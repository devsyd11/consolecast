//! Finding PS5s and PS4s on the home network and waking them from rest mode.
//!
//! This is the consoles' own discovery protocol (what chiaki-ng's
//! discovery.c speaks): a "SRCH" packet to UDP port 9302 (PS5) or 987 (PS4)
//! is answered with "200 Ok" when the console is on, or "620 Server Standby"
//! in rest mode, plus its name and id. A "WAKEUP" packet carrying the
//! pairing's credential turns it on (when the console allows turning on from
//! the network).

use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

const PS5_PORT: u16 = 9302;
const PS5_PROTOCOL: &str = "00030010";
const PS4_PORT: u16 = 987;
const PS4_PROTOCOL: &str = "00020020";

fn port(ps5: bool) -> u16 {
    if ps5 { PS5_PORT } else { PS4_PORT }
}

fn protocol(ps5: bool) -> &'static str {
    if ps5 { PS5_PROTOCOL } else { PS4_PROTOCOL }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Ready,
    Standby,
}

#[derive(Clone, Debug)]
pub struct Found {
    pub ip: String,
    pub state: State,
    pub host_name: String,
    pub host_id: String,
    pub running_app: Option<String>,
    /// PS5 (true) or PS4 (false).
    pub ps5: bool,
}

/// A socket on one of the local ports chiaki-ng uses (9303-9319), or any port.
fn socket() -> std::io::Result<UdpSocket> {
    let s = (9303..=9319)
        .find_map(|p| UdpSocket::bind((Ipv4Addr::UNSPECIFIED, p)).ok())
        .map_or_else(|| UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)), Ok)?;
    s.set_broadcast(true)?;
    Ok(s)
}

fn srch(ps5: bool) -> String {
    format!("SRCH * HTTP/1.1\ndevice-discovery-protocol-version:{}\n", protocol(ps5))
}

/// Reads one SRCH answer ("HTTP/1.1 200 Ok\nhost-name:…").
pub fn parse(ip: &str, text: &str) -> Option<Found> {
    let mut lines = text.lines();
    let code: u32 = lines.next()?.split_whitespace().nth(1)?.parse().ok()?;
    let state = match code {
        200 => State::Ready,
        620 => State::Standby,
        _ => return None,
    };
    let mut f = Found { ip: ip.to_string(), state, host_name: String::new(), host_id: String::new(), running_app: None, ps5: true };
    for l in lines {
        let Some((k, v)) = l.split_once(':') else { continue };
        let v = v.trim().to_string();
        match k.trim() {
            "host-name" => f.host_name = v,
            "host-id" => f.host_id = v,
            "running-app-name" if !v.is_empty() => f.running_app = Some(v),
            "host-type" if v.eq_ignore_ascii_case("PS5") => f.ps5 = true,
            "host-type" if v.eq_ignore_ascii_case("PS4") => f.ps5 = false,
            "host-type" => return None,
            _ => {}
        }
    }
    Some(f)
}

/// Asks the whole network, and each address in `known` directly (in case
/// broadcasts don't get through), which PS5s and PS4s are there. Takes `wait`.
pub fn scan(known: &[String], wait: Duration) -> Vec<Found> {
    let Ok(sock) = socket() else { return Vec::new() };
    let mut targets: Vec<(SocketAddr, bool)> = Vec::new();
    for ps5 in [true, false] {
        targets.push((SocketAddr::from((Ipv4Addr::BROADCAST, port(ps5))), ps5));
        for ip in known {
            if let Ok(a) = ip.trim().parse::<Ipv4Addr>() {
                targets.push((SocketAddr::from((a, port(ps5))), ps5));
            }
        }
    }
    let mut found: Vec<Found> = Vec::new();
    let start = Instant::now();
    let mut sent = 0;
    let mut buf = [0u8; 2048];
    while start.elapsed() < wait {
        // Send twice (UDP can drop a packet), half a second apart.
        if sent < 2 && start.elapsed() >= Duration::from_millis(500 * sent) {
            for (t, ps5) in &targets {
                let _ = sock.send_to(srch(*ps5).as_bytes(), t);
            }
            sent += 1;
        }
        let _ = sock.set_read_timeout(Some(Duration::from_millis(100)));
        if let Ok((n, from)) = sock.recv_from(&mut buf) {
            let ip = from.ip().to_string();
            if let Some(f) = parse(&ip, &String::from_utf8_lossy(&buf[..n])) {
                if !found.iter().any(|x| x.ip == f.ip || (!f.host_id.is_empty() && x.host_id == f.host_id)) {
                    found.push(f);
                }
            }
        }
    }
    found
}

/// Asks one console for its state.
pub fn probe(ip: &str, ps5: bool) -> Option<Found> {
    scan_one(ip, ps5, Duration::from_millis(1200))
}

fn scan_one(ip: &str, ps5: bool, wait: Duration) -> Option<Found> {
    let sock = socket().ok()?;
    let addr = SocketAddr::from((ip.trim().parse::<Ipv4Addr>().ok()?, port(ps5)));
    let start = Instant::now();
    let mut buf = [0u8; 2048];
    let mut next_send = start;
    while start.elapsed() < wait {
        if Instant::now() >= next_send {
            let _ = sock.send_to(srch(ps5).as_bytes(), addr);
            next_send += Duration::from_millis(400);
        }
        let _ = sock.set_read_timeout(Some(Duration::from_millis(100)));
        if let Ok((n, from)) = sock.recv_from(&mut buf) {
            if from.ip() == addr.ip() {
                if let Some(f) = parse(ip.trim(), &String::from_utf8_lossy(&buf[..n])) {
                    return Some(f);
                }
            }
        }
    }
    None
}

/// Sends the wake-up packet (needs turning on from the network allowed in
/// the console's power settings).
pub fn wake(ip: &str, credential: u64, ps5: bool) -> std::io::Result<()> {
    let sock = socket()?;
    let addr = SocketAddr::from((
        ip.trim().parse::<Ipv4Addr>().map_err(|_| std::io::Error::other("not an IPv4 address"))?,
        port(ps5),
    ));
    let packet = format!(
        "WAKEUP * HTTP/1.1\nclient-type:vr\nauth-type:R\nmodel:w\napp-type:r\nuser-credential:{credential}\ndevice-discovery-protocol-version:{}\n",
        protocol(ps5)
    );
    sock.send_to(packet.as_bytes(), addr)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_ready_and_standby_answers() {
        let ready = "HTTP/1.1 200 Ok\nhost-id:A1B2C3D4E5F6\nhost-type:PS5\nhost-name:PS5-123\nhost-request-port:997\n\
                     device-discovery-protocol-version:00030010\nsystem-version:14400005\nrunning-app-name:ASTRO BOT\n";
        let f = parse("192.168.1.213", ready).unwrap();
        assert_eq!(f.state, State::Ready);
        assert_eq!((f.host_name.as_str(), f.host_id.as_str()), ("PS5-123", "A1B2C3D4E5F6"));
        assert_eq!(f.running_app.as_deref(), Some("ASTRO BOT"));
        let standby = parse("192.168.1.213", "HTTP/1.1 620 Server Standby\nhost-type:PS5\nhost-name:PS5-123\n").unwrap();
        assert_eq!(standby.state, State::Standby);
        let ps4 = parse("1.2.3.4", "HTTP/1.1 620 Server Standby\nhost-type:PS4\nhost-name:PS4-111\n").unwrap();
        assert!(!ps4.ps5 && ps4.state == State::Standby);
        assert!(f.ps5);
        assert!(parse("1.2.3.4", "HTTP/1.1 200 Ok\nhost-type:PS3\n").is_none());
        assert!(parse("1.2.3.4", "garbage").is_none());
    }

    /// Needs the PS5 on the network:  cargo test real_ps5_discovery -- --ignored --nocapture
    #[test]
    #[ignore]
    fn real_ps5_discovery() {
        crate::config::migrate_from_livebridge();
        let cfg = crate::config::Config::load();
        let known: Vec<String> = cfg.consoles.iter().map(|c| c.ip.clone()).collect();
        let found = scan(&known, Duration::from_millis(1500));
        eprintln!("{found:#?}");
        assert!(!found.is_empty(), "no PS5 answered");
        assert!(probe(&known[0], true).is_some());
    }
}
