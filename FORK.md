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
  - without a usable binary, or on Windows, with `OMNIGENT_BRIDGE_BIND_HOST` or with startup tracing, Python serves as upstream does
  - build: `scripts/build_rust_mcp.sh`; parity test: `tests/harnesses/claude_native/test_rust_mcp_server.py`

- Rust status relay, `rust/omnigent-status-relay`
  - sits between tmux and each Claude terminal; `omnigent/terminals/program_status.py` replaces itself with it at start, keeping pid and terminal
  - private memory: 8.5 -> 0.1 MB per terminal; idle wake-ups: 5 -> 0 a second; CPU for the same 8 MB of output: 0.48 -> 0.09 s
  - without a usable binary, Python relays as upstream does; the binary is static on Linux, as one that starts but cannot load glibc would not fall back
  - build: `scripts/build_rust_mcp.sh`; the relay tests in `tests/terminals/test_program_status.py` run against both

- logs stay small, `SharedRotatingFileHandler` in `omnigent/process_logging.py`
  - a process's log moves to `.log.1` at 100 MB, replacing the one before; upstream's server log grew 0.4 GB a day

- Codex sessions skip the plugin catalog, `_skip_unused_plugins` in `omnigent/harnesses/codex_native/app_server.py`
  - Codex downloads it into each session's home, 122 MB in 8,400 files, although no plugin is configured
  - left on when the user's Codex config names a plugin or marketplace, or sets `features.plugins`

- a resumed Codex session keeps its model, `_codex_thread_last_model` in `omnigent/runner/native/orchestration.py`
  - order: selected model, `--model` in the launch args, the agent spec's, the thread's last one if still offered, the default
  - upstream took the default and sent only the provider, for which Codex drops the thread's saved model

## installing

- `scripts/build_fork_wheel.sh` on each platform makes `dist/omnigent-*+ours*.whl`; needs `cargo` and `uv`
- bump `version` in `pyproject.toml` (`+oursN`) for each rollout
- base on a release at least 7 days old, as upstream's `uv.toml` asks of every dependency
- install into a new virtual environment beside the old one, so going back only means switching paths
- `scripts/switch_install.sh to OLD_VENV NEW_VENV` backs up the database and systemd units, then switches; `back` undoes it
    - going back drops what was written after the switch, as a new version migrates the database; that database is kept as `chat.db.after`
    - `scripts/resend_messages.py` saves messages from it and sends them again

## measured

- on a copy of Oak's database, 6 resumed or new sessions (3 Claude, 3 Codex), Dec 23 2026, upstream 0.21.0 -> 0.26.0+ours1
    - memory without the agent CLIs: 1521 -> 1053 MB (1522 after going back)
    - CPU: 25% -> 11% of a core (23% after going back)

## measuring

- `Private_Dirty` in `/proc/PID/smaps_rollup`; RSS counts shared pages once per process, so it overstates
- when a session's children import new modules after the fork, add them to `_NATIVE_SESSION_MODULES`
