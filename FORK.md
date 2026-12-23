# Our Omnigent fork
(authored by agents unless marked 🧑)

🧑 "We'll maintain our fork because. It's really important for our performance."

- base: upstream tag `v0.21.0`; branch `ours` holds upstream plus our commits
- goal: low memory and CPU per session, for tens of sessions per machine

## changes

- runner zygote preloads and warms, `omnigent/runner/_zygote.py`
  - each session forks 1 runner and 1 harness child from the zygote, sharing memory until written
  - upstream preloads too little: every runner imported ~340 more modules privately, incl. SQLAlchemy
  - `_NATIVE_SESSION_MODULES` lists what native Claude and Codex sessions import
  - `_warm_session_code` builds the FastAPI apps and a TLS context once, to fill caches before the fork
  - private memory on a test server: runner 87 -> 43 MB, harness child 26-66 -> 17-20 MB
- lazy exports, `omnigent/tools/builtins/__init__.py`
  - every `serve-mcp` process imports this package only for `os_env`
  - private memory: 47 -> 34 MB per process
- Rust tool server, `rust/omnigent-mcp`
  - `serve-mcp` replaces itself with it at start, keeping pid and stdio, so no harness config changes
  - private memory: 34 -> 1 MB per process
  - relays tool calls to the runner; starts Python (`serve-mcp --tools-only`) only for a `sys_os_*` tool the relay lacks
  - without a usable binary, or on Windows or with `OMNIGENT_BRIDGE_BIND_HOST`, Python serves as upstream does
  - build: `scripts/build_rust_mcp.sh`; parity test: `tests/harnesses/claude_native/test_rust_mcp_server.py`

## installing

- `scripts/build_fork_wheel.sh` on each platform makes `dist/omnigent-*+ours*.whl`; needs `cargo` and `uv`
- bump `version` in `pyproject.toml` (`+oursN`) for each rollout
- install into a new virtual environment beside the old one, so going back only means switching paths

## measuring

- 6 fresh sessions, 3 Claude and 3 Codex, all Omnigent helper processes: 921 MB stock, 535 MB ours (`Pss`)

- `Private_Dirty` in `/proc/PID/smaps_rollup`; RSS counts shared pages once per process, so it overstates
- when a session's children import new modules after the fork, add them to `_NATIVE_SESSION_MODULES`
