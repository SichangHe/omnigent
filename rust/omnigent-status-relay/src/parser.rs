//! Bounded OSC 7501 parsing, as `ProgramStatusParser` in
//! `omnigent/terminals/program_status.py`.

const ESC: u8 = 0x1b;
const MAX_HELD: usize = 4096;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub state: String,
    pub app: Option<String>,
    pub id: Option<String>,
    pub kind: Option<String>,
    pub message: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    Report(Status),
    Query,
    /// `true` for a full terminal reset, `false` for a shell prompt.
    Reset(bool),
}

#[derive(Clone, Copy, PartialEq)]
enum State {
    Ground,
    Escape,
    String,
    StringEscape,
}

pub struct Parser {
    state: State,
    osc: bool,
    overflow: bool,
    held: Vec<u8>,
}

impl Parser {
    pub fn new() -> Self {
        Self {
            state: State::Ground,
            osc: false,
            overflow: false,
            held: Vec::new(),
        }
    }

    /// Append pass-through output to `out`, withholding only OSC 7501 queries.
    pub fn feed(&mut self, mut data: &[u8], out: &mut Vec<u8>, on_event: &mut impl FnMut(Event)) {
        while let Some(&byte) = data.first() {
            if self.state == State::Ground {
                let plain = data.iter().position(|&b| b == ESC).unwrap_or(data.len());
                out.extend_from_slice(&data[..plain]);
                data = &data[plain..];
                if !data.is_empty() {
                    self.held.push(ESC);
                    self.state = State::Escape;
                    data = &data[1..];
                }
                continue;
            }
            data = &data[1..];
            if self.state == State::Escape {
                self.after_escape(byte, out, on_event);
            } else {
                self.in_string(byte, out, on_event);
            }
        }
    }

    fn after_escape(&mut self, byte: u8, out: &mut Vec<u8>, on_event: &mut impl FnMut(Event)) {
        if matches!(byte, b']' | b'P' | b'_' | b'^' | b'X') {
            self.osc = byte == b']';
            self.overflow = false;
            self.state = State::String;
            self.held.push(byte);
            if !self.osc {
                out.append(&mut self.held);
            }
            return;
        }
        if byte == b'c' {
            on_event(Event::Reset(true));
        }
        out.append(&mut self.held);
        if byte == ESC {
            self.held.push(byte);
        } else {
            out.push(byte);
            self.state = State::Ground;
        }
    }

    fn in_string(&mut self, byte: u8, out: &mut Vec<u8>, on_event: &mut impl FnMut(Event)) {
        if self.osc && !self.overflow {
            self.held.push(byte);
            if self.held.len() > MAX_HELD {
                out.append(&mut self.held);
                self.overflow = true;
            }
        } else {
            out.push(byte);
        }
        let bell = self.osc && byte == 7;
        let terminated = bell || (self.state == State::StringEscape && byte == b'\\');
        if !terminated && !matches!(byte, 24 | 26) {
            self.state = if byte == ESC {
                State::StringEscape
            } else {
                State::String
            };
            return;
        }
        self.state = State::Ground;
        if terminated && self.osc && !self.overflow {
            let end = self.held.len() - if bell { 1 } else { 2 };
            let body = &self.held[2..end];
            if body == b"7501;?" {
                on_event(Event::Query);
                self.held.clear();
                return;
            }
            if let Some(report) = body.strip_prefix(b"7501;") {
                if let Some(status) = parse_report(report) {
                    on_event(Event::Report(status));
                }
            } else if body == b"133;A" || body.starts_with(b"133;A;") {
                on_event(Event::Reset(false));
            }
        }
        out.append(&mut self.held);
    }

    /// An incomplete escape sequence, to flush when the program exits.
    pub fn finish(&mut self) -> Vec<u8> {
        self.state = State::Ground;
        std::mem::take(&mut self.held)
    }
}

/// Parse an OSC body, validating all fields before applying any of it.
pub fn parse_report(body: &[u8]) -> Option<Status> {
    let (mut state, mut app, mut id, mut kind, mut message) = (None, None, None, None, None);
    for pair in body.split(|&b| b == b':') {
        let (key, value) = match pair.iter().position(|&b| b == b'=') {
            Some(at) => (strip(&pair[..at]), Some(strip(&pair[at + 1..]))),
            None => (strip(pair), None),
        };
        if key.len() > 16 {
            return None;
        }
        let Some(value) = value else { continue };
        if key == b"id"
            && (value.len() > 128
                || value.split(|&b| b == b'/').count() > 8
                || !value.split(|&b| b == b'/').all(is_segment))
        {
            return None;
        }
        if key == b"app" && value.len() > 32 {
            return None;
        }
        // Bytes outside this set also cover everything that is not ASCII.
        if !value
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b"_.,+/=-".contains(&b))
        {
            continue;
        }
        let text = || Some(String::from_utf8_lossy(value).into_owned());
        match key {
            b"state" => state = text(),
            b"app" => app = text(),
            b"id" => id = text(),
            b"kind" => kind = text(),
            b"msg" => message = Some(decode_text(value, 2732, 2048)?),
            b"title" => drop(decode_text(value, 256, 192)?),
            _ => {}
        }
    }
    let state = state.filter(|s| {
        ["idle", "working", "done", "blocked", "error", "clear"].contains(&s.as_str())
    })?;
    let kind = kind
        .filter(|k| state == "blocked" && ["permission", "question", "auth"].contains(&k.as_str()));
    Some(Status {
        state,
        app: app.filter(|a| is_segment(a.as_bytes())),
        id,
        kind,
        message,
    })
}

/// Python's `str.strip()` for ASCII, which also strips 0x1c to 0x1f.
fn strip(mut text: &[u8]) -> &[u8] {
    let space = |b: &u8| matches!(b, 9..=13 | 28..=32);
    while text.first().is_some_and(space) {
        text = &text[1..];
    }
    while text.last().is_some_and(space) {
        text = &text[..text.len() - 1];
    }
    text
}

fn is_segment(part: &[u8]) -> bool {
    (1..=32).contains(&part.len())
        && part
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b"_.+-".contains(&b))
}

fn decode_text(value: &[u8], encoded_limit: usize, decoded_limit: usize) -> Option<String> {
    if value.len() > encoded_limit {
        return None;
    }
    let text = String::from_utf8(decode_base64(value)?).ok()?;
    (text.len() <= decoded_limit && !text.chars().any(char::is_control)).then_some(text)
}

/// Standard base64; the padding may be missing, but not wrong.
fn decode_base64(value: &[u8]) -> Option<Vec<u8>> {
    let digits = value.iter().position(|&b| b == b'=').unwrap_or(value.len());
    let (digits, padding) = value.split_at(digits);
    let missing = (4 - digits.len() % 4) % 4;
    if missing == 3 || padding.len() > missing || padding.iter().any(|&b| b != b'=') {
        return None;
    }
    let mut decoded = Vec::with_capacity(digits.len() * 3 / 4);
    let (mut bits, mut n_bits) = (0u32, 0);
    for &digit in digits {
        let six = match digit {
            b'A'..=b'Z' => digit - b'A',
            b'a'..=b'z' => digit - b'a' + 26,
            b'0'..=b'9' => digit - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        bits = bits << 6 | u32::from(six);
        n_bits += 6;
        if n_bits >= 8 {
            n_bits -= 8;
            decoded.push((bits >> n_bits) as u8);
        }
    }
    Some(decoded)
}
