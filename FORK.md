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

## measuring

- `Private_Dirty` in `/proc/PID/smaps_rollup`; RSS counts shared pages once per process, so it overstates
- when a session's children import new modules after the fork, add them to `_NATIVE_SESSION_MODULES`
