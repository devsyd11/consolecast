//! Settings saved in ConsoleCast/config.json under the OS config folder:
//! %APPDATA% on Windows, ~/Library/Application Support on macOS.

use crate::chiaki::Pairing;
use anyhow::{anyhow, Context, Result};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Quality {
    #[default]
    P1080_60,
    P1080_30,
    P720_60,
}

impl Quality {
    pub const ALL: [Quality; 3] = [Quality::P1080_60, Quality::P1080_30, Quality::P720_60];

    pub fn label(self) -> &'static str {
        match self {
            Quality::P1080_60 => "1080p60",
            Quality::P1080_30 => "1080p30",
            Quality::P720_60 => "720p60",
        }
    }
    pub fn size(self) -> (u32, u32) {
        match self {
            Quality::P720_60 => (1280, 720),
            _ => (1920, 1080),
        }
    }
    pub fn fps(self) -> u32 {
        match self {
            Quality::P1080_30 => 30,
            _ => 60,
        }
    }
    /// What we ask the PS5 to send over the home network.
    pub fn ps5_bitrate_kbps(self) -> u32 {
        match self {
            Quality::P720_60 => 10_000,
            _ => 15_000,
        }
    }
    /// Remote Play settings to fall back to when the PS5's connection is
    /// weak: (width, height, fps, kbps), best first. Level 0 is the chosen
    /// quality; each next level sends less data over the home network.
    pub fn ps5_levels(self) -> &'static [(u32, u32, u32, u32)] {
        match self {
            Quality::P1080_60 => &[(1920, 1080, 60, 15_000), (1920, 1080, 60, 10_000), (1280, 720, 60, 6_000), (1280, 720, 30, 4_000)],
            Quality::P1080_30 => &[(1920, 1080, 30, 15_000), (1920, 1080, 30, 8_000), (1280, 720, 30, 4_000)],
            Quality::P720_60 => &[(1280, 720, 60, 10_000), (1280, 720, 60, 6_000), (1280, 720, 30, 4_000)],
        }
    }
    /// What we send to Facebook (their recommended range for each size).
    pub fn upload_bitrate_kbps(self) -> u32 {
        match self {
            Quality::P1080_60 => 8_000,
            Quality::P1080_30 => 6_000,
            Quality::P720_60 => 4_500,
        }
    }
}

/// Where a stream can go. All of them take RTMP(S) with a stream key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Platform {
    Facebook,
    Twitch,
    YouTube,
    Kick,
    Custom,
}

impl Platform {
    pub const ALL: [Platform; 5] = [Platform::Facebook, Platform::Twitch, Platform::YouTube, Platform::Kick, Platform::Custom];

    pub fn name(self) -> &'static str {
        match self {
            Platform::Facebook => "Facebook Live",
            Platform::Twitch => "Twitch",
            Platform::YouTube => "YouTube Live",
            Platform::Kick => "Kick",
            Platform::Custom => "Custom RTMP",
        }
    }

    pub fn short(self) -> &'static str {
        match self {
            Platform::Facebook => "Facebook",
            Platform::Twitch => "Twitch",
            Platform::YouTube => "YouTube",
            Platform::Kick => "Kick",
            Platform::Custom => "Custom",
        }
    }

    /// The ingest server, for platforms where it is always the same
    /// (Twitch's is its "Default" entry from ingest.twitch.tv/ingests).
    pub fn fixed_server(self) -> Option<&'static str> {
        match self {
            Platform::Facebook => Some("rtmps://live-api-s.facebook.com:443/rtmp/"),
            Platform::Twitch => Some("rtmps://ingest.global-contribute.live-video.net/app/"),
            Platform::YouTube => Some("rtmps://a.rtmps.youtube.com/live2/"),
            Platform::Kick | Platform::Custom => None,
        }
    }

    pub fn key_help(self) -> &'static str {
        match self {
            Platform::Facebook => "Facebook → Live Producer → Streaming software",
            Platform::Twitch => "Twitch Creator Dashboard → Settings → Stream → Primary Stream key",
            Platform::YouTube => "YouTube Studio → Create → Go live → Stream key",
            Platform::Kick => "Kick Dashboard → Settings → Stream URL & Key",
            Platform::Custom => "Your server's RTMP address and key (Restream, your own server…)",
        }
    }

    /// The platform's own upload limit, if lower than ours.
    pub fn max_kbps(self) -> Option<u32> {
        match self {
            Platform::Twitch => Some(6_000), // Twitch's recommended maximum
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Destination {
    pub platform: Platform,
    pub enabled: bool,
    pub key: String,
    /// Server address for Kick and custom RTMP (the others have a fixed one).
    pub server: String,
}

impl Default for Destination {
    fn default() -> Self {
        Destination { platform: Platform::Custom, enabled: false, key: String::new(), server: String::new() }
    }
}

impl Destination {
    /// The full RTMP(S) URL, or None while it isn't set up.
    pub fn url(&self) -> Option<String> {
        let key = self.key.trim();
        let server = match self.platform.fixed_server() {
            Some(s) => s.to_string(),
            None => self.server.trim().to_string(),
        };
        if !(server.starts_with("rtmp://") || server.starts_with("rtmps://")) {
            return None;
        }
        if key.is_empty() {
            // A custom server may take the key inside the address already.
            return (self.platform == Platform::Custom).then_some(server);
        }
        Some(format!("{}/{key}", server.trim_end_matches('/')))
    }

    pub fn ready(&self) -> bool {
        self.url().is_some()
    }

    /// What we send to this platform: our quality's bitrate, capped at the
    /// platform's own limit.
    pub fn kbps(&self, q: Quality) -> u32 {
        let ours = q.upload_bitrate_kbps();
        self.platform.max_kbps().map_or(ours, |m| ours.min(m))
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SavedPairing {
    pub regist_key: String,
    pub rp_key: String,
    pub nickname: String,
}

/// A PS5 paired with ConsoleCast.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Console {
    /// The name the user gave it; empty = the PS5's own name.
    pub name: String,
    /// The PS5's own name (Settings → System → System Information).
    pub nickname: String,
    pub ip: String,
    /// The PS5's network id from discovery; finds it again if its IP changes.
    pub host_id: String,
    pub regist_key: String,
    pub rp_key: String,
    /// Unix seconds of the last connection (0 = never).
    pub last_used: u64,
    /// A PS4 rather than a PS5 (older settings files have only PS5s).
    pub ps4: bool,
}

impl Console {
    /// "PS5" or "PS4".
    pub fn model(&self) -> &'static str {
        if self.ps4 { "PS4" } else { "PS5" }
    }

    pub fn label(&self) -> &str {
        if !self.name.trim().is_empty() {
            self.name.trim()
        } else if !self.nickname.is_empty() {
            &self.nickname
        } else {
            &self.ip
        }
    }

    pub fn pairing(&self) -> Option<Pairing> {
        let rk = B64.decode(&self.regist_key).ok()?;
        let mk = B64.decode(&self.rp_key).ok()?;
        Some(Pairing { regist_key: rk.try_into().ok()?, rp_key: mk.try_into().ok()?, nickname: self.nickname.clone(), ps5: !self.ps4 })
    }

    /// The number a WAKEUP packet carries: the regist key's leading hex
    /// characters, read as a hex number (what chiaki-ng sends).
    pub fn wake_credential(&self) -> Option<u64> {
        let rk = B64.decode(&self.regist_key).ok()?;
        let hex: String = rk.iter().take_while(|b| **b != 0).map(|b| *b as char).collect();
        if hex.is_empty() || hex.len() > 8 {
            return None;
        }
        u64::from_str_radix(&hex, 16).ok()
    }

    /// Whether a discovery answer is this console.
    pub fn is(&self, host_id: &str, host_name: &str, ip: &str) -> bool {
        if !self.host_id.is_empty() && !host_id.is_empty() {
            return self.host_id.eq_ignore_ascii_case(host_id);
        }
        (!self.nickname.is_empty() && self.nickname == host_name) || self.ip == ip
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// The IP typed on the pairing screen (each console keeps its own).
    pub ps5_ip: String,
    /// Base64 of the 8-byte PSN account id (same format chiaki-ng uses).
    pub psn_account_id: String,
    /// Old single pairing; moved into `consoles` on load.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pairing: Option<SavedPairing>,
    pub consoles: Vec<Console>,
    /// Index into `consoles` of the PS5 to stream from.
    pub selected: usize,
    /// Old single Facebook key; moved into `destinations` on load.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub stream_key: String,
    /// One entry per platform, in `Platform::ALL` order.
    pub destinations: Vec<Destination>,
    pub quality: Quality,
    /// Optional full path to ffmpeg; empty = next to the app, then PATH.
    pub ffmpeg_path: String,
    pub camera: CameraSettings,
    pub mic: MicSettings,
}
/// The look around the webcam picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum FrameStyle {
    None,
    #[default]
    Neon,
    Hud,
    Circle,
    Glitch,
    Arcade,
    Esports,
    /// The user's own PNG (`CameraSettings::custom_frame`).
    Custom,
}

impl FrameStyle {
    pub const ALL: [FrameStyle; 8] = [
        FrameStyle::None,
        FrameStyle::Neon,
        FrameStyle::Hud,
        FrameStyle::Circle,
        FrameStyle::Glitch,
        FrameStyle::Arcade,
        FrameStyle::Esports,
        FrameStyle::Custom,
    ];

    pub fn label(self) -> &'static str {
        match self {
            FrameStyle::None => "None",
            FrameStyle::Neon => "Neon",
            FrameStyle::Hud => "Gamer HUD",
            FrameStyle::Circle => "Circle",
            FrameStyle::Glitch => "Glitch",
            FrameStyle::Arcade => "Arcade",
            FrameStyle::Esports => "Esports",
            FrameStyle::Custom => "My PNG",
        }
    }

    /// Whether the gamertag plate can be shown with this frame.
    pub fn has_tag(self) -> bool {
        !matches!(self, FrameStyle::None | FrameStyle::Custom)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Corner {
    TopLeft,
    TopRight,
    #[default]
    BottomLeft,
    BottomRight,
}

impl Corner {
    pub const ALL: [Corner; 4] = [
        Corner::TopLeft,
        Corner::TopRight,
        Corner::BottomLeft,
        Corner::BottomRight,
    ];
    pub fn top(self) -> bool {
        matches!(self, Corner::TopLeft | Corner::TopRight)
    }
    pub fn left(self) -> bool {
        matches!(self, Corner::TopLeft | Corner::BottomLeft)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum CamSize {
    Small,
    #[default]
    Medium,
    Large,
}

impl CamSize {
    pub const ALL: [CamSize; 3] = [CamSize::Small, CamSize::Medium, CamSize::Large];
    pub fn label(self) -> &'static str {
        match self {
            CamSize::Small => "S",
            CamSize::Medium => "M",
            CamSize::Large => "L",
        }
    }
}

/// Built-in frame colours.
pub const ACCENTS: [[u8; 3]; 6] = [
    [0xC5, 0xF0, 0x4A],
    [0x22, 0xD3, 0xEE],
    [0xF4, 0x72, 0xB6],
    [0xFB, 0x92, 0x3C],
    [0xA7, 0x8B, 0xFA],
    [0xF4, 0xF4, 0xF5],
];

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CameraSettings {
    pub enabled: bool,
    /// The webcam's DirectShow name, as ffmpeg lists it.
    pub device: String,
    pub frame: FrameStyle,
    pub accent: [u8; 3],
    pub gamertag: String,
    pub second_line: String,
    pub show_tag: bool,
    /// Neon and circle frames glow brighter while the mic hears you.
    pub glow_on_talk: bool,
    pub corner: Corner,
    pub size: CamSize,
    /// Frames the user added (copies in %APPDATA%\ConsoleCast\frames).
    pub custom_frames: Vec<String>,
    /// The one used by `FrameStyle::Custom`.
    pub custom_frame: String,
}

impl Default for CameraSettings {
    fn default() -> Self {
        CameraSettings {
            enabled: false,
            device: String::new(),
            frame: FrameStyle::Neon,
            accent: ACCENTS[0],
            gamertag: String::new(),
            second_line: String::new(),
            show_tag: true,
            glow_on_talk: true,
            corner: Corner::BottomLeft,
            size: CamSize::Medium,
            custom_frames: Vec::new(),
            custom_frame: String::new(),
        }
    }
}

impl CameraSettings {
    pub fn frames_dir() -> PathBuf {
        Config::path().with_file_name("frames")
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MicSettings {
    pub enabled: bool,
    pub device: String,
    /// 0..2 (1 = as recorded).
    pub volume: f32,
    /// Console game audio, 0..1.
    pub game_volume: f32,
    pub noise_suppression: bool,
    /// Lower the game audio while you talk.
    pub duck: bool,
    /// Holds your voice back to line up with the console's picture.
    pub delay_ms: u32,
}

impl Default for MicSettings {
    fn default() -> Self {
        MicSettings {
            enabled: false,
            device: String::new(),
            volume: 1.0,
            game_volume: 1.0,
            noise_suppression: true,
            duck: false,
            delay_ms: 120,
        }
    }
}

/// The app was called LiveBridge before. Copies its settings (PS5 pairing,
/// account ID, stream key) to the ConsoleCast folder once, so nobody has to
/// pair again after the rename. The old folder is left untouched.
pub fn migrate_from_livebridge() {
    let Some(base) = dirs::config_dir() else { return };
    let old = base.join("LiveBridge").join("config.json");
    let new = Config::path();
    if !new.exists() && old.exists() {
        if let Some(dir) = new.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::copy(&old, &new);
    }
}

impl Config {
    pub fn path() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("ConsoleCast")
            .join("config.json")
    }

    pub fn load() -> Config {
        std::fs::read_to_string(Self::path())
            .ok()
            // Tolerate a UTF-8 BOM (Notepad / PowerShell add one when hand-editing).
            .and_then(|s| serde_json::from_str::<Config>(s.trim_start_matches('\u{feff}')).ok())
            .unwrap_or_default()
            .normalized()
    }

    /// One destination per platform, in a fixed order; the old single
    /// Facebook stream key becomes the (enabled) Facebook destination.
    pub fn normalized(mut self) -> Config {
        let mut list = Vec::new();
        for p in Platform::ALL {
            let d = self.destinations.iter().find(|d| d.platform == p).cloned();
            list.push(d.unwrap_or(Destination { platform: p, ..Default::default() }));
        }
        if !self.stream_key.trim().is_empty() && list[0].key.trim().is_empty() {
            list[0].key = std::mem::take(&mut self.stream_key);
            list[0].enabled = true;
        }
        self.stream_key.clear();
        self.destinations = list;
        if let Some(p) = self.pairing.take() {
            if self.consoles.is_empty() {
                self.consoles.push(Console {
                    nickname: p.nickname,
                    ip: self.ps5_ip.trim().to_string(),
                    regist_key: p.regist_key,
                    rp_key: p.rp_key,
                    ..Default::default()
                });
            }
        }
        if self.selected >= self.consoles.len() {
            self.selected = 0;
        }
        self
    }

    pub fn console(&self) -> Option<&Console> {
        self.consoles.get(self.selected)
    }

    /// The selected PS5's IP address.
    pub fn host(&self) -> String {
        self.console().map(|c| c.ip.clone()).unwrap_or_default()
    }

    /// Saves a new pairing. Pairing a PS5 that is already in the list again
    /// (same name or IP) replaces its keys instead of adding a second entry.
    /// The console becomes the selected one.
    pub fn add_console(&mut self, p: &Pairing, ip: &str) {
        let ip = ip.trim().to_string();
        let i = match self.consoles.iter().position(|c| c.nickname == p.nickname || c.ip == ip) {
            Some(i) => i,
            None => {
                self.consoles.push(Console::default());
                self.consoles.len() - 1
            }
        };
        let c = &mut self.consoles[i];
        c.nickname = p.nickname.clone();
        c.ip = ip;
        c.regist_key = B64.encode(p.regist_key);
        c.rp_key = B64.encode(p.rp_key);
        c.ps4 = !p.ps5;
        self.selected = i;
    }

    pub fn remove_console(&mut self, i: usize) {
        if i < self.consoles.len() {
            self.consoles.remove(i);
            if self.selected > i || self.selected >= self.consoles.len() {
                self.selected = self.selected.saturating_sub(1);
            }
        }
    }

    #[cfg(test)]
    pub fn destination(&self, p: Platform) -> &Destination {
        self.destinations.iter().find(|d| d.platform == p).expect("normalized config")
    }

    /// Writes to a temp file first so a crash never leaves half a config.
    pub fn save(&self) -> Result<()> {
        let path = Self::path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(&tmp, &path).context("saving settings")?;
        Ok(())
    }

    pub fn account_id(&self) -> Result<[u8; 8]> {
        decode_account_id(&self.psn_account_id)
    }

    /// The selected console's pairing.
    pub fn pairing(&self) -> Option<Pairing> {
        self.console()?.pairing()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_facebook_key_becomes_a_destination() {
        let old: Config = serde_json::from_str(r#"{"ps5_ip":"1.2.3.4","stream_key":"FB-abc"}"#).unwrap();
        let c = old.normalized();
        assert_eq!(c.destinations.len(), Platform::ALL.len());
        let fb = c.destination(Platform::Facebook);
        assert!(fb.enabled);
        assert_eq!(fb.url().unwrap(), "rtmps://live-api-s.facebook.com:443/rtmp/FB-abc");
        assert!(c.stream_key.is_empty());
        let json = serde_json::to_string(&c).unwrap();
        assert!(!json.contains("\"stream_key\""), "old field isn't written back");
    }

    #[test]
    fn old_pairing_becomes_a_console_and_pairing_again_replaces_it() {
        let rk = B64.encode(*b"1a2b3c4d\0\0\0\0\0\0\0\0");
        let mk = B64.encode([7u8; 16]);
        let json = format!(r#"{{"ps5_ip":"192.168.1.20","pairing":{{"regist_key":"{rk}","rp_key":"{mk}","nickname":"PS5-123"}}}}"#);
        let mut c = serde_json::from_str::<Config>(&json).unwrap().normalized();
        assert_eq!(c.consoles.len(), 1);
        assert!(c.pairing.is_none());
        assert_eq!(c.host(), "192.168.1.20");
        assert_eq!(c.console().unwrap().label(), "PS5-123");
        assert_eq!(c.console().unwrap().wake_credential(), Some(0x1a2b3c4d));
        let p = c.pairing().expect("pairing");
        assert!(!serde_json::to_string(&c).unwrap().contains("\"pairing\""));

        // Same PS5 paired again (new IP): replaced, not added.
        c.add_console(&p, "192.168.1.50");
        assert_eq!(c.consoles.len(), 1);
        assert_eq!(c.host(), "192.168.1.50");
        // A different PS5: added and selected.
        assert_eq!(c.console().unwrap().model(), "PS5");
        let other = Pairing { nickname: "PS4-111".into(), ps5: false, ..p.clone() };
        c.add_console(&other, "192.168.1.88");
        assert_eq!(c.consoles.len(), 2);
        assert_eq!(c.selected, 1);
        assert_eq!(c.console().unwrap().model(), "PS4");
        assert!(!c.pairing().unwrap().ps5, "a PS4 connects as a PS4");
        c.remove_console(1);
        assert_eq!((c.consoles.len(), c.selected), (1, 0));
        assert!(c.consoles[0].is("", "PS5-123", "10.0.0.1"));
    }

    #[test]
    fn destination_urls() {
        let d = |p, key: &str, server: &str| Destination { platform: p, enabled: true, key: key.into(), server: server.into() };
        assert_eq!(d(Platform::Twitch, " live_1 ", "").url().unwrap(), "rtmps://ingest.global-contribute.live-video.net/app/live_1");
        assert_eq!(d(Platform::YouTube, "abcd-efgh", "").url().unwrap(), "rtmps://a.rtmps.youtube.com/live2/abcd-efgh");
        assert_eq!(d(Platform::Kick, "sk_1", "rtmps://x.global-contribute.live-video.net/app/").url().unwrap(), "rtmps://x.global-contribute.live-video.net/app/sk_1");
        assert!(d(Platform::Kick, "sk_1", "").url().is_none(), "Kick needs its server");
        assert!(d(Platform::Twitch, "", "").url().is_none());
        assert_eq!(d(Platform::Custom, "", "rtmp://my.server/live/key").url().unwrap(), "rtmp://my.server/live/key");
        assert!(d(Platform::Custom, "k", "http://nope").url().is_none());
        assert_eq!(d(Platform::Twitch, "k", "").kbps(Quality::P1080_60), 6_000);
        assert_eq!(d(Platform::Facebook, "k", "").kbps(Quality::P1080_60), 8_000);
    }
}

pub fn decode_account_id(s: &str) -> Result<[u8; 8]> {
    let bytes = B64
        .decode(s.trim())
        .map_err(|_| anyhow!("That isn't a valid account ID"))?;
    bytes
        .try_into()
        .map_err(|_| anyhow!("An account ID is 8 bytes (12 characters of Base64)"))
}

pub fn encode_account_id(id: [u8; 8]) -> String {
    B64.encode(id)
}
