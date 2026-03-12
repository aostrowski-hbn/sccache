Intel ICX/ICPX/DPCPP/SYCL Quickstart
======================================

This guide covers setting up sccache for caching and distributed compilation with
Intel's ICX, ICPX, and DPCPP compilers, including SYCL kernel compilation.

Prerequisites
-------------

- **Intel oneAPI DPC++/C++ Compiler** (2024.0 or later)
  - Source `setvars.sh` or manually add the compiler bin directory to `PATH`
- **Rust toolchain** (for building sccache from this fork)
- **bubblewrap** (`bwrap`) — required on build servers for distributed compilation

Building sccache
----------------

```
# Local caching only:
cargo build --release

# With distributed compilation support:
cargo build --release --features="dist-client dist-server"
```

This produces:
- `target/release/sccache` — the client/wrapper binary
- `target/release/sccache-dist` — the scheduler/server binary (with `dist-server`)

Local Caching Setup
-------------------

### Start the server

```bash
export SCCACHE_DIR=/path/to/cache     # where cached objects are stored
export SCCACHE_CACHE_SIZE=20G         # see "Cache Size" below
sccache --start-server
```

### Use as compiler wrapper

```bash
# Standard C/C++ compilation
sccache icx -c -O2 file.c
sccache icpx -c -O2 file.cpp

# SYCL compilation (fat objects with device + host code)
sccache icpx -fsycl -c -O2 file.cpp

# SYCL with specific device targets
sccache icpx -fsycl -fsycl-targets=spir64_gen -Xs "-device pvc" -c -O2 file.cpp

# dpcpp (deprecated alias for icpx -fsycl)
sccache dpcpp -c -O2 file.cpp
```

### Check statistics

```bash
sccache --show-stats
```

Cache Size Recommendations
--------------------------

SYCL "fat objects" embed both host object code and device bitcode (LLVM BC or SPIR-V),
making them significantly larger than standard `.o` files. Recommended cache sizes:

| Workload | `SCCACHE_CACHE_SIZE` |
|---|---|
| Small project, no SYCL | `10G` (default) |
| Medium project with SYCL | `20G` |
| Large project, multiple `-fsycl-targets` | `50G` |
| CI with many configurations | `100G` |

Different `-fsycl-targets=` values (e.g., `spir64` vs `spir64_gen`) produce different
cache entries, so multi-target builds multiply cache usage.

CMake Integration
-----------------

### Option 1: CMake variables (recommended)

```bash
cmake -DCMAKE_C_COMPILER_LAUNCHER=sccache \
      -DCMAKE_CXX_COMPILER_LAUNCHER=sccache \
      ..
```

### Option 2: In CMakeLists.txt

```cmake
find_program(SCCACHE sccache)
if(SCCACHE)
    set(CMAKE_C_COMPILER_LAUNCHER ${SCCACHE})
    set(CMAKE_CXX_COMPILER_LAUNCHER ${SCCACHE})
endif()
```

### Notes for SYCL projects

`CMAKE_CXX_COMPILER_LAUNCHER` works with `icpx` and `dpcpp`. sccache intercepts
the outer compiler invocation and caches the result, including fat objects produced
by `-fsycl -c`.

Linking (`-fsycl` without `-c`) is not cached — sccache only caches compilation steps.
The `-fsycl-max-parallel-link-jobs=N` flag is a link-time setting and is correctly
passed through to the linker.

Essential Settings
------------------

| Environment Variable | Description | Default |
|---|---|---|
| `SCCACHE_DIR` | Local cache directory | `~/.cache/sccache` |
| `SCCACHE_CACHE_SIZE` | Maximum cache size | `10G` |
| `SCCACHE_LOG` | Log level (`error`, `warn`, `info`, `debug`, `trace`) | `warn` |
| `SCCACHE_IDLE_TIMEOUT` | Server idle timeout in seconds | `600` |
| `SCCACHE_C_CUSTOM_CACHE_BUSTER` | Custom string to include in cache key hash | (none) |

Distributed Compilation
------------------------

Distributed compilation sends the preprocessed source and compiler toolchain to
remote build servers. For ICX/SYCL, the toolchain package includes:

- Compiler binaries (`icpx`, `icx`)
- SYCL internal tools (`clang-offload-bundler`, `llvm-spirv`, `sycl-post-link`, etc.)
- SYCL headers and device bitcode libraries (`libsycl-*.bc`)
- Clang built-in headers
- Compiler configuration files (`.cfg`)

### Configure the scheduler

Create `scheduler.conf`:

```toml
public_addr = "127.0.0.1:10600"

[client_auth]
type = "token"
token = "my_token"

[server_auth]
type = "jwt_hs256"
secret_key = "my_secret"
```

### Configure build servers

Create `server.conf` on each build server:

```toml
# Must be unique per server
public_addr = "127.0.0.1:10501"
scheduler_url = "http://127.0.0.1:10600"

[builder]
type = "overlay"
build_dir = "/tmp/sccache-build"
bwrap_path = "/usr/bin/bwrap"

# Size for caching received toolchains — set large for ICX/SYCL
toolchain_cache_size = 5368709120  # 5 GB

[scheduler_auth]
type = "jwt_token"
token = "my_server_token"
```

**Important**: Set `toolchain_cache_size` to at least 5 GB. The ICX/SYCL toolchain
package is large (~500 MB–1 GB) due to device libraries and headers.

### Configure the client

Create `~/.config/sccache/config`:

```toml
[dist]
scheduler_url = "http://127.0.0.1:10600"

[dist.auth]
type = "token"
token = "my_token"
```

### Start services

```bash
# Scheduler (Terminal 1)
SCCACHE_NO_DAEMON=1 sccache-dist scheduler --config scheduler.conf

# Build server (Terminal 2)
sudo SCCACHE_NO_DAEMON=1 sccache-dist server --config server.conf

# Client — use sccache normally
sccache --start-server
sccache icpx -fsycl -c -O2 file.cpp
```

Testing Distributed Compilation Locally
----------------------------------------

To test on a single machine, run multiple build servers with different ports:

```bash
# Terminal 1: Scheduler
SCCACHE_NO_DAEMON=1 sccache-dist scheduler --config scheduler.conf

# Terminal 2: Build server 1 (port 10501)
sudo SCCACHE_NO_DAEMON=1 sccache-dist server --config server1.conf

# Terminal 3: Build server 2 (port 10502)
sudo SCCACHE_NO_DAEMON=1 sccache-dist server --config server2.conf

# Terminal 4: Client
sccache --start-server
sccache icpx -fsycl -c -O2 -o out1.o file1.cpp &
sccache icpx -fsycl -c -O2 -o out2.o file2.cpp &
wait
sccache --show-stats  # should show distributed compilations
```

Each server needs a unique `public_addr` port in its config file. The scheduler
automatically distributes work across all registered servers.

Troubleshooting
---------------

### "unsupported compiler" error

Ensure you're using sccache built from this fork. The upstream sccache does not
recognize ICX/ICPX/DPCPP as supported compilers.

### Cache misses when expecting hits

- Check that the same `-fsycl-targets=` flags are used — different targets produce
  different cache keys
- Verify compiler version hasn't changed (`icpx --version`)
- Check for differences in `.cfg` files — these are included in the cache key hash
- Use `SCCACHE_LOG=debug sccache icpx ...` to see detailed hashing information

### `-fsycl-link` is not cached

This is expected. `-fsycl-link` is a device-only link step, not a compilation.
sccache only caches compilation (`-c`).

### Large cache usage

SYCL fat objects are larger than standard objects. If cache fills up quickly:
- Increase `SCCACHE_CACHE_SIZE`
- Consider separate cache directories for different target configurations
- Use `sccache --zero-stats` followed by a build to measure actual cache usage

### Distributed compilation: toolchain upload is slow

The ICX/SYCL toolchain is large. After the first upload, the toolchain is cached
on each build server (controlled by `toolchain_cache_size`). Subsequent builds
should be fast.
