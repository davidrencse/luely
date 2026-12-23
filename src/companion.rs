//! Read-only view of the overlay for a phone or second computer on the same network.
//!
//! This stays out of a capture on every desktop, because the text is not on the captured screen.
use serde_json::Value;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

const PAGE: &str = r#"<!doctype html><meta charset=utf-8><meta name=viewport content="width=device-width">
<title>Luely</title><style>
body{margin:0 auto;max-width:44rem;padding:1.25rem;background:#15171a;color:#e9e6df;font:18px/1.55 system-ui}
#a{white-space:pre-wrap;overflow-wrap:anywhere}#q{color:#f0b45a;margin:0 0 .75rem}
#t{white-space:pre-wrap;color:#a2a6ab;font-size:15px;border-top:1px solid #33373c;margin-top:1.5rem;padding-top:1rem}
</style><p id=q></p><div id=a>Waiting for the first answer.</div><div id=t></div><script>
const $=i=>document.getElementById(i);async function poll(){try{
const s=await(await fetch('state'+location.search)).json();
if(s.question)$('q').textContent=s.question;if(s.answer)$('a').textContent=s.answer;
$('t').textContent=s.transcript}catch(e){$('t').textContent='Disconnected from Luely.'}setTimeout(poll,700)}poll()</script>"#;

/// 128 random bits as hex.
pub fn token() -> String {
    let mut bytes = [0u8; 16];
    File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut bytes)).expect("/dev/urandom is readable");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn lan_ip() -> IpAddr {
    // Connecting a UDP socket sends nothing; it only picks a route.
    UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| s.connect("192.0.2.1:9").and_then(|()| s.local_addr()))
        .map_or(Ipv4Addr::LOCALHOST.into(), |a| a.ip())
}

pub struct Companion {
    pub url: String,
    address: SocketAddr,
    stop: Arc<AtomicBool>,
}

impl Companion {
    pub fn start(port: u16, state: Arc<Mutex<Value>>) -> io::Result<Self> {
        // If another program has the port, any free one will do.
        let listener = TcpListener::bind(("0.0.0.0", port)).or_else(|_| TcpListener::bind("0.0.0.0:0"))?;
        let address = listener.local_addr()?;
        let token = token();
        let url = format!("http://{}:{}/?t={token}", lan_ip(), address.port());
        let stop = Arc::new(AtomicBool::new(false));
        let (stopped, active) = (stop.clone(), Arc::new(()));
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                if stopped.load(Ordering::Relaxed) {
                    return;
                }
                if Arc::strong_count(&active) > 32 {
                    continue; // somebody is holding connections open
                }
                let (token, state, slot) = (token.clone(), state.clone(), active.clone());
                thread::spawn(move || {
                    let _ = answer(stream, &token, &state);
                    drop(slot);
                });
            }
        });
        Ok(Self { url, address, stop })
    }
}

impl Drop for Companion {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(("127.0.0.1", self.address.port())); // wakes the accept loop
    }
}

fn answer(mut stream: TcpStream, token: &str, state: &Mutex<Value>) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut reader = BufReader::new(stream.try_clone()?.take(8192));
    let mut request = String::new();
    reader.read_line(&mut request)?;
    let mut header = String::new();
    while reader.read_line(&mut header)? > 2 {
        header.clear();
    }
    let target = request.strip_prefix("GET ").and_then(|r| r.split(' ').next()).unwrap_or_default();
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let given = query.split('&').find_map(|p| p.strip_prefix("t=")).unwrap_or_default();
    let matches = given.len() == token.len() && given.bytes().zip(token.bytes()).fold(0, |d, (a, b)| d | (a ^ b)) == 0;
    let (status, kind, body) = match path {
        _ if !matches => ("403 Forbidden", "text/plain", String::new()),
        "/" => ("200 OK", "text/html; charset=utf-8", PAGE.to_string()),
        "/state" => {
            ("200 OK", "application/json", state.lock().unwrap_or_else(|e| e.into_inner()).to_string())
        }
        _ => ("404 Not Found", "text/plain", String::new()),
    };
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\n\
         Referrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get(port: u16, target: &str) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(s, "GET {target} HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out
    }

    #[test]
    fn needs_its_token_and_survives_a_busy_port() {
        let state = Arc::new(Mutex::new(serde_json::json!({"answer": "42"})));
        let first = Companion::start(0, state.clone()).unwrap();
        let port = first.address.port();
        let second = Companion::start(port, state).unwrap();
        assert_ne!(second.address.port(), port);
        let token = first.url.split("?t=").nth(1).unwrap();
        assert!(get(port, &format!("/state?t={token}")).ends_with(r#"{"answer":"42"}"#));
        for bad in ["/state", "/state?t=nope", "/?t=", "/../../etc/passwd"] {
            assert!(get(port, bad).starts_with("HTTP/1.1 403"), "{bad}");
        }
        assert!(get(port, &format!("/../etc/passwd?t={token}")).starts_with("HTTP/1.1 404"));
    }
}
