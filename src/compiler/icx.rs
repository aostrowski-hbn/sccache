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
use std::ffi::OsString;
use std::future::Future;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process;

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

        gcc::preprocess(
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
        .await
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

// ICX-specific argument definitions.
// ICX accepts all Clang args (inherited via gcc::ARGS) plus Intel-specific flags.
counted_array!(pub static ARGS: [ArgInfo<gcc::ArgData>; _] = [
    // Intel-specific passthrough flags
    take_arg!("--dependent-lib", OsString, Concatenated(b'='), PassThrough),
    take_arg!("--serialize-diagnostics", OsString, Separated, PassThrough),
    take_arg!("--target", OsString, Separated, PassThrough),
    // Clang-compatible flags (same as clang.rs)
    take_arg!("-MF", PathBuf, CanBeSeparated, DepArgumentPath),
    take_arg!("-MQ", OsString, CanBeSeparated, DepTarget),
    take_arg!("-MT", OsString, CanBeSeparated, DepTarget),
    take_arg!("-Xclang", OsString, Separated, XClang),
    take_arg!("-debug-info-kind", OsString, Concatenated(b'='), PassThrough),
    take_arg!("-dependency-file", PathBuf, Separated, DepArgumentPath),
    flag!("-fcolor-diagnostics", DiagnosticsColorFlag),
    take_arg!("-fdebug-compilation-dir", OsString, Separated, PassThrough),
    take_arg!("-fmodule-file", OsString, Concatenated(b'='), ExtraHashFileClangModuleFile),
    flag!("-fno-color-diagnostics", NoDiagnosticsColorFlag),
    flag!("-fno-profile-instr-generate", TooHardFlag),
    flag!("-fno-profile-instr-use", TooHardFlag),
    take_arg!("-fplugin", PathBuf, CanBeConcatenated(b'='), ExtraHashFile),
    flag!("-fprofile-instr-generate", ProfileGenerate),
    take_arg!("-fprofile-instr-use", PathBuf, Concatenated(b'='), ClangProfileUse),
    take_arg!("-fprofile-use", PathBuf, Concatenated(b'='), ClangProfileUse),
    take_arg!("-fsanitize-blacklist", PathBuf, Concatenated(b'='), ExtraHashFile),
    take_arg!("-fsanitize-ignorelist", PathBuf, Concatenated(b'='), ExtraHashFile),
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
            CompilerArguments::CannotCache(
                "multiple input files",
                Some("[\"bar.c\"]".to_string())
            ),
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
}
