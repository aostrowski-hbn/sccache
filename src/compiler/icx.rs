// Copyright 2026 Intel Corporation
// Copyright 2024 Mozilla Foundation
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

#![allow(unused_imports, dead_code, unused_variables)]

use crate::compiler::args::*;
use crate::compiler::c::{ArtifactDescriptor, CCompilerImpl, CCompilerKind, ParsedArguments};
use crate::compiler::gcc::ArgData::*;
use crate::compiler::{
    CCompileCommand, Cacheable, CompileCommand, CompilerArguments, Language, gcc, write_temp_file,
};
use crate::mock_command::{CommandCreator, CommandCreatorSync, RunCommand};
use crate::util::{OsStrExt, run_input_output};
use crate::{counted_array, dist};
use async_trait::async_trait;
use fs::File;
use fs_err as fs;
use regex::bytes::Regex;
use std::ffi::OsString;
use std::future::Future;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::LazyLock;

use crate::errors::*;

/// A struct on which to implement `CCompilerImpl` for Intel ICX/ICPX/DPCPP compilers.
///
/// ICX and ICPX are Intel's oneAPI DPC++/C++ compilers based on LLVM/Clang.
/// They define `__INTEL_LLVM_COMPILER` in addition to `__clang__`.
/// DPCPP is a deprecated alias for `icpx -fsycl`.
#[derive(Clone, Debug)]
pub struct Icx {
    /// true iff this is icpx (C++ mode) or dpcpp.
    pub icpx: bool,
    /// true iff this was invoked as `dpcpp` (implies -fsycl).
    pub is_dpcpp: bool,
    /// String from __VERSION__ macro.
    pub version: Option<String>,
}

#[async_trait]
impl CCompilerImpl for Icx {
    fn kind(&self) -> CCompilerKind {
        CCompilerKind::Icx
    }

    fn plusplus(&self) -> bool {
        self.icpx
    }

    fn version(&self) -> Option<String> {
        self.version.clone()
    }

    fn parse_arguments(
        &self,
        arguments: &[OsString],
        cwd: &Path,
        _env_vars: &[(OsString, OsString)],
    ) -> CompilerArguments<ParsedArguments> {
        // When invoked as dpcpp, implicitly add -fsycl if not already present
        if self.is_dpcpp && !arguments.iter().any(|a| a == "-fsycl") {
            let mut args_with_sycl = vec![OsString::from("-fsycl")];
            args_with_sycl.extend_from_slice(arguments);
            return gcc::parse_arguments(
                &args_with_sycl,
                cwd,
                (&gcc::ARGS[..], &ARGS[..]),
                self.icpx,
                self.kind(),
            );
        }

        gcc::parse_arguments(
            arguments,
            cwd,
            (&gcc::ARGS[..], &ARGS[..]),
            self.icpx,
            self.kind(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    async fn preprocess<T>(
        &self,
        creator: &T,
        executable: &Path,
        parsed_args: &ParsedArguments,
        cwd: &Path,
        env_vars: &[(OsString, OsString)],
        may_dist: bool,
        rewrite_includes_only: bool,
        preprocessor_cache_mode: bool,
    ) -> Result<process::Output>
    where
        T: CommandCreatorSync,
    {
        let ignorable_whitespace_flags = if preprocessor_cache_mode {
            vec![]
        } else {
            // ICX supports -fminimize-whitespace (it's Clang-based)
            let mut flags = vec!["-P".to_string()];
            if parsed_args.language != Language::AssemblerToPreprocess {
                flags.push("-fminimize-whitespace".to_string());
            }
            flags
        };

        // -P is skipped in distributed or profile-generate mode, so #line
        // directives are preserved.  ICX SYCL may emit references to
        // /tmp/icx-<random>/ temp files whose paths change every run.
        // Normalize them so the hash stays deterministic.
        let needs_temp_path_normalization =
            may_dist || parsed_args.profile_generate || preprocessor_cache_mode;

        let mut output = gcc::preprocess(
            creator,
            executable,
            parsed_args,
            cwd,
            env_vars,
            may_dist,
            self.kind(),
            rewrite_includes_only,
            ignorable_whitespace_flags,
            language_to_icx_arg,
        )
        .await?;

        if needs_temp_path_normalization && output.status.success() {
            output.stdout = normalize_icx_temp_paths(&output.stdout);
        }

        Ok(output)
    }

    /// Return ICX/ICPX .cfg files that live next to the compiler binary.
    /// These config files can contain default flags that affect compilation.
    fn extra_compiler_config_files(&self, executable: &Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        if let Some(bin_dir) = executable.parent() {
            for cfg_name in &["icpx.cfg", "icx.cfg"] {
                let cfg_path = bin_dir.join(cfg_name);
                if cfg_path.exists() {
                    files.push(cfg_path);
                }
            }
        }
        files
    }

    fn generate_compile_commands<T>(
        &self,
        path_transformer: &mut dist::PathTransformer,
        executable: &Path,
        parsed_args: &ParsedArguments,
        cwd: &Path,
        env_vars: &[(OsString, OsString)],
        rewrite_includes_only: bool,
    ) -> Result<(
        Box<dyn CompileCommand<T>>,
        Option<dist::CompileCommand>,
        Cacheable,
    )>
    where
        T: CommandCreatorSync,
    {
        gcc::generate_compile_commands(
            path_transformer,
            executable,
            parsed_args,
            cwd,
            env_vars,
            self.kind(),
            rewrite_includes_only,
            language_to_icx_arg,
        )
        .map(|(command, dist_command, cacheable)| {
            (CCompileCommand::new(command), dist_command, cacheable)
        })
    }
}

/// Map Language to the ICX -x argument value.
/// ICX uses the same language argument names as Clang.
pub fn language_to_icx_arg(lang: Language) -> Option<&'static str> {
    lang.to_clang_arg()
}

/// Regex matching `/tmp/icx-<random>/filename-<hex>.ext` paths in preprocessor output.
/// ICX SYCL creates temporary wrapper files under /tmp/icx-<random>/ with random
/// names that change every invocation. These appear in #line directives and would
/// make the hash non-deterministic when -P is not used (distributed mode).
static ICX_TMP_PATH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"/tmp/icx-[0-9a-f]+/([^"'\s]+?)(?:-[0-9a-f]+)(\.\w+)"#)
        .expect("invalid ICX temp path regex")
});

/// Normalize ICX temporary paths in preprocessor output.
///
/// Replaces `/tmp/icx-<random>/Filename-<hex>.ext` with `<icx-tmp>/Filename.ext`
/// so that the preprocessor output hash is deterministic across invocations.
fn normalize_icx_temp_paths(output: &[u8]) -> Vec<u8> {
    ICX_TMP_PATH_RE
        .replace_all(output, b"<icx-tmp>/$1$2" as &[u8])
        .into_owned()
}

// ICX-specific argument definitions.
// ICX accepts all Clang args (inherited via gcc::ARGS) plus Intel-specific flags
// and SYCL-specific flags.
// NOTE: Entries MUST be sorted alphabetically by flag string.
counted_array!(pub static ARGS: [ArgInfo<gcc::ArgData>; _] = [
    take_arg!("--dependent-lib", OsString, Concatenated(b'='), PassThrough),
    take_arg!("--serialize-diagnostics", OsString, Separated, PassThrough),
    take_arg!("--target", OsString, Separated, PassThrough),
    take_arg!("-MF", PathBuf, CanBeSeparated, DepArgumentPath),
    take_arg!("-MQ", OsString, CanBeSeparated, DepTarget),
    take_arg!("-MT", OsString, CanBeSeparated, DepTarget),
    take_arg!("-Xclang", OsString, Separated, XClang),
    take_arg!("-Xs", OsString, Separated, PassThrough),
    take_arg!("-Xsycl-target-backend", OsString, Concatenated(b'='), PassThrough),
    take_arg!("-Xsycl-target-frontend", OsString, Concatenated(b'='), PassThrough),
    take_arg!("-Xsycl-target-linker", OsString, Concatenated(b'='), PassThrough),
    take_arg!("-debug-info-kind", OsString, Concatenated(b'='), PassThrough),
    take_arg!("-dependency-file", PathBuf, Separated, DepArgumentPath),
    flag!("-fcolor-diagnostics", DiagnosticsColorFlag),
    take_arg!("-fdebug-compilation-dir", OsString, Separated, PassThrough),
    take_arg!("-fmodule-file", OsString, Concatenated(b'='), ExtraHashFileClangModuleFile),
    flag!("-fno-color-diagnostics", NoDiagnosticsColorFlag),
    flag!("-fno-profile-instr-generate", TooHardFlag),
    flag!("-fno-profile-instr-use", TooHardFlag),
    flag!("-fno-sycl-dead-args-optimization", PassThroughFlag),
    flag!("-fno-sycl-early-optimizations", PassThroughFlag),
    flag!("-fno-sycl-id-queries-fit-in-int", PassThroughFlag),
    flag!("-fno-sycl-instrument-device-code", PassThroughFlag),
    flag!("-fno-sycl-rdc", PassThroughFlag),
    take_arg!("-fplugin", PathBuf, CanBeConcatenated(b'='), ExtraHashFile),
    flag!("-fprofile-instr-generate", ProfileGenerate),
    take_arg!("-fprofile-instr-use", PathBuf, Concatenated(b'='), ClangProfileUse),
    take_arg!("-fprofile-use", PathBuf, Concatenated(b'='), ClangProfileUse),
    take_arg!("-fsanitize-blacklist", PathBuf, Concatenated(b'='), ExtraHashFile),
    take_arg!("-fsanitize-ignorelist", PathBuf, Concatenated(b'='), ExtraHashFile),
    // SYCL flags — affect compilation output (go into cache key via PassThrough/common_args)
    flag!("-fsycl", PassThroughFlag),
    flag!("-fsycl-dead-args-optimization", PassThroughFlag),
    take_arg!("-fsycl-default-sub-group-size", OsString, Separated, PassThrough),
    take_arg!("-fsycl-device-code-split", OsString, Concatenated(b'='), PassThrough),
    take_arg!("-fsycl-device-obj", OsString, Concatenated(b'='), PassThrough),
    flag!("-fsycl-device-only", PassThroughFlag),
    flag!("-fsycl-embed-ir", PassThroughFlag),
    take_arg!("-fsycl-force-target", OsString, Concatenated(b'='), PassThrough),
    flag!("-fsycl-fp32-prec-sqrt", PassThroughFlag),
    flag!("-fsycl-fp64-conv-emu", PassThroughFlag),
    take_arg!("-fsycl-host-compiler", OsString, Concatenated(b'='), PassThrough),
    take_arg!("-fsycl-host-compiler-options", OsString, Concatenated(b'='), PassThrough),
    flag!("-fsycl-host-only", PassThroughFlag),
    flag!("-fsycl-id-queries-fit-in-int", PassThroughFlag),
    flag!("-fsycl-instrument-device-code", PassThroughFlag),
    take_arg!("-fsycl-libspirv-path", PathBuf, Concatenated(b'='), ExtraHashFile),
    // -fsycl-link is a link-time flag — not cacheable
    flag!("-fsycl-link", TooHardFlag),
    // -fsycl-max-parallel-link-jobs is a link-time parallelism control
    take_arg!("-fsycl-max-parallel-link-jobs", OsString, Concatenated(b'='), TooHard),
    flag!("-fsycl-optimize-non-user-code", PassThroughFlag),
    take_arg!("-fsycl-range-rounding", OsString, Concatenated(b'='), PassThrough),
    take_arg!("-fsycl-targets", OsString, Concatenated(b'='), PassThrough),
    take_arg!("-gcc-toolchain", OsString, Separated, PassThrough),
    take_arg!("-include-pch", PathBuf, CanBeSeparated, PreprocessorArgumentPath),
    take_arg!("-mllvm", OsString, Separated, PassThrough),
    take_arg!("-target", OsString, Separated, PassThrough),
]);

#[cfg(test)]
mod test {
    use super::*;
    use crate::compiler::gcc;
    use crate::compiler::*;
    use crate::mock_command::*;
    use std::collections::HashMap;
    use std::future::Future;
    use std::path::PathBuf;

    fn parse_arguments_(arguments: Vec<String>) -> CompilerArguments<ParsedArguments> {
        let arguments = arguments.iter().map(OsString::from).collect::<Vec<_>>();
        Icx {
            icpx: false,
            is_dpcpp: false,
            version: None,
        }
        .parse_arguments(&arguments, &std::env::current_dir().unwrap(), &[])
    }

    fn parse_arguments_icpx(arguments: Vec<String>) -> CompilerArguments<ParsedArguments> {
        let arguments = arguments.iter().map(OsString::from).collect::<Vec<_>>();
        Icx {
            icpx: true,
            is_dpcpp: false,
            version: None,
        }
        .parse_arguments(&arguments, &std::env::current_dir().unwrap(), &[])
    }

    macro_rules! parses {
        ( $( $s:expr ),* ) => {
            match parse_arguments_(vec![ $( $s.to_string(), )* ]) {
                CompilerArguments::Ok(a) => a,
                o => panic!("Got unexpected parse result: {:?}", o),
            }
        }
    }

    macro_rules! parses_icpx {
        ( $( $s:expr ),* ) => {
            match parse_arguments_icpx(vec![ $( $s.to_string(), )* ]) {
                CompilerArguments::Ok(a) => a,
                o => panic!("Got unexpected parse result: {:?}", o),
            }
        }
    }

    #[test]
    fn test_parse_arguments_simple_c() {
        let a = parses!("-c", "foo.c", "-o", "foo.o");
        assert_eq!(Some("foo.c"), a.input.to_str());
        assert_eq!(Language::C, a.language);
        assert_map_contains!(
            a.outputs,
            (
                "obj",
                ArtifactDescriptor {
                    path: PathBuf::from("foo.o"),
                    optional: false
                }
            )
        );
        assert!(a.preprocessor_args.is_empty());
        assert!(a.common_args.is_empty());
    }

    #[test]
    fn test_parse_arguments_simple_cxx() {
        let a = parses_icpx!("-c", "foo.cpp", "-o", "foo.o");
        assert_eq!(Some("foo.cpp"), a.input.to_str());
        assert_eq!(Language::Cxx, a.language);
        assert_map_contains!(
            a.outputs,
            (
                "obj",
                ArtifactDescriptor {
                    path: PathBuf::from("foo.o"),
                    optional: false
                }
            )
        );
    }

    #[test]
    fn test_parse_arguments_with_optimization() {
        let a = parses!("-c", "foo.c", "-o", "foo.o", "-O2");
        assert_eq!(Some("foo.c"), a.input.to_str());
        assert_eq!(1, a.common_args.len());
        assert_eq!(Some("-O2"), a.common_args[0].to_str());
    }

    #[test]
    fn test_parse_arguments_with_debug() {
        let a = parses!("-c", "foo.c", "-o", "foo.o", "-g");
        assert_eq!(Some("foo.c"), a.input.to_str());
        assert_eq!(1, a.common_args.len());
        assert_eq!(Some("-g"), a.common_args[0].to_str());
    }

    #[test]
    fn test_parse_arguments_with_include() {
        let a = parses!("-c", "foo.c", "-o", "foo.o", "-I", "/path/to/include");
        assert_eq!(Some("foo.c"), a.input.to_str());
        // -I /path is a single preprocessor arg with CanBeSeparated
        assert_eq!(1, a.preprocessor_args.len());
    }

    #[test]
    fn test_parse_arguments_multiple_inputs() {
        // Multiple inputs should not parse.
        assert_eq!(
            CompilerArguments::CannotCache("multiple input files", Some("[\"bar.c\"]".to_string())),
            parse_arguments_(vec![
                "-c".to_string(),
                "foo.c".to_string(),
                "bar.c".to_string(),
            ])
        );
    }

    #[test]
    fn test_parse_arguments_link_only() {
        // No -c flag means linking, which is not cacheable.
        assert_eq!(
            CompilerArguments::NotCompilation,
            parse_arguments_(vec!["foo.c".to_string()])
        );
    }

    // --- SYCL flag parsing tests ---

    fn parse_arguments_dpcpp(arguments: Vec<String>) -> CompilerArguments<ParsedArguments> {
        let arguments = arguments.iter().map(OsString::from).collect::<Vec<_>>();
        Icx {
            icpx: true,
            is_dpcpp: true,
            version: None,
        }
        .parse_arguments(&arguments, &std::env::current_dir().unwrap(), &[])
    }

    macro_rules! parses_dpcpp {
        ( $( $s:expr ),* ) => {
            match parse_arguments_dpcpp(vec![ $( $s.to_string(), )* ]) {
                CompilerArguments::Ok(a) => a,
                o => panic!("Got unexpected parse result: {:?}", o),
            }
        }
    }

    #[test]
    fn test_fsycl_flag_in_common_args() {
        let a = parses_icpx!("-c", "foo.cpp", "-o", "foo.o", "-fsycl");
        assert_eq!(Language::Cxx, a.language);
        assert!(
            a.common_args.iter().any(|a| a == "-fsycl"),
            "common_args should contain -fsycl, got: {:?}",
            a.common_args
        );
    }

    #[test]
    fn test_fsycl_targets_in_common_args() {
        let a = parses_icpx!(
            "-c",
            "foo.cpp",
            "-o",
            "foo.o",
            "-fsycl",
            "-fsycl-targets=spir64_gen"
        );
        assert!(
            a.common_args
                .iter()
                .any(|a| a.to_string_lossy().contains("spir64_gen")),
            "common_args should contain -fsycl-targets=spir64_gen, got: {:?}",
            a.common_args
        );
    }

    #[test]
    fn test_fsycl_device_only_in_common_args() {
        let a = parses_icpx!(
            "-c",
            "foo.cpp",
            "-o",
            "foo.o",
            "-fsycl",
            "-fsycl-device-only"
        );
        assert!(
            a.common_args.iter().any(|a| a == "-fsycl-device-only"),
            "common_args should contain -fsycl-device-only, got: {:?}",
            a.common_args
        );
    }

    #[test]
    fn test_fsycl_host_only_in_common_args() {
        let a = parses_icpx!("-c", "foo.cpp", "-o", "foo.o", "-fsycl", "-fsycl-host-only");
        assert!(
            a.common_args.iter().any(|a| a == "-fsycl-host-only"),
            "common_args should contain -fsycl-host-only, got: {:?}",
            a.common_args
        );
    }

    #[test]
    fn test_xs_device_backend_flags() {
        let a = parses_icpx!(
            "-c",
            "foo.cpp",
            "-o",
            "foo.o",
            "-fsycl",
            "-Xs",
            "-device pvc"
        );
        assert!(
            a.common_args
                .iter()
                .any(|a| a.to_string_lossy().contains("-device pvc")),
            "common_args should contain -Xs device flags, got: {:?}",
            a.common_args
        );
    }

    #[test]
    fn test_fsycl_link_is_not_cacheable() {
        // -fsycl-link is a link-time flag, should cause TooHard
        assert_eq!(
            CompilerArguments::CannotCache("-fsycl-link", None),
            parse_arguments_icpx(vec![
                "-c".to_string(),
                "foo.cpp".to_string(),
                "-o".to_string(),
                "foo.o".to_string(),
                "-fsycl".to_string(),
                "-fsycl-link".to_string(),
            ])
        );
    }

    #[test]
    fn test_fsycl_max_parallel_link_jobs_is_not_cacheable() {
        assert_eq!(
            CompilerArguments::CannotCache("-fsycl-max-parallel-link-jobs", None),
            parse_arguments_icpx(vec![
                "-c".to_string(),
                "foo.cpp".to_string(),
                "-o".to_string(),
                "foo.o".to_string(),
                "-fsycl".to_string(),
                "-fsycl-max-parallel-link-jobs=4".to_string(),
            ])
        );
    }

    #[test]
    fn test_dpcpp_implicit_fsycl() {
        // When invoked as dpcpp, -fsycl should be implicitly added
        let a = parses_dpcpp!("-c", "foo.cpp", "-o", "foo.o");
        assert!(
            a.common_args.iter().any(|a| a == "-fsycl"),
            "dpcpp should implicitly add -fsycl to common_args, got: {:?}",
            a.common_args
        );
    }

    #[test]
    fn test_dpcpp_explicit_fsycl_no_duplicate() {
        // When invoked as dpcpp with explicit -fsycl, should not duplicate
        let a = parses_dpcpp!("-c", "foo.cpp", "-o", "foo.o", "-fsycl");
        let fsycl_count = a
            .common_args
            .iter()
            .filter(|a| a.to_string_lossy() == "-fsycl")
            .count();
        assert_eq!(
            1, fsycl_count,
            "dpcpp with explicit -fsycl should have exactly one -fsycl, got {}",
            fsycl_count
        );
    }

    #[test]
    fn test_fno_sycl_rdc_in_common_args() {
        let a = parses_icpx!("-c", "foo.cpp", "-o", "foo.o", "-fsycl", "-fno-sycl-rdc");
        assert!(
            a.common_args.iter().any(|a| a == "-fno-sycl-rdc"),
            "common_args should contain -fno-sycl-rdc, got: {:?}",
            a.common_args
        );
    }

    #[test]
    fn test_extra_compiler_config_files() {
        use std::fs;
        use tempfile::TempDir;

        let icx = Icx {
            icpx: true,
            is_dpcpp: false,
            version: None,
        };

        // Create a temp dir with .cfg files
        let tmp = TempDir::new().unwrap();
        let bin_dir = tmp.path();
        let icpx_cfg = bin_dir.join("icpx.cfg");
        let icx_cfg = bin_dir.join("icx.cfg");
        fs::write(&icpx_cfg, "-O2\n").unwrap();
        fs::write(&icx_cfg, "").unwrap();

        let executable = bin_dir.join("icpx");
        let files = icx.extra_compiler_config_files(&executable);
        assert_eq!(files.len(), 2);
        assert!(files.contains(&icpx_cfg));
        assert!(files.contains(&icx_cfg));

        // No .cfg files → empty
        let tmp2 = TempDir::new().unwrap();
        let executable2 = tmp2.path().join("icpx");
        let files2 = icx.extra_compiler_config_files(&executable2);
        assert!(files2.is_empty());
    }

    #[test]
    fn test_normalize_icx_temp_paths() {
        // Typical #line directive with ICX temp path
        let input = b"# 1 \"/tmp/icx-a1b2c3d4/FakeQuantize-header-74ef1c.h\" 1\nint x;\n";
        let output = normalize_icx_temp_paths(input);
        assert_eq!(
            String::from_utf8_lossy(&output),
            "# 1 \"<icx-tmp>/FakeQuantize-header.h\" 1\nint x;\n"
        );
    }

    #[test]
    fn test_normalize_icx_temp_paths_multiple() {
        let input = b"# 1 \"/tmp/icx-aabb/Wrap-abcd12.hpp\" 1\n# 2 \"/tmp/icx-aabb/Other-ff0011.h\" 3\n";
        let output = normalize_icx_temp_paths(input);
        let result = String::from_utf8_lossy(&output);
        assert!(
            result.contains("<icx-tmp>/Wrap.hpp"),
            "got: {}",
            result
        );
        assert!(
            result.contains("<icx-tmp>/Other.h"),
            "got: {}",
            result
        );
    }

    #[test]
    fn test_normalize_icx_temp_paths_no_match() {
        // Normal paths should be untouched
        let input = b"# 1 \"/usr/include/stdio.h\" 1\nint x;\n";
        let output = normalize_icx_temp_paths(input);
        assert_eq!(output, input);
    }

    #[test]
    fn test_normalize_icx_temp_paths_different_random_same_result() {
        let input1 = b"# 1 \"/tmp/icx-111111/Kernel-aaaaaa.h\" 1\n";
        let input2 = b"# 1 \"/tmp/icx-222222/Kernel-bbbbbb.h\" 1\n";
        let out1 = normalize_icx_temp_paths(input1);
        let out2 = normalize_icx_temp_paths(input2);
        assert_eq!(out1, out2, "Different random suffixes should normalize to same output");
    }

    #[test]
    fn test_fsycl_device_code_split_value() {
        let a = parses_icpx!(
            "-c",
            "foo.cpp",
            "-o",
            "foo.o",
            "-fsycl",
            "-fsycl-device-code-split=per_kernel"
        );
        assert!(
            a.common_args
                .iter()
                .any(|a| a.to_string_lossy().contains("per_kernel")),
            "common_args should contain -fsycl-device-code-split=per_kernel, got: {:?}",
            a.common_args
        );
    }
}
