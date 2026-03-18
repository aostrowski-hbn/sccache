Intel ICX/ICPX/DPCPP/SYCL Quickstart
======================================

This guide covers setting up sccache for caching and distributed compilation with
Intel's ICX, ICPX, and DPCPP compilers, including SYCL kernel compilation.

Architecture Overview
---------------------

sccache has two modes: **local caching** and **distributed compilation**.

**Local caching** uses two processes on one machine:

- **`sccache`** (client) — wraps your compiler invocation, talks to the local server
- **`sccache` server** (daemon) — started automatically or via `sccache --start-server`,
  manages the local cache, hashes inputs, and runs compilations

**Distributed compilation** adds two more processes:

- **scheduler** (`sccache-dist scheduler`) — central dispatcher that receives compilation
  requests from clients and assigns them to available build servers
- **build server** (`sccache-dist server`) — runs on each build machine, receives
  preprocessed source + toolchain from the client via the scheduler, compiles inside
  a bubblewrap sandbox, and returns the result

The typical flow is:

```
Client (sccache) ──► Scheduler (HTTP) ──► Build Server (HTTPS, bwrap sandbox)
       │                                        │
       │   preprocessed source + toolchain      │
       └───────────────────────────────────────►│
                                                │
       ◄────────────────────────────────────────┘  (compiled object)
```

The scheduler itself listens on **HTTP** (not HTTPS). Build servers generate
self-signed TLS certificates and communicate with clients over HTTPS. The
scheduler distributes these certificates to clients as part of job allocation.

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
- `target/release/sccache-dist` — the scheduler/build-server binary (with `dist-server`)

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

# SYCL compile+link in one step (also cached — sccache automatically splits
# into a cached compile step followed by an uncached link step)
sccache icpx -fsycl -fsycl-targets=spir64_gen -Xs "-device pvc" -O2 -o my_app file.cpp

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

For compile+link targets (single-source executables without a separate `-c` step),
sccache automatically splits the command into a cached compile step and an uncached
link step. The expensive device compilation is still cached.

Linking (`-fsycl` without `-c` and without a source file) is not cached — sccache
only caches compilation steps.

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

- Internal compiler binaries (`clang++`, `clang`) — `icpx` is a driver that delegates
  to these
- SYCL internal tools (`clang-offload-bundler`, `llvm-spirv`, `sycl-post-link`,
  `llvm-objcopy`, etc.)
- Compiler driver binaries (`icpx`, `icx`)
- SYCL headers and device bitcode libraries (`libsycl-*.bc`)
- Clang built-in headers (`lib/clang/N/include/`)
- Compiler configuration files (`.cfg`)

### Generate authentication tokens

Distributed compilation uses token-based authentication. Three types of tokens
are needed and they must be consistent across configs:

1. **Client token** — a shared secret between the scheduler and all clients.
   Clients present this token to prove they are authorized to submit jobs.

2. **Scheduler secret key** — an HMAC-SHA256 key used by the scheduler to
   sign and verify JWT tokens for build servers.

3. **Build server token** — a JWT token generated *from* the scheduler's
   secret key. Each build server gets its own token (bound to its address).

Generate them with `sccache-dist auth`:

```bash
# 1. Generate the client token (shared between scheduler and clients)
sccache-dist auth generate-shared-token
# Example output: kAsn4ctwxgmPHqMYPvNO4grnTNz9FyN1_FUAiHKCBh4

# 2. Generate the scheduler's secret key
sccache-dist auth generate-jwt-hs256-key
# Example output: S6KYkiSQEHg5aF3UnDvWXDEgScVmey4sxw_5-DQjs58

# 3. Generate a build server token FROM the scheduler's secret key.
#    Run this once per build server, using its public_addr as --server.
sccache-dist auth generate-jwt-hs256-server-token \
    --server 127.0.0.1:10501 \
    --secret-key "S6KYkiSQEHg5aF3UnDvWXDEgScVmey4sxw_5-DQjs58"
# Or read the key from the scheduler config directly:
sccache-dist auth generate-jwt-hs256-server-token \
    --server 127.0.0.1:10501 \
    --config scheduler.conf
```

### Configure the scheduler

Create `scheduler.conf`:

```toml
public_addr = "127.0.0.1:10600"

[client_auth]
type = "token"
token = "<CLIENT_TOKEN from step 1>"

[server_auth]
type = "jwt_hs256"
secret_key = "<SECRET_KEY from step 2>"
```

### Configure build servers

Create `server.conf` on each build server:

```toml
# Must be unique per build server
public_addr = "127.0.0.1:10501"
# Scheduler uses HTTP (not HTTPS) — see architecture note above
scheduler_url = "http://127.0.0.1:10600"

# Where received toolchains are cached on this build server
cache_dir = "/tmp/sccache-dist-toolchains"

# Maximum size for caching received toolchains — set large for ICX/SYCL
toolchain_cache_size = 5368709120  # 5 GB

[builder]
type = "overlay"
build_dir = "/tmp/sccache-build"
bwrap_path = "/usr/bin/bwrap"

[scheduler_auth]
type = "jwt_token"
token = "<SERVER_TOKEN from step 3>"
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
token = "<CLIENT_TOKEN from step 1 — must match scheduler's [client_auth] token>"
```

### Start services

```bash
# Scheduler (Terminal 1)
SCCACHE_NO_DAEMON=1 sccache-dist scheduler --config scheduler.conf

# Build server (Terminal 2) — requires root for bubblewrap sandboxing
sudo SCCACHE_NO_DAEMON=1 sccache-dist server --config server.conf

# Client — use sccache normally (Terminal 3)
sccache --start-server

# Verify distributed compilation is connected
sccache --dist-status
# Should show: {"SchedulerStatus":["http://...","num_servers":1,...]}

sccache icpx -fsycl -c -O2 file.cpp
```

Testing Distributed Compilation Locally
----------------------------------------

To test on a single machine, run multiple build servers with different ports.
Generate a separate server token for each:

```bash
# Generate tokens (do this once)
CLIENT_TOKEN=$(sccache-dist auth generate-shared-token)
SECRET_KEY=$(sccache-dist auth generate-jwt-hs256-key)
SERVER1_TOKEN=$(sccache-dist auth generate-jwt-hs256-server-token \
    --server 127.0.0.1:10501 --secret-key "$SECRET_KEY")
SERVER2_TOKEN=$(sccache-dist auth generate-jwt-hs256-server-token \
    --server 127.0.0.1:10502 --secret-key "$SECRET_KEY")
# Write these into scheduler.conf, server1.conf, server2.conf, and client config.
```

Then start all processes:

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

Each build server needs a unique `public_addr` port and its own JWT token
(generated from the same scheduler secret key). The scheduler automatically
distributes work across all registered build servers.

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

### `-fsycl-link` caching

`-fsycl-link` device-link operations are automatically cached when both `-fsycl`
and `-fsycl-link` are present. The input `.o` file contents and all flags
(including `-fsycl-targets`, `-Xs`, `-fsycl-max-parallel-link-jobs`) contribute
to the cache key.

This works locally with no extra configuration. For distributed compilation,
device-link operations are currently **not** distributed because the build
servers would need `ocloc` and IGC tools. To enable distributed device-link,
set `dist_sycl_device_link = true` in the `[dist]` section of your config:

```toml
[dist]
scheduler_url = "http://scheduler:10600"
dist_sycl_device_link = true  # Package ocloc for distributed device-link
```

### Large cache usage

SYCL fat objects are larger than standard objects. If cache fills up quickly:
- Increase `SCCACHE_CACHE_SIZE`
- Consider separate cache directories for different target configurations
- Use `sccache --zero-stats` followed by a build to measure actual cache usage

### Distributed compilation: toolchain upload is slow

The ICX/SYCL toolchain is large. After the first upload, the toolchain is cached
on each build server (controlled by `toolchain_cache_size`) and on the client
side (`~/.cache/sccache-dist-client/`). Subsequent builds should be fast.

### Distributed compilation: stale toolchain cache

If you rebuild sccache with changes to the toolchain packager, the client-side
cache at `~/.cache/sccache-dist-client/` may serve a stale toolchain. Clear it:

```bash
rm -rf ~/.cache/sccache-dist-client/
sccache --stop-server && sccache --start-server
```

### Cache write errors after rebuilding sccache

If you rebuild the `sccache` binary but don't restart the server, the running
server is still the old binary. Stop and restart the server after every rebuild:

```bash
sccache --stop-server
sccache --start-server
```
