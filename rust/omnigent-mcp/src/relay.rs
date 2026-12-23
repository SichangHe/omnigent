//! The runner's tool relay: its advertised tools, and calls to it.
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use std::{
    fs,
    io::{Read, Write},
    net::{TcpStream, ToSocketAddrs},
    path::Path,
    time::Duration,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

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
            let schema = json!({
                "name": name,
                "description": spec["description"].as_str().unwrap_or(""),
                "inputSchema": parameters,
            });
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

    /// Run one tool through the runner and return its MCP result verbatim.
    pub fn call(
        &self,
        name: &str,
        arguments: &RawValue,
        timeout: Duration,
    ) -> Result<Box<RawValue>, CallError> {
        let (Some(url), Some(token)) = (
            self.url.as_ref().and_then(Value::as_str),
            self.token.as_ref().and_then(Value::as_str),
        ) else {
            return Err(CallError::Tool(
                "active Omnigent tool relay is missing url/token".to_owned(),
            ));
        };
        let body = format!(
            "{{\"name\":{},\"arguments\":{arguments}}}",
            Value::from(name)
        );
        let raw = post(url, token, &body, timeout).map_err(|error| {
            CallError::Tool(format!("failed to call Omnigent tool relay: {error}"))
        })?;
        let raw = String::from_utf8(raw).map_err(|error| CallError::Internal(error.to_string()))?;
        let result: Box<RawValue> = serde_json::from_str(&raw).map_err(|_| {
            CallError::Tool("Omnigent tool relay returned malformed JSON".to_owned())
        })?;
        if !result.get().starts_with('{') {
            return Err(CallError::Tool(
                "Omnigent tool relay returned non-object JSON".to_owned(),
            ));
        }
        Ok(result)
    }
}

/// POST to `{url}/tool`. HTTP/1.0 keeps the response unchunked and ended by close.
fn post(url: &str, token: &str, body: &str, timeout: Duration) -> Result<Vec<u8>, String> {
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
    stream.set_read_timeout(Some(timeout)).map_err(io)?;
    stream.set_write_timeout(Some(timeout)).map_err(io)?;
    let head = format!(
        "POST {path}/tool HTTP/1.0\r\nHost: {host}\r\nAuthorization: Bearer {token}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).map_err(io)?;
    stream.write_all(body.as_bytes()).map_err(io)?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).map_err(io)?;
    parse_response(&raw)
}

fn parse_response(raw: &[u8]) -> Result<Vec<u8>, String> {
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or("connection closed without a response")?;
    let head = String::from_utf8_lossy(&raw[..split]);
    let mut lines = head.split("\r\n");
    let (_, status) = lines
        .next()
        .unwrap_or("")
        .split_once(' ')
        .ok_or("bad status line")?;
    if !status.starts_with('2') {
        return Err(format!("HTTP Error {}", status.replacen(' ', ": ", 1)));
    }
    let body = &raw[split + 4..];
    let length = lines
        .filter_map(|line| line.split_once(':'))
        .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse::<usize>().ok());
    match length {
        Some(length) if body.len() < length => Err("response was cut short".to_owned()),
        Some(length) => Ok(body[..length].to_vec()),
        None => Ok(body.to_vec()),
    }
}
