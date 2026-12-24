//! Twitch chat, read anonymously (no login): Twitch lets anyone read a
//! channel's chat over IRC. Messages go to the Chat screen and the chat
//! overlay. The same connection tells of subs, gifted subs, raids and bits,
//! which become alerts. Messages that moderators remove disappear here too.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Messages kept (the screen and the overlay show the latest).
const KEEP: usize = 200;

#[derive(Clone, Debug)]
pub struct ChatMsg {
    /// Twitch's id of the message (for moderators' removals).
    pub id: String,
    pub user: String,
    pub name: String,
    pub color: [u8; 3],
    pub text: String,
    pub at: Instant,
}

#[derive(Clone, Debug, PartialEq)]
pub enum EventKind {
    Sub,
    Resub(u32),
    /// Gifted subs: how many.
    Gift(u32),
    Raid(u32),
    Bits(u32),
}

#[derive(Clone, Debug)]
pub struct ChatEvent {
    pub n: u64,
    pub kind: EventKind,
    pub name: String,
    /// What they said with it, if anything.
    pub text: String,
    pub at: Instant,
}

impl ChatEvent {
    /// The alert's headline, like "Sam subscribed for 5 months!".
    pub fn headline(&self) -> String {
        let n = &self.name;
        match self.kind {
            EventKind::Sub => format!("{n} just subscribed!"),
            EventKind::Resub(m) => format!("{n} subscribed for {m} months!"),
            EventKind::Gift(1) => format!("{n} gifted a sub!"),
            EventKind::Gift(c) => format!("{n} gifted {c} subs!"),
            EventKind::Raid(v) => format!("{n} is raiding with {v} viewers!"),
            EventKind::Bits(b) => format!("{n} cheered {b} bits!"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Default)]
pub enum Status {
    #[default]
    Off,
    Connecting,
    /// Reading the channel's chat.
    Joined,
    /// Lost; trying again.
    Retrying(String),
}

/// Which events become alerts on stream.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct AlertFilter {
    pub subs: bool,
    pub gifts: bool,
    pub raids: bool,
    pub bits: bool,
    /// Cheers below this many bits get no alert.
    pub min_bits: u32,
    pub sounds: AlertSounds,
}

/// A sound file for each kind of alert (empty = none).
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct AlertSounds {
    pub sub: String,
    pub gift: String,
    pub raid: String,
    pub bits: String,
    pub volume: f32,
}

impl Default for AlertSounds {
    fn default() -> Self {
        AlertSounds { sub: String::new(), gift: String::new(), raid: String::new(), bits: String::new(), volume: 0.8 }
    }
}

impl AlertSounds {
    pub fn of(&self, k: &EventKind) -> &str {
        match k {
            EventKind::Sub | EventKind::Resub(_) => &self.sub,
            EventKind::Gift(_) => &self.gift,
            EventKind::Raid(_) => &self.raid,
            EventKind::Bits(_) => &self.bits,
        }
    }
}

impl Default for AlertFilter {
    fn default() -> Self {
        AlertFilter { subs: true, gifts: true, raids: true, bits: true, min_bits: 1, sounds: AlertSounds::default() }
    }
}

impl AlertFilter {
    pub fn allows(&self, k: &EventKind) -> bool {
        match *k {
            EventKind::Sub | EventKind::Resub(_) => self.subs,
            EventKind::Gift(_) => self.gifts,
            EventKind::Raid(_) => self.raids,
            EventKind::Bits(b) => self.bits && b >= self.min_bits,
        }
    }
}

/// What the chat connection hands to the app and the overlay layer.
#[derive(Default)]
pub struct Feed {
    /// Set by the app from its settings.
    pub filter: Mutex<AlertFilter>,
    pub messages: Mutex<VecDeque<ChatMsg>>,
    pub events: Mutex<VecDeque<ChatEvent>>,
    pub status: Mutex<Status>,
    /// Goes up with every change (the overlay redraws then).
    version: AtomicU64,
    next_event: AtomicU64,
}

impl Feed {
    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Relaxed)
    }

    fn changed(&self) {
        self.version.fetch_add(1, Ordering::Relaxed);
    }

    pub fn push(&self, m: ChatMsg) {
        let mut l = self.messages.lock().unwrap();
        l.push_back(m);
        while l.len() > KEEP {
            l.pop_front();
        }
        drop(l);
        self.changed();
    }

    pub fn event(&self, kind: EventKind, name: &str, text: &str) {
        let n = self.next_event.fetch_add(1, Ordering::Relaxed) + 1;
        let mut l = self.events.lock().unwrap();
        l.push_back(ChatEvent { n, kind, name: name.to_string(), text: text.to_string(), at: Instant::now() });
        while l.len() > 50 {
            l.pop_front();
        }
        drop(l);
        self.changed();
    }

    /// A moderator removed one message (`id`) or all of someone's (`user`).
    fn remove(&self, id: Option<&str>, user: Option<&str>) {
        self.messages.lock().unwrap().retain(|m| Some(m.id.as_str()) != id && Some(m.user.as_str()) != user);
        self.changed();
    }

    fn clear(&self) {
        self.messages.lock().unwrap().clear();
        self.changed();
    }

    /// The latest `n` messages, oldest first.
    /// Events after number `n`.
    pub fn events_after(&self, n: u64) -> Vec<ChatEvent> {
        self.events.lock().unwrap().iter().filter(|e| e.n > n).cloned().collect()
    }

    pub fn last_event(&self) -> u64 {
        self.next_event.load(Ordering::Relaxed)
    }

    pub fn latest(&self, n: usize) -> Vec<ChatMsg> {
        let l = self.messages.lock().unwrap();
        l.iter().skip(l.len().saturating_sub(n)).cloned().collect()
    }

    fn set_status(&self, s: Status) {
        *self.status.lock().unwrap() = s;
        self.changed();
    }
}

/// Reading one Twitch channel's chat.
pub struct TwitchChat {
    pub channel: String,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl TwitchChat {
    pub fn start(channel: &str, feed: Arc<Feed>) -> TwitchChat {
        let channel = clean_channel(channel);
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (channel, stop) = (channel.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut wait = 1;
                while !stop.load(Ordering::Relaxed) {
                    feed.set_status(Status::Connecting);
                    let t0 = Instant::now();
                    let why = match read_chat(&channel, &feed, &stop) {
                        Ok(()) => break,
                        Err(e) => e,
                    };
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    if t0.elapsed() > Duration::from_secs(60) {
                        wait = 1;
                    }
                    feed.set_status(Status::Retrying(why));
                    for _ in 0..wait * 10 {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    wait = (wait * 2).min(30);
                }
                feed.set_status(Status::Off);
            })
        };
        TwitchChat { channel, stop, thread: Some(thread) }
    }
}

impl Drop for TwitchChat {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// "twitch.tv/Name", "@Name" or "Name" → "name".
pub fn clean_channel(s: &str) -> String {
    let s = s.trim();
    let s = s.rsplit('/').find(|p| !p.is_empty()).unwrap_or(s);
    s.trim_start_matches(['@', '#']).to_ascii_lowercase()
}

fn read_chat(channel: &str, feed: &Feed, stop: &AtomicBool) -> Result<(), String> {
    let mut sock = TcpStream::connect("irc.chat.twitch.tv:6667").map_err(|e| format!("Can't reach Twitch chat: {e}"))?;
    sock.set_read_timeout(Some(Duration::from_millis(500))).ok();
    // justinfan + digits is Twitch's anonymous, read-only login.
    let nick = format!("justinfan{}", 10_000 + std::process::id() % 80_000);
    let hello = format!("CAP REQ :twitch.tv/tags twitch.tv/commands\r\nPASS SCHMOOPIIE\r\nNICK {nick}\r\nJOIN #{channel}\r\n");
    sock.write_all(hello.as_bytes()).map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(sock.try_clone().map_err(|e| e.to_string())?);
    let mut line = String::new();
    let mut last_heard = Instant::now();
    let mut pinged = false;
    while !stop.load(Ordering::Relaxed) {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => return Err("Twitch closed the chat connection".into()),
            Ok(_) => {}
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                // Quiet chat: make sure the connection is still there.
                if last_heard.elapsed() > Duration::from_secs(240) && !pinged {
                    sock.write_all(b"PING :tmi.twitch.tv\r\n").map_err(|e| e.to_string())?;
                    pinged = true;
                } else if last_heard.elapsed() > Duration::from_secs(270) {
                    return Err("Twitch chat stopped answering".into());
                }
                continue;
            }
            Err(e) => return Err(e.to_string()),
        }
        last_heard = Instant::now();
        pinged = false;
        let Some(m) = parse(line.trim_end()) else { continue };
        match m.command.as_str() {
            "PING" => sock.write_all(format!("PONG :{}\r\n", m.trailing).as_bytes()).map_err(|e| e.to_string())?,
            "RECONNECT" => return Err("Twitch asked to reconnect".into()),
            "ROOMSTATE" | "366" => feed.set_status(Status::Joined),
            "PRIVMSG" => handle_message(&m, feed),
            "USERNOTICE" => handle_notice(&m, feed),
            "CLEARMSG" => feed.remove(m.tags.get("target-msg-id").map(String::as_str), None),
            "CLEARCHAT" if m.trailing.is_empty() => feed.clear(),
            "CLEARCHAT" => feed.remove(None, Some(&m.trailing.to_ascii_lowercase())),
            "NOTICE" if m.trailing.to_ascii_lowercase().contains("login") => return Err(m.trailing.clone()),
            _ => {}
        }
    }
    Ok(())
}

fn handle_message(m: &Irc, feed: &Feed) {
    let user = m.prefix.split('!').next().unwrap_or("").to_string();
    let name = m.tags.get("display-name").filter(|n| !n.is_empty()).cloned().unwrap_or_else(|| user.clone());
    let mut text = m.trailing.clone();
    // "/me" messages.
    if let Some(t) = text.strip_prefix("\u{1}ACTION ") {
        text = t.trim_end_matches('\u{1}').to_string();
    }
    if let Some(b) = m.tags.get("bits").and_then(|b| b.parse::<u32>().ok()) {
        // Without the cheer words ("Cheer100", "Kappa50"…).
        let said: Vec<&str> = text
            .split_whitespace()
            .filter(|w| {
                let d = w.trim_start_matches(|c: char| c.is_ascii_alphabetic());
                !(d.len() < w.len() && !d.is_empty() && d.chars().all(|c| c.is_ascii_digit()))
            })
            .collect();
        feed.event(EventKind::Bits(b), &name, &said.join(" "));
    }
    let color = m.tags.get("color").and_then(|c| hex_color(c)).unwrap_or_else(|| name_color(&user));
    feed.push(ChatMsg { id: m.tags.get("id").cloned().unwrap_or_default(), user, name, color, text, at: Instant::now() });
}

fn handle_notice(m: &Irc, feed: &Feed) {
    let tag = |k: &str| m.tags.get(k).cloned().unwrap_or_default();
    let num = |k: &str| tag(k).parse::<u32>().unwrap_or(0);
    let name = Some(tag("display-name")).filter(|n| !n.is_empty()).unwrap_or_else(|| tag("login"));
    let kind = match tag("msg-id").as_str() {
        "sub" => EventKind::Sub,
        "resub" => EventKind::Resub(num("msg-param-cumulative-months").max(1)),
        // One gift of many comes with the mystery gift; that one is enough.
        "subgift" if !m.tags.contains_key("msg-param-community-gift-id") => EventKind::Gift(1),
        "submysterygift" => EventKind::Gift(num("msg-param-mass-gift-count").max(1)),
        "raid" => {
            let raider = tag("msg-param-displayName");
            feed.event(EventKind::Raid(num("msg-param-viewerCount")), if raider.is_empty() { &name } else { &raider }, "");
            return;
        }
        _ => return,
    };
    feed.event(kind, &name, &m.trailing);
}

/// One IRC line.
#[derive(Debug, Default)]
struct Irc {
    tags: HashMap<String, String>,
    prefix: String,
    command: String,
    trailing: String,
}

fn parse(line: &str) -> Option<Irc> {
    let mut m = Irc::default();
    let mut rest = line;
    if let Some(r) = rest.strip_prefix('@') {
        let (tags, r) = r.split_once(' ')?;
        for t in tags.split(';') {
            let (k, v) = t.split_once('=').unwrap_or((t, ""));
            m.tags.insert(k.to_string(), unescape(v));
        }
        rest = r;
    }
    if let Some(r) = rest.strip_prefix(':') {
        let (p, r) = r.split_once(' ')?;
        m.prefix = p.to_string();
        rest = r;
    }
    let (head, trailing) = match rest.split_once(" :") {
        Some((h, t)) => (h, t),
        None => (rest, ""),
    };
    m.command = head.split(' ').next()?.to_string();
    m.trailing = trailing.to_string();
    if m.command == "PING" && m.trailing.is_empty() {
        m.trailing = head.split(' ').nth(1).unwrap_or("").to_string();
    }
    Some(m)
}

/// IRCv3 tag values: `\s` is a space and so on.
fn unescape(v: &str) -> String {
    let mut out = String::new();
    let mut it = v.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('s') => out.push(' '),
            Some(':') => out.push(';'),
            Some('r') => out.push('\r'),
            Some('n') => out.push('\n'),
            Some(o) => out.push(o),
            None => {}
        }
    }
    out
}

fn hex_color(s: &str) -> Option<[u8; 3]> {
    let s = s.strip_prefix('#')?;
    if s.len() != 6 {
        return None;
    }
    let v = u32::from_str_radix(s, 16).ok()?;
    let c = [(v >> 16) as u8, (v >> 8) as u8, v as u8];
    // Too dark to read on a dark stream: lighten it.
    let l = (c[0] as u32 * 3 + c[1] as u32 * 6 + c[2] as u32) / 10;
    Some(if l < 90 { c.map(|x| x / 2 + 128) } else { c })
}

/// Twitch's colour for people who never picked one.
fn name_color(user: &str) -> [u8; 3] {
    const P: [[u8; 3]; 8] = [[0xFF, 0x6B, 0x6B], [0x4D, 0xA3, 0xFF], [0x5C, 0xE0, 0x7A], [0xFF, 0xB3, 0x47], [0xC0, 0x84, 0xFC], [0x2D, 0xD4, 0xBF], [0xF4, 0x72, 0xB6], [0xFA, 0xCC, 0x15]];
    let h = user.bytes().fold(0u32, |h, b| h.wrapping_mul(31).wrapping_add(b as u32));
    P[h as usize % P.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed_lines(lines: &[&str]) -> Feed {
        let f = Feed::default();
        for l in lines {
            let m = parse(l).unwrap();
            match m.command.as_str() {
                "PRIVMSG" => handle_message(&m, &f),
                "USERNOTICE" => handle_notice(&m, &f),
                "CLEARMSG" => f.remove(m.tags.get("target-msg-id").map(String::as_str), None),
                "CLEARCHAT" => f.remove(None, Some(&m.trailing)),
                _ => {}
            }
        }
        f
    }

    #[test]
    fn messages_events_and_removals() {
        let f = feed_lines(&[
            "@badge-info=;color=#1E90FF;display-name=Sam_Plays;id=a1;mod=0 :sam_plays!sam_plays@sam_plays.tmi.twitch.tv PRIVMSG #chan :hello there",
            "@color=;display-name=;id=a2 :quiet!quiet@quiet.tmi.twitch.tv PRIVMSG #chan :\u{1}ACTION waves\u{1}",
            "@bits=100;color=#000000;display-name=Rich;id=a3 :rich!rich@rich.tmi.twitch.tv PRIVMSG #chan :Cheer100 gg",
            "@display-name=Ann;login=ann;msg-id=resub;msg-param-cumulative-months=5;system-msg=Ann\\ssubscribed :tmi.twitch.tv USERNOTICE #chan :love it",
            "@display-name=Gifty;login=gifty;msg-id=submysterygift;msg-param-mass-gift-count=10 :tmi.twitch.tv USERNOTICE #chan",
            "@display-name=Gifty;login=gifty;msg-id=subgift;msg-param-community-gift-id=99 :tmi.twitch.tv USERNOTICE #chan",
            "@display-name=Raider;login=raider;msg-id=raid;msg-param-displayName=Raider;msg-param-viewerCount=42 :tmi.twitch.tv USERNOTICE #chan",
            "@login=quiet;target-msg-id=a2 :tmi.twitch.tv CLEARMSG #chan :waves",
        ]);
        let msgs = f.latest(10);
        assert_eq!(msgs.len(), 2, "the removed message is gone");
        assert_eq!((msgs[0].name.as_str(), msgs[0].text.as_str(), msgs[0].color), ("Sam_Plays", "hello there", [0x1E, 0x90, 0xFF]));
        assert!(msgs[1].color.iter().all(|c| *c >= 128), "black names are lightened");
        let ev: Vec<String> = f.events.lock().unwrap().iter().map(|e| e.headline()).collect();
        assert_eq!(ev, ["Rich cheered 100 bits!", "Ann subscribed for 5 months!", "Gifty gifted 10 subs!", "Raider is raiding with 42 viewers!"]);
        assert_eq!(f.events.lock().unwrap()[1].text, "love it");
        assert_eq!(f.events.lock().unwrap()[0].text, "gg", "cheer words are left out");
        let f2 = feed_lines(&["@display-name=X;id=b :x!x@x PRIVMSG #c :spam", "@ban-duration=600 :tmi.twitch.tv CLEARCHAT #c :x"]);
        assert!(f2.latest(5).is_empty(), "a timed-out person's messages go");
        assert_eq!(clean_channel("https://www.twitch.tv/Some_Streamer/"), "some_streamer");
        assert_eq!(clean_channel("@Name"), "name");
    }

    /// Reads a real, busy channel for a few seconds. Needs the internet.
    /// `TWITCH_CHANNEL=name cargo test -- --ignored real_twitch_chat`
    #[test]
    #[ignore]
    fn real_twitch_chat() {
        let channel = std::env::var("TWITCH_CHANNEL").unwrap_or("twitchdev".into());
        let feed = Arc::new(Feed::default());
        let c = TwitchChat::start(&channel, feed.clone());
        let t0 = Instant::now();
        while *feed.status.lock().unwrap() != Status::Joined {
            assert!(t0.elapsed() < Duration::from_secs(15), "{:?}", feed.status.lock().unwrap());
            std::thread::sleep(Duration::from_millis(100));
        }
        std::thread::sleep(Duration::from_secs(8));
        eprintln!("{} messages: {:?}", feed.latest(200).len(), feed.latest(3).iter().map(|m| format!("{}: {}", m.name, m.text)).collect::<Vec<_>>());
        drop(c);
        assert_eq!(*feed.status.lock().unwrap(), Status::Off);
    }
}
