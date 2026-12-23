# Our Omnigent fork
(authored by agents unless marked 🧑)

🧑 "We'll maintain our fork because. It's really important for our performance."

- base: upstream tag `v0.26.0`; branch `ours-0.26` holds upstream plus our commits
- goal: low memory and CPU per session, for tens of sessions per machine

## changes

- runner zygote preloads and warms, `omnigent/runner/_zygote.py`
  - each session forks 1 runner and 1 harness child from the zygote, sharing memory until written
  - upstream preloads too little: every runner imported ~340 more modules privately, incl. SQLAlchemy
  - `_NATIVE_SESSION_MODULES` lists what native Claude and Codex sessions import
  - `_warm_session_code` builds the FastAPI apps and a TLS context once, to fill caches before the fork
  - private memory on a test server: runner 87 -> 43 MB, harness child 26-66 -> 17-20 MB
- Rust tool server, `rust/omnigent-mcp`
  - `serve-mcp` replaces itself with it at start, keeping pid and stdio, so no harness config changes
  - private memory: 34 -> 1 MB per process
  - relays tool calls to the runner
  - without the binary, or on Windows, with `OMNIGENT_BRIDGE_BIND_HOST` or with startup tracing, Python serves as upstream does
  - build: `scripts/build_rust_mcp.sh`; parity test: `tests/harnesses/claude_native/test_rust_mcp_server.py`

## measuring

- `Private_Dirty` in `/proc/PID/smaps_rollup`; RSS counts shared pages once per process, so it overstates
- when a session's children import new modules after the fork, add them to `_NATIVE_SESSION_MODULES`
