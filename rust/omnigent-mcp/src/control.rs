//! Unix-socket HTTP endpoint through which the runner announces tool changes.
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::Path,
    sync::mpsc::Sender,
    thread,
    time::Duration,
};

const BODY_MAX_BYTES: usize = 4096;
const HEAD_MAX_BYTES: u64 = 16_384;
const IO_TIMEOUT: Duration = Duration::from_secs(10);
const LIST_CHANGED: &str =
    r#"{"jsonrpc":"2.0","method":"notifications/tools/list_changed","params":{}}"#;

pub fn listen(socket: &Path, token: String, out: Sender<Vec<u8>>) -> std::io::Result<()> {
    let listener = UnixListener::bind(socket)?;
    fs::set_permissions(socket, fs::Permissions::from_mode(0o600))?;
    thread::Builder::new()
        .name("control".to_owned())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                // A broken client connection concerns only that client.
                let _ = serve(stream, &token, &out);
            }
        })?;
    Ok(())
}

fn serve(stream: UnixStream, token: &str, out: &Sender<Vec<u8>>) -> std::io::Result<()> {
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    let mut head = (&mut reader).take(HEAD_MAX_BYTES);
    let mut request = String::new();
    head.read_line(&mut request)?;
    let (mut authorized, mut length) = (false, Some(0));
    loop {
        let mut line = String::new();
        if head.read_line(&mut line)? == 0 || line.trim_end().is_empty() {
            break;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        match key.to_ascii_lowercase().as_str() {
            "authorization" => authorized = value.trim() == format!("Bearer {token}"),
            "content-length" => length = value.trim().parse::<usize>().ok(),
            _ => {}
        }
    }
    let mut words = request.split(' ');
    let (status, body) = match (words.next(), words.next()) {
        (Some("GET"), Some("/health")) => ("200 OK", r#"{"status":"ok"}"#),
        (Some("POST"), Some("/tools-changed")) => match (authorized, length) {
            (false, _) => ("401 Unauthorized", ""),
            (true, Some(length)) if length <= BODY_MAX_BYTES => {
                // The client writes its body after the headers; closing before
                // draining it would fail that write.
                reader.read_exact(&mut vec![0; length])?;
                // The stdout writer lives as long as the process.
                let _ = out.send(LIST_CHANGED.as_bytes().to_vec());
                ("200 OK", r#"{"ok":true}"#)
            }
            (true, _) => ("413 Request Entity Too Large", ""),
        },
        _ => ("404 Not Found", ""),
    };
    let response = format!(
        "HTTP/1.0 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    writer.write_all(response.as_bytes())
}
