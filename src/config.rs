//! Settings saved in ConsoleCast/config.json under the OS config folder:
//! %APPDATA% on Windows, ~/Library/Application Support on macOS.

use crate::media::{Music, VideoEnd};
use crate::monitor::MonitorSettings;
use crate::transition::{Transition, TransitionKind};
use crate::chiaki::Pairing;
use anyhow::{anyhow, Context, Result};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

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
    /// Video bitrate chosen by hand, in kbps (0 = automatic, from the quality).
    pub kbps_override: u32,
}

impl Default for Destination {
    fn default() -> Self {
        Destination { platform: Platform::Custom, enabled: false, key: String::new(), server: String::new(), kbps_override: 0 }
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
        let ours = if self.kbps_override > 0 { self.kbps_override } else { q.upload_bitrate_kbps() };
        self.platform.max_kbps().map_or(ours, |m| ours.min(m))
    }

    /// The bitrates a hand-picked bitrate can be set to, in kbps.
    pub fn kbps_range(&self) -> std::ops::RangeInclusive<u32> {
        1_500..=self.platform.max_kbps().unwrap_or(20_000)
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
    /// Where the game picture comes from.
    pub source: VideoSource,
    pub camera: CameraSettings,
    pub mic: MicSettings,
    pub recording: RecordingSettings,
    pub encoding: EncodingSettings,
    /// Old overlays from before scenes; moved into a Gameplay scene on load.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub overlays: Vec<OverlayItem>,
    /// What viewers see: the game with overlays, or a cover like "Starting
    /// soon". One is on the stream at a time (`scene`).
    pub scenes: Vec<Scene>,
    /// The id of the scene on the stream.
    pub scene: u64,
    /// Pick a scene to look at and change, then switch to it (the stream
    /// keeps showing the current one until then).
    pub studio_mode: bool,
    /// How scenes change, unless the new scene has its own.
    pub transition: Transition,
    /// All overlays hidden at once (the "Overlays on stream" switch).
    pub overlays_hidden: bool,
    /// More sounds mixed in (desktop audio through Stereo Mix, Discord…).
    pub audio_sources: Vec<AudioSource>,
    /// The soundboard, and background music.
    pub sounds: Vec<Sound>,
    pub music: Music,
    /// Hearing the stream in your headphones.
    pub monitor: MonitorSettings,
    pub hotkeys: Vec<Hotkey>,
    /// Reading chat (and alerts) from Twitch.
    pub chat: ChatSettings,
    /// Control from a phone (see `remote`).
    pub remote: RemoteSettings,
    /// Saved setups to switch between (one per game, say).
    pub profiles: Vec<Profile>,
    /// The profile last used or saved; empty = none.
    pub profile: String,
    /// "Get started" shows on the Stream screen. None until the first load
    /// decides (see `normalized`); going live turns it off.
    pub guide: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RemoteSettings {
    pub on: bool,
    pub port: u16,
    pub password: String,
}

impl Default for RemoteSettings {
    fn default() -> Self {
        RemoteSettings { on: false, port: 4466, password: String::new() }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ChatSettings {
    pub on: bool,
    /// The Twitch channel whose chat is read (no login needed).
    pub twitch: String,
    pub alerts: crate::chat::AlertFilter,
}

/// A saved setup: the parts of `Config` in `PROFILE_KEYS`, plus which
/// platforms are on. Consoles, the PSN account and stream keys are shared
/// by every profile.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct Profile {
    pub name: String,
    pub settings: serde_json::Value,
}

const PROFILE_KEYS: [&str; 16] = [
    "chat", "quality", "source", "camera", "mic", "recording", "encoding", "scenes", "scene", "studio_mode", "transition", "overlays_hidden", "audio_sources", "sounds", "music", "hotkeys",
];

/// How video is encoded, for streams and recordings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EncodingSettings {
    pub speed: EncSpeed,
    /// Seconds between keyframes (most platforms want 2).
    pub keyframe_secs: u32,
    /// Codec of recordings; streams always use H.264, which every platform takes.
    pub rec_codec: Codec,
}

impl Default for EncodingSettings {
    fn default() -> Self {
        EncodingSettings { speed: EncSpeed::Balanced, keyframe_secs: 2, rec_codec: Codec::H264 }
    }
}

/// The encoder's trade-off between picture quality and work.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum EncSpeed {
    Quality,
    #[default]
    Balanced,
    Fast,
}

impl EncSpeed {
    pub const ALL: [EncSpeed; 3] = [EncSpeed::Quality, EncSpeed::Balanced, EncSpeed::Fast];
    pub fn label(self) -> &'static str {
        match self {
            EncSpeed::Quality => "Best quality",
            EncSpeed::Balanced => "Balanced",
            EncSpeed::Fast => "Fastest",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum Codec {
    #[default]
    H264,
    Hevc,
    Av1,
}

impl Codec {
    pub const ALL: [Codec; 3] = [Codec::H264, Codec::Hevc, Codec::Av1];
    pub fn label(self) -> &'static str {
        match self {
            Codec::H264 => "H.264",
            Codec::Hevc => "HEVC",
            Codec::Av1 => "AV1",
        }
    }
}

/// Recording to a file and the replay buffer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RecordingSettings {
    /// Where recordings and replays go; empty = Videos\ConsoleCast.
    pub folder: String,
    pub format: RecFormat,
    pub quality: RecQuality,
    /// How much the replay buffer keeps, in seconds.
    pub replay_secs: u32,
    /// Start the replay buffer whenever a console connects.
    pub replay_auto: bool,
    /// The game, voice and other sounds also on tracks of their own.
    pub tracks: bool,
}

impl Default for RecordingSettings {
    fn default() -> Self {
        RecordingSettings { folder: String::new(), format: RecFormat::Mp4, quality: RecQuality::High, replay_secs: 30, replay_auto: false, tracks: false }
    }
}

impl RecordingSettings {
    pub const REPLAY_LENGTHS: [u32; 4] = [15, 30, 60, 120];

    pub fn folder(&self) -> PathBuf {
        if !self.folder.trim().is_empty() {
            return PathBuf::from(self.folder.trim());
        }
        dirs::video_dir().or_else(dirs::home_dir).unwrap_or_else(|| PathBuf::from(".")).join("ConsoleCast")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum RecFormat {
    #[default]
    Mp4,
    Mkv,
}

impl RecFormat {
    pub const ALL: [RecFormat; 2] = [RecFormat::Mp4, RecFormat::Mkv];
    pub fn label(self) -> &'static str {
        match self {
            RecFormat::Mp4 => "MP4",
            RecFormat::Mkv => "MKV",
        }
    }
    pub fn ext(self) -> &'static str {
        match self {
            RecFormat::Mp4 => "mp4",
            RecFormat::Mkv => "mkv",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum RecQuality {
    #[default]
    High,
    Medium,
    Small,
}

impl RecQuality {
    pub const ALL: [RecQuality; 3] = [RecQuality::High, RecQuality::Medium, RecQuality::Small];
    pub fn label(self) -> &'static str {
        match self {
            RecQuality::High => "High",
            RecQuality::Medium => "Medium",
            RecQuality::Small => "Small",
        }
    }
    /// Video bitrate at 1080p (scaled down for 720p).
    pub fn kbps(self, q: Quality) -> u32 {
        let k = match self {
            RecQuality::High => 24_000,
            RecQuality::Medium => 14_000,
            RecQuality::Small => 8_000,
        };
        if q.size().1 < 1080 { k * 5 / 9 } else { k }
    }
    /// Roughly how much disk an hour takes, for the settings screen.
    pub fn gb_per_hour(self, q: Quality) -> f32 {
        (self.kbps(q) + 160) as f32 * 3600.0 / 8.0 / 1_000_000.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum OverlayKind {
    Image,
    #[default]
    Text,
    Clock,
    /// A web page (alert box, chat widget…), see `browser`.
    Browser,
    /// The latest Twitch chat messages (see `chat`).
    Chat,
    /// Subs, gifts, raids and bits from Twitch, one after another.
    Alert,
    /// A video file, with its sound (see `media`).
    Video,
}

/// One picture, line of text or clock over the game. Positions and sizes
/// are fractions of the picture, so they work at any stream size.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OverlayItem {
    pub id: u64,
    pub kind: OverlayKind,
    pub visible: bool,
    /// Centre of the item (0..1 of the picture's width / height).
    pub x: f32,
    pub y: f32,
    /// Height of the item: for text and clocks the letters, for images the
    /// picture (0..1 of the picture's height).
    pub size: f32,
    /// Text items: what to show.
    pub text: String,
    /// Image items: the picture (PNG, JPG, WebP…).
    pub path: String,
    pub color: [u8; 3],
    /// A dark plate behind text and clocks, so they stay readable.
    pub plate: bool,
    pub clock_24h: bool,
    pub clock_seconds: bool,
    /// Web pages: the address, and the size the page lays itself out for.
    pub url: String,
    pub page_w: u32,
    pub page_h: u32,
    /// Chat: box width (fraction of the picture), lines shown, and seconds
    /// a message stays (0 = until pushed out).
    pub chat_w: f32,
    pub chat_lines: u32,
    pub fade_secs: u32,
    /// Alert: seconds each one shows.
    pub alert_secs: u32,
    /// Video (its file is `path`): 0..2, what it does at its end, and
    /// whether it starts over when its scene shows.
    pub volume: f32,
    pub at_end: VideoEnd,
    pub restart: bool,
}

impl Default for OverlayItem {
    fn default() -> Self {
        OverlayItem {
            id: 0,
            kind: OverlayKind::Text,
            visible: true,
            x: 0.5,
            y: 0.1,
            size: 0.05,
            text: String::new(),
            path: String::new(),
            color: [0xF4, 0xF4, 0xF5],
            plate: true,
            clock_24h: false,
            clock_seconds: false,
            url: String::new(),
            page_w: 800,
            page_h: 600,
            chat_w: 0.28,
            chat_lines: 8,
            fade_secs: 0,
            alert_secs: 6,
            volume: 1.0,
            at_end: VideoEnd::Loop,
            restart: true,
        }
    }
}

impl OverlayItem {
    pub fn name(&self) -> String {
        match self.kind {
            OverlayKind::Text if self.text.trim().is_empty() => "Text".into(),
            OverlayKind::Text => self.text.trim().chars().take(28).collect(),
            OverlayKind::Clock => "Clock".into(),
            OverlayKind::Image => Path::new(&self.path).file_name().and_then(|n| n.to_str()).unwrap_or("Picture").to_string(),
            OverlayKind::Chat => "Chat".into(),
            OverlayKind::Alert => "Alerts".into(),
            OverlayKind::Video => Some(crate::media::file_name(&self.path)).filter(|n| !n.is_empty()).unwrap_or_else(|| "Video".into()),
            OverlayKind::Browser => {
                let u = self.url.trim().trim_start_matches("https://").trim_start_matches("http://").trim_start_matches("www.");
                if u.is_empty() { "Web page".into() } else { u.chars().take(28).collect() }
            }
        }
    }

    /// Web pages: the page's size, and the size it's drawn at on the
    /// 1920×1080 layer (`size` is its height there).
    pub fn page(&self) -> (u32, u32, u32, u32) {
        let (pw, ph) = (self.page_w.clamp(100, 3840), self.page_h.clamp(100, 2160));
        let oh = ((self.size.clamp(0.02, 1.0) * 1080.0).round() as u32).max(8);
        let ow = ((pw as f32 * oh as f32 / ph as f32).round() as u32).clamp(8, 3840);
        (pw, ph, ow, oh)
    }
}

/// Another sound mixed into the stream.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioSource {
    pub enabled: bool,
    /// The device as ffmpeg lists it.
    pub device: String,
    /// 0..2 (1 = as captured).
    pub volume: f32,
    pub muted: bool,
}

impl Default for AudioSource {
    fn default() -> Self {
        AudioSource { enabled: true, device: String::new(), volume: 1.0, muted: false }
    }
}

/// Where the game picture comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum SourceKind {
    /// A PS5 or PS4 through Remote Play.
    #[default]
    Console,
    /// A capture card (or any video device).
    Capture,
    /// A screen of this computer.
    Screen,
}

impl SourceKind {
    pub const ALL: [SourceKind; 3] = [SourceKind::Console, SourceKind::Capture, SourceKind::Screen];
    pub fn label(self) -> &'static str {
        match self {
            SourceKind::Console => "Console",
            SourceKind::Capture => "Capture card",
            SourceKind::Screen => "Screen",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct VideoSource {
    pub kind: SourceKind,
    /// Capture card: the video device.
    pub device: String,
    /// The sound viewers hear as the game (the capture card's audio, Stereo
    /// Mix…); empty = none.
    pub audio: String,
    /// Screen: which one (0 = the main one).
    pub screen: u32,
}

/// What hides the game in a scene.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Cover {
    /// The game shows.
    #[default]
    None,
    Color,
    Image,
}

/// One scene: what's over (or instead of) the game.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Scene {
    pub id: u64,
    pub name: String,
    /// Pictures, text and clocks; the last is drawn on top.
    pub overlays: Vec<OverlayItem>,
    pub cover: Cover,
    pub cover_color: [u8; 3],
    pub cover_image: String,
    /// The webcam shows in this scene.
    pub camera: bool,
    /// Viewers hear the game in this scene.
    pub game_audio: bool,
    /// A key combination that switches to this scene, from any app.
    pub keys: String,
    /// How this scene comes in; None = like the others.
    pub transition: Option<Transition>,
}

impl Default for Scene {
    fn default() -> Self {
        Scene {
            id: 0,
            name: "Scene".into(),
            overlays: Vec::new(),
            cover: Cover::None,
            cover_color: [0x12, 0x12, 0x18],
            cover_image: String::new(),
            camera: true,
            game_audio: true,
            keys: String::new(),
            transition: None,
        }
    }
}

impl Config {
    /// How the scene on the stream came in.
    pub fn scene_transition(&self) -> &Transition {
        self.program().transition.as_ref().unwrap_or(&self.transition)
    }

    /// Some scene puts something on the layer, or a scene change does.
    pub fn has_layer(&self) -> bool {
        self.scenes.iter().any(|s| s.has_layer() || s.transition.as_ref().unwrap_or(&self.transition).stings())
    }

    /// Some scene change moves, or a scene has a video (streams then take
    /// the layer smoothly).
    pub fn is_smooth(&self) -> bool {
        self.scenes.iter().any(|s| s.overlays.iter().any(|o| o.kind == OverlayKind::Video))
            || self.scenes.len() > 1 && self.scenes.iter().any(|s| s.transition.as_ref().unwrap_or(&self.transition).kind != TransitionKind::Cut)
    }
}

impl Scene {
    /// Has something that moves: a web page or chat (streams then take
    /// the layer more often).
    pub fn has_page(&self) -> bool {
        self.overlays.iter().any(|o| matches!(o.kind, OverlayKind::Browser | OverlayKind::Chat | OverlayKind::Alert))
    }

    /// Something to draw on the overlay layer (a cover, or overlays).
    pub fn has_layer(&self) -> bool {
        self.cover != Cover::None || !self.overlays.is_empty()
    }

    /// The scenes a fresh install (or an update) starts with; `gameplay`
    /// holds the overlays there were before scenes.
    pub fn starter(gameplay: Vec<OverlayItem>) -> Vec<Scene> {
        let title = |text: &str, y: f32, size: f32| OverlayItem { id: 1, kind: OverlayKind::Text, text: text.into(), x: 0.5, y, size, plate: false, ..Default::default() };
        let card = |id: u64, name: &str, text: &str, camera: bool| Scene {
            id,
            name: name.into(),
            overlays: vec![title(text, 0.45, 0.09)],
            cover: Cover::Color,
            camera,
            game_audio: false,
            ..Default::default()
        };
        vec![
            card(1, "Starting soon", "Starting soon", false),
            Scene { id: 2, name: "Gameplay".into(), overlays: gameplay, ..Default::default() },
            card(3, "Be right back", "Be right back", false),
            card(4, "Ending", "Thanks for watching!", true),
        ]
    }
}

/// Something a key combination does, from any app.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HotkeyAction {
    MuteMic,
    ToggleRecording,
    SaveReplay,
    ToggleReplay,
    ToggleCamera,
    ToggleOverlays,
    /// Switch to the scene with this id (keys are kept on the scene).
    Scene(u64),
    /// Play the soundboard clip with this id (keys are kept on the clip).
    Sound(u64),
    StopSounds,
    ToggleMusic,
    NextSong,
}

impl HotkeyAction {
    pub const ALL: [HotkeyAction; 9] = [
        HotkeyAction::MuteMic,
        HotkeyAction::ToggleRecording,
        HotkeyAction::SaveReplay,
        HotkeyAction::ToggleReplay,
        HotkeyAction::ToggleCamera,
        HotkeyAction::ToggleOverlays,
        HotkeyAction::ToggleMusic,
        HotkeyAction::NextSong,
        HotkeyAction::StopSounds,
    ];
    pub fn label(self) -> &'static str {
        match self {
            HotkeyAction::MuteMic => "Mute / unmute the mic",
            HotkeyAction::ToggleRecording => "Start / stop recording",
            HotkeyAction::SaveReplay => "Save a replay",
            HotkeyAction::ToggleReplay => "Start / stop the replay buffer",
            HotkeyAction::ToggleCamera => "Show / hide the camera",
            HotkeyAction::ToggleOverlays => "Show / hide overlays",
            HotkeyAction::Scene(_) => "Switch scene",
            HotkeyAction::Sound(_) => "Play a sound",
            HotkeyAction::StopSounds => "Stop all sounds",
            HotkeyAction::ToggleMusic => "Play / pause music",
            HotkeyAction::NextSong => "Next song",
        }
    }
    /// What a fresh install uses (Ctrl+Alt+M was the only hotkey before).
    pub fn default_keys(self) -> &'static str {
        match self {
            HotkeyAction::MuteMic => "Ctrl+Alt+M",
            HotkeyAction::SaveReplay => "Ctrl+Alt+S",
            _ => "",
        }
    }
}

/// A soundboard clip.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Sound {
    pub id: u64,
    pub name: String,
    pub path: String,
    pub volume: f32,
    pub keys: String,
}

impl Default for Sound {
    fn default() -> Self {
        Sound { id: 0, name: String::new(), path: String::new(), volume: 0.8, keys: String::new() }
    }
}

/// A key combination like "Ctrl+Alt+M" (empty = none).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Hotkey {
    pub action: HotkeyAction,
    pub keys: String,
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
    /// Where the camera's centre was dragged to (fractions of the picture);
    /// None: in `corner`.
    pub pos: Option<[f32; 2]>,
    /// Bigger or smaller than `size` (dragging its corner).
    pub scale: f32,
    /// Green screen and colour effects on the webcam picture.
    pub fx: CamEffects,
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
            pos: None,
            scale: 1.0,
            fx: CamEffects::default(),
            custom_frames: Vec::new(),
            custom_frame: String::new(),
        }
    }
}

/// Which colour a green screen removes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum KeyMode {
    #[default]
    Off,
    Green,
    Blue,
    /// `CamEffects::key_color`.
    Color,
}

impl KeyMode {
    pub const ALL: [KeyMode; 4] = [KeyMode::Off, KeyMode::Green, KeyMode::Blue, KeyMode::Color];
    pub fn label(self) -> &'static str {
        match self {
            KeyMode::Off => "Off",
            KeyMode::Green => "Green",
            KeyMode::Blue => "Blue",
            KeyMode::Color => "Other",
        }
    }
}

/// Effects on the webcam picture (see `camfx`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CamEffects {
    pub key: KeyMode,
    pub key_color: [u8; 3],
    /// How close to the key colour a pixel must be to go see-through.
    pub similarity: f32,
    /// How softly the edge fades.
    pub smoothness: f32,
    /// Take the key colour's cast off the edges.
    pub spill: bool,
    /// -0.5..0.5 (0 = as captured).
    pub brightness: f32,
    /// 0.5..2 (1 = as captured).
    pub contrast: f32,
    /// 0..2 (1 = as captured).
    pub saturation: f32,
    /// A .cube colour look; empty = none.
    pub lut: String,
    /// How much of the look (0..1).
    pub lut_mix: f32,
}

impl Default for CamEffects {
    fn default() -> Self {
        CamEffects {
            key: KeyMode::Off,
            key_color: [0x00, 0xB1, 0x40],
            similarity: 0.12,
            smoothness: 0.08,
            spill: true,
            brightness: 0.0,
            contrast: 1.0,
            saturation: 1.0,
            lut: String::new(),
            lut_mix: 1.0,
        }
    }
}

impl CameraSettings {
    /// The settings the frame's picture depends on (not where it goes, or
    /// the effects on the webcam picture), to know when to redraw it.
    pub fn art_key(&self) -> CameraSettings {
        CameraSettings { pos: None, scale: 1.0, fx: CamEffects::default(), ..self.clone() }
    }

    pub const SCALES: std::ops::RangeInclusive<f32> = 0.4..=3.0;

    /// Where the framed webcam goes on a 16:9 picture, as (x, y, width,
    /// height) fractions of it. `sprite` is the framed webcam's size in
    /// 1080p pixels.
    pub fn rect(&self, sprite: (u32, u32)) -> [f32; 4] {
        let k = self.scale.clamp(*Self::SCALES.start(), *Self::SCALES.end());
        let w = (sprite.0 as f32 / 1920.0 * k).min(1.0);
        let h = (sprite.1 as f32 / 1080.0 * k).min(1.0);
        let (cx, cy) = match self.pos {
            Some([x, y]) => (x, y),
            None => {
                // 1.2% of the width from the edges, the same in pixels both ways.
                let (mx, my) = (0.012, 0.012 * 16.0 / 9.0);
                let cx = if self.corner.left() { mx + w / 2.0 } else { 1.0 - mx - w / 2.0 };
                let cy = if self.corner.top() { my + h / 2.0 } else { 1.0 - my - h / 2.0 };
                (cx, cy)
            }
        };
        [(cx - w / 2.0).clamp(0.0, 1.0 - w), (cy - h / 2.0).clamp(0.0, 1.0 - h), w, h]
    }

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
    /// Voice filters, in the order they run: noise gate (silence between
    /// words), bass / treble in dB, compressor (evens out loud and quiet),
    /// limiter (never clips).
    pub gate: bool,
    pub bass_db: f32,
    pub treble_db: f32,
    pub compressor: bool,
    pub limiter: bool,
}

impl MicSettings {
    /// The ffmpeg audio filters for these settings (empty = none).
    pub fn filters(&self) -> String {
        let mut f: Vec<String> = Vec::new();
        if self.noise_suppression {
            f.push("highpass=f=80".into());
            f.push("afftdn=nf=-25".into());
        }
        if self.gate {
            f.push("agate=threshold=0.02:ratio=4:attack=5:release=250".into());
        }
        if self.bass_db.abs() >= 0.5 {
            f.push(format!("bass=g={:.0}:f=120", self.bass_db));
        }
        if self.treble_db.abs() >= 0.5 {
            f.push(format!("treble=g={:.0}:f=5000", self.treble_db));
        }
        if self.compressor {
            f.push("acompressor=threshold=0.125:ratio=3:attack=10:release=150:makeup=2".into());
        }
        if self.limiter {
            f.push("alimiter=limit=0.9:level=false".into());
        }
        f.join(",")
    }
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
            gate: false,
            bass_db: 0.0,
            treble_db: 0.0,
            compressor: false,
            limiter: false,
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
        // From before "Get started" existed: people who are set up don't need it.
        if self.guide.is_none() {
            let video = self.source.kind != SourceKind::Console || !self.consoles.is_empty();
            self.guide = Some(!(video && self.destinations.iter().any(|d| d.ready())));
        }
        if self.selected >= self.consoles.len() {
            self.selected = 0;
        }
        // One entry per hotkey action, in a fixed order; new ones get their default.
        let mut keys = Vec::new();
        for a in HotkeyAction::ALL {
            let k = self.hotkeys.iter().find(|h| h.action == a).map(|h| h.keys.clone());
            keys.push(Hotkey { action: a, keys: k.unwrap_or_else(|| a.default_keys().to_string()) });
        }
        self.hotkeys = keys;
        // Scenes: the overlays from before scenes go into Gameplay.
        if self.scenes.is_empty() {
            self.scenes = Scene::starter(std::mem::take(&mut self.overlays));
            self.scene = 2;
        } else if !self.overlays.is_empty() {
            let old = std::mem::take(&mut self.overlays);
            self.scenes[0].overlays.extend(old);
        }
        for i in 0..self.sounds.len() {
            let id = self.sounds[i].id;
            if id == 0 || self.sounds[..i].iter().any(|s| s.id == id) {
                self.sounds[i].id = self.sounds.iter().map(|s| s.id).max().unwrap_or(0) + 1;
            }
        }
        // Every scene, and every overlay in it, needs its own id (dragging,
        // the preview and hotkeys use them).
        let mut seen = std::collections::HashSet::new();
        let mut next = self.scenes.iter().map(|s| s.id).max().unwrap_or(0) + 1;
        for sc in &mut self.scenes {
            if sc.id == 0 || !seen.insert(sc.id) {
                sc.id = next;
                seen.insert(next);
                next += 1;
            }
            let mut seen = std::collections::HashSet::new();
            let mut next = sc.overlays.iter().map(|o| o.id).max().unwrap_or(0) + 1;
            for o in &mut sc.overlays {
                if o.id == 0 || !seen.insert(o.id) {
                    o.id = next;
                    seen.insert(next);
                    next += 1;
                }
            }
        }
        if !self.scenes.iter().any(|s| s.id == self.scene) {
            self.scene = self.scenes[0].id;
        }
        self
    }

    /// The scene on the stream.
    pub fn program(&self) -> &Scene {
        self.scenes.iter().find(|s| s.id == self.scene).unwrap_or(&self.scenes[0])
    }

    /// Gives `a` these keys; whatever had them before loses them (one
    /// combination, one action).
    pub fn set_hotkey(&mut self, a: HotkeyAction, keys: String) {
        for h in &mut self.hotkeys {
            if h.action == a {
                h.keys = keys.clone();
            } else if h.keys == keys {
                h.keys.clear();
            }
        }
        for sc in &mut self.scenes {
            if HotkeyAction::Scene(sc.id) == a {
                sc.keys = keys.clone();
            } else if sc.keys == keys {
                sc.keys.clear();
            }
        }
        for s in &mut self.sounds {
            if HotkeyAction::Sound(s.id) == a {
                s.keys = keys.clone();
            } else if s.keys == keys {
                s.keys.clear();
            }
        }
    }

    /// What a profile saved now would hold.
    pub fn snapshot(&self) -> serde_json::Value {
        let all = serde_json::to_value(self).unwrap_or_default();
        let mut m = serde_json::Map::new();
        for k in PROFILE_KEYS {
            if let Some(v) = all.get(k) {
                m.insert(k.into(), v.clone());
            }
        }
        let on: Vec<serde_json::Value> = self
            .destinations
            .iter()
            .map(|d| serde_json::json!({ "platform": d.platform, "enabled": d.enabled, "kbps_override": d.kbps_override }))
            .collect();
        m.insert("destinations".into(), serde_json::Value::Array(on));
        serde_json::Value::Object(m)
    }

    /// Saves the current setup as `name` (replacing one of that name).
    pub fn save_profile(&mut self, name: &str) {
        let p = Profile { name: name.to_string(), settings: self.snapshot() };
        match self.profiles.iter_mut().find(|q| q.name == name) {
            Some(q) => *q = p,
            None => self.profiles.push(p),
        }
        self.profile = name.to_string();
    }

    /// This config with profile `name`'s setup in place.
    pub fn with_profile(&self, name: &str) -> Option<Config> {
        let p = self.profiles.iter().find(|p| p.name == name)?;
        let mut all = serde_json::to_value(self).ok()?;
        for k in PROFILE_KEYS {
            if let Some(v) = p.settings.get(k) {
                all[k] = v.clone();
            }
        }
        if let (Some(saved), Some(dests)) = (p.settings.get("destinations").and_then(|d| d.as_array()), all.get_mut("destinations").and_then(|d| d.as_array_mut())) {
            for d in dests.iter_mut() {
                if let Some(s) = saved.iter().find(|s| s.get("platform") == d.get("platform")) {
                    for k in ["enabled", "kbps_override"] {
                        if let Some(v) = s.get(k) {
                            d[k] = v.clone();
                        }
                    }
                }
            }
        }
        let mut c = serde_json::from_value::<Config>(all).ok()?.normalized();
        c.profile = name.to_string();
        Some(c)
    }

    /// The current setup differs from the profile it came from.
    pub fn profile_changed(&self) -> bool {
        self.profiles.iter().find(|p| p.name == self.profile).is_some_and(|p| p.settings != self.snapshot())
    }

    /// Every hotkey: the fixed ones, then each scene's.
    pub fn all_hotkeys(&self) -> Vec<Hotkey> {
        let mut v = self.hotkeys.clone();
        v.extend(self.scenes.iter().map(|s| Hotkey { action: HotkeyAction::Scene(s.id), keys: s.keys.clone() }));
        v.extend(self.sounds.iter().map(|s| Hotkey { action: HotkeyAction::Sound(s.id), keys: s.keys.clone() }));
        v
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
    /// The keys bound to `a` ("" = none).
    pub fn hotkey(&self, a: HotkeyAction) -> &str {
        self.hotkeys.iter().find(|h| h.action == a).map_or("", |h| h.keys.as_str())
    }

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
    fn guide_is_for_new_users() {
        assert_eq!(Config::default().normalized().guide, Some(true));
        let mut c = Config { consoles: vec![Console::default()], ..Default::default() }.normalized();
        assert_eq!(c.guide, Some(true)); // nowhere to stream yet
        c.destinations[1].key = "live_key".into();
        assert_eq!(c.clone().normalized().guide, Some(true)); // halfway: it stays
        c.guide = None;
        assert_eq!(c.normalized().guide, Some(false)); // set up before it existed
    }

    #[test]
    fn old_overlays_become_the_gameplay_scene() {
        let json = r#"{"overlays":[{"id":7,"kind":"Clock"}],"hotkeys":[{"action":"MuteMic","keys":"Ctrl+Alt+M"}]}"#;
        let mut c: Config = serde_json::from_str::<Config>(json).unwrap().normalized();
        assert!(c.overlays.is_empty());
        assert_eq!(c.scenes.len(), 4);
        assert_eq!(c.program().name, "Gameplay");
        assert_eq!(c.program().overlays[0].kind, OverlayKind::Clock);
        assert!(c.scenes[0].has_layer() && !c.scenes[0].game_audio);
        // Scene hotkeys join the others, and keys move rather than repeat.
        c.set_hotkey(HotkeyAction::Scene(1), "Ctrl+Alt+M".into());
        assert_eq!(c.hotkey(HotkeyAction::MuteMic), "");
        assert!(c.all_hotkeys().contains(&Hotkey { action: HotkeyAction::Scene(1), keys: "Ctrl+Alt+M".into() }));
        // Saved and loaded again: unchanged.
        let again: Config = serde_json::from_str::<Config>(&serde_json::to_string(&c).unwrap()).unwrap().normalized();
        assert_eq!(again.scenes, c.scenes);
    }

    #[test]
    fn profiles_keep_a_setup_but_share_keys_and_consoles() {
        let mut c = Config::default().normalized();
        c.destinations[0].key = "secret".into();
        c.destinations[0].enabled = true;
        c.quality = Quality::P720_60;
        c.save_profile("Racing");
        assert!(!c.profile_changed());
        c.quality = Quality::P1080_60;
        c.destinations[0].enabled = false;
        c.destinations[0].key = "new key".into();
        c.scenes[0].name = "Lobby".into();
        assert!(c.profile_changed());
        let r = c.with_profile("Racing").unwrap();
        assert_eq!(r.quality, Quality::P720_60);
        assert!(r.destinations[0].enabled);
        assert_eq!(r.destinations[0].key, "new key", "keys aren't in profiles");
        assert_eq!(r.scenes[0].name, "Starting soon");
        assert_eq!((r.profile.as_str(), r.profiles.len()), ("Racing", 1));
        assert!(!r.profile_changed());
        assert!(c.with_profile("Nope").is_none());
    }

    #[test]
    fn camera_goes_where_it_was_dragged() {
        let sprite = (480, 270); // a quarter of the picture each way
        let mut cam = CameraSettings { corner: Corner::TopLeft, ..Default::default() };
        let [x, y, w, h] = cam.rect(sprite);
        assert!((w - 0.25).abs() < 1e-4 && (h - 0.25).abs() < 1e-4);
        assert!((x - 0.012).abs() < 1e-4 && (y - 0.012 * 16.0 / 9.0).abs() < 1e-4);
        cam.pos = Some([0.5, 0.5]);
        cam.scale = 2.0;
        let [x, y, w, h] = cam.rect(sprite);
        assert!((w - 0.5).abs() < 1e-4 && (x - 0.25).abs() < 1e-4 && (y - 0.25).abs() < 1e-4 && (h - 0.5).abs() < 1e-4);
        // Dragged past the edge: stays on the picture.
        cam.pos = Some([1.0, 0.0]);
        let [x, y, w, _] = cam.rect(sprite);
        assert!((x + w - 1.0).abs() < 1e-4 && y == 0.0);
    }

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
        let d = |p, key: &str, server: &str| Destination { platform: p, enabled: true, key: key.into(), server: server.into(), kbps_override: 0 };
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
