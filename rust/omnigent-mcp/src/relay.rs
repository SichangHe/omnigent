//! The runner's tool relay: its advertised tools, and calls to it.
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use std::{
    fs,
    io::{BufRead, BufReader, ErrorKind, Read, Write},
    net::{TcpStream, ToSocketAddrs},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How soon a waiting call notices its cancellation.
const CANCEL_POLL: Duration = Duration::from_secs(1);
const LOST_CONNECTION: &str = "Omnigent tools aren't available: this session's connection files \
    are missing. If this doesn't clear within a few seconds, restart the session.";
const CANCELLED: &str = "Tool call cancelled; completion is unknown";
const READ_ONLY_TOOLS: [&str; 3] = ["memory_search", "memory_get", "memory_list"];

#[derive(Deserialize, Default)]
pub struct Relay {
    url: Option<Value>,
    token: Option<Value>,
    #[serde(default)]
    tools: Option<Value>,
}

pub struct Tool {
    pub name: String,
    pub schema: Value,
}

pub enum CallError {
    /// Shown to the agent as a failed tool call.
    Tool(String),
    /// Reported as a JSON-RPC error.
    Internal(String),
}

impl Relay {
    /// Missing or malformed relay files mean no active relay.
    pub fn read(bridge_dir: &Path) -> Self {
        fs::read(bridge_dir.join("tool_relay.json"))
            .ok()
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .unwrap_or_default()
    }

    /// Named tools in MCP list shape; the last of duplicate names wins.
    pub fn tools(&self) -> Vec<Tool> {
        let specs = self.tools.as_ref().and_then(Value::as_array);
        let mut tools: Vec<Tool> = Vec::new();
        for spec in specs.into_iter().flatten() {
            let Some(name) = spec["name"].as_str().filter(|name| !name.is_empty()) else {
                continue;
            };
            let parameters = match &spec["parameters"] {
                object @ Value::Object(_) => object.clone(),
                _ => json!({"type": "object", "properties": {}}),
            };
            let mut schema = json!({
                "name": name,
                "description": spec["description"].as_str().unwrap_or(""),
                "inputSchema": parameters,
            });
            let read_only = json!({"readOnlyHint": true});
            if READ_ONLY_TOOLS.contains(&name) && spec["annotations"] == read_only {
                schema["annotations"] = read_only;
            }
            match tools.iter_mut().find(|tool| tool.name == name) {
                Some(tool) => tool.schema = schema,
                None => tools.push(Tool {
                    name: name.to_owned(),
                    schema,
                }),
            }
        }
        tools
    }

    fn address(&self) -> Option<(&str, &str)> {
        Some((self.url.as_ref()?.as_str()?, self.token.as_ref()?.as_str()?))
    }

    /// Why a call to a tool that is not advertised fails.
    pub fn unknown_tool(&self, name: &str) -> String {
        match self.address() {
            Some(_) => format!("unknown tool: {name}"),
            None => LOST_CONNECTION.to_owned(),
        }
    }

    /// Run one tool through the runner and return its MCP result verbatim.
    pub fn call(
        &self,
        name: &str,
        arguments: &RawValue,
        timeout: Duration,
        cancelled: &AtomicBool,
    ) -> Result<Box<RawValue>, CallError> {
        let Some((url, token)) = self.address() else {
            return Err(CallError::Tool(LOST_CONNECTION.to_owned()));
        };
        if cancelled.load(Ordering::Relaxed) {
            return Err(CallError::Tool(
                "Omnigent tool call cancelled before dispatch".to_owned(),
            ));
        }
        let unsure = |detail: &str| {
            CallError::Tool(format!(
                "{detail}. Completion is unknown; check the affected state before retrying."
            ))
        };
        let body = format!(
            "{{\"name\":{},\"arguments\":{arguments}}}",
            Value::from(name)
        );
        let raw = post(url, token, &body, timeout, cancelled)
            .map_err(|error| unsure(&format!("failed to call Omnigent tool relay: {error}")))?;
        let raw = String::from_utf8(raw).map_err(|error| CallError::Internal(error.to_string()))?;
        let result: Box<RawValue> = serde_json::from_str(&raw)
            .map_err(|_| unsure("Omnigent tool relay returned malformed JSON"))?;
        if !result.get().starts_with('{') {
            return Err(unsure("Omnigent tool relay returned non-object JSON"));
        }
        Ok(result)
    }
}

/// POST to `{url}/tool`. HTTP/1.0 keeps the response unchunked and ended by close.
fn post(
    url: &str,
    token: &str,
    body: &str,
    timeout: Duration,
    cancelled: &AtomicBool,
) -> Result<Vec<u8>, String> {
    let rest = url.strip_prefix("http://").ok_or("relay URL is not http")?;
    let (host, path) = rest
        .split_once('/')
        .map_or((rest, String::new()), |(host, path)| {
            (host, format!("/{}", path.trim_end_matches('/')))
        });
    let address = host
        .to_socket_addrs()
        .map_err(|error| error.to_string())?
        .next()
        .ok_or("relay host has no address")?;
    let io = |error: std::io::Error| error.to_string();
    let mut stream = TcpStream::connect_timeout(&address, CONNECT_TIMEOUT).map_err(io)?;
    stream.set_read_timeout(Some(CANCEL_POLL)).map_err(io)?;
    stream.set_write_timeout(Some(timeout)).map_err(io)?;
    let head = format!(
        "POST {path}/tool HTTP/1.0\r\nHost: {host}\r\nAuthorization: Bearer {token}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).map_err(io)?;
    stream.write_all(body.as_bytes()).map_err(io)?;
    read_response(&mut BufReader::new(Reply {
        stream,
        timeout,
        cancelled,
    }))
}

/// Reads fail once the relay was silent for `timeout`, or the call was cancelled.
struct Reply<'a> {
    stream: TcpStream,
    timeout: Duration,
    cancelled: &'a AtomicBool,
}

impl Read for Reply<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let mut silent = Duration::ZERO;
        loop {
            match self.stream.read(buffer) {
                Err(error)
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    silent += CANCEL_POLL;
                    if self.cancelled.load(Ordering::Relaxed) {
                        return Err(std::io::Error::other(CANCELLED));
                    }
                    if silent >= self.timeout {
                        return Err(std::io::Error::new(ErrorKind::TimedOut, "timed out"));
                    }
                }
                Ok(_) if self.cancelled.load(Ordering::Relaxed) => {
                    return Err(std::io::Error::other(CANCELLED));
                }
                done => return done,
            }
        }
    }
}

fn read_response(reply: &mut impl BufRead) -> Result<Vec<u8>, String> {
    let io = |error: std::io::Error| error.to_string();
    let mut line = String::new();
    reply.read_line(&mut line).map_err(io)?;
    let (_, status) = line
        .trim_end()
        .split_once(' ')
        .ok_or("Remote end closed connection without response")?;
    if !status.starts_with('2') {
        return Err(format!("HTTP Error {}", status.replacen(' ', ": ", 1)));
    }
    let (mut length, mut heartbeat) = (None, false);
    loop {
        line.clear();
        if reply.read_line(&mut line).map_err(io)? == 0 || line.trim_end().is_empty() {
            break;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        match key.to_ascii_lowercase().as_str() {
            "content-length" => length = value.trim().parse::<u64>().ok(),
            "x-omnigent-relay-heartbeat" => heartbeat = value.trim() == "1",
            _ => {}
        }
    }
    let mut body = Vec::new();
    if heartbeat {
        // Blank lines keep the connection alive until the one-line result.
        while body.trim_ascii().is_empty() {
            body.clear();
            if reply.read_until(b'\n', &mut body).map_err(io)? == 0 {
                return Err("Omnigent tool relay closed before delivering its result".to_owned());
            }
        }
        return Ok(body);
    }
    let n_read = reply
        .take(length.unwrap_or(u64::MAX))
        .read_to_end(&mut body)
        .map_err(io)?;
    match length {
        Some(length) if (n_read as u64) < length => Err("response was cut short".to_owned()),
        _ => Ok(body),
    }
}
