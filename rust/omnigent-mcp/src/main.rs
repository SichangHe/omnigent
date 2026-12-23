//! Stdio MCP server for one native session.
//!
//! Relays tool calls from the agent CLI to the session's runner. Python's
//! `serve-mcp` replaces itself with this program to free its memory; see
//! `_exec_rust_mcp` in `omnigent/harnesses/claude_native/bridge.py`.
mod control;
mod local;
mod relay;

use local::{Message, Outcome};
use relay::{CallError, Relay};
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use std::{
    env, fs,
    io::{BufRead, Read, Write},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc::{RecvTimeoutError, Sender, channel},
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const PROGRESS_INTERVAL: Duration = Duration::from_secs(15);
const MAX_CONCURRENT_REQUESTS: usize = 64;
const THREAD_STACK_BYTES: usize = 256 * 1024;
/// Tools Python can run itself when the relay does not offer them.
const LOCAL_TOOLS: [&str; 4] = ["sys_os_read", "sys_os_write", "sys_os_edit", "sys_os_shell"];
const INSTRUCTIONS: &str = "Omnigent tools are available as MCP tools when the active Omnigent \
    turn advertises them; local sys_os_* tools are available outside an active turn for \
    workspace file and shell access.";

struct Server {
    bridge_dir: PathBuf,
    relay_timeout: Duration,
    has_workspace: bool,
    out: Sender<Vec<u8>>,
    local: Sender<Message>,
    n_requests: AtomicUsize,
}

/// `RawValue` passes payloads through untouched, incl. lone surrogates that
/// a parsed Rust string cannot hold.
#[derive(Deserialize)]
struct Request {
    id: Option<Box<RawValue>>,
    method: Option<Value>,
    params: Option<Box<RawValue>>,
}

#[derive(Deserialize, Default)]
struct CallParams {
    name: Option<Value>,
    arguments: Option<Box<RawValue>>,
    #[serde(rename = "_meta")]
    meta: Option<Value>,
    #[serde(rename = "progressToken")]
    progress_token: Option<Value>,
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("omnigent-mcp: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Usage: `omnigent-mcp BRIDGE_DIR SOCKET RELAY_TIMEOUT_S LOCAL_TOOLS_COMMAND...`
fn run() -> Result<(), String> {
    let mut args = env::args().skip(1);
    let (Some(bridge_dir), Some(socket), Some(timeout_s)) = (args.next(), args.next(), args.next())
    else {
        return Err("expected BRIDGE_DIR SOCKET RELAY_TIMEOUT_S COMMAND...".to_owned());
    };
    let bridge_dir = PathBuf::from(bridge_dir);
    let socket = PathBuf::from(socket);
    let relay_timeout = Duration::from_secs_f64(timeout_s.parse().map_err(|_| "bad timeout")?);
    let config: Value = fs::read(bridge_dir.join("bridge.json"))
        .ok()
        .and_then(|raw| serde_json::from_slice(&raw).ok())
        .ok_or("bridge config missing")?;
    let token = config["token"].as_str().filter(|token| !token.is_empty());
    let token = token.ok_or("bridge config missing token")?;

    let (out, lines) = channel::<Vec<u8>>();
    thread::spawn(move || {
        let mut stdout = std::io::stdout().lock();
        for mut line in lines {
            if !line.starts_with(b"Content-Length:") {
                line.push(b'\n');
            }
            if stdout
                .write_all(&line)
                .and_then(|()| stdout.flush())
                .is_err()
            {
                return;
            }
        }
    });
    let io = |error: std::io::Error| error.to_string();
    control::listen(&socket, token.to_owned(), out.clone()).map_err(io)?;
    write_server_file(&bridge_dir, &socket, token).map_err(io)?;
    let server = Arc::new(Server {
        relay_timeout,
        has_workspace: config["workspace"]
            .as_str()
            .is_some_and(|path| !path.is_empty()),
        out,
        local: local::start(args.collect()).map_err(io)?,
        n_requests: AtomicUsize::new(0),
        bridge_dir,
    });
    let served = read_requests(&server);
    let _ = fs::remove_file(&socket);
    served.map_err(io)
}

/// Tell the runner where the control socket is, replacing the file atomically.
fn write_server_file(bridge_dir: &Path, socket: &Path, token: &str) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let updated_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let info = json!({
        "token": token,
        "pid": std::process::id(),
        "updated_at": updated_at.as_secs_f64(),
        "socket": socket,
    });
    let tmp = bridge_dir.join(format!(".server.json.{}.tmp", std::process::id()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(info.to_string().as_bytes())?;
    fs::rename(tmp, bridge_dir.join("server.json"))
}

/// Serve newline-delimited or `Content-Length` framed requests until stdin closes.
fn read_requests(server: &Arc<Server>) -> std::io::Result<()> {
    let mut stdin = std::io::stdin().lock();
    let mut framed = false;
    loop {
        let mut line = Vec::new();
        if stdin.read_until(b'\n', &mut line)? == 0 {
            return Ok(());
        }
        let text = String::from_utf8_lossy(&line);
        if let Some(value) = text.to_ascii_lowercase().strip_prefix("content-length:") {
            framed = true;
            let Ok(length) = value.trim().parse::<usize>() else {
                continue;
            };
            loop {
                let mut header = Vec::new();
                if stdin.read_until(b'\n', &mut header)? == 0 || header.trim_ascii().is_empty() {
                    break;
                }
            }
            line = vec![0; length];
            if stdin.read_exact(&mut line).is_err() {
                return Ok(());
            }
        }
        let text = String::from_utf8_lossy(&line);
        let Ok(request) = serde_json::from_str::<Request>(&text) else {
            continue;
        };
        let (Some(id), Some(Value::String(method))) = (request.id, request.method) else {
            continue;
        };
        if id.get() == "null" {
            continue;
        }
        start_request(server, id, method, request.params, framed);
    }
}

fn start_request(
    server: &Arc<Server>,
    id: Box<RawValue>,
    method: String,
    params: Option<Box<RawValue>>,
    framed: bool,
) {
    let busy = r#""error":{"code":-32000,"message":"server busy"}"#;
    if server.n_requests.fetch_add(1, Ordering::Relaxed) >= MAX_CONCURRENT_REQUESTS {
        server.n_requests.fetch_sub(1, Ordering::Relaxed);
        return server.respond(&id, busy, framed);
    }
    let (worker, busy_id) = (Arc::clone(server), id.clone());
    let spawned = thread::Builder::new()
        .stack_size(THREAD_STACK_BYTES)
        .spawn(move || {
            let body = match worker.handle(&method, params, framed) {
                Outcome::Result(result) => format!("\"result\":{result}"),
                Outcome::Error(error) => format!("\"error\":{error}"),
            };
            worker.respond(&id, &body, framed);
            worker.n_requests.fetch_sub(1, Ordering::Relaxed);
        });
    if spawned.is_err() {
        server.n_requests.fetch_sub(1, Ordering::Relaxed);
        server.respond(&busy_id, busy, framed);
    }
}

impl Server {
    fn respond(&self, id: &RawValue, body: &str, framed: bool) {
        self.write(
            &format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},{body}}}"),
            framed,
        );
    }

    fn write(&self, message: &str, framed: bool) {
        // Passed-through JSON may hold raw newlines, but only between tokens.
        let line = message.replace(['\n', '\r'], " ");
        let line = if framed {
            format!("Content-Length: {}\r\n\r\n{line}", line.len())
        } else {
            line
        };
        // The writer stops only when the client closed stdout.
        let _ = self.out.send(line.into_bytes());
    }

    fn handle(&self, method: &str, params: Option<Box<RawValue>>, framed: bool) -> Outcome {
        match method {
            "initialize" => result(&json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {"tools": {"listChanged": true}},
                "serverInfo": {"name": "omnigent", "version": "0.1.0"},
                "instructions": INSTRUCTIONS,
            })),
            "tools/list" => self.list_tools(),
            "tools/call" => self.call_tool(params, framed),
            _ => result(&json!({})),
        }
    }

    fn list_tools(&self) -> Outcome {
        let mut tools = Relay::read(&self.bridge_dir).tools();
        let relayed = |name: &&str| tools.iter().any(|tool| tool.name == **name);
        if self.has_workspace && !LOCAL_TOOLS.iter().all(relayed) {
            return self.run_locally("tools/list", "{}".to_owned());
        }
        tools.sort_by_key(|tool| {
            LOCAL_TOOLS
                .iter()
                .position(|name| *name == tool.name)
                .unwrap_or(4)
        });
        let schemas: Vec<Value> = tools.into_iter().map(|tool| tool.schema).collect();
        result(&json!({"tools": schemas}))
    }

    fn call_tool(&self, params: Option<Box<RawValue>>, framed: bool) -> Outcome {
        let Some(raw) = params.filter(|raw| raw.get().starts_with('{')) else {
            return tool_error("tool call params must be an object");
        };
        let call: CallParams = serde_json::from_str(raw.get()).unwrap_or_default();
        let name = match call.name {
            Some(Value::String(name)) => name,
            other => return tool_error(&format!("unknown tool: {}", other.unwrap_or_default())),
        };
        let relay = Relay::read(&self.bridge_dir);
        if relay.tools().iter().any(|tool| tool.name == name) {
            let token = [
                call.meta.map(|mut meta| meta["progressToken"].take()),
                call.progress_token,
            ]
            .into_iter()
            .flatten()
            .find(|token| token.is_string() || token.is_i64() || token.is_u64());
            return self.call_relay(relay, name, call.arguments, token, framed);
        }
        if self.has_workspace && LOCAL_TOOLS.contains(&name.as_str()) {
            return self.run_locally("tools/call", raw.get().to_owned());
        }
        tool_error(&format!("unknown tool: '{name}'"))
    }

    /// Call the relay, sending progress so that the client does not time out.
    fn call_relay(
        &self,
        relay: Relay,
        name: String,
        arguments: Option<Box<RawValue>>,
        progress_token: Option<Value>,
        framed: bool,
    ) -> Outcome {
        let arguments = arguments
            .filter(|raw| raw.get().starts_with('{'))
            .unwrap_or_else(|| to_raw(&json!({})));
        let finish = |called: Result<Box<RawValue>, CallError>| match called {
            Ok(raw) => Outcome::Result(raw),
            Err(CallError::Tool(error)) => tool_error(&error),
            Err(CallError::Internal(error)) => internal_error(&error),
        };
        let timeout = self.relay_timeout;
        let Some(token) = progress_token else {
            return finish(relay.call(&name, &arguments, timeout));
        };
        let (sender, called) = channel();
        let spawned = thread::Builder::new()
            .stack_size(THREAD_STACK_BYTES)
            .spawn(move || {
                // The receiver outlives this call.
                let _ = sender.send(relay.call(&name, &arguments, timeout));
            });
        if let Err(error) = spawned {
            return tool_error(&format!("cannot start tool call: {error}"));
        }
        for tick in 1_u64.. {
            let progress = json!({
                "jsonrpc": "2.0",
                "method": "notifications/progress",
                "params": {"progressToken": token, "progress": tick},
            });
            self.write(&progress.to_string(), framed);
            match called.recv_timeout(PROGRESS_INTERVAL) {
                Ok(called) => return finish(called),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        tool_error("tool call stopped without a result")
    }

    fn run_locally(&self, method: &'static str, params: String) -> Outcome {
        let (reply, response) = channel();
        let sent = self.local.send(Message::Request {
            method,
            params,
            reply,
        });
        match sent
            .map_err(|_| ())
            .and_then(|()| response.recv().map_err(|_| ()))
        {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(error)) => internal_error(&error),
            Err(()) => internal_error("local tools stopped"),
        }
    }
}

fn to_raw(value: &Value) -> Box<RawValue> {
    serde_json::value::to_raw_value(value).expect("a JSON value always serializes")
}

fn result(value: &Value) -> Outcome {
    Outcome::Result(to_raw(value))
}

fn internal_error(message: &str) -> Outcome {
    let message = format!("internal error: {message}");
    Outcome::Error(to_raw(&json!({"code": -32603, "message": message})))
}

fn tool_error(message: &str) -> Outcome {
    let text = format!("{{\"error\": {}}}", Value::from(message));
    result(&json!({"content": [{"type": "text", "text": text}], "isError": true}))
}
