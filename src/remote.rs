//! The phone remote: a small server on this computer (off unless switched
//! on). A browser on the same network opens its page, and the page (or any
//! program) controls the app over a WebSocket on the same port, after
//! giving the password:
//!
//! ```text
//! → {"op":"hello","password":"…"}       ← {"type":"status",…}
//! → {"op":"scene","id":3}  {"op":"record"}  {"op":"replay"}  {"op":"save_replay"}
//!   {"op":"mute"}  {"op":"camera"}  {"op":"overlays"}  {"op":"connect"}  {"op":"go_live"}  {"op":"stop_live"}
//!   {"op":"sound","id":1}  {"op":"stop_sounds"}  {"op":"music"}  {"op":"next_song"}
//! ← {"type":"status",…} whenever it changes; {"type":"error","message":…}
//! ```

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::config::HotkeyAction;
use eframe::egui;

const PAGE: &str = include_str!("remote.html");

#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    /// Same as its hotkey (muting included).
    Do(HotkeyAction),
    GoLive,
    StopLive,
    /// Connect the console (waking it), or start capturing.
    Connect,
}

struct Shared {
    password: String,
    /// The app's state as JSON, and a number that goes up when it changes.
    status: Mutex<String>,
    version: AtomicU64,
    clients: AtomicUsize,
    stop: AtomicBool,
    tx: Mutex<Sender<Command>>,
    ctx: egui::Context,
}

pub struct Remote {
    pub port: u16,
    pub password: String,
    shared: Arc<Shared>,
    rx: Receiver<Command>,
    thread: Option<JoinHandle<()>>,
}

impl Remote {
    pub fn start(port: u16, password: &str, ctx: egui::Context) -> Result<Remote, String> {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, port))).map_err(|e| {
            if e.kind() == std::io::ErrorKind::AddrInUse {
                format!("Port {port} is in use by another program: pick another")
            } else {
                format!("Couldn't open port {port}: {e}")
            }
        })?;
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        let (tx, rx) = std::sync::mpsc::channel();
        let shared = Arc::new(Shared {
            password: password.to_string(),
            status: Mutex::new("{}".into()),
            version: AtomicU64::new(0),
            clients: AtomicUsize::new(0),
            stop: AtomicBool::new(false),
            tx: Mutex::new(tx),
            ctx,
        });
        let thread = {
            let shared = shared.clone();
            std::thread::spawn(move || {
                while !shared.stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((s, _)) => {
                            let shared = shared.clone();
                            std::thread::spawn(move || serve(s, &shared));
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(100)),
                    }
                }
            })
        };
        Ok(Remote { port, password: password.to_string(), shared, rx, thread: Some(thread) })
    }

    /// Commands that came in since last time.
    pub fn take(&self) -> Vec<Command> {
        self.rx.try_iter().collect()
    }

    /// Hands the app's state to the phones (cheap when unchanged).
    pub fn set_status(&self, json: String) {
        let mut s = self.shared.status.lock().unwrap();
        if *s != json {
            *s = json;
            self.shared.version.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Phones connected (with the password).
    pub fn clients(&self) -> usize {
        self.shared.clients.load(Ordering::Relaxed)
    }
}

impl Drop for Remote {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// One connection: the page, or a WebSocket.
fn serve(s: TcpStream, shared: &Shared) {
    s.set_nonblocking(false).ok();
    s.set_read_timeout(Some(Duration::from_secs(5))).ok();
    let mut head = [0u8; 2048];
    let n = s.peek(&mut head).unwrap_or(0);
    let head = String::from_utf8_lossy(&head[..n]).to_ascii_lowercase();
    if head.contains("upgrade: websocket") {
        if let Ok(ws) = tungstenite::accept(s) {
            socket(ws, shared);
        }
    } else {
        page(s, &head);
    }
}

fn page(mut s: TcpStream, head: &str) {
    let mut buf = [0u8; 4096];
    let _ = s.read(&mut buf);
    let path = head.split_whitespace().nth(1).unwrap_or("/");
    let reply = if path == "/" || path.starts_with("/?") || path == "/index.html" {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{PAGE}",
            PAGE.len()
        )
    } else {
        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
    };
    let _ = s.write_all(reply.as_bytes());
}

fn socket(mut ws: tungstenite::WebSocket<TcpStream>, shared: &Shared) {
    use tungstenite::Message;
    ws.get_mut().set_nonblocking(true).ok();
    let mut authed = false;
    let mut sent = u64::MAX;
    let mut last_send = Instant::now();
    let started = Instant::now();
    let send = |ws: &mut tungstenite::WebSocket<TcpStream>, v: serde_json::Value| ws.send(Message::text(v.to_string()));
    let result = (|| -> Result<(), tungstenite::Error> {
        while !shared.stop.load(Ordering::Relaxed) {
            match ws.read() {
                Ok(Message::Text(t)) => {
                    let v: serde_json::Value = serde_json::from_str(t.as_str()).unwrap_or_default();
                    let op = v["op"].as_str().unwrap_or("");
                    if !authed {
                        if op == "hello" && v["password"].as_str().is_some_and(|p| same(p, &shared.password)) {
                            authed = true;
                            shared.clients.fetch_add(1, Ordering::Relaxed);
                            shared.ctx.request_repaint();
                        } else {
                            // Slows down guessing.
                            std::thread::sleep(Duration::from_secs(1));
                            send(&mut ws, serde_json::json!({ "type": "error", "message": "Wrong password", "auth": true }))?;
                            ws.flush().ok();
                            return Ok(());
                        }
                        continue;
                    }
                    let cmd = match op {
                        "scene" => v["id"].as_u64().map(|id| Command::Do(HotkeyAction::Scene(id))),
                        "sound" => v["id"].as_u64().map(|id| Command::Do(HotkeyAction::Sound(id))),
                        "stop_sounds" => Some(Command::Do(HotkeyAction::StopSounds)),
                        "music" => Some(Command::Do(HotkeyAction::ToggleMusic)),
                        "next_song" => Some(Command::Do(HotkeyAction::NextSong)),
                        "record" => Some(Command::Do(HotkeyAction::ToggleRecording)),
                        "replay" => Some(Command::Do(HotkeyAction::ToggleReplay)),
                        "save_replay" => Some(Command::Do(HotkeyAction::SaveReplay)),
                        "mute" => Some(Command::Do(HotkeyAction::MuteMic)),
                        "camera" => Some(Command::Do(HotkeyAction::ToggleCamera)),
                        "overlays" => Some(Command::Do(HotkeyAction::ToggleOverlays)),
                        "connect" => Some(Command::Connect),
                        "go_live" => Some(Command::GoLive),
                        "stop_live" => Some(Command::StopLive),
                        "status" => {
                            sent = u64::MAX;
                            None
                        }
                        _ => {
                            send(&mut ws, serde_json::json!({ "type": "error", "message": format!("Unknown op \"{op}\"") }))?;
                            None
                        }
                    };
                    if let Some(c) = cmd {
                        let _ = shared.tx.lock().unwrap().send(c);
                        shared.ctx.request_repaint();
                    }
                }
                Ok(Message::Close(_)) => return Ok(()),
                Ok(_) => {}
                Err(tungstenite::Error::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if !authed && started.elapsed() > Duration::from_secs(30) {
                        return Ok(());
                    }
                    std::thread::sleep(Duration::from_millis(30));
                }
                Err(e) => return Err(e),
            }
            if authed {
                let v = shared.version.load(Ordering::Relaxed);
                // State when it changes, and now and then so a dropped
                // connection is noticed.
                if v != sent || last_send.elapsed() > Duration::from_secs(5) {
                    let status = shared.status.lock().unwrap().clone();
                    ws.send(Message::text(format!("{{\"type\":\"status\",\"state\":{status}}}")))?;
                    sent = v;
                    last_send = Instant::now();
                }
            }
        }
        Ok(())
    })();
    let _ = result;
    let _ = ws.close(None);
    let _ = ws.flush();
    if authed {
        shared.clients.fetch_sub(1, Ordering::Relaxed);
        shared.ctx.request_repaint();
    }
}

/// Compares without stopping at the first difference.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

/// A password that's easy to type on a phone.
pub fn new_password() -> String {
    const CH: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
    let mut seed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(7, |d| d.as_nanos() as u64) ^ ((std::process::id() as u64) << 32);
    (0..8)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            CH[(seed % CH.len() as u64) as usize] as char
        })
        .collect()
}

/// This computer's address on the local network (for the phone).
pub fn local_ip() -> Option<String> {
    // No packet is sent: this only asks which address would be used.
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.168.0.1:9").ok()?;
    let ip = s.local_addr().ok()?.ip();
    (!ip.is_unspecified()).then(|| ip.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_password_and_commands() {
        let port = 47_000 + (std::process::id() % 1000) as u16;
        let r = Remote::start(port, "secret12", egui::Context::default()).unwrap();
        r.set_status(r#"{"live":false}"#.into());

        // The page.
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
        let mut body = String::new();
        s.read_to_string(&mut body).unwrap();
        assert!(body.starts_with("HTTP/1.1 200") && body.contains("<html"), "{}", &body[..80.min(body.len())]);

        // A wrong password is refused.
        let (mut ws, _) = tungstenite::connect(format!("ws://127.0.0.1:{port}/")).unwrap();
        ws.send(tungstenite::Message::text(r#"{"op":"hello","password":"nope"}"#)).unwrap();
        let m = ws.read().unwrap();
        assert!(m.to_text().unwrap().contains("Wrong password"));
        assert!(r.take().is_empty());

        // The right one: state comes, commands go through.
        let (mut ws, _) = tungstenite::connect(format!("ws://127.0.0.1:{port}/")).unwrap();
        ws.send(tungstenite::Message::text(r#"{"op":"hello","password":"secret12"}"#)).unwrap();
        ws.send(tungstenite::Message::text(r#"{"op":"scene","id":3}"#)).unwrap();
        ws.send(tungstenite::Message::text(r#"{"op":"go_live"}"#)).unwrap();
        let m = ws.read().unwrap();
        assert_eq!(m.to_text().unwrap(), r#"{"type":"status","state":{"live":false}}"#);
        r.set_status(r#"{"live":true}"#.into());
        let m = ws.read().unwrap();
        assert!(m.to_text().unwrap().contains(r#""live":true"#));
        assert_eq!(r.take(), [Command::Do(HotkeyAction::Scene(3)), Command::GoLive]);
        assert_eq!(r.clients(), 1);
        drop(ws);
        drop(r);
        assert!(TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], port)), Duration::from_millis(300)).is_err(), "closed when switched off");
    }
}
