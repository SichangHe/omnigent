//! Fallback for `sys_os_*` calls the runner's relay does not serve.
//!
//! One actor thread owns a Python `serve-mcp --tools-only` child, started on
//! first use. It keeps the child once a tool ran, as tools may hold state.
use serde::Deserialize;
use serde_json::value::RawValue;
use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Write},
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{Receiver, Sender, channel},
    thread,
};

pub enum Outcome {
    Result(Box<RawValue>),
    Error(Box<RawValue>),
}
type Reply = Sender<Result<Outcome, String>>;

pub enum Message {
    Request {
        method: &'static str,
        params: String,
        reply: Reply,
    },
    Line {
        generation: u64,
        line: String,
    },
    Exited {
        generation: u64,
    },
}

#[derive(Deserialize)]
struct Response {
    id: u64,
    result: Option<Box<RawValue>>,
    error: Option<Box<RawValue>>,
}

struct Running {
    child: Child,
    stdin: ChildStdin,
}

pub fn start(command: Vec<String>) -> std::io::Result<Sender<Message>> {
    let (sender, receiver) = channel();
    let to_self = sender.clone();
    thread::Builder::new()
        .name("local".to_owned())
        .spawn(move || run(&command, &receiver, &to_self))?;
    Ok(sender)
}

fn run(command: &[String], receiver: &Receiver<Message>, to_self: &Sender<Message>) {
    let mut running: Option<Running> = None;
    let mut pending: HashMap<u64, Reply> = HashMap::new();
    let (mut generation, mut next_id, mut called) = (0_u64, 0_u64, false);
    // A dropped reply receiver means the server is exiting, so send errors are moot.
    for message in receiver {
        match message {
            Message::Request {
                method,
                params,
                reply,
            } => {
                if running.is_none() {
                    generation += 1;
                    match spawn(command, generation, to_self) {
                        Ok(started) => running = Some(started),
                        Err(error) => {
                            let _ = reply.send(Err(format!("cannot start local tools: {error}")));
                            continue;
                        }
                    }
                }
                called |= method == "tools/call";
                next_id += 1;
                let line = format!(
                    "{{\"jsonrpc\":\"2.0\",\"id\":{next_id},\"method\":\"{method}\",\"params\":{params}}}\n"
                );
                pending.insert(next_id, reply);
                if let Some(process) = &mut running {
                    // A failed write means the child died; `Exited` then fails the request.
                    let _ = process.stdin.write_all(line.as_bytes());
                }
            }
            Message::Line {
                generation: from,
                line,
            } if from == generation => {
                let Ok(response) = serde_json::from_str::<Response>(&line) else {
                    continue;
                };
                let Some(reply) = pending.remove(&response.id) else {
                    continue;
                };
                let _ = reply.send(match (response.result, response.error) {
                    (Some(result), _) => Ok(Outcome::Result(result)),
                    (None, Some(error)) => Ok(Outcome::Error(error)),
                    (None, None) => Err("local tools sent an empty response".to_owned()),
                });
                if pending.is_empty() && !called {
                    stop(running.take());
                }
            }
            Message::Exited { generation: from } if from == generation => {
                stop(running.take());
                called = false;
                for (_, reply) in pending.drain() {
                    let _ = reply.send(Err("local tools exited".to_owned()));
                }
            }
            Message::Line { .. } | Message::Exited { .. } => {}
        }
    }
}

fn spawn(
    command: &[String],
    generation: u64,
    to_self: &Sender<Message>,
) -> std::io::Result<Running> {
    let (program, args) = command
        .split_first()
        .ok_or_else(|| std::io::Error::other("no local tools command"))?;
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return Err(std::io::Error::other("local tools have no pipes"));
    };
    let to_actor = to_self.clone();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if to_actor.send(Message::Line { generation, line }).is_err() {
                return;
            }
        }
        let _ = to_actor.send(Message::Exited { generation });
    });
    Ok(Running { child, stdin })
}

/// Closing stdin ends the child, which first releases its own helpers.
fn stop(running: Option<Running>) {
    if let Some(Running { mut child, stdin }) = running {
        drop(stdin);
        thread::spawn(move || child.wait());
    }
}
