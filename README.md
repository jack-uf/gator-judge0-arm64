# Gator++ Native Judge0 (macOS, Windows, Linux)

Run Gator++ C++ challenges locally on **macOS (Apple Silicon & Intel)**, **Windows (Docker Desktop with WSL 2)**, or **Linux (`x86_64` & `arm64`)** using a single native Docker build with zero x86 emulation.

## What you need

- macOS (Apple Silicon or Intel), Windows 10/11 (with WSL 2), or Linux (`x86_64` or `arm64`).
- Docker Desktop (macOS/Windows) or Docker Engine with Compose v2 (Linux) installed and running.
- Git and an internet connection for the first build.

Everything else is included. You do not need to install Ruby, a compiler, or a database on your machine.

## Start Judge0

### Fast single-container Rust runner (recommended)

For Gator++ local development and high-throughput runs, use the drop-in Rust runner (`gator-judge0-rs`). It replaces Rails, Resque, Postgres, and Redis with one container using persistent `setns`/`pivot_root` sandboxes (per-box mount, network, and IPC namespaces, lazy PID-1 `gator-boxd` helpers with pre-installed multi-arch `seccomp-bpf` syscall allowlisting, and per-box cgroup v2 `memory.max`/`pids.max`/`cgroup.kill`), a single-fork LRU persistent GCC 13 `cc1plus` fork-zygote plugin (`gator_gcc_zygote.so` + `vfork(as)` + `mold --no-fork -s`), and multi-standard C++ precompiled headers:

```sh
git clone https://github.com/jack-uf/gator-judge0-arm64.git
cd gator-judge0-arm64
docker compose -f docker-compose.rust.yml up -d --build --wait
```

Gator++ submits with `wait=true&wait_ms=500`. A terminal response includes the result. If the wait budget expires, HTTP 202 returns the token while the same job continues. Poll `GET /submissions/{token}` until the status ID exceeds 2. The wait budget is capped at 60 seconds and does not change execution limits. A runner restart clears its in-memory jobs.

The Rust service requires writable cgroup v2 memory and process controllers, swap controls, cgroup.kill and a working seccomp filter. Startup fails if the host cannot provide them. Check the container logs and the Docker Linux VM configuration before retrying. The API rejects network-enabled jobs with HTTP 422. Keep the privileged container bound to loopback and dedicated to judging. These checks do not certify the host for public multi-tenant use.

Completed results are evicted oldest-first at 1,024 records or 64 MiB of combined output buffers in the supplied Compose configuration. `MAX_STORED_SUBMISSIONS` and `MAX_RESULT_MB` control these limits. They apply to retained stdout, stderr, compiler diagnostics and messages. Active jobs remain pollable and have a separate queue limit. The compiler cache, running jobs and process overhead also use memory. A runner restart clears the in-memory results.

The image builds the Rust binary with `cargo build --locked` using `rust-runner/Cargo.lock`. Commit dependency updates together with the lockfile. Run `python3 checks/check_submission.py` after startup to check bounded waiting, compiler diagnostics, source fidelity and time limits.

At startup the runner initializes one C++17 compiler worker with the grid runtime headers. The grid precompiled header is eligible only when the leading includes already request all seven headers (iostream, vector, string, limits, cstdio, cstdlib and cstring). The image builds this header for strict C++17 and verifies its checksum at startup. This trades some startup time and idle memory for a faster first submission. The worker counts toward the pool limit and expires after the configured idle period (300 seconds by default).

The compilation cache shares binaries and compiler diagnostics for exact source and additional-file archive bytes with matching compiler settings. Changes to whitespace, comments, or identifiers trigger a fresh compile. C++ macros can turn source spelling into output, and compiler diagnostics depend on the original layout. Run `python3 checks/check_submission.py` against the running service to check both source and header spelling.

On Windows, clone inside the WSL 2 Linux filesystem (for example `~/gator-judge0-arm64`) rather than `/mnt/c/...` so Docker mounts stay fast.

### Classic Ruby Judge0 stack

If you need full upstream Postgres/Redis persistence:

```sh
docker compose up -d --build --wait --wait-timeout 180
```

Then check that Judge0 responds:

```sh
curl -fsS http://localhost:2358/languages
```

You should see a list of supported languages. If startup fails or times out, use the troubleshooting commands below.

## Connect Gator++

Add these settings to your Gator++ backend's `.env` file:

```dotenv
JUDGE0_BASE_URL=http://localhost:2358
JUDGE0_CPP_LANGUAGE_ID=54
JUDGE0_CPU_TIME_LIMIT_SECONDS=2
JUDGE0_WALL_TIME_LIMIT_SECONDS=5
JUDGE0_MEMORY_LIMIT_KB=128000
GRID_LOCAL_RUNNER=false
```

Restart the backend, then open Gator Phone → Grid challenges and run a challenge.

Each collaborator starts Judge0 on their own Mac. These settings assume the backend runs directly on that same Mac.

If your backend runs in Docker, connect its running container to Judge0's network (replace `YOUR_BACKEND_CONTAINER` with its name):

```sh
docker network connect gator-judge0-arm64_default YOUR_BACKEND_CONTAINER
```

Set `JUDGE0_BASE_URL=http://server:2358` for that backend. If its container is recreated, reconnect it. For a permanent connection, add `gator-judge0-arm64_default` as an external network in the backend's Compose file.

## Try a C++ program

To test Judge0 without opening Gator++, run:

```sh
curl -fsS -X POST \
  'http://localhost:2358/submissions?base64_encoded=false&wait=true' \
  -H 'Content-Type: application/json' \
  -d '{"language_id":54,"source_code":"#include <iostream>\nint main() { std::cout << \"Judge0 works!\"; }","expected_output":"Judge0 works!"}'
```

The response should contain `"stdout": "Judge0 works!"` and a status of `Accepted`.

## Stop, restart, or update

Run these commands from the repository folder:

```sh
docker compose down                 # stop Judge0; keep saved submissions
docker compose up -d --wait --wait-timeout 180  # start it again
git pull --ff-only                  # get the latest repository changes
docker compose up -d --build --wait --wait-timeout 180  # rebuild after an update
```

## If something goes wrong

Check which services are running and view their recent logs:

```sh
docker compose ps
docker compose logs --tail=100 server worker db redis
```

- **Docker cannot connect:** open Docker Desktop and wait for it to finish starting.
- **Port 2358 is already in use:** stop the other Judge0 instance before starting this one.
- **Judge0 responds, but a submission stays queued:** check the worker logs for an error.
- **Gator++ cannot connect:** confirm the backend settings above and restart the backend.
- **Git refuses an update because of local changes:** commit your changes on a branch before updating. See [CONTRIBUTING.md](CONTRIBUTING.md).

This setup is for local use. It listens at `http://localhost:2358` and has no API authentication configured.

## License

GPL-3.0. Based on [Judge0](https://github.com/judge0/judge0). See [LICENSE](LICENSE) and [SOURCE_PROVENANCE.md](SOURCE_PROVENANCE.md) for licensing and source details.

To make changes, see [CONTRIBUTING.md](CONTRIBUTING.md).
