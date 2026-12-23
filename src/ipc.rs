//! Local control socket: one JSON request and one JSON reply per connection.
use crate::app::Msg;
use crate::config;
use iced::futures::channel::mpsc::UnboundedSender;
use serde_json::{Value, json};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;
use std::{env, fs, thread};

pub fn socket_path() -> PathBuf {
    let runtime = env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()).map(PathBuf::from);
    runtime.unwrap_or_else(config::data_dir).join("luely.sock")
}

/// The reply of the running overlay, or None if there is none.
pub fn send(command: &str, text: &str) -> Option<Value> {
    let mut stream = UnixStream::connect(socket_path()).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(12))).ok()?;
    writeln!(stream, "{}", json!({"cmd": command, "text": text})).ok()?;
    let mut reply = String::new();
    let read = BufReader::new(stream).read_line(&mut reply);
    let failed = json!({"error": "Luely did not answer."});
    Some(read.ok().and_then(|_| serde_json::from_str(&reply).ok()).unwrap_or(failed))
}

pub fn serve(tx: UnboundedSender<Msg>) -> io::Result<()> {
    let path = socket_path();
    if let Some(dir) = path.parent() {
        config::private_dir(dir)?;
    }
    let _ = fs::remove_file(&path); // the caller has checked that nobody answers on it
    let listener = UnixListener::bind(&path)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let tx = tx.clone();
            thread::spawn(move || {
                let _ = handle(stream, &tx);
            });
        }
    });
    Ok(())
}

fn handle(mut stream: UnixStream, tx: &UnboundedSender<Msg>) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut line = vec![];
    BufReader::new((&stream).take(1 << 20)).read_until(b'\n', &mut line)?;
    let request: Value = serde_json::from_slice(&line).unwrap_or_default();
    let reply = match request["cmd"].as_str() {
        None => json!({"error": "bad request"}),
        Some(command) => {
            let (answer, wait) = mpsc::channel();
            let text = request["text"].as_str().unwrap_or_default().to_string();
            let _ = tx.unbounded_send(Msg::Command(command.to_string(), text, answer));
            wait.recv_timeout(Duration::from_secs(10)).unwrap_or(json!({"error": "Luely did not answer."}))
        }
    };
    writeln!(stream, "{reply}")
}
