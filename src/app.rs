//! The window: pairing wizard, "ready to go live" screen and the live screen.
//! Visual design follows the "Modern redesign" row of the mockup canvas.

use crate::capture::{self, MicBus, Stems};
use crate::chiaki::{self, LogLevel, Pairing, Session, SessionEvent, SessionSink, VideoProfile};
use crate::config::{self, AudioSource, CamSize, Config, Corner, FrameStyle, HotkeyAction, OverlayItem, OverlayKind, Platform, Quality, RecFormat, RecQuality, RecordingSettings, ACCENTS};
use crate::hotkeys::{self, Hotkeys};
use crate::overlays::{self, Overlays};
use crate::replay;
use crate::sysstats::Cpu;
use crate::discovery::{self, Found};
use crate::h264;
use crate::psn;
use crate::signin;
use crate::streamer::{self, Encoder, Mode, Pipeline, Preview, Stats, PREVIEW_H, PREVIEW_W};
use crate::studio::Studio;
use crate::transition::Transition;
use eframe::egui::{self, Align2, Color32, CornerRadius, FontFamily, FontId, Pos2, Rect, RichText, Sense, Stroke, StrokeKind, Vec2};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// Palette (modern mockup): zinc neutrals, one lime accent, red only for "live".
const BG: Color32 = Color32::from_rgb(0x0A, 0x0A, 0x0B);
const PANEL: Color32 = Color32::from_rgb(0x14, 0x14, 0x16);
const RAISED: Color32 = Color32::from_rgb(0x1C, 0x1C, 0x1F);
const BORDER: Color32 = Color32::from_rgb(0x1F, 0x1F, 0x23);
const FIELD_BORDER: Color32 = Color32::from_rgb(0x2A, 0x2A, 0x2E);
const TEXT: Color32 = Color32::from_rgb(0xF4, 0xF4, 0xF5);
const LABEL: Color32 = Color32::from_rgb(0xD4, 0xD4, 0xD8);
const MUTED: Color32 = Color32::from_rgb(0xA1, 0xA1, 0xAA);
const DIM: Color32 = Color32::from_rgb(0x71, 0x71, 0x7A);
const ACCENT: Color32 = Color32::from_rgb(0xC5, 0xF0, 0x4A);
const LIVE_RED: Color32 = Color32::from_rgb(0xDC, 0x26, 0x26);
const RED_SOFT: Color32 = Color32::from_rgb(0xFC, 0xA5, 0xA5);
const RED_BG: Color32 = Color32::from_rgb(0x2A, 0x11, 0x13);
const RED_BORDER: Color32 = Color32::from_rgb(0x7F, 0x1D, 0x1D);
const OK_GREEN: Color32 = Color32::from_rgb(0x4A, 0xDE, 0x80);
const OK_BG: Color32 = Color32::from_rgb(0x13, 0x26, 0x1A);
const WARN: Color32 = Color32::from_rgb(0xFA, 0xCC, 0x15);
const WARN_BG: Color32 = Color32::from_rgb(0x2A, 0x24, 0x0C);

/// Smooth when the 1280×720 preview is drawn smaller than its real size.
const PREVIEW_TEXTURE: egui::TextureOptions = egui::TextureOptions {
    mipmap_mode: Some(egui::TextureFilter::Linear),
    ..egui::TextureOptions::LINEAR
};

const SIDEBAR_W: f32 = 164.0;
const ASIDE_W: f32 = 340.0;

fn heading(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("heading".into()))
}

type Task<T> = Arc<Mutex<Option<Result<T, String>>>>;

fn spawn_task<T: Send + 'static>(ctx: &egui::Context, f: impl FnOnce() -> anyhow::Result<T> + Send + 'static) -> Task<T> {
    let task: Task<T> = Arc::new(Mutex::new(None));
    let t2 = task.clone();
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let r = f().map_err(|e| format!("{e:#}"));
        *t2.lock().unwrap() = Some(r);
        ctx.request_repaint();
    });
    task
}

fn take_task<T>(task: &mut Option<Task<T>>) -> Option<Result<T, String>> {
    let done = task.as_ref()?.lock().unwrap().take();
    if done.is_some() {
        *task = None;
    }
    done
}

/// Where the game picture is coming from right now.
enum Source {
    Console(Session),
    /// Kept for its Drop, which stops the capture.
    #[allow(dead_code)]
    Capture(crate::source::CaptureSource),
}

impl Source {
    fn request_keyframe(&self) {
        // A capture makes a keyframe every second on its own.
        if let Source::Console(s) = self {
            s.request_keyframe();
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Conn {
    Idle,
    Connecting,
    Connected,
    Ended(Option<String>),
}

#[derive(Default)]
struct Incoming {
    size: Option<(u32, u32)>,
    fps: f32,
    window_start: Option<Instant>,
    window_frames: u32,
    window_lost: u32,
    /// Frames the PS5 lost on the network in the last ~1 s window.
    lost_per_sec: f32,
    /// Last time any frame was lost, for the health message.
    last_loss: Option<Instant>,
    last_frame: Option<Instant>,
}

/// What a live ffmpeg makes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OutKind {
    /// A stream to a platform (indexes `cfg.destinations`).
    Platform(usize),
    /// A recording to a file.
    Recording,
    /// The replay buffer's pieces.
    Replay,
}

/// A live ffmpeg fed with the console's video and audio.
struct Output {
    kind: OutKind,
    name: &'static str,
    pipe: Pipeline,
}

/// A recording or the replay buffer, as the UI sees it.
struct FileOut {
    /// The recording's file, or the folder of replay pieces.
    path: PathBuf,
    since: Instant,
    kbps: u32,
    /// Keeps the sounds on separate tracks.
    tracks: bool,
    stats: Arc<Mutex<Stats>>,
}

/// A wake-up in progress: the task finishes once the PS5 is ready.
struct Waking {
    console: usize,
    since: Instant,
    task: Task<()>,
    cancel: Arc<AtomicBool>,
}

/// What the Consoles screen shows for each PS5.
#[derive(Clone, PartialEq)]
enum ConsoleState {
    Checking,
    Ready(Option<String>),
    Standby,
    Offline,
    Waking(u64),
    Connecting,
    Connected,
}

/// The UI's view of one platform while live.
struct OutState {
    dest: usize,
    platform: Platform,
    kbps: u32,
    stats: Arc<Mutex<Stats>>,
    /// Automatic reconnects in a row (reset after a healthy 90 s).
    reconnects: u32,
    last_reconnect: Option<Instant>,
    /// Set when this platform stopped (by the user, or after giving up).
    ended: Option<String>,
}

/// Shared between the UI thread and libchiaki's callback threads.
struct Hub {
    ctx: egui::Context,
    log: Mutex<VecDeque<String>>,
    conn: Mutex<Conn>,
    nickname: Mutex<String>,
    incoming: Mutex<Incoming>,
    /// The preview ffmpeg (always running while connected).
    pipeline: Mutex<Option<Pipeline>>,
    /// One live ffmpeg per platform being streamed to.
    outputs: Mutex<Vec<Output>>,
    audio_fmt: Mutex<(u32, u32)>,
    /// Peak audio level since the UI last looked (f32 bits, 0..1).
    audio_peak: AtomicU32,
    keyframe_needed: AtomicBool,
    /// When a keyframe was last requested, and how many so far (shared by the
    /// video thread and the UI, at most one request a second).
    last_idr: Mutex<Option<Instant>>,
    idr_requests: AtomicU32,
    /// Latest SPS/PPS from the PS5, to prime encoders that start mid-session.
    param_sets: Mutex<Option<Vec<u8>>>,
    /// Frames received this session (for the first-frames diagnostics).
    frames_seen: AtomicU32,
    /// Frames the PS5 reported lost on the network (Wi-Fi trouble).
    frames_lost_total: AtomicU32,
    /// Times ffmpeg's input queue was full, and frames thrown away waiting for a keyframe.
    fell_behind: AtomicU32,
    discarded: AtomicU32,
    /// Which Remote Play session is current. Each session reports through a
    /// `SessionTap` holding its number; reports from an older session (e.g.
    /// its "ended" notice arriving after a reconnect) are ignored.
    session_gen: AtomicU32,
    /// Moments (at least 1 s apart) when the PS5 lost frames, last 60 s.
    bad_moments: Mutex<VecDeque<Instant>>,
    /// The PS5 draws "Remote Play connected" over its video for ~5 s after
    /// each connection. Until this time, live pipelines get the reconnect
    /// card instead of PS5 video, so viewers never see that message.
    hide_until: Mutex<Option<Instant>>,
    /// When the console last connected: the notification is looked for in
    /// the preview for a minute after that (it only comes with a connection).
    connected_at: Mutex<Option<Instant>>,
    /// The decoded preview pictures, where the notification is spotted.
    preview: Arc<Mutex<Preview>>,
    /// The "Reconnecting to the console" keyframe for this size, made once.
    slate: Mutex<Option<((u32, u32), Arc<Vec<u8>>)>>,
    /// The microphone, mixed into the game audio of every live stream.
    mic: Arc<MicBus>,
    /// Your headphones.
    phones: Arc<crate::monitor::Feed>,
    /// The picture comes from a console (whose "Remote Play connected"
    /// message is hidden from viewers), not a capture card or screen.
    from_console: AtomicBool,
    log_file: Mutex<Option<std::fs::File>>,
}

impl Hub {
    /// True (and counted, and logged) if a keyframe request may go out now.
    fn keyframe_request_due(&self) -> bool {
        let mut last = self.last_idr.lock().unwrap();
        if last.is_some_and(|t| t.elapsed() < Duration::from_secs(1)) {
            return false;
        }
        *last = Some(Instant::now());
        drop(last);
        let n = self.idr_requests.fetch_add(1, Ordering::Relaxed) + 1;
        if n <= 5 || n % 30 == 0 {
            self.push_log(format!("Asking the console for a keyframe (request {n})"));
        }
        true
    }

    fn new(ctx: egui::Context) -> Hub {
        // Fresh log file each run: consolecast.log next to config.json
        // Tests leave the app's own log file alone.
        let log_file = if cfg!(test) { None } else { Some(config::Config::path()) };
        let log_file = log_file
            .as_deref()
            .and_then(std::path::Path::parent)
            .and_then(|dir| std::fs::create_dir_all(dir).ok().map(|_| dir.join("consolecast.log")))
            .and_then(|p| std::fs::File::create(p).ok());
        Hub {
            ctx,
            log: Mutex::new(VecDeque::new()),
            conn: Mutex::new(Conn::Idle),
            nickname: Mutex::new(String::new()),
            incoming: Mutex::new(Incoming::default()),
            pipeline: Mutex::new(None),
            outputs: Mutex::new(Vec::new()),
            audio_fmt: Mutex::new((2, 48_000)),
            audio_peak: AtomicU32::new(0),
            keyframe_needed: AtomicBool::new(false),
            last_idr: Mutex::new(None),
            idr_requests: AtomicU32::new(0),
            param_sets: Mutex::new(None),
            frames_seen: AtomicU32::new(0),
            frames_lost_total: AtomicU32::new(0),
            fell_behind: AtomicU32::new(0),
            discarded: AtomicU32::new(0),
            session_gen: AtomicU32::new(0),
            bad_moments: Mutex::new(VecDeque::new()),
            hide_until: Mutex::new(None),
            connected_at: Mutex::new(None),
            preview: Arc::new(Mutex::new(Preview::default())),
            slate: Mutex::new(None),
            mic: Arc::new(MicBus::default()),
            phones: Default::default(),
            from_console: AtomicBool::new(true),
            log_file: Mutex::new(log_file),
        }
    }

    /// The console's notification was in the preview just now (allowing for
    /// the preview's decoding delay and the notification fading out).
    fn toast_showing(&self, now: Instant) -> bool {
        let recent = self.connected_at.lock().unwrap().is_some_and(|t| now.duration_since(t) < PS5_MESSAGE_WATCH);
        recent && self.preview.lock().unwrap().toast_seen.is_some_and(|t| now.duration_since(t) < PS5_MESSAGE_LINGER)
    }

    fn push_log(&self, line: String) {
        let line = hide_stream_key(&line);
        eprintln!("{line}");
        if let Some(f) = self.log_file.lock().unwrap().as_mut() {
            use std::io::Write;
            let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
            let _ = writeln!(f, "{:02}:{:02}:{:02} {line}", secs / 3600 % 24, secs / 60 % 60, secs % 60);
        }
        let mut l = self.log.lock().unwrap();
        l.push_back(line);
        while l.len() > 400 {
            l.pop_front();
        }
    }

    fn take_audio_peak(&self) -> f32 {
        f32::from_bits(self.audio_peak.swap(0, Ordering::Relaxed))
    }

    /// Hands one PS5 frame to one ffmpeg, noting when it falls behind.
    fn feed(&self, p: &Pipeline, name: &str, annexb: &[u8], n: u32, ps: Option<&[u8]>) {
        let waiting = p.waiting_for_keyframe();
        if !p.send_video(annexb, ps) {
            self.keyframe_needed.store(true, Ordering::Relaxed);
            let k = self.fell_behind.fetch_add(1, Ordering::Relaxed) + 1;
            if k <= 5 || k % 20 == 0 {
                self.push_log(format!("[{name}] ffmpeg fell behind (queue full, {k} times so far): skipping to the next keyframe"));
            }
        } else if waiting && p.waiting_for_keyframe() {
            self.discarded.fetch_add(1, Ordering::Relaxed);
        } else if waiting && !p.waiting_for_keyframe() {
            self.push_log(format!("[{name}] Keyframe found at frame {n} ({}), video flowing to ffmpeg", h264::describe(annexb)));
        }
    }

    /// Any ffmpeg (preview or live) still waiting for its first keyframe.
    fn any_waiting(&self) -> bool {
        self.pipeline.lock().unwrap().as_ref().is_some_and(|p| p.waiting_for_keyframe())
            || self.outputs.lock().unwrap().iter().any(|o| o.pipe.waiting_for_keyframe())
    }
}

/// A session's view of the hub: passes reports on only while that session
/// is still the current one.
struct SessionTap {
    hub: Arc<Hub>,
    id: u32,
}

impl SessionTap {
    fn current(&self) -> bool {
        self.hub.session_gen.load(Ordering::Relaxed) == self.id
    }
}

impl SessionSink for SessionTap {
    fn log(&self, level: LogLevel, msg: &str) {
        self.hub.log(level, msg); // old sessions' shutdown lines are still useful
    }
    fn video(&self, annexb: &[u8], frames_lost: i32) -> bool {
        self.current() && self.hub.video(annexb, frames_lost)
    }
    fn audio_format(&self, channels: u32, rate: u32) {
        if self.current() {
            self.hub.audio_format(channels, rate);
        }
    }
    fn audio(&self, pcm: &[i16]) {
        if self.current() {
            self.hub.audio(pcm);
        }
    }
    fn event(&self, event: SessionEvent) {
        if self.current() {
            self.hub.event(event);
        }
    }
}

impl SessionSink for Hub {
    fn log(&self, level: LogLevel, msg: &str) {
        let tag = match level {
            LogLevel::Error => "E",
            LogLevel::Warning => "W",
            LogLevel::Info => "I",
        };
        self.push_log(format!("[{tag}] {msg}"));
    }

    fn video(&self, annexb: &[u8], frames_lost: i32) -> bool {
        let now = Instant::now();
        let n = self.frames_seen.fetch_add(1, Ordering::Relaxed);
        if frames_lost > 0 {
            self.frames_lost_total.fetch_add(frames_lost as u32, Ordering::Relaxed);
        }
        if n < 5 || (frames_lost > 0 && n < 600) {
            self.push_log(format!("Video frame {n}: {} bytes, {} (lost {frames_lost})", annexb.len(), h264::describe(annexb)));
        }
        if let Some(ps) = h264::param_sets(annexb) {
            *self.param_sets.lock().unwrap() = Some(ps);
        }
        {
            let mut inc = self.incoming.lock().unwrap();
            if let Some(size) = h264::sps_resolution(annexb) {
                inc.size = Some(size);
            }
            inc.last_frame = Some(now);
            inc.window_frames += 1;
            if frames_lost > 0 {
                inc.window_lost += frames_lost as u32;
                inc.last_loss = Some(now);
                let mut b = self.bad_moments.lock().unwrap();
                if b.back().is_none_or(|t| now.duration_since(*t) > Duration::from_secs(1)) {
                    b.push_back(now);
                }
                while b.front().is_some_and(|t| now.duration_since(*t) > Duration::from_secs(60)) {
                    b.pop_front();
                }
            }
            let start = *inc.window_start.get_or_insert(now);
            let el = now.duration_since(start).as_secs_f32();
            if el >= 1.0 {
                inc.fps = inc.window_frames as f32 / el;
                inc.lost_per_sec = inc.window_lost as f32 / el;
                inc.window_frames = 0;
                inc.window_lost = 0;
                inc.window_start = Some(now);
            }
        }
        let ps = self.param_sets.lock().unwrap().clone();
        if let Some(p) = self.pipeline.lock().unwrap().as_ref() {
            self.feed(p, "Preview", annexb, n, ps.as_deref());
        }
        // "Remote Play connected" is on screen: viewers get the card instead.
        let hiding = self.hide_until.lock().unwrap().is_some_and(|t| now < t) || self.toast_showing(now);
        if !hiding {
            for o in self.outputs.lock().unwrap().iter() {
                self.feed(&o.pipe, o.name, annexb, n, ps.as_deref());
            }
        }
        // Ask from this thread, not the UI's: macOS doesn't draw hidden
        // windows, so the UI loop can stall for many seconds while the window
        // is behind Live Producer - Facebook then got no video and ended the
        // stream.
        self.any_waiting() && self.keyframe_request_due()
    }
    fn audio_format(&self, channels: u32, rate: u32) {
        *self.audio_fmt.lock().unwrap() = (channels, rate);
    }

    fn audio(&self, pcm: &[i16]) {
        let peak = pcm.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0) as f32 / 32768.0;
        let prev = f32::from_bits(self.audio_peak.load(Ordering::Relaxed));
        if peak > prev {
            self.audio_peak.store(peak.to_bits(), Ordering::Relaxed);
        }
        let outputs = self.outputs.lock().unwrap();
        let phones = self.phones.on();
        if outputs.is_empty() && !phones {
            return;
        }
        let fmt = *self.audio_fmt.lock().unwrap();
        let mut stems = (phones || outputs.iter().any(|o| o.pipe.keeps_tracks())).then(Stems::default);
        let mixed = self.mic.mix(pcm, fmt, stems.as_mut());
        let pcm = mixed.as_deref().unwrap_or(pcm);
        if let Some(st) = stems.as_ref().filter(|_| fmt == (2, 48_000)) {
            self.phones.push(pcm, st);
        }
        for o in outputs.iter() {
            o.pipe.send_audio(pcm, stems.as_ref());
        }
    }

    fn event(&self, event: SessionEvent) {
        match event {
            SessionEvent::Connected => {
                let console = self.from_console.load(Ordering::Relaxed);
                *self.hide_until.lock().unwrap() = console.then(|| Instant::now() + PS5_MESSAGE_HIDE);
                *self.connected_at.lock().unwrap() = console.then(Instant::now);
                self.preview.lock().unwrap().toast_seen = None;
                *self.conn.lock().unwrap() = Conn::Connected;
                self.push_log(if console { "Connected to the console" } else { "Capturing" }.into());
            }
            SessionEvent::Nickname(n) => *self.nickname.lock().unwrap() = n,
            SessionEvent::LoginPinRequested => {
                self.push_log("The console asked for its login PIN; turn that off on the console.".into());
                *self.conn.lock().unwrap() =
                    Conn::Ended(Some("Your console asks for a login passcode. Turn it off in its user settings and try again.".into()));
            }
            SessionEvent::Quit { error, reason } => {
                self.push_log(format!("Session ended: {reason}"));
                *self.conn.lock().unwrap() = Conn::Ended(error.then_some(reason));
            }
        }
        self.ctx.request_repaint();
    }
}

#[derive(PartialEq, Clone, Copy)]
enum Screen {
    Pairing,
    Main,
    Studio,
    Overlays,
    Chat,
    Sounds,
    Destinations,
    Consoles,
    Settings,
}

/// The way to a live stream, in order. The big button on the Stream screen
/// and "Get started" both show the one that's next.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Step {
    /// Link a console, or choose the capture card.
    SetUp,
    /// Connect the console, or start the capture.
    Start,
    /// Add a platform or switch one on.
    Platform,
    GoLive,
}

fn step_after(set_up: bool, connected: bool, platform: bool) -> Step {
    match (connected, platform) {
        (false, _) if !set_up => Step::SetUp,
        (false, _) => Step::Start,
        (true, false) => Step::Platform,
        (true, true) => Step::GoLive,
    }
}

/// How a "Get started" step looks.
#[derive(Clone, Copy, PartialEq)]
enum RowState {
    Done,
    Next,
    Later,
}

#[derive(Clone, Copy, PartialEq)]
enum Check {
    Ok,
    Wait,
    Warn,
}

pub struct ConsoleCastApp {
    cfg: Config,
    hub: Arc<Hub>,
    screen: Screen,
    session: Option<Source>,
    live: bool,
    /// When Go live was pressed; survives automatic reconnects.
    live_since: Option<Instant>,
    /// The platforms being streamed to while live.
    outs: Vec<OutState>,
    /// While live: when the PS5 video was lost, and when to try Remote Play again.
    ps5_lost_since: Option<Instant>,
    ps5_retry_at: Option<Instant>,
    /// Automatic quality: index into `Quality::ps5_levels` (0 = as chosen).
    ps5_level: usize,
    level_changed: Instant,
    /// Doubles the clean time needed before trying a higher level again,
    /// each time a step up had to be undone quickly.
    upgrade_backoff: u32,
    stepped_up_last: bool,
    stop_requested: bool,
    preview: Arc<Mutex<Preview>>,
    preview_seq: u64,
    /// Spare frame buffer swapped with the preview's, so frames are reused.
    preview_buf: Vec<u8>,
    texture: Option<egui::TextureHandle>,
    /// Webcam, mic and frames.
    studio: Studio,
    cam_texture: Option<egui::TextureHandle>,
    /// The last output started takes the overlays smoothly.
    smooth_out: bool,
    cam_seq: u64,
    mic_meter: VecDeque<f32>,
    /// The streams now running were started with the camera on.
    live_cam: bool,
    /// The streams now running carry the overlay layer.
    live_gfx: bool,
    recording: Option<FileOut>,
    replay: Option<FileOut>,
    replay_task: Option<Task<PathBuf>>,
    /// The replay buffer was started on its own for this connection.
    replay_auto_tried: bool,
    /// A short good-news line (e.g. "Replay saved"), shown for a few seconds.
    notice: Option<(String, Instant)>,
    /// Pictures, text and clocks over the game.
    overlays: Overlays,
    /// Web pages of every scene, kept running.
    pages: crate::browser::Pool,
    /// Video files in scenes, and every sound file playing.
    videos: crate::media::Videos,
    files: Arc<crate::media::Bank>,
    board: crate::media::Board,
    monitor: crate::monitor::Monitor,
    monitor_looked: bool,
    /// The scene viewers see (a stinger changes it part way through).
    air_scene: u64,
    jukebox: crate::media::Jukebox,
    /// Chat messages and alerts, from `chat`.
    chat_feed: Arc<crate::chat::Feed>,
    chat: Option<crate::chat::TwitchChat>,
    chat_typed: Option<(Option<String>, Instant)>,
    /// The phone remote, while switched on; or why it couldn't start.
    remote: Option<crate::remote::Remote>,
    remote_error: Option<(u16, String, String)>,
    remote_sent: Option<serde_json::Value>,
    overlay_texture: Option<egui::TextureHandle>,
    overlay_seq: u64,
    /// The scene looked at and changed on the Scenes screen. In studio
    /// mode it can differ from the one on the stream (`cfg.scene`).
    scene_edit: u64,
    /// Draws `scene_edit` while it isn't the one on the stream.
    editor: Option<Overlays>,
    editor_texture: Option<egui::TextureHandle>,
    editor_seq: u64,
    /// A scene's name being changed.
    scene_rename: Option<u64>,
    /// The name for a new profile.
    profile_name: String,
    /// The overlay picked on the Overlays screen.
    overlay_sel: Option<u64>,
    /// The overlay being dragged on the preview.
    overlay_drag: Option<u64>,
    /// The webcam being dragged (true: resized by its corner).
    cam_drag: Option<bool>,
    hotkeys: Hotkeys,
    /// Waiting for a key combination for this action (Settings screen).
    capturing: Option<HotkeyAction>,
    show_stats: bool,
    cpu: Cpu,
    /// Level of each other sound (0..1), for its meter.
    aux_levels: Vec<f32>,
    /// Camera / mic settings changed; saved once the mouse is let go.
    settings_dirty: bool,
    logo: Option<egui::TextureHandle>,
    ffmpeg: Option<PathBuf>,
    encoder: Option<Task<Encoder>>,
    encoder_ready: Option<Result<Encoder, String>>,
    codec_task: Option<Task<Vec<config::Codec>>>,
    /// Codecs this computer's encoder can make (for recordings).
    codecs: Vec<config::Codec>,
    /// Can each switched-on destination's server be reached (by index)?
    net_check: Option<Task<Vec<(usize, bool)>>>,
    net_ok: Option<Vec<(usize, bool)>>,
    /// The pairing screen is set up for a PS4 instead of a PS5.
    pair_ps4: bool,
    /// PS5s that answered the last network scan.
    found: Vec<Found>,
    scan_task: Option<Task<Vec<Found>>>,
    last_scan: Option<Instant>,
    scanned_once: bool,
    /// Waking a PS5 from rest mode before connecting.
    waking: Option<Waking>,
    /// Console being renamed (index, new name) / asked to confirm removal.
    renaming: Option<(usize, String)>,
    confirm_remove: Option<usize>,
    /// Destination being edited on the Destinations screen.
    dest_sel: usize,
    /// "Test connection" result on the Platforms screen.
    dest_test: Option<Task<()>>,
    dest_test_result: Option<(usize, Result<(), String>)>,
    show_key: bool,
    show_log: bool,
    error: Option<String>,
    meter: VecDeque<f32>,
    last_meter: Instant,
    // pairing wizard
    redo_sign_in: bool,
    redirect_input: String,
    /// Sony's page, open in its own window.
    sign_in: Option<signin::SignIn>,
    /// Signing in with the user's browser instead of our window.
    sign_in_browser: bool,
    /// Why the last try ended without a sign-in.
    sign_in_note: Option<String>,
    account_input: String,
    account_task: Option<Task<[u8; 8]>>,
    pin: String,
    pair_task: Option<Task<Pairing>>,
    pair_msg: Option<Result<String, String>>,
}

impl ConsoleCastApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        install_fonts(&cc.egui_ctx);
        style(&cc.egui_ctx);
        let cfg = Config::load();
        let ctx = cc.egui_ctx.clone();
        let hub = Arc::new(Hub::new(ctx.clone()));
        let studio = Studio::new(ctx.clone(), hub.mic.clone());
        let pages = crate::browser::Pool::default();
        let videos = crate::media::Videos::default();
        let monitor = crate::monitor::Monitor::new(hub.phones.clone());
        let files = crate::media::Bank::new(hub.phones.clone());
        let _ = hub.mic.files.set(files.clone());
        let chat_feed = Arc::new(crate::chat::Feed::default());
        let overlays = Overlays::start(ctx.clone(), pages.frames(), videos.frames(), chat_feed.clone());
        let hotkeys = Hotkeys::start(ctx.clone(), hub.mic.clone());
        let preview = hub.preview.clone();
        let ffmpeg = streamer::find_ffmpeg(&cfg.ffmpeg_path);
        let encoder = ffmpeg.clone().map(|f| spawn_task(&ctx, move || Ok(streamer::detect_encoder(&f))));
        let net_check = Some(check_servers(&ctx, &cfg));
        // Always the same first screen: its button and "Get started" lead on.
        let screen = Screen::Main;
        let account_input = cfg.psn_account_id.clone();
        ConsoleCastApp {
            cfg,
            hub,
            screen,
            session: None,
            live: false,
            live_since: None,
            outs: Vec::new(),
            ps5_lost_since: None,
            ps5_retry_at: None,
            ps5_level: 0,
            level_changed: Instant::now(),
            upgrade_backoff: 0,
            stepped_up_last: false,
            stop_requested: false,
            preview,
            preview_seq: 0,
            preview_buf: Vec::new(),
            texture: None,
            studio,
            cam_texture: None,
            smooth_out: false,
            cam_seq: 0,
            mic_meter: VecDeque::from(vec![0.0; 24]),
            live_cam: false,
            live_gfx: false,
            recording: None,
            replay: None,
            replay_task: None,
            replay_auto_tried: false,
            notice: None,
            overlays,
            pages,
            videos,
            files,
            board: Default::default(),
            monitor,
            monitor_looked: false,
            air_scene: 0,
            jukebox: Default::default(),
            chat_feed,
            chat: None,
            chat_typed: None,
            remote: None,
            remote_error: None,
            remote_sent: None,
            overlay_texture: None,
            overlay_seq: 0,
            scene_edit: 0,
            editor: None,
            editor_texture: None,
            editor_seq: 0,
            scene_rename: None,
            profile_name: String::new(),
            overlay_sel: None,
            overlay_drag: None,
            cam_drag: None,
            hotkeys,
            capturing: None,
            show_stats: false,
            cpu: Cpu::default(),
            aux_levels: Vec::new(),
            settings_dirty: false,
            logo: None,
            ffmpeg,
            encoder,
            encoder_ready: None,
            codec_task: None,
            codecs: vec![config::Codec::H264],
            net_check,
            net_ok: None,
            pair_ps4: false,
            found: Vec::new(),
            scan_task: None,
            last_scan: None,
            scanned_once: false,
            waking: None,
            renaming: None,
            confirm_remove: None,
            dest_sel: 0,
            dest_test: None,
            dest_test_result: None,
            show_key: false,
            show_log: false,
            error: None,
            meter: VecDeque::from(vec![0.0; 8]),
            last_meter: Instant::now(),
            redo_sign_in: false,
            redirect_input: String::new(),
            sign_in: None,
            sign_in_browser: false,
            sign_in_note: None,
            account_input,
            account_task: None,
            pin: String::new(),
            pair_task: None,
            pair_msg: None,
        }
    }

    fn save(&mut self) {
        if let Err(e) = self.cfg.save() {
            self.error = Some(format!("Couldn't save settings: {e:#}"));
        }
    }

    fn log_fn(&self) -> streamer::LogFn {
        let hub = self.hub.clone();
        Arc::new(move |l| hub.push_log(l))
    }

    fn conn(&self) -> Conn {
        self.hub.conn.lock().unwrap().clone()
    }

    // ---------------------------------------------------------------- actions

    fn connect(&mut self) {
        self.error = None;
        let console = self.cfg.source.kind == config::SourceKind::Console;
        if console && (self.cfg.pairing().is_none() || self.cfg.account_id().is_err()) {
            self.screen = Screen::Pairing;
            return;
        }
        let Some(ffmpeg) = self.ffmpeg.clone() else {
            self.error = Some(streamer::FFMPEG_MISSING.into());
            return;
        };
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        if let (true, Some(c)) = (console, self.cfg.consoles.get_mut(self.cfg.selected)) {
            c.last_used = now;
        }
        self.save();
        self.ps5_level = 0;
        self.upgrade_backoff = 0;
        self.level_changed = Instant::now();
        self.hub.bad_moments.lock().unwrap().clear();
        // Preview pipeline first, so the first keyframe isn't missed.
        let stats = Arc::new(Mutex::new(Stats::default()));
        match Pipeline::start(&ffmpeg, &Mode::Preview, self.cfg.quality, Encoder::X264, (2, 48_000), self.preview.clone(), stats, self.log_fn()) {
            Ok(p) => *self.hub.pipeline.lock().unwrap() = Some(p),
            Err(e) => self.hub.push_log(format!("preview: {e:#}")),
        }
        if !self.start_session() {
            self.replace_pipeline(None);
        }
    }

    /// Opens a Remote Play session to the saved PS5 (also used to reconnect
    /// while live). On failure `hub.conn` is `Ended` with the reason.
    fn start_session(&mut self) -> bool {
        if self.cfg.source.kind != config::SourceKind::Console {
            return self.start_capture();
        }
        self.hub.from_console.store(true, Ordering::Relaxed);
        let (Some(pairing), Ok(account)) = (self.cfg.pairing(), self.cfg.account_id()) else {
            return false;
        };
        // last_frame = now gives a new session a few seconds to send video.
        *self.hub.incoming.lock().unwrap() = Incoming { last_frame: Some(Instant::now()), ..Default::default() };
        *self.hub.param_sets.lock().unwrap() = None;
        self.hub.frames_seen.store(0, Ordering::Relaxed);
        *self.hub.conn.lock().unwrap() = Conn::Connecting;
        let levels = self.cfg.quality.ps5_levels();
        let (width, height, fps, bitrate_kbps) = levels[self.ps5_level.min(levels.len() - 1)];
        let profile = VideoProfile { width, height, fps, bitrate_kbps };
        let host = self.cfg.host();
        self.hub.push_log(format!("Connecting to {host} at {}…", level_label(levels[self.ps5_level.min(levels.len() - 1)])));
        let id = self.hub.session_gen.fetch_add(1, Ordering::Relaxed) + 1;
        let tap = Arc::new(SessionTap { hub: self.hub.clone(), id });
        match Session::start(&host, &pairing, account, &profile, tap) {
            Ok(s) => {
                self.session = Some(Source::Console(s));
                true
            }
            Err(e) => {
                *self.hub.conn.lock().unwrap() = Conn::Ended(Some(format!("{e:#}")));
                false
            }
        }
    }

    /// Starts capturing from a capture card or screen instead of a console.
    fn start_capture(&mut self) -> bool {
        let Some(ffmpeg) = self.ffmpeg.clone() else { return false };
        self.hub.from_console.store(false, Ordering::Relaxed);
        *self.hub.incoming.lock().unwrap() = Incoming { last_frame: Some(Instant::now()), ..Default::default() };
        *self.hub.param_sets.lock().unwrap() = None;
        self.hub.frames_seen.store(0, Ordering::Relaxed);
        *self.hub.conn.lock().unwrap() = Conn::Connecting;
        let id = self.hub.session_gen.fetch_add(1, Ordering::Relaxed) + 1;
        let tap = Arc::new(SessionTap { hub: self.hub.clone(), id });
        let src = self.cfg.source.clone();
        match crate::source::CaptureSource::start(&ffmpeg, &src, self.cfg.quality.size(), self.cfg.quality.fps(), tap) {
            Ok(c) => {
                self.session = Some(Source::Capture(c));
                true
            }
            Err(e) => {
                *self.hub.conn.lock().unwrap() = Conn::Ended(Some(format!("{e:#}")));
                false
            }
        }
    }

    fn disconnect(&mut self) {
        self.live = false;
        self.stop_outputs();
        if self.recording.is_some() {
            self.stop_recording();
        }
        self.stop_file_output(OutKind::Replay);
        self.replay_auto_tried = false;
        self.replace_pipeline(None);
        self.hub.session_gen.fetch_add(1, Ordering::Relaxed); // ignore the old session from now on
        if let Some(s) = self.session.take() {
            std::thread::spawn(move || drop(s)); // stopping joins threads; keep the UI responsive
        }
        *self.hub.conn.lock().unwrap() = Conn::Idle;
        self.texture = None;
    }

    /// Swaps the preview ffmpeg; the old one is shut down off the UI thread.
    fn replace_pipeline(&self, new: Option<Pipeline>) {
        let old = std::mem::replace(&mut *self.hub.pipeline.lock().unwrap(), new);
        if let Some(old) = old {
            std::thread::spawn(move || drop(old));
        }
        if let Some(s) = &self.session {
            s.request_keyframe();
        }
    }

    /// Stops the stream to every platform (off the UI thread: each waits
    /// for ffmpeg). Recordings and the replay buffer carry on.
    fn stop_outputs(&mut self) {
        self.take_outputs(|k| matches!(k, OutKind::Platform(_)));
        self.outs.clear();
    }

    /// Takes the outputs `which` picks off the hub and stops them.
    fn take_outputs(&self, which: impl Fn(OutKind) -> bool) {
        let old: Vec<Output> = {
            let mut outs = self.hub.outputs.lock().unwrap();
            let (old, keep) = std::mem::take(&mut *outs).into_iter().partition(|o| which(o.kind));
            *outs = keep;
            old
        };
        for o in old {
            std::thread::spawn(move || drop(o.pipe));
        }
    }

    /// The overlay layer for a stream or recording started now (none while
    /// there are no overlays, so they cost nothing).
    fn gfx_layer(&self) -> Option<streamer::Layer> {
        // As often as the liveliest thing in any scene needs.
        let fps = if self.cfg.is_smooth() {
            crate::overlays::SMOOTH_FPS
        } else if self.cfg.scenes.iter().any(|s| s.has_page()) {
            crate::browser::PAGE_FPS
        } else {
            crate::overlays::LAYER_FPS
        };
        self.cfg.has_layer().then(|| self.overlays.layer(fps))
    }

    /// The scene being changed on the Scenes screen.
    fn edit_index(&self) -> usize {
        self.cfg.scenes.iter().position(|s| s.id == self.scene_edit).unwrap_or_else(|| self.cfg.scenes.iter().position(|s| s.id == self.cfg.scene).unwrap_or(0))
    }

    /// The scene changed on the Scenes screen isn't the one on the stream.
    fn editing_other(&self) -> bool {
        self.cfg.scenes[self.edit_index()].id != self.cfg.scene
    }

    /// Puts a scene on the stream.
    fn switch_scene(&mut self, id: u64) {
        if self.cfg.scene == id || !self.cfg.scenes.iter().any(|s| s.id == id) {
            return;
        }
        self.cfg.scene = id;
        if !self.cfg.studio_mode {
            self.scene_edit = id;
        }
        let name = self.cfg.program().name.clone();
        self.hub.push_log(format!("Scene: {name}"));
        self.settings_dirty = true;
    }

    /// Encoding for a stream (H.264, which every platform takes).
    fn video_opts(&self) -> streamer::VideoOpts {
        let e = self.cfg.encoding;
        streamer::VideoOpts { codec: config::Codec::H264, speed: e.speed, gop_secs: e.keyframe_secs, tracks: false }
    }

    /// Recordings are made from the console's picture, through the encoder.
    fn can_record(&self) -> bool {
        self.conn() == Conn::Connected && matches!(self.encoder_ready, Some(Ok(_))) && self.ffmpeg.is_some()
    }

    fn say(&mut self, text: String) {
        self.hub.push_log(text.clone());
        self.notice = Some((text, Instant::now()));
    }

    /// Starts writing a recording, or the replay buffer.
    fn start_file_output(&mut self, kind: OutKind) -> Result<(), String> {
        let (Some(ffmpeg), Some(Ok(encoder))) = (self.ffmpeg.clone(), self.encoder_ready.clone()) else {
            return Err("the video encoder isn't ready yet".into());
        };
        let rec = self.cfg.recording.clone();
        let kbps = rec.quality.kbps(self.cfg.quality);
        let (path, url, container, name) = match kind {
            OutKind::Replay => {
                let dir = replay::buffer_dir().map_err(|e| format!("{e:#}"))?;
                let segs = streamer::Container::Segments { secs: replay::PIECE_SECS, keep: replay::pieces(rec.replay_secs) };
                (dir.clone(), replay::pattern(&dir), segs, "Replay")
            }
            _ => {
                let dir = rec.folder();
                std::fs::create_dir_all(&dir).map_err(|e| format!("couldn't make the folder {}: {e}", dir.display()))?;
                let file = replay::new_file(&dir, "ConsoleCast", rec.format.ext());
                let container = match rec.format {
                    RecFormat::Mp4 => streamer::Container::Mp4,
                    RecFormat::Mkv => streamer::Container::Mkv,
                };
                (file.clone(), file.to_string_lossy().into_owned(), container, "Recording")
            }
        };
        let audio = *self.hub.audio_fmt.lock().unwrap();
        let stats = Arc::new(Mutex::new(Stats::default()));
        let log: streamer::LogFn = {
            let hub = self.hub.clone();
            Arc::new(move |l| hub.push_log(format!("[{name}] {l}")))
        };
        let cam = self.studio.overlay(&self.cfg.camera);
        let mut opts = self.video_opts();
        if kind == OutKind::Replay {
            // Pieces start on keyframes, every 2 s, in a codec MPEG-TS always takes.
            (opts.codec, opts.gop_secs) = (config::Codec::H264, replay::PIECE_SECS);
        } else {
            opts.codec = self.cfg.encoding.rec_codec;
        }
        opts.tracks = rec.tracks;
        self.smooth_out = self.cfg.is_smooth();
        let mode = Mode::Live { url, kbps, cam, gfx: self.gfx_layer(), container, opts };
        let pipe = Pipeline::start(&ffmpeg, &mode, self.cfg.quality, encoder, audio, self.preview.clone(), stats.clone(), log)
            .map_err(|e| format!("{e:#}"))?;
        if let Some(card) = self.slate_now(&ffmpeg) {
            pipe.set_slate(card);
        }
        let f = FileOut { path, since: Instant::now(), kbps, tracks: pipe.keeps_tracks(), stats };
        self.hub.outputs.lock().unwrap().push(Output { kind, name, pipe });
        if kind == OutKind::Replay {
            self.replay = Some(f);
        } else {
            self.recording = Some(f);
        }
        if let Some(s) = &self.session {
            s.request_keyframe();
        }
        Ok(())
    }

    /// Stops a recording or the replay buffer (no-op if it isn't running).
    fn stop_file_output(&mut self, kind: OutKind) {
        self.take_outputs(|k| k == kind);
        let f = if kind == OutKind::Replay { self.replay.take() } else { self.recording.take() };
        if let (OutKind::Replay, Some(f)) = (kind, f) {
            replay::remove_later(f.path);
        }
    }

    fn stop_recording(&mut self) {
        let Some(path) = self.recording.as_ref().map(|f| f.path.clone()) else { return };
        self.stop_file_output(OutKind::Recording);
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
        self.say(format!("Recording saved: {name}"));
    }

    fn toggle_recording(&mut self) {
        if self.recording.is_some() {
            self.stop_recording();
        } else if !self.can_record() {
            self.error = Some("Connect your console first: recordings are made from its picture.".into());
        } else {
            match self.start_file_output(OutKind::Recording) {
                Ok(()) => {
                    let p = self.recording.as_ref().map(|f| f.path.display().to_string()).unwrap_or_default();
                    self.hub.push_log(format!("Recording to {p}"));
                }
                Err(e) => self.error = Some(format!("Couldn't start recording: {e}")),
            }
        }
    }

    fn toggle_replay(&mut self) {
        if self.replay.is_some() {
            self.stop_file_output(OutKind::Replay);
            self.say("Replay buffer off".into());
        } else if !self.can_record() {
            self.error = Some("Connect your console first: the replay buffer keeps the last moments of its picture.".into());
        } else {
            match self.start_file_output(OutKind::Replay) {
                Ok(()) => self.hub.push_log(format!("Replay buffer on: keeping the last {} s", self.cfg.recording.replay_secs)),
                Err(e) => self.error = Some(format!("Couldn't start the replay buffer: {e}")),
            }
        }
    }

    /// Saves the last moments from the replay buffer to a file.
    fn save_replay(&mut self) {
        let (Some(f), Some(ffmpeg)) = (&self.replay, self.ffmpeg.clone()) else {
            self.error = Some("Turn on the replay buffer first: it keeps the last moments so you can save them.".into());
            return;
        };
        if self.replay_task.is_some() {
            return;
        }
        let dir = f.path.clone();
        let tracks = f.tracks;
        let secs = self.cfg.recording.replay_secs;
        let out_dir = self.cfg.recording.folder();
        self.replay_task = Some(spawn_task(&self.hub.ctx, move || {
            let out = replay::new_file(&out_dir, "Replay", "mp4");
            replay::save(&ffmpeg, &dir, secs, &out, tracks)?;
            Ok(out)
        }));
    }

    /// The phone remote follows its settings, takes its commands and gets
    /// the state.
    fn run_remote(&mut self, ctx: &egui::Context) {
        let r = &self.cfg.remote;
        let want = (r.on && !r.password.is_empty()).then(|| (r.port, r.password.clone()));
        let have = self.remote.as_ref().map(|m| (m.port, m.password.clone()));
        if want != have {
            self.remote = None;
            if let Some((port, pw)) = want {
                // Don't retry the same failing setting every frame.
                if self.remote_error.as_ref().is_none_or(|(p, w, _)| (*p, w) != (port, &pw)) {
                    match crate::remote::Remote::start(port, &pw, ctx.clone()) {
                        Ok(m) => {
                            self.hub.push_log(format!("Phone remote on, port {port}"));
                            self.remote = Some(m);
                            self.remote_error = None;
                            self.remote_sent = None;
                        }
                        Err(e) => self.remote_error = Some((port, pw, e)),
                    }
                }
            } else {
                self.remote_error = None;
            }
        }
        let Some(cmds) = self.remote.as_ref().map(|m| m.take()) else { return };
        for c in cmds {
            use crate::remote::Command;
            self.hub.push_log(format!("Phone remote: {c:?}"));
            match c {
                Command::Do(HotkeyAction::MuteMic) => {
                    let muted = self.hub.mic.muted.load(Ordering::Relaxed);
                    self.hub.mic.muted.store(!muted, Ordering::Relaxed);
                }
                Command::Do(a) => self.hotkey(a),
                Command::GoLive if !self.live => {
                    if self.conn() == Conn::Connected {
                        self.go_live();
                    } else {
                        self.error = Some("Connect your console (or start capture) before going live.".into());
                    }
                }
                Command::Connect if self.conn() == Conn::Idle && self.waking.is_none() => {
                    if self.cfg.source.kind != config::SourceKind::Console {
                        self.connect();
                    } else if self.cfg.console().is_some() {
                        self.connect_console(self.cfg.selected);
                    }
                }
                Command::StopLive if self.live => self.stop_live(),
                _ => {}
            }
        }
        let rec = self.recording.as_ref().map(|f| f.since.elapsed().as_secs());
        let status = serde_json::json!({
            "live": self.live,
            "live_secs": self.live_since.map_or(0, |s| s.elapsed().as_secs()),
            "recording": rec.is_some(),
            "rec_secs": rec.unwrap_or(0),
            "replay": self.replay.is_some(),
            "replay_secs": self.cfg.recording.replay_secs,
            "mic_on": self.cfg.mic.enabled,
            "mic_muted": self.hub.mic.muted.load(Ordering::Relaxed),
            "camera": self.cfg.camera.enabled,
            "overlays_hidden": self.cfg.overlays_hidden,
            "scene": self.cfg.scene,
            "scenes": self.cfg.scenes.iter().map(|s| serde_json::json!({ "id": s.id, "name": s.name })).collect::<Vec<_>>(),
            "sounds": self.cfg.sounds.iter().map(|s| serde_json::json!({ "id": s.id, "name": s.name, "playing": self.board.is_playing(s.id) })).collect::<Vec<_>>(),
            "music": { "songs": self.cfg.music.files.len(), "playing": self.jukebox.playing(), "name": self.jukebox.song().map(crate::media::file_name).unwrap_or_default() },
            "source_ready": self.conn() == Conn::Connected,
            "connecting": self.waking.is_some() || self.conn() == Conn::Connecting,
            "error": self.error.clone().unwrap_or_default(),
        });
        // Counting seconds isn't a change: phones count those themselves.
        let mut key = status.clone();
        key["live_secs"] = 0.into();
        key["rec_secs"] = 0.into();
        if self.remote_sent.as_ref() != Some(&key) {
            let Some(m) = &self.remote else { return };
            m.set_status(status.to_string());
            self.remote_sent = Some(key);
        }
    }

    /// A global hotkey was pressed (muting the mic is already done).
    fn hotkey(&mut self, a: HotkeyAction) {
        self.hub.push_log(format!("Hotkey: {}", a.label()));
        match a {
            HotkeyAction::MuteMic => {}
            HotkeyAction::ToggleRecording => self.toggle_recording(),
            HotkeyAction::SaveReplay => self.save_replay(),
            HotkeyAction::ToggleReplay => self.toggle_replay(),
            HotkeyAction::ToggleCamera => {
                self.cfg.camera.enabled = !self.cfg.camera.enabled;
                self.save();
            }
            HotkeyAction::ToggleOverlays => {
                self.cfg.overlays_hidden = !self.cfg.overlays_hidden;
                self.save();
            }
            HotkeyAction::Scene(id) => self.switch_scene(id),
            HotkeyAction::Sound(id) => self.play_sound(id),
            HotkeyAction::StopSounds => self.board.stop_all(),
            HotkeyAction::ToggleMusic => {
                if let Some(ff) = &self.ffmpeg {
                    self.jukebox.toggle(ff, &self.files, &self.cfg.music);
                }
            }
            HotkeyAction::NextSong => {
                if let Some(ff) = self.ffmpeg.as_ref().filter(|_| self.jukebox.song().is_some()) {
                    self.jukebox.next(ff, &self.files, &self.cfg.music);
                }
            }
        }
    }

    fn play_sound(&mut self, id: u64) {
        if let (Some(ff), Some(s)) = (&self.ffmpeg, self.cfg.sounds.iter().find(|s| s.id == id)) {
            self.board.play(ff, &self.files, id, &s.path, s.volume);
        }
    }

    /// Destinations that are switched on and have what they need.
    fn chosen_destinations(&self) -> Vec<usize> {
        self.cfg.destinations.iter().enumerate().filter(|(_, d)| d.enabled && d.ready()).map(|(i, _)| i).collect()
    }

    fn go_live(&mut self) {
        self.error = None;
        let chosen = self.chosen_destinations();
        if chosen.is_empty() {
            self.error = Some("Turn on at least one platform with a stream key.".into());
            return;
        }
        self.stop_outputs();
        self.live_cam = self.cfg.camera.enabled;
        self.live_gfx = self.cfg.has_layer();
        let mut started = Vec::new();
        let mut failed = Vec::new();
        for dest in chosen {
            match self.start_output(dest) {
                Ok(()) => started.push(self.cfg.destinations[dest].platform.short()),
                Err(e) => failed.push(format!("{}: {e}", self.cfg.destinations[dest].platform.short())),
            }
        }
        if started.is_empty() {
            self.error = Some(format!("Couldn't start streaming. {}", failed.join(" · ")));
            return;
        }
        if !failed.is_empty() {
            self.error = Some(format!("Couldn't start {}", failed.join(" · ")));
        }
        self.live = true;
        if self.cfg.guide != Some(false) {
            self.cfg.guide = Some(false); // they know the way now
            self.save();
        }
        self.stop_requested = false;
        self.live_since = Some(Instant::now());
        self.ps5_lost_since = None;
        self.ps5_retry_at = None;
        self.hub.push_log(format!("Going live on {}", started.join(", ")));
    }

    /// Starts (or restarts) the live ffmpeg for one destination.
    fn start_output(&mut self, dest: usize) -> Result<(), String> {
        let (Some(ffmpeg), Some(Ok(encoder))) = (self.ffmpeg.clone(), self.encoder_ready.clone()) else {
            return Err("the video encoder isn't ready yet".into());
        };
        let d = self.cfg.destinations[dest].clone();
        let url = d.url().ok_or("no stream key")?;
        let kbps = d.kbps(self.cfg.quality);
        let audio = *self.hub.audio_fmt.lock().unwrap();
        let name = d.platform.short();
        // Every ffmpeg gets its own Stats (a shared one once made the
        // preview's exit look like the live stream ending).
        let stats = Arc::new(Mutex::new(Stats::default()));
        let log: streamer::LogFn = {
            let hub = self.hub.clone();
            Arc::new(move |l| hub.push_log(format!("[{name}] {l}")))
        };
        let cam = if self.live_cam { self.studio.overlay(&self.cfg.camera) } else { None };
        let gfx = if self.live_gfx { self.gfx_layer() } else { None };
        let mode = Mode::Live { url, kbps, cam, gfx, container: streamer::Container::Flv, opts: self.video_opts() };
        let pipe = Pipeline::start(&ffmpeg, &mode, self.cfg.quality, encoder, audio, self.preview.clone(), stats.clone(), log)
            .map_err(|e| format!("{e:#}"))?;
        if let Some(card) = self.slate_now(&ffmpeg) {
            pipe.set_slate(card);
        }
        {
            let mut outs = self.hub.outputs.lock().unwrap();
            if let Some(i) = outs.iter().position(|o| o.kind == OutKind::Platform(dest)) {
                let old = outs.remove(i);
                std::thread::spawn(move || drop(old.pipe));
            }
            outs.push(Output { kind: OutKind::Platform(dest), name, pipe });
        }
        match self.outs.iter_mut().find(|o| o.dest == dest) {
            Some(o) => {
                o.stats = stats;
                o.ended = None;
                o.kbps = kbps;
            }
            None => self.outs.push(OutState {
                dest,
                platform: d.platform,
                kbps,
                stats,
                reconnects: 0,
                last_reconnect: None,
                ended: None,
            }),
        }
        if let Some(s) = &self.session {
            s.request_keyframe();
        }
        self.hub.push_log(format!("[{name}] streaming at {} Mbps with {}", kbps / 1000, encoder.label()));
        Ok(())
    }

    /// The reconnect card if it's made; otherwise starts making it and
    /// hands it to the live outputs when ready.
    fn slate_now(&self, ffmpeg: &std::path::Path) -> Option<Arc<Vec<u8>>> {
        let size = self.cfg.quality.size();
        let cached = self.hub.slate.lock().unwrap().as_ref().filter(|(s, _)| *s == size).map(|(_, c)| c.clone());
        if cached.is_some() {
            return cached;
        }
        let (hub, ffmpeg) = (self.hub.clone(), ffmpeg.to_path_buf());
        std::thread::spawn(move || match streamer::make_slate(&ffmpeg, size.0, size.1) {
            Some(card) => {
                let card = Arc::new(card);
                *hub.slate.lock().unwrap() = Some((size, card.clone()));
                for o in hub.outputs.lock().unwrap().iter() {
                    o.pipe.set_slate(card.clone());
                }
            }
            None => hub.push_log("Couldn't make the reconnect card; console dropouts will pause the stream".into()),
        });
        None
    }

    /// One platform's connection dropped or stalled: start a fresh ffmpeg on
    /// the same stream key (the platform resumes the same live video), up to
    /// 5 times in a row before that platform is ended with `why`.
    fn reconnect_output(&mut self, idx: usize, why: String) {
        let o = &mut self.outs[idx];
        if o.last_reconnect.is_some_and(|t| t.elapsed() > Duration::from_secs(90)) {
            o.reconnects = 0;
        }
        let (dest, name) = (o.dest, o.platform.short());
        if o.reconnects >= 5 {
            self.hub.push_log(format!("[{name}] giving up after {} reconnects", o.reconnects));
            self.end_output(idx, why);
            return;
        }
        o.reconnects += 1;
        o.last_reconnect = Some(Instant::now());
        self.hub.push_log(format!("[{name}] reconnecting (attempt {}): {}", o.reconnects, why.lines().next().unwrap_or("")));
        if let Err(e) = self.start_output(dest) {
            self.end_output(idx, format!("Couldn't reconnect: {e}"));
        }
    }

    /// Stops one platform; the stream ends once no platform is left.
    fn end_output(&mut self, idx: usize, why: String) {
        let dest = self.outs[idx].dest;
        let name = self.outs[idx].platform.short();
        {
            let mut outs = self.hub.outputs.lock().unwrap();
            if let Some(i) = outs.iter().position(|o| o.kind == OutKind::Platform(dest)) {
                let old = outs.remove(i);
                std::thread::spawn(move || drop(old.pipe));
            }
        }
        self.hub.push_log(format!("[{name}] stopped: {}", why.lines().next().unwrap_or("")));
        self.outs[idx].ended = Some(why.clone());
        if self.outs.iter().all(|o| o.ended.is_some()) {
            let user_stopped = why == "Ended by you";
            if !user_stopped {
                self.error = Some(if self.outs.len() == 1 { why } else { "Every platform stopped. Press Go live to start again.".into() });
            }
            self.stop_live();
        }
    }

    fn stop_live(&mut self) {
        self.stop_requested = true;
        self.live = false;
        self.live_since = None;
        self.ps5_lost_since = None;
        self.ps5_retry_at = None;
        self.stop_outputs();
        self.hub.push_log("Stream stopped".into());
    }

    // ------------------------------------------------------------ background

    /// Automatic quality while live: repeated frame loss steps the PS5 down a
    /// level (less data on a weak home network); a long clean stretch steps
    /// it back up. Changing level reopens Remote Play (~5-10 s on the
    /// reconnect card), so it only reacts to repeated trouble.
    fn adapt_ps5_quality(&mut self) {
        if self.cfg.source.kind != config::SourceKind::Console || self.ps5_lost_since.is_some() || !matches!(self.conn(), Conn::Connected) {
            return;
        }
        let levels = self.cfg.quality.ps5_levels();
        let since_change = self.level_changed.elapsed();
        let recent_bad = {
            let b = self.hub.bad_moments.lock().unwrap();
            b.iter().filter(|t| t.elapsed() < Duration::from_secs(30)).count()
        };
        let clean_needed = Duration::from_secs(300 << self.upgrade_backoff.min(3)); // 5, 10, 20, 40 min
        let last_bad = self.hub.bad_moments.lock().unwrap().back().copied();
        let clean_for = last_bad.map_or(since_change, |t| t.elapsed().min(since_change));
        let new_level = if recent_bad >= 3 && since_change > Duration::from_secs(20) && self.ps5_level + 1 < levels.len() {
            // A step up that goes wrong within 2 min: wait longer before the next one.
            if since_change < Duration::from_secs(120) && self.stepped_up_last {
                self.upgrade_backoff += 1;
            }
            self.stepped_up_last = false;
            self.ps5_level + 1
        } else if self.ps5_level > 0 && clean_for > clean_needed {
            self.stepped_up_last = true;
            self.ps5_level - 1
        } else {
            return;
        };
        let (from, to) = (level_label(levels[self.ps5_level]), level_label(levels[new_level]));
        self.hub.push_log(if new_level > self.ps5_level {
            format!("Weak console connection ({recent_bad} glitches in 30 s): lowering quality {from} -> {to}")
        } else {
            format!("Console connection clean for {} min: raising quality {from} -> {to}", clean_for.as_secs() / 60)
        });
        self.ps5_level = new_level;
        self.level_changed = Instant::now();
        self.hub.bad_moments.lock().unwrap().clear();
        // Reopen Remote Play at the new level through the reconnect path; the
        // PS5 needs a few seconds before it accepts the new session.
        self.hub.session_gen.fetch_add(1, Ordering::Relaxed);
        if let Some(s) = self.session.take() {
            std::thread::spawn(move || drop(s));
        }
        *self.hub.conn.lock().unwrap() = Conn::Ended(None);
        self.ps5_lost_since = Some(Instant::now());
        self.ps5_retry_at = Some(Instant::now() + Duration::from_secs(4));
    }

    fn watch_ps5(&mut self) {
        let conn = self.conn();
        let now = Instant::now();
        let video_recent = self.hub.incoming.lock().unwrap().last_frame.is_some_and(|t| t.elapsed() < Duration::from_secs(5));
        let attempt_over = self.ps5_retry_at.is_none_or(|t| now >= t);
        let dead = match conn {
            Conn::Ended(_) | Conn::Idle => true,
            Conn::Connected => !video_recent,
            Conn::Connecting => self.ps5_lost_since.is_some() && attempt_over,
        };
        if !dead {
            if matches!(conn, Conn::Connected) && video_recent {
                if let Some(t) = self.ps5_lost_since.take() {
                    self.hub.push_log(format!("Console back after {} s", t.elapsed().as_secs()));
                    self.ps5_retry_at = None;
                }
            }
            return;
        }
        let since = *self.ps5_lost_since.get_or_insert_with(|| {
            self.hub.push_log(match &conn {
                Conn::Ended(Some(r)) => format!("Console connection lost ({r}); reconnecting while staying live"),
                _ => "No video from the console for 5 s; reconnecting while staying live".into(),
            });
            now
        });
        if since.elapsed() > Duration::from_secs(180) {
            self.hub.push_log("Gave up reconnecting to the console after 3 minutes".into());
            self.error = Some("Lost the connection to the console and couldn't get it back, so the stream was stopped. \
                               A network cable on the console avoids most dropouts."
                .into());
            self.disconnect();
            *self.hub.conn.lock().unwrap() = Conn::Ended(Some("Lost the connection to the console".into()));
            return;
        }
        if attempt_over {
            self.hub.session_gen.fetch_add(1, Ordering::Relaxed);
            if let Some(s) = self.session.take() {
                std::thread::spawn(move || drop(s));
            }
            // The PS5 refuses a new session for a few seconds after the old
            // one ("already in use"), so attempts are 8 s apart.
            self.ps5_retry_at = Some(now + Duration::from_secs(8));
            self.hub.push_log("Reopening Remote Play…".into());
            self.start_session();
        }
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if let Some(r) = take_task(&mut self.encoder) {
            if let (Ok(enc), Some(ffmpeg)) = (&r, self.ffmpeg.clone()) {
                let enc = *enc;
                self.codec_task = Some(spawn_task(ctx, move || Ok(streamer::codecs(&ffmpeg, enc))));
            }
            self.encoder_ready = Some(r);
        }
        if let Some(Ok(c)) = take_task(&mut self.codec_task) {
            self.codecs = c;
        }
        if let Some(r) = take_task(&mut self.net_check) {
            self.net_ok = r.ok();
        }
        self.poll_consoles();
        if let Some(r) = take_task(&mut self.dest_test) {
            self.dest_test_result = Some((self.dest_sel, r));
        }
        if let Some(o) = self.sign_in.as_ref().and_then(|s| s.take_outcome()) {
            self.sign_in = None;
            self.sign_in_ended(ctx, o);
        }
        if let Some(r) = take_task(&mut self.account_task) {
            match r {
                Ok(id) => {
                    self.cfg.psn_account_id = config::encode_account_id(id);
                    self.account_input = self.cfg.psn_account_id.clone();
                    self.redo_sign_in = false;
                    self.sign_in_browser = false;
                    self.sign_in_note = None;
                    self.redirect_input.clear();
                    self.save();
                    self.pair_msg = Some(Ok("You're signed in. You won't need to do this again.".into()));
                }
                Err(e) => self.pair_msg = Some(Err(e)),
            }
        }
        if let Some(r) = take_task(&mut self.pair_task) {
            match r {
                Ok(p) => {
                    let ip = self.cfg.ps5_ip.clone();
                    self.cfg.add_console(&p, &ip);
                    self.save();
                    self.last_scan = None;
                    self.pin.clear();
                    self.pair_msg = None;
                    self.screen = Screen::Main;
                }
                Err(e) => self.pair_msg = Some(Err(e)),
            }
        }

        // Session ended on its own (PS5 went to sleep, network dropped…).
        // While live, a lost PS5 (session ended, or no video for 5 s - the
        // PS5 sometimes drops the connection without libchiaki noticing)
        // doesn't end the stream: Facebook gets the reconnect card while
        // Remote Play is reopened, for up to 3 minutes.
        if self.live {
            self.watch_ps5();
            self.adapt_ps5_quality();
        } else if let Conn::Ended(err) = self.conn() {
            if self.session.is_some() {
                self.disconnect();
                *self.hub.conn.lock().unwrap() = Conn::Ended(err.clone());
            }
        }

        // Not live: the console stopped sending video but Remote Play never
        // reported the session as ended (it keeps retrying a connection the
        // console dropped). While live, watch_ps5 reconnects instead.
        if !self.live && matches!(self.conn(), Conn::Connected) {
            let last = self.hub.incoming.lock().unwrap().last_frame;
            if last.is_some_and(|t| t.elapsed() > Duration::from_secs(10)) {
                self.hub.push_log("No video from the console for 10 seconds: treating the connection as lost".into());
                *self.hub.conn.lock().unwrap() = Conn::Ended(Some(
                    "The console stopped sending video: the network connection to it dropped. \
                     If your computer or console is on Wi-Fi, try a wired connection or 720p60, then connect again."
                        .into(),
                ));
            }
        }

        // A platform's ffmpeg died or stalled (bad key, the platform closed
        // the connection, upload stuck…): reconnect just that platform.
        if self.live {
            let ps5_flowing = self.hub.incoming.lock().unwrap().last_frame.is_some_and(|t| t.elapsed() < Duration::from_secs(2));
            for idx in 0..self.outs.len() {
                if self.outs[idx].ended.is_some() || !self.live {
                    continue;
                }
                let (exited, last_progress, started) = {
                    let s = self.outs[idx].stats.lock().unwrap();
                    (s.exited.clone(), s.last_progress, s.started)
                };
                let platform = self.outs[idx].platform;
                let name = platform.short();
                let stalled_since = last_progress.or(started).map(|t| t.elapsed()).unwrap_or_default();
                if let Some(Err(msg)) = exited {
                    self.hub.push_log(format!("[{name}] ffmpeg exited with an error"));
                    if key_rejected(&msg) {
                        self.end_output(idx, friendly_live_error(platform, &msg));
                    } else {
                        self.reconnect_output(idx, friendly_live_error(platform, &msg));
                    }
                } else if exited.is_some() {
                    self.hub.push_log(format!("[{name}] ffmpeg exited"));
                    self.reconnect_output(idx, format!("The {name} stream ended unexpectedly."));
                } else if ps5_flowing && stalled_since > Duration::from_secs(12) {
                    self.hub.push_log(format!("[{name}] no video went out for {} s", stalled_since.as_secs()));
                    self.reconnect_output(idx, format!("{name} stopped accepting the stream. Check your internet connection."));
                }
            }
        }

        // Fallback for when no video is arriving to request it from (the
        // video thread asks on its own; see Hub::video).
        if self.hub.keyframe_needed.swap(false, Ordering::Relaxed) || self.hub.any_waiting() {
            if let Some(s) = &self.session {
                if self.hub.keyframe_request_due() {
                    s.request_keyframe();
                }
            }
        }

        // Audio meter: one bar every ~80 ms.
        if self.last_meter.elapsed() >= Duration::from_millis(80) {
            self.last_meter = Instant::now();
            let level = if self.session.is_some() { self.hub.take_audio_peak().sqrt() } else { 0.0 };
            self.meter.push_back(level);
            while self.meter.len() > 24 {
                self.meter.pop_front();
            }
            self.aux_levels = self.studio.aux_peaks();
            let mic = if self.studio.mic_live() { self.studio.mic_bus.take_peak().sqrt() } else { 0.0 };
            self.mic_meter.push_back(mic);
            while self.mic_meter.len() > 24 {
                self.mic_meter.pop_front();
            }
        }

        if self.settings_dirty && !ctx.input(|i| i.pointer.any_down()) {
            self.settings_dirty = false;
            self.save();
        }

        // Hotkeys and overlays follow the settings.
        self.hotkeys.set(&self.cfg.all_hotkeys());
        self.run_remote(ctx);
        for a in self.hotkeys.take_fired() {
            self.hotkey(a);
        }
        self.monitor.sync(&self.cfg.monitor);
        // Clips, music, and the sounds of alerts that just came up.
        self.board.tidy();
        if let Some(ff) = &self.ffmpeg {
            self.jukebox.sync(ff, &self.files, &self.cfg.music);
            for k in self.overlays.popped.lock().unwrap().drain(..) {
                let s = &self.cfg.chat.alerts.sounds;
                if !s.of(&k).is_empty() {
                    self.files.play(ff, s.of(&k), s.volume, false, false, false);
                }
            }
        }
        if self.board.any() || self.jukebox.playing() {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
        // Every scene's web pages keep running (an alert box stays connected).
        let pages: Vec<(crate::browser::Key, crate::browser::Page)> = self
            .cfg
            .scenes
            .iter()
            .flat_map(|sc| {
                sc.overlays.iter().filter(|o| o.kind == OverlayKind::Browser && !o.url.trim().is_empty()).map(move |o| {
                    let (w, h, ow, oh) = o.page();
                    ((sc.id, o.id), crate::browser::Page { url: o.url.trim().to_string(), w, h, out: (ow, oh) })
                })
            })
            .collect();
        self.pages.sync(&pages);
        if *self.chat_feed.filter.lock().unwrap() != self.cfg.chat.alerts {
            *self.chat_feed.filter.lock().unwrap() = self.cfg.chat.alerts.clone();
        }
        // Twitch chat follows its settings (a channel being typed, once
        // it stays put a moment).
        let want = crate::chat::clean_channel(&self.cfg.chat.twitch);
        let want = (self.cfg.chat.on && !want.is_empty()).then_some(want);
        if self.chat_typed.as_ref().map(|(w, _)| w) != Some(&want) {
            self.chat_typed = Some((want.clone(), Instant::now()));
        }
        let settled = self.chat_typed.as_ref().is_some_and(|(_, t)| t.elapsed() > Duration::from_millis(800)) || want.is_none();
        if !settled {
            ctx.request_repaint_after(Duration::from_millis(850));
        }
        if settled && self.chat.as_ref().map(|c| &c.channel) != want.as_ref() {
            self.chat = None;
            if let Some(ch) = want {
                self.hub.push_log(format!("Reading Twitch chat of {ch}"));
                self.chat = Some(crate::chat::TwitchChat::start(&ch, self.chat_feed.clone()));
            }
        }
        let over = self.cfg.scene_transition().time();
        let sting = self.overlays.show(self.cfg.program(), self.cfg.overlays_hidden, self.ffmpeg.as_deref(), self.cfg.scene_transition());
        if let (Some(k), Some(ff)) = (sting, &self.ffmpeg) {
            self.videos.sting(ff, &self.files, k, self.cfg.scene_transition());
        }
        // Until a stinger covers the change, the scene before it is still on.
        let stinging = self.overlays.stinging();
        if stinging != Some(false) || !self.cfg.scenes.iter().any(|s| s.id == self.air_scene) {
            self.air_scene = self.cfg.scene;
        }
        if stinging.is_some() {
            ctx.request_repaint_after(Duration::from_millis(33));
        }
        let air_scene = self.air_scene;
        if self.editing_other() && self.screen == Screen::Overlays {
            let ei = self.edit_index();
            let (frames, videos, feed) = (self.pages.frames(), self.videos.frames(), self.chat_feed.clone());
            let ed = self.editor.get_or_insert_with(|| Overlays::start(ctx.clone(), frames, videos, feed));
            ed.show(&self.cfg.scenes[ei], self.cfg.overlays_hidden, self.ffmpeg.as_deref(), &Transition::default());
            let sp = ed.sprite.lock().unwrap();
            if sp.seq != self.editor_seq && sp.w > 0 && sp.rgba.len() == (sp.w * sp.h * 4) as usize {
                self.editor_seq = sp.seq;
                let img = egui::ColorImage::from_rgba_unmultiplied([sp.w as usize, sp.h as usize], &sp.rgba);
                match &mut self.editor_texture {
                    Some(t) => t.set(img, PREVIEW_TEXTURE),
                    None => self.editor_texture = Some(ctx.load_texture("scene-editor", img, PREVIEW_TEXTURE)),
                }
            }
        } else if self.editor.is_some() && !self.editing_other() {
            self.editor = None;
            self.editor_texture = None;
            self.editor_seq = 0;
        }
        // Videos: those on the stream play, and those of the scene being
        // looked at (silently).
        let looking = (self.screen == Screen::Overlays).then(|| self.cfg.scenes[self.edit_index()].id);
        let hidden = self.cfg.overlays_hidden;
        let videos: Vec<(crate::browser::Key, crate::media::Video)> = self
            .cfg
            .scenes
            .iter()
            .flat_map(|sc| {
                let on_air = sc.id == air_scene && !hidden;
                let shown = on_air || looking == Some(sc.id) && !hidden;
                sc.overlays.iter().filter(|o| o.kind == OverlayKind::Video && o.visible && !o.path.is_empty()).map(move |o| {
                    let h = (o.size.clamp(0.02, 1.0) * 1080.0).round() as u32;
                    ((sc.id, o.id), crate::media::Video { path: o.path.clone(), h, end: o.at_end, restart: o.restart, volume: o.volume, on_air, shown })
                })
            })
            .collect();
        self.videos.sync(self.ffmpeg.as_deref(), &self.files, &videos, over);
        if matches!(self.screen, Screen::Main | Screen::Studio | Screen::Overlays) {
            let sp = self.overlays.sprite.lock().unwrap();
            if sp.seq != self.overlay_seq && sp.w > 0 && sp.rgba.len() == (sp.w * sp.h * 4) as usize {
                self.overlay_seq = sp.seq;
                let img = egui::ColorImage::from_rgba_unmultiplied([sp.w as usize, sp.h as usize], &sp.rgba);
                match &mut self.overlay_texture {
                    Some(t) => t.set(img, PREVIEW_TEXTURE),
                    None => self.overlay_texture = Some(ctx.load_texture("overlays", img, PREVIEW_TEXTURE)),
                }
            }
        }

        // Recordings and the replay buffer.
        if let Some(r) = take_task(&mut self.replay_task) {
            match r {
                Ok(p) => {
                    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
                    self.say(format!("Replay saved: {name}"));
                }
                Err(e) => self.error = Some(format!("Couldn't save the replay: {e}")),
            }
        }
        for kind in [OutKind::Recording, OutKind::Replay] {
            let f = if kind == OutKind::Replay { &self.replay } else { &self.recording };
            let Some(exited) = f.as_ref().and_then(|f| f.stats.lock().unwrap().exited.clone()) else { continue };
            let what = if kind == OutKind::Replay { "The replay buffer" } else { "The recording" };
            let why = match exited {
                Err(m) => m.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim().to_string(),
                Ok(()) => String::new(),
            };
            self.hub.push_log(format!("{what} stopped on its own: {why}"));
            self.stop_file_output(kind);
            self.error = Some(format!("{what} stopped unexpectedly. {why}").trim().to_string());
        }
        if self.cfg.recording.replay_auto && self.replay.is_none() && !self.replay_auto_tried && self.can_record() {
            self.replay_auto_tried = true;
            if let Err(e) = self.start_file_output(OutKind::Replay) {
                self.hub.push_log(format!("Couldn't start the replay buffer: {e}"));
            }
        }
        if self.notice.as_ref().is_some_and(|(_, t)| t.elapsed() > Duration::from_secs(8)) {
            self.notice = None;
        }
        if self.show_stats {
            self.cpu.update();
            ctx.request_repaint_after(Duration::from_millis(500));
        }

        // Webcam and mic follow the settings; the framed webcam → texture.
        // The scene on the stream can hide the camera and mute the game.
        // The camera is drawn above the scene, so it makes way for a stinger.
        let program = self.cfg.scenes.iter().find(|s| s.id == self.air_scene).unwrap_or(self.cfg.program());
        let over = self.cfg.scene_transition().time();
        let camera = program.camera && self.overlays.stinging().is_none();
        self.studio.cam_shown.to(camera as u8 as f32, over);
        self.hub.mic.scene_gain.to(program.game_audio as u8 as f32, over);
        self.studio.sync(self.ffmpeg.as_ref(), &self.cfg.camera, &self.cfg.mic, &self.cfg.audio_sources);
        let shows_cam = self.cfg.camera.enabled && matches!(self.screen, Screen::Main | Screen::Studio);
        if shows_cam {
            let sp = self.studio.sprite.lock().unwrap();
            if sp.seq != self.cam_seq && sp.rgba.len() == (sp.w * sp.h * 4) as usize && sp.w > 0 {
                self.cam_seq = sp.seq;
                let img = egui::ColorImage::from_rgba_unmultiplied([sp.w as usize, sp.h as usize], &sp.rgba);
                match &mut self.cam_texture {
                    Some(t) => t.set(img, PREVIEW_TEXTURE),
                    None => self.cam_texture = Some(ctx.load_texture("camera", img, PREVIEW_TEXTURE)),
                }
            }
        } else if !self.cfg.camera.enabled {
            self.cam_texture = None;
        }
        if shows_cam || (self.screen == Screen::Studio && self.cfg.mic.enabled) {
            ctx.request_repaint_after(Duration::from_millis(33));
        }

        // Preview frame → texture. Take the frame out quickly and convert it
        // after unlocking, so ffmpeg's preview reader is never held up.
        let mut p = self.preview.lock().unwrap();
        let fresh = (p.seq != self.preview_seq && p.rgba.len() == PREVIEW_W * PREVIEW_H * 4).then(|| {
            self.preview_seq = p.seq;
            std::mem::replace(&mut p.rgba, std::mem::take(&mut self.preview_buf))
        });
        drop(p);
        if let Some(rgba) = fresh {
            let img = egui::ColorImage::from_rgba_unmultiplied([PREVIEW_W, PREVIEW_H], &rgba);
            self.preview_buf = rgba;
            match &mut self.texture {
                Some(t) => t.set(img, PREVIEW_TEXTURE),
                None => self.texture = Some(ctx.load_texture("preview", img, PREVIEW_TEXTURE)),
            }
        }

        if self.screen == Screen::Consoles || self.scan_task.is_some() {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
        if self.session.is_some() || self.encoder.is_some() || self.net_check.is_some() || self.dest_test.is_some() || self.live || self.waking.is_some() || self.replay_task.is_some() {
            ctx.request_repaint_after(Duration::from_millis(33));
        }
    }
}

impl eframe::App for ConsoleCastApp {
    /// Runs before every frame, and on its own while the window is covered
    /// or minimized (macOS doesn't redraw those, so `ui` stops being called).
    /// Reconnecting to the console and the platforms must not wait for the
    /// window to be looked at again.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();

        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(BG))
            .show(ui, |ui| {
                let full = ui.available_rect_before_wrap();
                let side = Rect::from_min_size(full.min, Vec2::new(SIDEBAR_W, full.height()));
                self.sidebar(ui, side);
                let content = Rect::from_min_max(Pos2::new(side.right(), full.top()), full.max).shrink(if full.width() < 1100.0 { 20.0 } else { 28.0 });
                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(content).layout(egui::Layout::top_down(egui::Align::LEFT)));
                let ui = &mut child;
                match self.screen {
                    Screen::Pairing => self.pairing_screen(ui),
                    Screen::Main => self.main_screen(ui),
                    Screen::Studio => self.studio_screen(ui),
                    Screen::Overlays => self.overlays_screen(ui),
                    Screen::Settings => self.settings_screen(ui),
                    Screen::Chat => self.chat_screen(ui),
                    Screen::Sounds => self.sounds_screen(ui),
                    Screen::Destinations => self.destinations_screen(ui),
                    Screen::Consoles => self.consoles_screen(ui),
                }
            });

        if self.show_log {
            let mut open = true;
            egui::Window::new("Log").open(&mut open).default_pos([SIDEBAR_W + 40.0, 100.0]).default_size([640.0, 320.0]).show(&ctx, |ui| {
                egui::ScrollArea::vertical().stick_to_bottom(true).show(ui, |ui| {
                    let log = self.hub.log.lock().unwrap();
                    if log.is_empty() {
                        ui.label(RichText::new("Nothing has happened yet.").size(12.0).color(MUTED));
                    }
                    for l in log.iter() {
                        ui.label(RichText::new(l).monospace().size(12.0).color(LABEL));
                    }
                });
            });
            self.show_log = open;
        }
        if self.show_stats {
            let mut open = true;
            egui::Window::new("Stats").open(&mut open).default_pos([SIDEBAR_W + 40.0, 380.0]).default_size([620.0, 260.0]).show(&ctx, |ui| self.stats_window(ui));
            self.show_stats = open;
        }
    }

    fn on_exit(&mut self) {
        self.live = false;
        self.stop_outputs();
        self.stop_file_output(OutKind::Recording);
        self.stop_file_output(OutKind::Replay);
        self.replace_pipeline(None);
        self.session.take();
        self.studio.shutdown();
        self.pages.sync(&[]); // closes the page browser
    }
}

// -------------------------------------------------------------------- shell

#[derive(Clone, Copy)]
enum Icon {
    Stream,
    Camera,
    Layers,
    Chat,
    Note,
    Globe,
    Gamepad,
    Gear,
}

impl ConsoleCastApp {
    fn sidebar(&mut self, ui: &mut egui::Ui, rect: Rect) {
        let painter = ui.painter_at(rect);
        painter.line_segment([rect.right_top(), rect.right_bottom()], Stroke::new(1.0, BORDER));

        // Logo: the app icon and name
        let logo = Rect::from_center_size(Pos2::new(rect.left() + 34.0, rect.top() + 38.0), Vec2::splat(36.0));
        let tex = self.logo.get_or_insert_with(|| {
            let icon = eframe::icon_data::from_png_bytes(crate::ICON_PNG).unwrap_or_default();
            let img = egui::ColorImage::from_rgba_unmultiplied([icon.width as usize, icon.height as usize], &icon.rgba);
            ui.ctx().load_texture("logo", img, PREVIEW_TEXTURE)
        });
        egui::Image::new((tex.id(), logo.size())).paint_at(ui, logo);
        painter.text(logo.right_center() + Vec2::new(9.0, 0.0), Align2::LEFT_CENTER, "ConsoleCast", heading(14.5), TEXT);

        const ROW: f32 = 40.0;
        let set_up = [
            (Icon::Stream, "Stream", self.screen == Screen::Main),
            (Icon::Gamepad, "Console", matches!(self.screen, Screen::Consoles | Screen::Pairing)),
            (Icon::Globe, "Platforms", self.screen == Screen::Destinations),
            (Icon::Camera, "Camera & mic", self.screen == Screen::Studio),
        ];
        let yours = [
            (Icon::Layers, "Scenes", self.screen == Screen::Overlays),
            (Icon::Note, "Sounds", self.screen == Screen::Sounds),
            (Icon::Chat, "Chat & alerts", self.screen == Screen::Chat),
        ];
        let mut y = rect.top() + 72.0;
        for (title, items) in [("Set up", &set_up[..]), ("Make it yours", &yours[..])] {
            painter.text(Pos2::new(rect.left() + 20.0, y + 12.0), Align2::LEFT_CENTER, title, FontId::proportional(11.5), DIM);
            y += 26.0;
            for &(icon, name, active) in items {
                self.nav_row(ui, Rect::from_min_size(Pos2::new(rect.left() + 10.0, y), Vec2::new(rect.width() - 20.0, ROW - 2.0)), icon, name, active);
                y += ROW;
            }
            y += 14.0;
        }
        let last = Rect::from_min_size(Pos2::new(rect.left() + 10.0, rect.bottom() - ROW - 12.0), Vec2::new(rect.width() - 20.0, ROW - 2.0));
        self.nav_row(ui, last, Icon::Gear, "Settings", self.screen == Screen::Settings);
    }

    /// One screen in the sidebar: its icon and name.
    fn nav_row(&mut self, ui: &egui::Ui, r: Rect, icon: Icon, name: &str, active: bool) {
        let painter = ui.painter();
        let resp = ui.interact(r, egui::Id::unique(("lb-nav", name)), Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, name));
        let bg = if active { RAISED } else if resp.hovered() { PANEL } else { Color32::TRANSPARENT };
        painter.rect_filled(r, 12.0, bg);
        draw_icon(painter, icon, r.left_center() + Vec2::new(22.0, 0.0), if active { ACCENT } else { MUTED });
        painter.text(r.left_center() + Vec2::new(43.0, 0.0), Align2::LEFT_CENTER, name, FontId::proportional(13.5), if active { TEXT } else { LABEL });
        // Live, or recording to a file.
        if matches!(icon, Icon::Stream) && (self.live || self.recording.is_some()) {
            painter.circle_filled(r.right_center() - Vec2::new(14.0, 0.0), 3.5, LIVE_RED);
        }
        if resp.clicked() {
            match icon {
                Icon::Stream => self.screen = Screen::Main,
                Icon::Gamepad => self.screen = if self.cfg.consoles.is_empty() { Screen::Pairing } else { Screen::Consoles },
                Icon::Globe => self.screen = Screen::Destinations,
                Icon::Camera => self.screen = Screen::Studio,
                Icon::Layers => self.screen = Screen::Overlays,
                Icon::Note => self.screen = Screen::Sounds,
                Icon::Chat => self.screen = Screen::Chat,
                Icon::Gear => self.screen = Screen::Settings,
            }
        }
    }

    fn header(&self, ui: &mut egui::Ui, title: &str, subtitle: &str, right: impl FnOnce(&mut egui::Ui)) {
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.label(RichText::new(title).font(heading(28.0)).color(TEXT));
                if !subtitle.is_empty() {
                    ui.label(RichText::new(subtitle).size(13.0).color(MUTED));
                }
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), right);
        });
    }
}

// -------------------------------------------------------------------- screens

impl ConsoleCastApp {
    fn main_screen(&mut self, ui: &mut egui::Ui) {
        let conn = self.conn();
        let mut rec_action = None;
        if self.live {
            let secs = self.live_since.map(|s| s.elapsed().as_secs()).unwrap_or(0);
            let (health, good) = self.health();
            self.header(ui, "You're live", "", |ui| {
                let (bg, dot) = match good {
                    Some(true) => (PANEL, OK_GREEN),
                    Some(false) => (WARN_BG, WARN),
                    None => (PANEL, MUTED),
                };
                status_pill(ui, &health, dot, bg);
                ui.add_space(4.0);
                live_pill(ui, &format!("LIVE · {}", hms(secs)));
                ui.add_space(4.0);
                self.record_buttons(ui, &mut rec_action);
            });
        } else {
            let console = self.cfg.source.kind == config::SourceKind::Console;
            let ip = if console { self.cfg.console().map(|c| c.label().to_string()).unwrap_or_default() } else { crate::source::describe(&self.cfg.source) };
            let mut disconnect = false;
            let names: Vec<&str> = self.chosen_destinations().iter().map(|&i| self.cfg.destinations[i].platform.short()).collect();
            let model = if console { self.cfg.console().map_or("Console", |c| c.model()) } else { self.cfg.source.kind.label() };
            let subtitle = if names.is_empty() { format!("{model} → choose where to stream") } else { format!("{model} → {}", names.join(", ")) };
            self.header(ui, "Stream", &subtitle, |ui| {
                if matches!(conn, Conn::Connected | Conn::Connecting) && pill_button(ui, "Disconnect").clicked() {
                    disconnect = true;
                }
                let (text, dot) = match &conn {
                    Conn::Idle if self.waking.is_some() => (format!("Waking {ip}…"), WARN),
                    Conn::Idle if !console => ("Not capturing".to_string(), DIM),
                    Conn::Idle => ("Console not connected".to_string(), DIM),
                    Conn::Connecting => (format!("Connecting to {ip}…"), WARN),
                    Conn::Connected => (format!("Connected · {ip}"), OK_GREEN),
                    Conn::Ended(Some(_)) => ("Connection lost".to_string(), LIVE_RED),
                    Conn::Ended(None) => ("Console disconnected".to_string(), DIM),
                };
                status_pill(ui, &text, dot, PANEL);
                ui.add_space(4.0);
                self.record_buttons(ui, &mut rec_action);
            });
            if disconnect {
                self.disconnect();
            }
        }
        match rec_action {
            Some(OutKind::Recording) => self.toggle_recording(),
            Some(OutKind::Replay) => self.toggle_replay(),
            Some(OutKind::Platform(_)) => self.save_replay(),
            None => {}
        }
        ui.add_space(20.0);
        if let Some(err) = self.error.clone() {
            if banner(ui, &err, true) {
                self.error = None;
            }
            ui.add_space(12.0);
        }
        if let Some((n, _)) = self.notice.clone() {
            if banner(ui, &n, false) {
                self.notice = None;
            }
            ui.add_space(12.0);
        }
        if let Conn::Ended(Some(reason)) = &conn {
            banner(ui, &format!("The console connection ended: {reason}"), true);
            ui.add_space(12.0);
        }

        let avail = ui.available_rect_before_wrap();
        let left = Rect::from_min_max(avail.min, Pos2::new(avail.right() - ASIDE_W - 20.0, avail.bottom()));
        let right = Rect::from_min_max(Pos2::new(avail.right() - ASIDE_W, avail.top()), avail.max);

        let mut lui = ui.new_child(egui::UiBuilder::new().max_rect(left).layout(egui::Layout::top_down(egui::Align::LEFT)));
        // 16:9 at full width, unless that would push the cards below off
        // the window (a maximized window is wider than it is tall).
        let below = if self.live { 112.0 } else { 108.0 } + 52.0;
        let max_h = (left.height() - 16.0 - below).max(180.0);
        let preview_h = (left.width() * 9.0 / 16.0).min(max_h);
        let guide = self.cfg.guide == Some(true) && !self.live;
        if guide && self.waking.is_none() && matches!(conn, Conn::Idle | Conn::Ended(_)) {
            // Nothing to preview yet: the steps get the whole space.
            self.guide_card(&mut lui, left.height());
        } else {
            self.preview_area(&mut lui, left.width(), preview_h);
            lui.add_space(12.0);
            self.scene_strip(&mut lui, false);
            lui.add_space(14.0);
            if self.live {
                self.bitrate_chart(&mut lui);
            } else if guide {
                self.guide_next(&mut lui);
            } else {
                self.stat_cards(&mut lui, left.width());
            }
        }

        let mut rui = ui.new_child(egui::UiBuilder::new().max_rect(right).layout(egui::Layout::top_down(egui::Align::LEFT)));
        egui::Frame::new()
            .fill(PANEL)
            .stroke(Stroke::new(1.0, BORDER))
            .corner_radius(20)
            .inner_margin(22)
            .show(&mut rui, |ui| {
                ui.set_width(ASIDE_W - 46.0);
                ui.set_min_height(right.height() - 46.0);
                if self.live {
                    self.live_panel(ui);
                } else {
                    self.ready_panel(ui);
                }
            });
    }

    /// What to do next to go live.
    fn next_step(&self) -> Step {
        let src = &self.cfg.source;
        let set_up = match src.kind {
            config::SourceKind::Console => self.cfg.pairing().is_some() && self.cfg.account_id().is_ok(),
            config::SourceKind::Capture => !src.device.is_empty(),
            config::SourceKind::Screen => true,
        };
        step_after(set_up, self.conn() == Conn::Connected, !self.chosen_destinations().is_empty())
    }

    /// The words on the button for `step`.
    fn step_label(&self, step: Step) -> String {
        match (step, self.cfg.source.kind) {
            (Step::SetUp, config::SourceKind::Console) => "Set up your console".into(),
            (Step::SetUp, _) => "Choose your capture card".into(),
            (Step::Start, config::SourceKind::Screen) => "Start screen capture".into(),
            (Step::Start, config::SourceKind::Capture) => "Start capture card".into(),
            (Step::Start, config::SourceKind::Console) => {
                if self.console_state(self.cfg.selected) == ConsoleState::Standby {
                    "Wake & connect".into()
                } else {
                    format!("Connect {}", self.cfg.console().map_or("console", |c| c.model()))
                }
            }
            (Step::Platform, _) if self.cfg.destinations.iter().any(|d| d.ready()) => "Turn on a platform".into(),
            (Step::Platform, _) => "Add a platform".into(),
            (Step::GoLive, _) => match self.chosen_destinations().len() {
                0 | 1 => "Go live".into(),
                n => format!("Go live on {n} platforms"),
            },
        }
    }

    /// Whether the button for `step` can be pressed.
    fn step_ready(&self, step: Step) -> bool {
        match step {
            // The list of capture cards is on the Stream screen itself.
            Step::SetUp => self.cfg.source.kind == config::SourceKind::Console,
            Step::GoLive => matches!(self.encoder_ready, Some(Ok(_))),
            Step::Start | Step::Platform => true,
        }
    }

    fn do_step(&mut self, step: Step) {
        match step {
            Step::SetUp => self.screen = Screen::Pairing,
            Step::Start if self.cfg.source.kind == config::SourceKind::Console => self.connect_console(self.cfg.selected),
            Step::Start => self.connect(),
            Step::Platform => {
                // The one that only needs switching on, or else the first.
                self.dest_sel = self.cfg.destinations.iter().position(|d| d.ready()).unwrap_or(0);
                self.dest_test_result = None;
                self.screen = Screen::Destinations;
            }
            Step::GoLive => self.go_live(),
        }
    }

    /// "Get started": every step to the first stream, each with its button.
    fn guide_card(&mut self, ui: &mut egui::Ui, height: f32) {
        let next = self.next_step();
        let console = self.cfg.source.kind == config::SourceKind::Console;
        let platforms: Vec<&str> = self.chosen_destinations().iter().map(|&i| self.cfg.destinations[i].platform.short()).collect();
        let you = self.cfg.camera.enabled || self.cfg.mic.enabled;
        let mut act = None;
        let mut hide = false;
        egui::Frame::new().fill(PANEL).stroke(Stroke::new(1.0, BORDER)).corner_radius(20).inner_margin(22).show(ui, |ui| {
            ui.set_width(ui.available_width());
            egui::ScrollArea::vertical().id_salt("guide").max_height(height - 46.0).auto_shrink([false, true]).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Get started").font(heading(20.0)).color(TEXT));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        hide = link_button(ui, "Hide").on_hover_text("Bring it back any time from Settings").clicked();
                    });
                });
                ui.label(RichText::new("Your first stream, one step at a time.").size(13.0).color(MUTED));
                ui.add_space(12.0);

                let (title, sub) = match (console, next) {
                    (true, Step::SetUp) => ("Connect your console", "Link your PS5 or PS4 once. No console? Pick a capture card or your screen on the right.".to_string()),
                    (true, _) => {
                        let name = self.cfg.console().map(|c| c.label().to_string()).unwrap_or_default();
                        ("Connect your console", format!("{name} is linked. Connect to see your game here."))
                    }
                    (false, Step::SetUp) => ("Start your capture card", "Choose it on the right first.".into()),
                    (false, _) if self.cfg.source.kind == config::SourceKind::Screen => ("Start your screen capture", "You'll see your screen here before anyone else does.".into()),
                    (false, _) => ("Start your capture card", "You'll see your game here before anyone else does.".into()),
                };
                let first = self.step_label(next);
                if guide_row(ui, 1, title, &sub, RowState::Next, self.step_ready(next).then_some(first.as_str())) {
                    act = Some(next);
                }
                if platforms.is_empty() {
                    let label = self.step_label(Step::Platform);
                    if guide_row(ui, 2, "Add where you stream", "Facebook, Twitch, YouTube, Kick or your own server.", RowState::Later, Some(&label)) {
                        act = Some(Step::Platform);
                    }
                } else {
                    guide_row(ui, 2, "Add where you stream", &format!("Streaming to {}.", platforms.join(", ")), RowState::Done, None);
                }
                if you {
                    guide_row(ui, 3, "Add your camera and mic", "You're on the stream.", RowState::Done, None);
                } else if guide_row(ui, 3, "Add your camera and mic", "Optional. You can do this later.", RowState::Later, Some("Open")) {
                    self.screen = Screen::Studio;
                }
                guide_row(ui, 4, "Go live", "Once the steps above are done, the button on the right says Go live.", RowState::Later, None);
                ui.add_space(8.0);
                ui.label(RichText::new("Starting soon, Be right back and Ending scenes are already made for you, so you can skip Scenes for now.").size(12.0).color(DIM));
            });
        });
        self.guide_act(act, hide);
    }

    /// "Get started" under the preview, once there is a picture: only the
    /// step that's next.
    fn guide_next(&mut self, ui: &mut egui::Ui) {
        let next = self.next_step();
        let you = self.cfg.camera.enabled || self.cfg.mic.enabled;
        let (title, sub, button) = match next {
            Step::SetUp | Step::Start => ("Connecting", "Your game shows up here in a moment.", None),
            Step::Platform => ("Next: add where you stream", "Facebook, Twitch, YouTube, Kick or your own server.", Some(self.step_label(next))),
            Step::GoLive if you => ("You're ready", "Press Go live when you want viewers to see this.", None),
            Step::GoLive => ("You're ready to go live", "Want your camera or mic on the stream first? It's optional.", Some("Camera & mic".to_string())),
        };
        let mut act = None;
        let mut hide = false;
        egui::Frame::new().fill(PANEL).stroke(Stroke::new(1.0, BORDER)).corner_radius(16).inner_margin(egui::Margin::symmetric(16, 12)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.horizontal(|ui| {
                ui.label(RichText::new("Get started").size(12.0).strong().color(LABEL));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    hide = link_button(ui, "Hide").on_hover_text("Bring it back any time from Settings").clicked();
                });
            });
            let n = match next {
                Step::SetUp | Step::Start => 1,
                Step::Platform => 2,
                Step::GoLive => 4,
            };
            // The camera is optional: Go live stays the brightest button.
            let state = if next == Step::GoLive && !you { RowState::Later } else { RowState::Next };
            if guide_row(ui, n, title, sub, state, button.as_deref()) {
                act = Some(next);
            }
        });
        if act == Some(Step::GoLive) {
            act = None;
            self.screen = Screen::Studio;
        }
        self.guide_act(act, hide);
    }

    fn guide_act(&mut self, act: Option<Step>, hide: bool) {
        if hide {
            self.cfg.guide = Some(false);
            self.save();
        }
        if let Some(step) = act {
            self.do_step(step);
        }
    }

    /// While "Get started" is on, the screens it opens lead back to it.
    /// Bright once the step is `done`.
    fn guide_back(&self, ui: &mut egui::Ui, done: bool) -> bool {
        let text = "Back to Stream";
        self.cfg.guide == Some(true) && !self.live && if done { filled_pill(ui, text) } else { pill_button(ui, text) }.clicked()
    }

    fn health(&self) -> (String, Option<bool>) {
        let q = self.cfg.quality;
        let target_fps = q.fps() as f32;
        let (ps5_fps, ps5_alive, recent_loss) = {
            let inc = self.hub.incoming.lock().unwrap();
            let recent = |t: Option<Instant>, secs| t.is_some_and(|t| t.elapsed() < Duration::from_secs(secs));
            (inc.fps, recent(inc.last_frame, 2), recent(inc.last_loss, 5))
        };
        let live: Vec<(&OutState, Stats)> = self.outs.iter().filter(|o| o.ended.is_none()).map(|o| (o, o.stats.lock().unwrap().clone())).collect();
        let names = |f: &dyn Fn(&OutState, &Stats) -> bool| -> Option<String> {
            let n: Vec<&str> = live.iter().filter(|(o, s)| f(o, s)).map(|(o, _)| o.platform.short()).collect();
            (!n.is_empty()).then(|| n.join(" and "))
        };
        let settled = |s: &Stats| s.started.is_some_and(|t| t.elapsed() > Duration::from_secs(5));
        if self.ps5_lost_since.is_some() {
            ("Reconnecting to the console… viewers see a reconnect card".into(), Some(false))
        } else if let Some(n) = names(&|o, _| o.last_reconnect.is_some_and(|t| t.elapsed() < Duration::from_secs(15))) {
            (format!("Reconnecting to {n}…"), Some(false))
        } else if live.iter().all(|(_, s)| s.frames == 0) {
            ("Starting the stream…".into(), None)
        } else if !ps5_alive {
            ("No video from the console".into(), Some(false))
        } else if self.ps5_level > 0 {
            let levels = q.ps5_levels();
            let l = levels[self.ps5_level.min(levels.len() - 1)];
            (format!("Lower quality ({}): weak console connection", level_label(l)), Some(false))
        } else if recent_loss || ps5_fps < target_fps * 0.75 {
            ("Weak console connection: use a cable or 5 GHz Wi-Fi".into(), Some(false))
        } else if let Some(n) = names(&|o, s| settled(s) && s.upload_kbps < o.kbps as f32 * 0.6) {
            (format!("Upload to {n} is slow"), Some(false))
        } else if names(&|_, s| settled(s) && s.fps_now < target_fps * 0.85).is_some() {
            ("Struggling: this computer can't keep up".into(), Some(false))
        } else if let Some(o) = self.outs.iter().find(|o| o.ended.is_some()) {
            (format!("{} stopped · live on {} of {}", o.platform.short(), live.len(), self.outs.len()), Some(false))
        } else {
            ("Stream health: Excellent".into(), Some(true))
        }
    }

    fn preview_area(&mut self, ui: &mut egui::Ui, w: f32, h: f32) {
        let size = Vec2::new(w, h);
        let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
        let painter = ui.painter_at(rect.expand(6.0));
        let radius = 20.0;
        if self.live {
            painter.rect_stroke(rect.expand(3.0), radius + 3.0, Stroke::new(4.0, Color32::from_rgba_unmultiplied(220, 38, 38, 40)), StrokeKind::Outside);
        }
        painter.rect_filled(rect, radius, Color32::from_rgb(0x11, 0x13, 0x18));
        let has_video = self.texture.is_some() && self.session.is_some();
        if let (true, Some(t)) = (has_video, &self.texture) {
            // The picture keeps its 16:9 shape, centred (black bars on the
            // sides when the frame is wider than 16:9).
            let pic = Rect::from_center_size(rect.center(), Vec2::new(rect.width().min(rect.height() * 16.0 / 9.0), rect.height().min(rect.width() * 9.0 / 16.0)));
            let full = (pic.width() - rect.width()).abs() < 1.0;
            egui::Image::new((t.id(), pic.size()))
                .corner_radius(if full { radius as u8 } else { 0 })
                .paint_at(ui, pic);
            if !self.live || self.live_gfx {
                self.paint_overlays(ui, pic, false);
            }
            let shown = self.studio.cam_shown.now();
            if shown > 0.0 {
                self.paint_camera(ui, pic, shown);
            }
        } else {
            let waking = self.waking.as_ref().map(|w| (self.cfg.consoles.get(w.console).map(|c| c.label().to_string()).unwrap_or_default(), w.since.elapsed().as_secs()));
            let (wake_title, wake_sub) = match &waking {
                Some((name, secs)) => (format!("Waking {name}…"), format!("{secs} s · this usually takes 15–30 seconds")),
                None => (String::new(), String::new()),
            };
            let (title, sub) = match self.conn() {
                _ if waking.is_some() => (wake_title.as_str(), wake_sub.as_str()),
                Conn::Connecting => ("Connecting to your console…", "This usually takes a few seconds"),
                Conn::Connected => ("Waiting for video…", "Asking the console for a keyframe"),
                _ if self.cfg.source.kind != config::SourceKind::Console => ("Nothing to show yet", "Press Start to see the picture here"),
                _ if self.cfg.consoles.is_empty() => ("No console yet", "Set up your console to see your game here"),
                _ => ("Console not connected", "Press Connect to see your game here"),
            };
            let c = rect.center();
            painter.circle_filled(c - Vec2::new(0.0, 34.0), 34.0, RAISED);
            draw_icon(&painter, Icon::Gamepad, c - Vec2::new(0.0, 34.0), MUTED);
            painter.text(c + Vec2::new(0.0, 22.0), Align2::CENTER_CENTER, title, heading(17.0), TEXT);
            painter.text(c + Vec2::new(0.0, 46.0), Align2::CENTER_CENTER, sub, FontId::proportional(13.0), MUTED);
        }
        let border = if self.live { LIVE_RED } else { FIELD_BORDER };
        painter.rect_stroke(rect, radius, Stroke::new(1.0, border), StrokeKind::Inside);

        let scrim = Color32::from_rgba_unmultiplied(10, 10, 11, 190);
        // Top chips
        if !self.live {
            chip(&painter, rect.left_top() + Vec2::new(16.0, 16.0), "PREVIEW", scrim, LABEL, false);
        }
        let inc = self.hub.incoming.lock().unwrap();
        let res = match inc.size {
            Some((w, h)) => format!("{w}×{h} · {:.0} fps", inc.fps),
            None => {
                let (w, h) = self.cfg.quality.size();
                format!("{w}×{h} · {} fps", self.cfg.quality.fps())
            }
        };
        drop(inc);
        chip(&painter, rect.right_top() + Vec2::new(-16.0, 16.0), &res, scrim, TEXT, true);

        // Bottom bar with message + audio meter
        if has_video || self.live {
            let bar = Rect::from_min_max(rect.left_bottom() + Vec2::new(16.0, -56.0), rect.right_bottom() + Vec2::new(-16.0, -16.0));
            painter.rect_filled(bar, 14.0, scrim);
            let msg = if self.live { "This is what your viewers see." } else { "Not live yet. Only you can see this preview." };
            painter.text(bar.left_center() + Vec2::new(14.0, 0.0), Align2::LEFT_CENTER, msg, FontId::proportional(13.0), LABEL);
            let recent: Vec<f32> = self.meter.iter().rev().take(8).rev().copied().collect();
            for (i, v) in recent.iter().enumerate() {
                let h = (v.clamp(0.0, 1.0) * 16.0).max(2.0);
                let x = bar.right() - 14.0 - (recent.len() - i) as f32 * 6.0;
                let r = Rect::from_min_max(Pos2::new(x, bar.center().y + 8.0 - h), Pos2::new(x + 3.0, bar.center().y + 8.0));
                painter.rect_filled(r, 1.5, ACCENT);
            }
        }
    }

    /// The overlays over a 16:9 picture.
    /// `editing`: the scene being changed on the Scenes screen, rather than
    /// the one on the stream.
    fn paint_overlays(&self, ui: &egui::Ui, pic: Rect, editing: bool) {
        let tex = if editing && self.editing_other() { &self.editor_texture } else { &self.overlay_texture };
        if let Some(t) = tex {
            egui::Image::new((t.id(), pic.size())).paint_at(ui, pic);
        }
    }

    /// The scene a preview shows (see `paint_overlays`).
    fn shown_scene(&self, editing: bool) -> &config::Scene {
        if editing { &self.cfg.scenes[self.edit_index()] } else { self.cfg.program() }
    }

    /// Record / replay buttons for the Stream screen's header (laid out
    /// right to left). `act` gets Recording / Replay to switch one, or
    /// Platform to save a replay.
    fn record_buttons(&self, ui: &mut egui::Ui, act: &mut Option<OutKind>) {
        let can = self.can_record();
        if let Some(f) = &self.replay {
            let saving = self.replay_task.is_some();
            let keys = self.cfg.hotkey(HotkeyAction::SaveReplay);
            let tip = if keys.is_empty() { "Save the last moments to a file".to_string() } else { format!("Save the last moments to a file ({})", hotkeys::display(keys)) };
            if dot_pill(ui, if saving { "Saving…" } else { "Save replay" }, Some(ACCENT), false, !saving).on_hover_text(tip).clicked() {
                *act = Some(OutKind::Platform(0));
            }
            let held = f.since.elapsed().as_secs().min(self.cfg.recording.replay_secs as u64);
            if dot_pill(ui, &format!("Replay · {held} s"), Some(OK_GREEN), false, true).on_hover_text("The replay buffer is on. Click to turn it off.").clicked() {
                *act = Some(OutKind::Replay);
            }
        } else if dot_pill(ui, "Replay", Some(DIM), false, can)
            .on_hover_text(format!("Keep the last {} s so you can save a great moment", self.cfg.recording.replay_secs))
            .clicked()
        {
            *act = Some(OutKind::Replay);
        }
        match &self.recording {
            Some(f) => {
                let t = format!("REC {}", hms(f.since.elapsed().as_secs()));
                if dot_pill(ui, &t, Some(LIVE_RED), true, true).on_hover_text("Stop recording").clicked() {
                    *act = Some(OutKind::Recording);
                }
            }
            None => {
                let tip = format!("Record to a file in {}", self.cfg.recording.folder().display());
                if dot_pill(ui, "Record", Some(LIVE_RED), false, can).on_hover_text(tip).clicked() {
                    *act = Some(OutKind::Recording);
                }
            }
        }
    }

    /// The framed webcam over a 16:9 picture, where viewers will see it.
    fn paint_camera(&self, ui: &egui::Ui, pic: Rect, shown: f32) {
        let (Some(t), true) = (&self.cam_texture, self.cfg.camera.enabled) else { return };
        let r = self.camera_rect(pic);
        egui::Image::new((t.id(), r.size())).tint(Color32::WHITE.gamma_multiply(shown)).paint_at(ui, r);
    }

    /// Where the framed webcam sits on a 16:9 picture on screen.
    fn camera_rect(&self, pic: Rect) -> Rect {
        let [x, y, w, h] = self.cfg.camera.rect(crate::frames::canvas_size(self.cfg.camera.size));
        Rect::from_min_size(pic.min + Vec2::new(x * pic.width(), y * pic.height()), Vec2::new(w * pic.width(), h * pic.height()))
    }

    /// Moving the webcam (drag it) and resizing it (drag its corner handle)
    /// on the Camera & mic preview. Locked while live: the streams place it
    /// when they start.
    fn edit_camera_on(&mut self, ui: &egui::Ui, resp: &egui::Response, pic: Rect) {
        if !self.cfg.camera.enabled || self.cam_texture.is_none() {
            return;
        }
        let r = self.camera_rect(pic);
        let handle = Rect::from_center_size(r.right_bottom(), Vec2::splat(22.0));
        let pointer = resp.interact_pointer_pos().or(resp.hover_pos());
        let locked = self.live;
        if resp.drag_started() && !locked {
            // Where the button went down: the drag starts a few pixels later.
            let origin = ui.input(|i| i.pointer.press_origin()).or(pointer);
            self.cam_drag = origin.and_then(|p| if handle.contains(p) { Some(true) } else if r.contains(p) { Some(false) } else { None });
        }
        if let Some(resize) = self.cam_drag {
            let d = resp.drag_delta();
            let cam = &mut self.cfg.camera;
            if resize {
                let w = (r.width() + d.x.max(d.y * r.width() / r.height().max(1.0))).max(8.0);
                cam.scale = (cam.scale * w / r.width().max(1.0)).clamp(*config::CameraSettings::SCALES.start(), *config::CameraSettings::SCALES.end());
                // Keep the top-left corner where it is.
                let k = w / r.width().max(1.0);
                let c = r.min + r.size() * k / 2.0;
                cam.pos = Some([((c.x - pic.left()) / pic.width()).clamp(0.0, 1.0), ((c.y - pic.top()) / pic.height()).clamp(0.0, 1.0)]);
            } else {
                let c = r.center() + d;
                cam.pos = Some([((c.x - pic.left()) / pic.width()).clamp(0.0, 1.0), ((c.y - pic.top()) / pic.height()).clamp(0.0, 1.0)]);
            }
            self.settings_dirty = true;
            if resp.drag_stopped() {
                self.cam_drag = None;
            }
        }
        let p = ui.painter_at(pic);
        let hover = resp.hover_pos();
        if !locked && (self.cam_drag.is_some() || hover.is_some_and(|h| r.expand(10.0).contains(h))) {
            p.rect_stroke(r, 4.0, Stroke::new(1.5, ACCENT), StrokeKind::Outside);
            p.rect_filled(Rect::from_center_size(r.right_bottom(), Vec2::splat(10.0)), 2.0, ACCENT);
            let icon = match (self.cam_drag, hover) {
                (Some(true), _) => egui::CursorIcon::ResizeNwSe,
                (Some(false), _) => egui::CursorIcon::Grabbing,
                (None, Some(h)) if handle.contains(h) => egui::CursorIcon::ResizeNwSe,
                (None, Some(h)) if r.contains(h) => egui::CursorIcon::Grab,
                _ => egui::CursorIcon::Default,
            };
            ui.ctx().set_cursor_icon(icon);
        }
    }

    fn stat_cards(&self, ui: &mut egui::Ui, w: f32) {
        let inc = self.hub.incoming.lock().unwrap();
        let ps5 = match inc.size {
            Some((_, h)) => format!("{h}p{:.0}", inc.fps),
            None => "—".into(),
        };
        drop(inc);
        let q = self.cfg.quality;
        let (enc, enc_hint) = match &self.encoder_ready {
            Some(Ok(e)) => (e.label().split(" · ").next().unwrap_or("—").to_string(), "H.264 hardware encode".to_string()),
            Some(Err(_)) => ("Unavailable".into(), "Check ffmpeg".into()),
            None if self.ffmpeg.is_none() => ("No ffmpeg".into(), streamer::FFMPEG_HINT.into()),
            None => ("Checking…".into(), String::new()),
        };
        let cards = [
            ("From console", ps5, format!("{} Mbps requested", q.ps5_bitrate_kbps() / 1000)),
            ("Encoder", enc, enc_hint),
            {
                let chosen = self.chosen_destinations();
                let total: u32 = chosen.iter().map(|&i| self.cfg.destinations[i].kbps(q)).sum();
                let hint = match chosen.len() {
                    0 => "No platform on".to_string(),
                    1 => format!("To {}", self.cfg.destinations[chosen[0]].platform.short()),
                    n => format!("{n} platforms in total"),
                };
                ("Upload", format!("{} Mbps", total as f32 / 1000.0), hint)
            },
            ("Audio", "AAC".into(), "160 kbps · stereo".into()),
        ];
        let cw = (w - 36.0) / 4.0;
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 12.0;
            for (label, value, hint) in cards {
                egui::Frame::new().fill(PANEL).stroke(Stroke::new(1.0, BORDER)).corner_radius(16).inner_margin(egui::Margin::symmetric(16, 14)).show(ui, |ui| {
                    ui.set_width(cw - 34.0);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 4.0;
                        ui.label(RichText::new(label).size(12.0).color(MUTED));
                        ui.add(egui::Label::new(RichText::new(value).font(heading(20.0)).color(TEXT)).truncate());
                        ui.add(egui::Label::new(RichText::new(hint).size(12.0).color(DIM)).truncate());
                    });
                });
            }
        });
    }

    fn bitrate_chart(&self, ui: &mut egui::Ui) {
        let mut now_kbps = 0.0;
        let mut target = 0.0;
        let mut history = vec![0.0f32; 60];
        let mut filled = 0;
        for o in self.outs.iter().filter(|o| o.ended.is_none()) {
            let s = o.stats.lock().unwrap();
            now_kbps += s.upload_kbps;
            target += o.kbps as f32;
            filled = filled.max(s.bitrate_history.len().min(60));
            for (i, v) in s.bitrate_history.iter().rev().take(60).enumerate() {
                history[59 - i] += v;
            }
        }
        let history = &history[60 - filled..];
        let target: f32 = target.max(1.0);
        egui::Frame::new().fill(PANEL).stroke(Stroke::new(1.0, BORDER)).corner_radius(16).inner_margin(egui::Margin::symmetric(18, 16)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(RichText::new("Upload bitrate · last 60 s").size(12.0).strong().color(LABEL));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(RichText::new(format!("Mbps · target {:.1}", target / 1000.0)).size(12.0).color(MUTED));
                    ui.label(RichText::new(format!("{:.1}", now_kbps / 1000.0)).font(heading(18.0)).color(TEXT));
                });
            });
            ui.add_space(10.0);
            let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 44.0), Sense::hover());
            let n = 60usize;
            let bw = rect.width() / n as f32;
            let pad = n - history.len();
            for i in 0..n {
                let x = rect.left() + i as f32 * bw;
                let (h, color) = if i >= pad {
                    let v = history[i - pad];
                    ((v / (target * 1.4)).clamp(0.04, 1.0) * rect.height(), ACCENT)
                } else {
                    (3.0, RAISED)
                };
                let r = Rect::from_min_max(Pos2::new(x + 1.5, rect.bottom() - h), Pos2::new(x + bw - 1.5, rect.bottom()));
                ui.painter().rect_filled(r, 3.0, color);
            }
        });
    }

    fn source_noun(&self) -> &'static str {
        match self.cfg.source.kind {
            config::SourceKind::Console => "Console",
            config::SourceKind::Capture => "Capture card",
            config::SourceKind::Screen => "Screen",
        }
    }

    fn checks(&self) -> Vec<(Check, String)> {
        let conn = self.conn();
        let inc = self.hub.incoming.lock().unwrap();
        let (qw, qh) = self.cfg.quality.size();
        let want_fps = self.cfg.quality.fps() as f32;
        let video = match (&conn, inc.size) {
            (Conn::Connected, Some((w, h))) if w == qw && h == qh && inc.fps >= want_fps * 0.85 => {
                (Check::Ok, format!("{} sending {w}×{h} at {:.0} fps", self.source_noun(), inc.fps))
            }
            (Conn::Connected, Some((w, h))) if w == qw && h == qh => (Check::Wait, format!("{} sending {w}×{h}, measuring fps…", self.source_noun())),
            (Conn::Connected, Some((w, h))) => (Check::Warn, format!("{} only sending {w}×{h}", self.source_noun())),
            (Conn::Connected, None) => (Check::Wait, "Waiting for the video…".into()),
            _ if self.cfg.source.kind != config::SourceKind::Console => (Check::Wait, "Start it to check the picture".into()),
            _ => (Check::Wait, format!("Connect to check the console sends {qh}p")),
        };
        drop(inc);
        let enc = match (&self.ffmpeg, &self.encoder_ready) {
            (None, _) => (Check::Warn, format!("{} not found", streamer::FFMPEG_EXE)),
            (_, Some(Ok(e))) => (Check::Ok, format!("GPU encoder ready ({})", e.label().split(" · ").next().unwrap_or(""))),
            (_, Some(Err(e))) => (Check::Warn, format!("Encoder problem: {e}")),
            _ => (Check::Wait, "Checking the video encoder…".into()),
        };
        let chosen = self.chosen_destinations();
        let unreachable: Vec<&str> = match &self.net_ok {
            Some(r) => r.iter().filter(|(i, ok)| !ok && chosen.contains(i)).map(|(i, _)| self.cfg.destinations[*i].platform.short()).collect(),
            None => Vec::new(),
        };
        let net = if chosen.is_empty() {
            (Check::Wait, "Servers are checked once a platform is on".to_string())
        } else if self.net_ok.is_none() || self.net_check.is_some() {
            (Check::Wait, "Checking the live servers…".to_string())
        } else if !unreachable.is_empty() {
            (Check::Warn, format!("Can't reach {}'s server", unreachable.join(", ")))
        } else {
            (Check::Ok, "Live servers reachable".to_string())
        };
        let dest = match chosen.len() {
            0 => (Check::Warn, "Turn on a platform with a stream key".to_string()),
            1 => (Check::Ok, format!("Going live on {}", self.cfg.destinations[chosen[0]].platform.short())),
            n => (Check::Ok, format!("Going live on {n} platforms")),
        };
        vec![video, enc, net, dest]
    }

    fn ready_panel(&mut self, ui: &mut egui::Ui) {
        let conn = self.conn();
        let connected = conn == Conn::Connected;
        let busy = matches!(conn, Conn::Connecting | Conn::Connected);
        let next = self.next_step();
        let checks = self.checks();
        let ok = checks.iter().filter(|(c, _)| *c == Check::Ok).count();

        // Everything but the button scrolls when the window is short.
        let room = (ui.available_height() - 66.0).max(120.0);
        egui::ScrollArea::vertical().max_height(room).auto_shrink([false, true]).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 4.0;
            ui.label(RichText::new("Go live").font(heading(20.0)).color(TEXT));
            let sub = if ok == checks.len() { "Everything checks out. You're ready." } else if connected { "Almost there. Finish the checks below." } else {
                match self.cfg.source.kind {
                    config::SourceKind::Console => "Connect your console to get started.",
                    config::SourceKind::Capture => "Start your capture card to get started.",
                    config::SourceKind::Screen => "Start your screen capture to get started.",
                }
            };
            ui.label(RichText::new(sub).size(13.0).color(MUTED));
            ui.add_space(14.0);

            self.source_card(ui, busy);
            ui.add_space(12.0);

            ui.horizontal(|ui| {
                field_label(ui, "Go live on");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if link_button(ui, "Manage").clicked() {
                        self.screen = Screen::Destinations;
                    }
                });
            });
            let mut changed = false;
            let mut open = None;
            // Set-up platforms get a row with a switch; the rest share one
            // "Add" line, so the panel stays short.
            let missing: Vec<&str> = self.cfg.destinations.iter().filter(|d| !d.ready()).map(|d| d.platform.short()).collect();
            egui::Frame::new().fill(BG).stroke(Stroke::new(1.0, BORDER)).corner_radius(14).inner_margin(egui::Margin::symmetric(12, 4)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 0.0;
                for d in self.cfg.destinations.iter_mut().filter(|d| d.ready()) {
                    ui.horizontal(|ui| {
                        ui.set_min_height(32.0);
                        badge(ui, d.platform, 20.0);
                        ui.add_space(4.0);
                        ui.label(RichText::new(d.platform.short()).size(14.0).color(TEXT));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if switch(ui, &mut d.enabled, true).changed() {
                                changed = true;
                            }
                        });
                    });
                }
                if !missing.is_empty() {
                    ui.horizontal(|ui| {
                        ui.set_min_height(32.0);
                        let r = link_button(ui, "+ Add a platform");
                        ui.add(egui::Label::new(RichText::new(missing.join(", ")).size(12.0).color(DIM)).truncate());
                        if r.clicked() {
                            open = self.cfg.destinations.iter().position(|d| !d.ready());
                        }
                    });
                }
            });
            if changed {
                self.save();
                self.recheck_servers();
            }
            if let Some(i) = open {
                self.dest_sel = i;
                self.screen = Screen::Destinations;
            }
            let total: u32 = self.chosen_destinations().iter().map(|&i| self.cfg.destinations[i].kbps(self.cfg.quality)).sum();
            if total > 0 {
                ui.label(RichText::new(format!("{:.1} Mbps upload in total", total as f32 / 1000.0)).size(12.0).color(DIM));
            }
            ui.add_space(12.0);

            field_label(ui, "Quality");
            let labels: Vec<&str> = Quality::ALL.iter().map(|q| q.label()).collect();
            let cur = Quality::ALL.iter().position(|q| *q == self.cfg.quality).unwrap_or(0);
            if let Some(i) = segmented(ui, &labels, cur, !busy) {
                self.cfg.quality = Quality::ALL[i];
                self.save();
            }
            let hint = if busy {
                "Disconnect to change quality."
            } else {
                match self.cfg.quality {
                    Quality::P1080_60 => "8 Mbps per platform · best for fast games",
                    Quality::P1080_30 => "6 Mbps per platform · for slower connections",
                    Quality::P720_60 => "4.5 Mbps per platform · smooth on weak upload",
                }
            };
            ui.label(RichText::new(hint).size(12.0).color(DIM));
            ui.add_space(14.0);

            // Ready check
            egui::Frame::new().fill(BG).stroke(Stroke::new(1.0, BORDER)).corner_radius(16).inner_margin(14).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 8.0;
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Ready check").size(12.0).strong().color(LABEL));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let c = if ok == checks.len() { OK_GREEN } else { MUTED };
                        ui.label(RichText::new(format!("{ok} of {}", checks.len())).size(12.0).strong().color(c));
                    });
                });
                let (bar, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 4.0), Sense::hover());
                ui.painter().rect_filled(bar, 2.0, RAISED);
                let mut fill = bar;
                fill.set_width(bar.width() * ok as f32 / checks.len() as f32);
                ui.painter().rect_filled(fill, 2.0, if ok == checks.len() { OK_GREEN } else { ACCENT });
                for (c, t) in &checks {
                    check_row(ui, *c, t);
                }
            });
        });

        // Bottom action
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Center), |ui| {
            let size = Vec2::new(ui.available_width(), 54.0);
            match conn {
                Conn::Connecting => {
                    if big_button(ui, size, "Cancel", RAISED, LABEL, None, true).clicked() {
                        self.disconnect();
                    }
                }
                _ if self.waking.is_some() => {
                    if big_button(ui, size, "Cancel", RAISED, LABEL, None, true).clicked() {
                        self.cancel_wake();
                    }
                }
                _ => {
                    let dot = (next == Step::GoLive).then_some(LIVE_RED);
                    if big_button(ui, size, &self.step_label(next), ACCENT, BG, dot, self.step_ready(next)).clicked() {
                        self.do_step(next);
                    }
                }
            }
        });
    }

    fn live_panel(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("Platforms").font(heading(20.0)).color(TEXT));
        ui.add_space(10.0);
        let mut end = None;
        let mut restart = None;
        for (idx, o) in self.outs.iter().enumerate() {
            let s = o.stats.lock().unwrap().clone();
            let reconnecting = o.last_reconnect.is_some_and(|t| t.elapsed() < Duration::from_secs(15));
            let (status, dot) = match &o.ended {
                Some(why) => (why.lines().next().unwrap_or("Ended").to_string(), DIM),
                None if reconnecting => (format!("Reconnecting · attempt {} of 5", o.reconnects), WARN),
                None if s.frames == 0 => ("Starting…".to_string(), WARN),
                None => (format!("Live · {:.1} Mbps · {:.0} fps", s.upload_kbps / 1000.0, s.fps_now), OK_GREEN),
            };
            egui::Frame::new().fill(BG).stroke(Stroke::new(1.0, BORDER)).corner_radius(14).inner_margin(egui::Margin::symmetric(12, 10)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    badge(ui, o.platform, 30.0);
                    ui.add_space(4.0);
                    ui.vertical(|ui| {
                        ui.set_max_width(ui.available_width() - 80.0);
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.label(RichText::new(o.platform.short()).size(14.0).strong().color(TEXT));
                        ui.horizontal(|ui| {
                            let (r, _) = ui.allocate_exact_size(Vec2::splat(8.0), Sense::hover());
                            ui.painter().circle_filled(r.center(), 3.5, dot);
                            ui.add(egui::Label::new(RichText::new(&status).size(12.0).color(MUTED)).truncate());
                        });
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if o.ended.is_some() {
                            if pill_button(ui, "Restart").clicked() {
                                restart = Some(idx);
                            }
                        } else if pill_button(ui, "End").clicked() {
                            end = Some(idx);
                        }
                    });
                });
            });
            ui.add_space(6.0);
        }
        if let Some(i) = end {
            self.end_output(i, "Ended by you".into());
        }
        if let Some(i) = restart {
            let dest = self.outs[i].dest;
            self.outs[i].reconnects = 0;
            self.outs[i].last_reconnect = None;
            if let Err(e) = self.start_output(dest) {
                self.error = Some(format!("Couldn't restart {}: {e}", self.outs[i].platform.short()));
            }
        }
        if !self.live {
            return;
        }

        ui.add_space(8.0);
        let inc = self.hub.incoming.lock().unwrap();
        let from_ps5 = inc.size.map(|(_, h)| format!("{h}p · {:.0}", inc.fps)).unwrap_or("—".into());
        drop(inc);
        let (frames, dropped) = self.outs.iter().filter(|o| o.ended.is_none()).fold((0u64, 0u64), |(f, d), o| {
            let s = o.stats.lock().unwrap();
            (f + s.frames as u64, d + s.dropped as u64)
        });
        let drop_pct = if frames > 0 { dropped as f32 * 100.0 / frames as f32 } else { 0.0 };
        let enc = match &self.encoder_ready {
            Some(Ok(e)) => e.label().split(" · ").next().unwrap_or("—").to_string(),
            _ => "—".into(),
        };
        let cells = [("From console", from_ps5), ("Dropped", format!("{dropped} · {drop_pct:.1}%")), ("Encoder", enc), ("Audio", "AAC 160k".into())];
        let cw = (ui.available_width() - 10.0) / 2.0;
        for pair in cells.chunks(2) {
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                for (l, v) in pair {
                    egui::Frame::new().fill(BG).stroke(Stroke::new(1.0, BORDER)).corner_radius(14).inner_margin(egui::Margin::symmetric(14, 10)).show(ui, |ui| {
                        ui.set_width(cw - 30.0);
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 3.0;
                            ui.label(RichText::new(*l).size(12.0).color(MUTED));
                            ui.add(egui::Label::new(RichText::new(v).font(heading(16.0)).color(TEXT)).truncate());
                        });
                    });
                }
            });
            ui.add_space(4.0);
        }

        ui.with_layout(egui::Layout::bottom_up(egui::Align::Center), |ui| {
            let size = Vec2::new(ui.available_width(), 54.0);
            let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
            let fill = if resp.hovered() { Color32::from_rgb(0x3A, 0x14, 0x17) } else { RED_BG };
            ui.painter().rect_filled(rect, 16.0, fill);
            ui.painter().rect_stroke(rect, 16.0, Stroke::new(1.0, RED_BORDER), StrokeKind::Inside);
            let text = if self.outs.len() > 1 { "End on all platforms" } else { "End stream" };
            let g = ui.painter().layout_no_wrap(text.into(), heading(17.0), RED_SOFT);
            let total = 12.0 + 10.0 + g.size().x;
            let x0 = rect.center().x - total / 2.0;
            ui.painter().rect_filled(Rect::from_center_size(Pos2::new(x0 + 6.0, rect.center().y), Vec2::splat(12.0)), 3.0, RED_SOFT);
            ui.painter().galley(Pos2::new(x0 + 22.0, rect.center().y - g.size().y / 2.0), g, RED_SOFT);
            if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                self.stop_live();
            }
        });
    }

    // ---------------------------------------------------------- destinations

    fn recheck_servers(&mut self) {
        self.net_check = Some(check_servers(&self.hub.ctx, &self.cfg));
    }

    fn destinations_screen(&mut self, ui: &mut egui::Ui) {
        let mut back = false;
        self.header(ui, "Platforms", "Where your stream goes. Turn on as many as your upload allows.", |ui| back = self.guide_back(ui, !self.chosen_destinations().is_empty()));
        if back {
            self.screen = Screen::Main;
        }
        ui.add_space(20.0);
        if self.live {
            banner(ui, "You're live. Changes here apply the next time you go live.", false);
            ui.add_space(12.0);
        }
        let avail = ui.available_rect_before_wrap();
        let left = Rect::from_min_max(avail.min, Pos2::new(avail.right() - ASIDE_W - 20.0, avail.bottom()));
        let right = Rect::from_min_max(Pos2::new(avail.right() - ASIDE_W, avail.top()), avail.max);
        let q = self.cfg.quality;

        let mut lui = ui.new_child(egui::UiBuilder::new().max_rect(left).layout(egui::Layout::top_down(egui::Align::LEFT)));
        let mut changed = false;
        let mut pick = None;
        for (i, d) in self.cfg.destinations.iter_mut().enumerate() {
            let sel = i == self.dest_sel;
            // Clicking the card (not its switch) opens it in the editor.
            let card = egui::Id::unique(("lb-dest", i));
            if card_clicked(&lui, card) {
                pick = Some(i);
            }
            let resp = egui::Frame::new()
                .fill(if sel { RAISED } else { PANEL })
                .stroke(Stroke::new(1.0, if sel { FIELD_BORDER } else { BORDER }))
                .corner_radius(16)
                .inner_margin(egui::Margin::symmetric(16, 12))
                .show(&mut lui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.style_mut().interaction.selectable_labels = false; // clicks go to the card
                    ui.horizontal(|ui| {
                        badge(ui, d.platform, 36.0);
                        ui.add_space(6.0);
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            ui.label(RichText::new(d.platform.name()).size(15.0).strong().color(TEXT));
                            let (t, c) = if d.ready() {
                                (format!("Key saved · {:.1} Mbps", d.kbps(q) as f32 / 1000.0), OK_GREEN)
                            } else {
                                ("Not set up".to_string(), DIM)
                            };
                            ui.label(RichText::new(t).size(12.0).color(c));
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let ready = d.ready();
                            if switch(ui, &mut d.enabled, ready).changed() {
                                changed = true;
                            }
                        });
                    });
                })
                .response;
            card_placed(&lui, card, resp.rect);
            lui.add_space(8.0);
        }
        if let Some(i) = pick {
            if i != self.dest_sel {
                self.dest_sel = i;
                self.dest_test_result = None;
            }
        }

        // Upload total
        let on: Vec<&config::Destination> = self.cfg.destinations.iter().filter(|d| d.enabled && d.ready()).collect();
        let total: u32 = on.iter().map(|d| d.kbps(q)).sum();
        lui.add_space(6.0);
        egui::Frame::new().fill(PANEL).stroke(Stroke::new(1.0, BORDER)).corner_radius(16).inner_margin(egui::Margin::symmetric(16, 14)).show(&mut lui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(RichText::new("Upload needed").size(12.0).strong().color(LABEL));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(RichText::new(format!("{:.1} Mbps", total as f32 / 1000.0)).font(heading(18.0)).color(TEXT));
                });
            });
            ui.add_space(4.0);
            let (bar, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 8.0), Sense::hover());
            ui.painter().rect_filled(bar, 4.0, RAISED);
            let mut x = bar.left();
            let scale = bar.width() / (total.max(1) as f32 * 1.5);
            for d in &on {
                let w = d.kbps(q) as f32 * scale;
                ui.painter().rect_filled(Rect::from_min_size(Pos2::new(x, bar.top()), Vec2::new((w - 2.0).max(1.0), bar.height())), 4.0, platform_color(d.platform));
                x += w;
            }
            ui.add_space(6.0);
            let hint = match on.len() {
                0 => "Turn on at least one platform.".to_string(),
                n => format!(
                    "{n} platform{} · keep your internet upload above {:.0} Mbps so it never gets tight",
                    if n == 1 { "" } else { "s" },
                    (total as f32 * 1.5 / 1000.0).ceil()
                ),
            };
            ui.label(RichText::new(hint).size(12.0).color(DIM));
        });
        if changed {
            self.save();
            self.recheck_servers();
        }

        // Editor
        let mut rui = ui.new_child(egui::UiBuilder::new().max_rect(right).layout(egui::Layout::top_down(egui::Align::LEFT)));
        egui::Frame::new().fill(PANEL).stroke(Stroke::new(1.0, BORDER)).corner_radius(20).inner_margin(22).show(&mut rui, |ui| {
            ui.set_width(ASIDE_W - 46.0);
            ui.set_min_height(right.height() - 46.0);
            self.destination_editor(ui);
        });
    }

    fn destination_editor(&mut self, ui: &mut egui::Ui) {
        let i = self.dest_sel.min(self.cfg.destinations.len() - 1);
        let q = self.cfg.quality;
        let platform = self.cfg.destinations[i].platform;
        ui.spacing_mut().item_spacing.y = 4.0;
        ui.horizontal(|ui| {
            badge(ui, platform, 32.0);
            ui.add_space(4.0);
            ui.label(RichText::new(platform.name()).font(heading(20.0)).color(TEXT));
        });
        ui.add_space(14.0);

        let mut changed = false;
        field_label(ui, "Server");
        match platform.fixed_server() {
            Some(server) => {
                egui::Frame::new().fill(BG).stroke(Stroke::new(1.0, BORDER)).corner_radius(12).inner_margin(egui::Margin::symmetric(14, 12)).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.add(egui::Label::new(RichText::new(server).size(13.0).color(MUTED)).truncate());
                });
                ui.label(RichText::new("Set automatically").size(12.0).color(DIM));
            }
            None => {
                let hint = if platform == Platform::Kick { "rtmps://…live-video.net/app/" } else { "rtmp://your.server/live/" };
                let d = &mut self.cfg.destinations[i];
                if ui.add(field(&mut d.server, hint).desired_width(f32::INFINITY)).changed() {
                    changed = true;
                }
                let t = d.server.trim();
                let bad = !t.is_empty() && !(t.starts_with("rtmp://") || t.starts_with("rtmps://"));
                let (msg, c) = if bad {
                    ("Must start with rtmp:// or rtmps://", WARN)
                } else if platform == Platform::Kick {
                    ("Kick calls this the Stream URL", DIM)
                } else {
                    ("Any RTMP or RTMPS address", DIM)
                };
                ui.label(RichText::new(msg).size(12.0).color(c));
            }
        }
        ui.add_space(12.0);

        field_label(ui, if platform == Platform::Custom { "Stream key (optional)" } else { "Stream key" });
        let show_key = self.show_key;
        let mut toggle = false;
        egui::Frame::new().fill(BG).stroke(Stroke::new(1.0, FIELD_BORDER)).corner_radius(12).inner_margin(egui::Margin { left: 4, right: 4, top: 2, bottom: 2 }).show(ui, |ui| {
            ui.horizontal(|ui| {
                let edit = egui::TextEdit::singleline(&mut self.cfg.destinations[i].key)
                    .id(egui::Id::unique(("lb-key", i)))
                    .hint_text("Paste your stream key")
                    .password(!show_key)
                    .frame(egui::Frame::NONE)
                    .margin(egui::Margin::symmetric(10, 10))
                    .font(FontId::proportional(14.0))
                    .desired_width(ui.available_width() - 40.0);
                if ui.add(edit).changed() {
                    changed = true;
                }
                let (r, resp) = ui.allocate_exact_size(Vec2::splat(32.0), Sense::click());
                let resp = resp.on_hover_text(if show_key { "Hide key" } else { "Show key" });
                if resp.hovered() {
                    ui.painter().rect_filled(r, 8.0, RAISED);
                }
                eye_icon(ui.painter(), r.center(), MUTED, !show_key);
                if resp.clicked() {
                    toggle = true;
                }
            });
        });
        if toggle {
            self.show_key = !self.show_key;
        }
        ui.label(RichText::new(platform.key_help()).size(12.0).color(DIM));
        ui.add_space(14.0);

        if changed {
            let live = self.live;
            let d = &mut self.cfg.destinations[i];
            // A destination switches itself on once it's set up, and off if it no longer is.
            if !d.ready() {
                d.enabled = false;
            } else if !live && !d.enabled && !d.key.trim().is_empty() {
                d.enabled = true;
            }
            self.dest_test_result = None;
            self.save();
            self.recheck_servers();
        }

        let d = self.cfg.destinations[i].clone();
        let (w, h) = q.size();
        let rate = d.kbps(q);
        let capped = d.kbps_override == 0 && platform.max_kbps().is_some_and(|m| m < q.upload_bitrate_kbps());
        let mut rate_changed = false;
        egui::Frame::new().fill(BG).stroke(Stroke::new(1.0, BORDER)).corner_radius(14).inner_margin(14).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 3.0;
            ui.label(RichText::new("Sent to this platform").size(12.0).strong().color(LABEL));
            ui.label(RichText::new(format!("{w}×{h} · {} fps · {:.1} Mbps", q.fps(), rate as f32 / 1000.0)).font(heading(16.0)).color(TEXT));
            let note = if capped {
                format!("Capped at {}'s {:.0} Mbps limit", platform.short(), rate as f32 / 1000.0)
            } else if d.kbps_override > 0 {
                "Your own bitrate".to_string()
            } else {
                "Follows your Quality setting".to_string()
            };
            ui.label(RichText::new(note).size(12.0).color(DIM));
            ui.add_space(4.0);
            let dest = &mut self.cfg.destinations[i];
            let mut own = dest.kbps_override > 0;
            if switch_row(ui, "Choose the bitrate myself", &mut own, !self.live) {
                dest.kbps_override = if own { rate } else { 0 };
                rate_changed = true;
            }
            if dest.kbps_override > 0 {
                ui.spacing_mut().slider_width = ui.available_width() - 8.0;
                let r = dest.kbps_range();
                let slider = egui::Slider::new(&mut dest.kbps_override, r).step_by(250.0).show_value(false);
                rate_changed |= ui.add_enabled(!self.live, slider).changed();
                let hint = if self.live { "Bitrate changes apply next time you go live." } else { "More is sharper but needs more upload. Leave room: use about two thirds of your upload speed." };
                ui.label(RichText::new(hint).size(12.0).color(DIM));
            }
        });
        if rate_changed {
            self.settings_dirty = true;
        }
        ui.add_space(12.0);

        let testing = self.dest_test.is_some();
        ui.horizontal(|ui| {
            let button = egui::Button::new(RichText::new(if testing { "Testing…" } else { "Test connection" }).size(13.0).color(LABEL))
                .fill(Color32::TRANSPARENT)
                .stroke(Stroke::new(1.0, FIELD_BORDER))
                .corner_radius(255)
                .min_size(Vec2::new(0.0, 36.0));
            if ui.add_enabled(d.ready() && !testing, button).clicked() {
                if let Some(url) = d.url() {
                    self.dest_test_result = None;
                    self.dest_test = Some(spawn_task(&self.hub.ctx, move || reach(&url)));
                }
            }
            if let Some((ti, res)) = &self.dest_test_result {
                if *ti == i {
                    let (t, c) = match res {
                        Ok(()) => ("Server reachable".to_string(), OK_GREEN),
                        Err(e) => (format!("Can't reach it: {e}"), WARN),
                    };
                    ui.add(egui::Label::new(RichText::new(t).size(12.0).color(c)).truncate());
                }
            }
        });
        ui.label(RichText::new("Checks the server answers. The key itself is checked when you go live.").size(11.0).color(DIM));
    }

    // --------------------------------------------------------------- consoles

    /// Network scans (every 8 s while not live) and wake-ups in progress.
    fn poll_consoles(&mut self) {
        if let Some(r) = take_task(&mut self.scan_task) {
            self.found = r.unwrap_or_default();
            self.scanned_once = true;
            // A PS5 that got a new IP from the router is found again by its id.
            let mut changed = false;
            for c in self.cfg.consoles.iter_mut() {
                if let Some(f) = self.found.iter().find(|f| c.is(&f.host_id, &f.host_name, &f.ip)) {
                    if c.ip != f.ip {
                        self.hub.push_log(format!("{} moved to {} (was {})", c.label(), f.ip, c.ip));
                        c.ip = f.ip.clone();
                        changed = true;
                    }
                    if c.host_id.is_empty() && !f.host_id.is_empty() {
                        c.host_id = f.host_id.clone();
                        changed = true;
                    }
                }
            }
            if changed {
                self.save();
            }
        }
        let quiet = !self.live && self.session.is_none() && self.waking.is_none();
        if quiet && self.scan_task.is_none() && self.last_scan.is_none_or(|t| t.elapsed() > Duration::from_secs(8)) {
            self.last_scan = Some(Instant::now());
            let known: Vec<String> = self.cfg.consoles.iter().map(|c| c.ip.clone()).collect();
            self.scan_task = Some(spawn_task(&self.hub.ctx, move || Ok(discovery::scan(&known, Duration::from_millis(1500)))));
        }

        let done = self.waking.as_mut().and_then(|w| take_task(&mut Some(w.task.clone())).map(|r| (w.console, r)));
        if let Some((i, r)) = done {
            self.waking = None;
            match r {
                Ok(()) => {
                    self.hub.push_log("Console is awake; connecting".into());
                    self.cfg.selected = i;
                    self.connect();
                }
                Err(e) if e == "cancelled" => {}
                Err(e) => self.error = Some(e),
            }
            self.last_scan = None;
        }
    }

    fn console_state(&self, i: usize) -> ConsoleState {
        if i == self.cfg.selected && self.session.is_some() {
            return match self.conn() {
                Conn::Connected => ConsoleState::Connected,
                _ => ConsoleState::Connecting,
            };
        }
        if let Some(w) = self.waking.as_ref().filter(|w| w.console == i) {
            return ConsoleState::Waking(w.since.elapsed().as_secs());
        }
        let Some(c) = self.cfg.consoles.get(i) else { return ConsoleState::Offline };
        match self.found.iter().find(|f| c.is(&f.host_id, &f.host_name, &f.ip)) {
            Some(f) if f.state == discovery::State::Ready => ConsoleState::Ready(f.running_app.clone()),
            Some(_) => ConsoleState::Standby,
            None if !self.scanned_once => ConsoleState::Checking,
            None => ConsoleState::Offline,
        }
    }

    fn state_text(st: &ConsoleState) -> (String, Color32) {
        match st {
            ConsoleState::Checking => ("Checking…".into(), DIM),
            ConsoleState::Ready(Some(app)) => (format!("Ready · playing {app}"), OK_GREEN),
            ConsoleState::Ready(None) => ("Ready".into(), OK_GREEN),
            ConsoleState::Standby => ("Rest mode".into(), WARN),
            ConsoleState::Offline => ("Not found on the network".into(), DIM),
            ConsoleState::Waking(s) => (format!("Waking up · {s} s"), WARN),
            ConsoleState::Connecting => ("Connecting…".into(), WARN),
            ConsoleState::Connected => ("Connected".into(), OK_GREEN),
        }
    }

    /// Connects to console `i`, waking it first if it's in rest mode.
    fn connect_console(&mut self, i: usize) {
        if i >= self.cfg.consoles.len() {
            return;
        }
        self.cfg.selected = i;
        self.save();
        self.screen = Screen::Main;
        if self.console_state(i) == ConsoleState::Standby {
            self.start_wake(i);
        } else {
            self.connect();
        }
    }

    fn start_wake(&mut self, i: usize) {
        let c = self.cfg.consoles[i].clone();
        let Some(cred) = c.wake_credential() else {
            self.error = Some("This console's pairing can't wake it. Turn it on with the controller, then press Connect.".into());
            return;
        };
        self.error = None;
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let log = self.hub.clone();
        let task = spawn_task(&self.hub.ctx, move || {
            let start = Instant::now();
            let mut last_wake: Option<Instant> = None;
            log.push_log(format!("Waking {} at {}", c.label(), c.ip));
            while start.elapsed() < Duration::from_secs(90) {
                if stop.load(Ordering::Relaxed) {
                    anyhow::bail!("cancelled");
                }
                if last_wake.is_none_or(|t| t.elapsed() > Duration::from_secs(10)) {
                    discovery::wake(&c.ip, cred, !c.ps4)?;
                    last_wake = Some(Instant::now());
                }
                if discovery::probe(&c.ip, !c.ps4).is_some_and(|f| f.state == discovery::State::Ready) {
                    log.push_log(format!("{} woke up after {} s", c.label(), start.elapsed().as_secs()));
                    // Remote Play takes a few more seconds than discovery to be ready
                    // (connecting at once gets "not ready", login state 0x2).
                    for _ in 0..16 {
                        if stop.load(Ordering::Relaxed) {
                            anyhow::bail!("cancelled");
                        }
                        std::thread::sleep(Duration::from_millis(500));
                    }
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(1500));
            }
            let m = c.model();
            anyhow::bail!(
                "The {m} didn't wake up. On the {m}, turn on Stay Connected to the Internet and Enable Turning On {m} \
                 from Network in its power saving settings, or turn it on with the controller."
            )
        });
        self.waking = Some(Waking { console: i, since: Instant::now(), task, cancel });
    }

    fn cancel_wake(&mut self) {
        if let Some(w) = self.waking.take() {
            w.cancel.store(true, Ordering::Relaxed);
        }
    }

    fn start_pairing(&mut self, ip: Option<String>) {
        self.cfg.ps5_ip = ip.unwrap_or_default();
        self.pin.clear();
        self.pair_msg = None;
        self.screen = Screen::Pairing;
    }

    fn ago(unix: u64) -> String {
        if unix == 0 {
            return "never used".into();
        }
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        match now.saturating_sub(unix) / 86_400 {
            0 => "last used today".into(),
            1 => "last used yesterday".into(),
            d => format!("last used {d} days ago"),
        }
    }

    /// The selected console on the Stream screen, with a link to change it.
    /// Where the picture comes from: a console, a capture card or a screen.
    fn source_card(&mut self, ui: &mut egui::Ui, busy: bool) {
        let kinds = config::SourceKind::ALL;
        let labels: Vec<&str> = kinds.iter().map(|k| k.label()).collect();
        let cur = kinds.iter().position(|k| *k == self.cfg.source.kind).unwrap_or(0);
        if busy || self.waking.is_some() {
            if self.cfg.source.kind != config::SourceKind::Console {
                field_label(ui, "Video from");
                let what = crate::source::describe(&self.cfg.source);
                ui.label(RichText::new(format!("{} · {what}", self.cfg.source.kind.label())).size(14.0).color(TEXT));
                return;
            }
        } else {
            field_label(ui, "Video from");
            if let Some(i) = segmented(ui, &labels, cur, true) {
                self.cfg.source.kind = kinds[i];
                self.save();
            }
            ui.add_space(8.0);
        }
        let mut dirty = false;
        match self.cfg.source.kind {
            config::SourceKind::Console => return self.console_card(ui, busy),
            config::SourceKind::Capture => {
                field_label(ui, "Capture card");
                let cams = self.studio.devices.as_ref().map(|d| d.cameras.as_slice());
                dirty |= device_picker(ui, "src-video", &mut self.cfg.source.device, cams, "Choose your capture card");
            }
            config::SourceKind::Screen => {
                field_label(ui, "Screen");
                let labels = ["1", "2", "3", "4"];
                let cur = (self.cfg.source.screen as usize).min(3);
                if let Some(i) = segmented(ui, &labels, cur, true) {
                    self.cfg.source.screen = i as u32;
                    dirty = true;
                }
            }
        }
        field_label(ui, "Game sound");
        let mics = self.studio.devices.as_ref().map(|d| d.mics.as_slice());
        let before = self.cfg.source.audio.clone();
        dirty |= device_picker(ui, "src-audio", &mut self.cfg.source.audio, mics, "No sound");
        if !before.is_empty() && ui.add(egui::Label::new(RichText::new("No sound").size(12.0).color(ACCENT)).sense(Sense::click())).clicked() {
            self.cfg.source.audio.clear();
            dirty = true;
        }
        let hint = if self.cfg.source.kind == config::SourceKind::Capture {
            "Any console or PC through a capture card. For its sound, pick the card's audio device."
        } else {
            "For the computer's sound, pick Stereo Mix or VB-Cable."
        };
        ui.label(RichText::new(hint).size(12.0).color(DIM));
        if dirty {
            self.save();
        }
    }

    fn console_card(&mut self, ui: &mut egui::Ui, busy: bool) {
        let Some(c) = self.cfg.console().cloned() else { return };
        let (status, dot) = Self::state_text(&self.console_state(self.cfg.selected));
        let mut open = false;
        ui.horizontal(|ui| {
            field_label(ui, "Console");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if !busy && self.waking.is_none() {
                    let label = if self.cfg.consoles.len() > 1 { "Change" } else { "Manage" };
                    open = link_button(ui, label).clicked();
                }
            });
        });
        egui::Frame::new().fill(BG).stroke(Stroke::new(1.0, BORDER)).corner_radius(14).inner_margin(egui::Margin::symmetric(12, 10)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let (r, _) = ui.allocate_exact_size(Vec2::splat(32.0), Sense::hover());
                ui.painter().rect_filled(r, 9.0, RAISED);
                console_icon(ui.painter(), r.center(), 32.0, c.ps4, MUTED);
                ui.add_space(4.0);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.label(RichText::new(c.label()).size(14.0).strong().color(TEXT));
                    ui.horizontal(|ui| {
                        let (d, _) = ui.allocate_exact_size(Vec2::splat(8.0), Sense::hover());
                        ui.painter().circle_filled(d.center(), 3.5, dot);
                        ui.add(egui::Label::new(RichText::new(format!("{} · {status}", c.ip)).size(12.0).color(MUTED)).truncate());
                    });
                });
            });
        });
        if open {
            self.screen = Screen::Consoles;
        }
    }

    fn consoles_screen(&mut self, ui: &mut egui::Ui) {
        let busy = self.live || self.session.is_some() || self.waking.is_some();
        let mut add = false;
        self.header(ui, "Console", "Pick the console you want to stream from.", |ui| {
            if pill_button(ui, "+ Add a console").clicked() {
                add = true;
            }
            if self.scan_task.is_some() {
                ui.add_space(6.0);
                ui.label(RichText::new("Searching your network…").size(12.0).color(DIM));
            }
        });
        if add {
            self.start_pairing(None);
            return;
        }
        ui.add_space(20.0);
        if let Some(err) = self.error.clone() {
            if banner(ui, &err, true) {
                self.error = None;
            }
            ui.add_space(12.0);
        }

        let avail = ui.available_rect_before_wrap();
        let left = Rect::from_min_max(avail.min, Pos2::new(avail.right() - ASIDE_W - 20.0, avail.bottom()));
        let right = Rect::from_min_max(Pos2::new(avail.right() - ASIDE_W, avail.top()), avail.max);
        let mut lui = ui.new_child(egui::UiBuilder::new().max_rect(left).layout(egui::Layout::top_down(egui::Align::LEFT)));
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(&mut lui, |ui| {
            ui.horizontal(|ui| {
                field_label(ui, "Your consoles");
                ui.label(RichText::new(format!("{} paired", self.cfg.consoles.len())).size(12.0).color(DIM));
            });
            ui.add_space(4.0);

            enum Act {
                Select(usize),
                Connect(usize),
                Disconnect,
                Retry,
                Rename(usize),
                SaveName,
                AskRemove(usize),
                Remove(usize),
                KeepIt,
            }
            let mut act = None;
            for i in 0..self.cfg.consoles.len() {
                let c = self.cfg.consoles[i].clone();
                let st = self.console_state(i);
                let (status, dot) = Self::state_text(&st);
                let sel = i == self.cfg.selected;
                let card = egui::Id::unique(("lb-console", i));
                if !busy && !sel && self.renaming.is_none() && card_clicked(ui, card) {
                    act = Some(Act::Select(i));
                }
                let resp = egui::Frame::new()
                    .fill(if sel { RAISED } else { PANEL })
                    .stroke(Stroke::new(1.0, if sel { FIELD_BORDER } else { BORDER }))
                    .corner_radius(16)
                    .inner_margin(egui::Margin::symmetric(16, 14))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.style_mut().interaction.selectable_labels = false; // clicks go to the card
                        if self.confirm_remove == Some(i) {
                            ui.horizontal(|ui| {
                                ui.vertical(|ui| {
                                    ui.label(RichText::new(format!("Remove {}?", c.label())).size(15.0).strong().color(TEXT));
                                    ui.label(RichText::new("You'd need the console's pairing code to add it again.").size(12.0).color(MUTED));
                                });
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if pill_button(ui, "Keep it").clicked() {
                                        act = Some(Act::KeepIt);
                                    }
                                    let b = egui::Button::new(RichText::new("Remove").size(13.0).color(RED_SOFT))
                                        .fill(RED_BG)
                                        .stroke(Stroke::new(1.0, RED_BORDER))
                                        .corner_radius(255)
                                        .min_size(Vec2::new(0.0, 36.0));
                                    if ui.add(b).clicked() {
                                        act = Some(Act::Remove(i));
                                    }
                                });
                            });
                            return;
                        }
                        ui.horizontal(|ui| {
                            let (r, _) = ui.allocate_exact_size(Vec2::splat(44.0), Sense::hover());
                            ui.painter().rect_filled(r, 12.0, if sel { PANEL } else { RAISED });
                            console_icon(ui.painter(), r.center(), 44.0, c.ps4, if sel { ACCENT } else { MUTED });
                            ui.add_space(6.0);
                            ui.vertical(|ui| {
                                ui.set_max_width(ui.available_width() - 210.0);
                                ui.spacing_mut().item_spacing.y = 3.0;
                                match &mut self.renaming {
                                    Some((ri, name)) if *ri == i => {
                                        let r = ui.add(field(name, c.nickname.as_str()).desired_width(220.0));
                                        r.request_focus();
                                        if r.lost_focus() {
                                            act = Some(Act::SaveName);
                                        }
                                    }
                                    _ => {
                                        ui.horizontal(|ui| {
                                            ui.label(RichText::new(c.label()).size(15.0).strong().color(TEXT));
                                            if sel {
                                                ui.label(RichText::new("Selected").size(11.0).strong().color(ACCENT));
                                            }
                                        });
                                    }
                                }
                                let named = if !c.name.trim().is_empty() && c.name.trim() != c.nickname { format!("{} · ", c.nickname) } else { String::new() };
                                ui.add(egui::Label::new(RichText::new(format!("{} · {named}{} · {}", c.model(), c.ip, Self::ago(c.last_used))).size(12.0).color(DIM)).truncate());
                                ui.horizontal(|ui| {
                                    let (d, _) = ui.allocate_exact_size(Vec2::splat(8.0), Sense::hover());
                                    ui.painter().circle_filled(d.center(), 3.5, dot);
                                    ui.add(egui::Label::new(RichText::new(&status).size(12.0).color(MUTED)).truncate());
                                });
                            });
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.menu_button(RichText::new("⋯").size(18.0).color(MUTED), |ui| {
                                    if ui.button("Rename").clicked() {
                                        act = Some(Act::Rename(i));
                                    }
                                    if ui.add_enabled(!(sel && busy), egui::Button::new("Remove…")).clicked() {
                                        act = Some(Act::AskRemove(i));
                                    }
                                });
                                ui.add_space(4.0);
                                let (label, enabled, a) = match st {
                                    ConsoleState::Connected | ConsoleState::Connecting if !self.live => ("Disconnect", true, Act::Disconnect),
                                    ConsoleState::Connected | ConsoleState::Connecting => ("Live", false, Act::Disconnect),
                                    ConsoleState::Waking(_) => ("Waking…", false, Act::Disconnect),
                                    ConsoleState::Standby => ("Wake & connect", !busy, Act::Connect(i)),
                                    ConsoleState::Offline => ("Search again", self.scan_task.is_none(), Act::Retry),
                                    _ => ("Connect", !busy, Act::Connect(i)),
                                };
                                let b = egui::Button::new(RichText::new(label).size(13.0).strong().color(if enabled { BG } else { DIM }))
                                    .fill(if enabled { if label == "Disconnect" || label == "Search again" { LABEL } else { ACCENT } } else { RAISED })
                                    .corner_radius(255)
                                    .min_size(Vec2::new(0.0, 36.0));
                                let r = ui.add_enabled(enabled, b);
                                let r = if !enabled && busy && !sel { r.on_disabled_hover_text("Disconnect the current console first") } else { r };
                                if r.clicked() {
                                    act = Some(a);
                                }
                            });
                        });
                    })
                    .response;
                card_placed(ui, card, resp.rect);
                ui.add_space(8.0);
            }

            match act {
                Some(Act::Select(i)) => {
                    self.cfg.selected = i;
                    self.save();
                }
                Some(Act::Connect(i)) => self.connect_console(i),
                Some(Act::Disconnect) => self.disconnect(),
                Some(Act::Retry) => self.last_scan = None,
                Some(Act::Rename(i)) => self.renaming = Some((i, self.cfg.consoles[i].label().to_string())),
                Some(Act::SaveName) => {
                    if let Some((i, name)) = self.renaming.take() {
                        if let Some(c) = self.cfg.consoles.get_mut(i) {
                            c.name = if name.trim() == c.nickname { String::new() } else { name.trim().to_string() };
                        }
                        self.save();
                    }
                }
                Some(Act::AskRemove(i)) => self.confirm_remove = Some(i),
                Some(Act::Remove(i)) => {
                    self.confirm_remove = None;
                    let name = self.cfg.consoles[i].label().to_string();
                    self.cfg.remove_console(i);
                    self.save();
                    self.hub.push_log(format!("Removed {name}"));
                    if self.cfg.consoles.is_empty() {
                        self.start_pairing(None);
                    }
                }
                Some(Act::KeepIt) => self.confirm_remove = None,
                None => {}
            }

            // PS5s on the network that aren't paired yet.
            let unpaired: Vec<Found> = self
                .found
                .iter()
                .filter(|f| !self.cfg.consoles.iter().any(|c| c.is(&f.host_id, &f.host_name, &f.ip)))
                .cloned()
                .collect();
            ui.add_space(12.0);
            field_label(ui, "Found on your network");
            ui.add_space(2.0);
            if unpaired.is_empty() {
                let t = if self.scanned_once { "No other console found. Use Add a console to pair one by its IP address." } else { "Searching…" };
                ui.label(RichText::new(t).size(12.0).color(DIM));
            }
            let mut pair = None;
            for f in &unpaired {
                egui::Frame::new().fill(BG).stroke(Stroke::new(1.0, BORDER)).corner_radius(14).inner_margin(egui::Margin::symmetric(14, 10)).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            ui.label(RichText::new(&f.host_name).size(14.0).strong().color(TEXT));
                            let st = if f.state == discovery::State::Ready { "Ready" } else { "Rest mode" };
                            let m = if f.ps5 { "PS5" } else { "PS4" };
                            ui.label(RichText::new(format!("{m} · {} · {st} · not paired yet", f.ip)).size(12.0).color(DIM));
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if pill_button(ui, "Pair").clicked() {
                                pair = Some((f.ip.clone(), !f.ps5));
                            }
                        });
                    });
                });
                ui.add_space(6.0);
            }
            if let Some((ip, ps4)) = pair {
                self.start_pairing(Some(ip));
                self.pair_ps4 = ps4;
            }
        });

        // Account and tips
        let mut rui = ui.new_child(egui::UiBuilder::new().max_rect(right).layout(egui::Layout::top_down(egui::Align::LEFT)));
        egui::Frame::new().fill(PANEL).stroke(Stroke::new(1.0, BORDER)).corner_radius(20).inner_margin(22).show(&mut rui, |ui| {
            ui.set_width(ASIDE_W - 46.0);
            ui.set_min_height(right.height() - 46.0);
            ui.spacing_mut().item_spacing.y = 6.0;
            ui.label(RichText::new("PSN account").font(heading(18.0)).color(TEXT));
            let have = self.cfg.account_id().is_ok();
            ui.horizontal(|ui| {
                let (t, c) = if have { ("Account ID saved · used for all consoles", OK_GREEN) } else { ("No account ID yet", WARN) };
                ui.label(RichText::new(t).size(12.0).color(c));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if link_button(ui, "Change").clicked() {
                        self.redo_sign_in = true;
                        self.screen = Screen::Pairing;
                    }
                });
            });
            ui.label(RichText::new("Each console must have this PSN account as one of its users.").size(12.0).color(DIM));
            ui.add_space(16.0);
            ui.label(RichText::new("Waking from rest mode").font(heading(18.0)).color(TEXT));
            ui.label(
                RichText::new(
                    "ConsoleCast can turn on a console in rest mode. Turn on Stay Connected to the Internet and Enable Turning On \
                     from Network in Features Available in Rest Mode: on a PS5 under Settings → System → Power Saving, \
                     on a PS4 under Settings → Power Saving Settings.",
                )
                .size(12.0)
                .color(MUTED),
            );
            ui.add_space(16.0);
            ui.label(RichText::new("IP addresses").font(heading(18.0)).color(TEXT));
            ui.label(
                RichText::new("If your router gives a console a new IP address, ConsoleCast finds it on the network and updates it for you.")
                    .size(12.0)
                    .color(MUTED),
            );
        });
    }

    // ---------------------------------------------------------------- pairing

    fn pairing_screen(&mut self, ui: &mut egui::Ui) {
        let have_id = config::decode_account_id(&self.account_input).is_ok();
        let paired = !self.cfg.consoles.is_empty();
        let step = if !have_id || self.redo_sign_in { 1 } else { 2 };

        if paired {
            self.header(ui, "Add a console", "Pair another PS5 or PS4. Your saved ones stay as they are.", |_| {});
        } else {
            self.header(ui, "Link your console", "One-time setup. Takes about two minutes.", |_| {});
        }
        ui.add_space(22.0);

        // Step cards
        let w = ui.available_width();
        let cw = (w - 24.0) / 3.0;
        let steps = [
            ("PlayStation sign-in", if have_id { "Account ID saved" } else { "Sign in once" }, if have_id && step != 1 { 0 } else if step == 1 { 1 } else { 2 }),
            ("Link your console", "IP address and pairing code", if paired && step != 2 { 0 } else if step == 2 { 1 } else { 2 }),
            ("Stream keys", "Add them under Platforms", 2),
        ];
        let mut clicked_step = None;
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 12.0;
            for (i, (title, sub, state)) in steps.iter().enumerate() {
                // state: 0 = done, 1 = current, 2 = upcoming
                let (fill, border) = match state {
                    1 => (PANEL, ACCENT),
                    0 => (PANEL, BORDER),
                    _ => (BG, BORDER),
                };
                let resp = egui::Frame::new().fill(fill).stroke(Stroke::new(1.0, border)).corner_radius(16).inner_margin(egui::Margin::symmetric(16, 14)).show(ui, |ui| {
                    ui.set_width(cw - 34.0);
                    ui.horizontal(|ui| {
                        let (r, _) = ui.allocate_exact_size(Vec2::splat(32.0), Sense::hover());
                        match state {
                            0 => {
                                ui.painter().rect_filled(r, 10.0, OK_BG);
                                check_icon(ui.painter(), r.center(), OK_GREEN, 6.0, 2.2);
                            }
                            1 => {
                                ui.painter().rect_filled(r, 10.0, ACCENT);
                                ui.painter().text(r.center(), Align2::CENTER_CENTER, (i + 1).to_string(), heading(15.0), BG);
                            }
                            _ => {
                                ui.painter().rect_stroke(r, 10.0, Stroke::new(1.0, FIELD_BORDER), StrokeKind::Inside);
                                ui.painter().text(r.center(), Align2::CENTER_CENTER, (i + 1).to_string(), heading(15.0), MUTED);
                            }
                        }
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            ui.label(RichText::new(*title).size(14.0).strong().color(if *state == 2 { LABEL } else { TEXT }));
                            ui.label(RichText::new(*sub).size(12.0).color(MUTED));
                        });
                    });
                });
                if i == 0 && have_id && resp.response.interact(Sense::click()).on_hover_text("Sign in again").clicked() {
                    clicked_step = Some(1);
                }
            }
        });
        if clicked_step == Some(1) {
            self.redo_sign_in = true;
        }
        ui.add_space(22.0);

        let avail = ui.available_rect_before_wrap();
        let mut cui = ui.new_child(egui::UiBuilder::new().max_rect(avail).layout(egui::Layout::top_down(egui::Align::LEFT)));
        egui::Frame::new().fill(PANEL).stroke(Stroke::new(1.0, BORDER)).corner_radius(20).inner_margin(28).show(&mut cui, |ui| {
            ui.set_width(avail.width() - 58.0);
            ui.set_min_height(avail.height() - 58.0);
            let col = (ui.available_width() - 28.0) / 2.0;
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 28.0;
                ui.allocate_ui_with_layout(Vec2::new(col, ui.available_height()), egui::Layout::top_down(egui::Align::LEFT), |ui| {
                    ui.set_width(col);
                    if step == 1 { self.sign_in_info(ui) } else { self.ps5_info(ui) }
                });
                ui.allocate_ui_with_layout(Vec2::new(col, ui.available_height()), egui::Layout::top_down(egui::Align::LEFT), |ui| {
                    ui.set_width(col);
                    if step == 1 { self.sign_in_form(ui) } else { self.pair_form(ui, paired) }
                });
            });
        });
    }

    fn sign_in_info(&self, ui: &mut egui::Ui) {
        ui.spacing_mut().item_spacing.y = 12.0;
        let (title, text, steps): (&str, &str, &[&str]) = if self.sign_in_browser {
            (
                "Sign in with your browser",
                "Sony's page opens in your browser. After you sign in, copy the address of the page you land on and paste it here.",
                &["Open sign-in", "Sign in", "Copy the address", "Paste it here"],
            )
        } else {
            (
                "Sign in to PlayStation",
                "This lets ConsoleCast pair with your PS5 or PS4. Sony's sign-in page opens in a small window. \
                 When you're done, it closes by itself.",
                &[],
            )
        };
        ui.label(RichText::new(title).font(heading(20.0)).color(TEXT));
        ui.label(RichText::new(text).size(14.0).color(MUTED));
        if !steps.is_empty() {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                for s in steps {
                    path_chip(ui, s);
                }
            });
        }
        lock_note(ui, "ConsoleCast never reads or saves your password.");
    }

    fn sign_in_form(&mut self, ui: &mut egui::Ui) {
        ui.spacing_mut().item_spacing.y = 8.0;
        let busy = self.account_task.is_some();
        if self.sign_in_browser {
            self.browser_form(ui, busy);
        } else {
            self.window_form(ui, busy);
        }
    }

    /// Signing in through our own window.
    fn window_form(&mut self, ui: &mut egui::Ui, busy: bool) {
        if let Some(note) = self.sign_in_note.clone() {
            note_box(ui, &note);
            ui.add_space(4.0);
        }
        let open = self.sign_in.is_some();
        let label = match (busy, open) {
            (true, _) => "Finishing sign-in…",
            (_, true) => "Waiting for you to sign in…",
            _ if self.sign_in_note.is_some() => "Try again",
            _ => "Sign in to PlayStation",
        };
        if big_button(ui, Vec2::new(ui.available_width(), 52.0), label, ACCENT, BG, None, !busy && !open).clicked() {
            self.open_sign_in(ui.ctx());
        }
        if open {
            ui.label(RichText::new("Sony's page is open in its own window. If you don't see it, look behind this one.").size(12.0).color(MUTED));
        }
        ui.add_space(4.0);
        if !busy {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 18.0;
                if link_button(ui, "Use my browser instead").clicked() {
                    self.sign_in = None;
                    self.sign_in_note = None;
                    self.sign_in_browser = true;
                }
                if open && link_button(ui, "Cancel").clicked() {
                    self.sign_in = None;
                }
            });
        }
        self.account_id_field(ui);
        self.pair_message(ui);
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Center), |ui| self.keep_account(ui));
    }

    /// The backup: sign in with a browser, and paste the address.
    fn browser_form(&mut self, ui: &mut egui::Ui, busy: bool) {
        if let Some(note) = self.sign_in_note.clone() {
            note_box(ui, &note);
            ui.add_space(4.0);
        }
        if big_button(ui, Vec2::new(ui.available_width(), 48.0), "Open sign-in in my browser", RAISED, TEXT, None, true).clicked() {
            let _ = open::that(psn::login_url());
        }
        ui.add_space(10.0);
        field_label(ui, "Address of the page you land on");
        ui.add(field(&mut self.redirect_input, "https://remoteplay.dl.playstation.net/…").desired_width(f32::INFINITY));
        ui.label(RichText::new("It starts with remoteplay.dl.playstation.net").size(12.0).color(DIM));
        ui.add_space(4.0);
        if !busy && link_button(ui, "Back to the sign-in window").clicked() {
            self.sign_in_browser = false;
            self.sign_in_note = None;
        }
        self.account_id_field(ui);
        self.pair_message(ui);
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Center), |ui| {
            let label = if busy { "Checking…" } else { "Finish sign-in" };
            let can = !busy && !self.redirect_input.trim().is_empty();
            if big_button(ui, Vec2::new(ui.available_width(), 52.0), label, ACCENT, BG, None, can).clicked() {
                let input = self.redirect_input.clone();
                self.look_up_account(ui.ctx(), input);
            }
            self.keep_account(ui);
        });
    }

    fn account_id_field(&mut self, ui: &mut egui::Ui) {
        egui::CollapsingHeader::new(RichText::new("I already have my account ID").size(12.0).color(MUTED)).default_open(false).show(ui, |ui| {
            if ui.add(field(&mut self.account_input, "Base64, e.g. AbCdEfGhIjk=").desired_width(f32::INFINITY)).changed()
                && config::decode_account_id(&self.account_input).is_ok()
            {
                self.cfg.psn_account_id = self.account_input.trim().to_string();
                self.sign_in = None;
                self.save();
            }
        });
    }

    /// When signing in again: a way back to the account that's already saved.
    fn keep_account(&mut self, ui: &mut egui::Ui) {
        if self.redo_sign_in && config::decode_account_id(&self.account_input).is_ok() {
            ui.add_space(6.0);
            if pill_button(ui, "Keep my saved account").clicked() {
                self.redo_sign_in = false;
                self.sign_in = None;
                self.sign_in_browser = false;
                self.sign_in_note = None;
            }
        }
    }

    fn open_sign_in(&mut self, ctx: &egui::Context) {
        self.pair_msg = None;
        self.sign_in_note = None;
        let center = ctx.input(|i| {
            let r = i.viewport().outer_rect?;
            let c = r.center() * i.pixels_per_point;
            Some((c.x as i32, c.y as i32))
        });
        let c2 = ctx.clone();
        match signin::SignIn::open(&psn::login_url(), center, move || c2.request_repaint()) {
            Ok(s) => self.sign_in = Some(s),
            Err(e) => self.sign_in_ended(ctx, signin::Outcome::Failed(format!("{e:#}"))),
        }
    }

    fn sign_in_ended(&mut self, ctx: &egui::Context, outcome: signin::Outcome) {
        use signin::Outcome;
        // Back to ConsoleCast, which may be behind other windows by now.
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        match outcome {
            // Sony also sends people here when they back out of its page.
            Outcome::Landed(url) if !psn::has_code(&url) => {
                self.sign_in_note = Some("The sign-in wasn't finished. Try again, or sign in with your browser.".into());
            }
            Outcome::Landed(url) => self.look_up_account(ctx, url),
            Outcome::Closed => {
                self.sign_in_note = Some("The window closed before you finished signing in. Try again, or sign in with your browser.".into());
            }
            Outcome::Browser => {
                self.sign_in_note = None;
                self.sign_in_browser = true;
            }
            Outcome::Failed(e) => {
                self.sign_in_browser = true;
                self.sign_in_note = Some(format!("The sign-in window couldn't open, so use your browser this time. ({e})"));
            }
        }
    }

    fn look_up_account(&mut self, ctx: &egui::Context, landed: String) {
        self.pair_msg = None;
        self.sign_in_note = None;
        self.account_task = Some(spawn_task(ctx, move || psn::account_id_from_redirect(&landed)));
    }

    fn ps5_info(&self, ui: &mut egui::Ui) {
        let m = if self.pair_ps4 { "PS4" } else { "PS5" };
        ui.spacing_mut().item_spacing.y = 14.0;
        ui.label(RichText::new(format!("On your {m}")).font(heading(20.0)).color(TEXT));
        let (how, path): (&str, &[&str]) = if self.pair_ps4 {
            ("Turn on Remote Play, then open Add Device. Your PS4 shows an 8-digit code for about 5 minutes.",
             &["Settings", "Remote Play Connection Settings", "Add Device"])
        } else {
            ("Make sure Remote Play is turned on, then open Link Device. Your PS5 shows an 8-digit code for about 5 minutes.",
             &["Settings", "System", "Remote Play", "Link Device"])
        };
        ui.label(RichText::new(how).size(14.0).color(MUTED));
        ui.horizontal_wrapped(|ui| {
            for s in path {
                path_chip(ui, s);
            }
        });
        egui::Frame::new().fill(BG).stroke(Stroke::new(1.0, BORDER)).corner_radius(16).inner_margin(22).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.vertical_centered(|ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                ui.label(RichText::new(format!("YOUR {m} SCREEN SHOWS")).size(12.0).color(DIM));
                ui.label(RichText::new("4820 1739").font(heading(34.0)).color(TEXT));
                ui.label(RichText::new("Example code").size(12.0).color(DIM));
            });
        });
    }

    fn pair_form(&mut self, ui: &mut egui::Ui, paired: bool) {
        ui.spacing_mut().item_spacing.y = 8.0;
        field_label(ui, "Console");
        if let Some(i) = segmented(ui, &["PS5", "PS4"], self.pair_ps4 as usize, self.pair_task.is_none()) {
            self.pair_ps4 = i == 1;
        }
        ui.add_space(6.0);
        let m = if self.pair_ps4 { "PS4" } else { "PS5" };
        field_label(ui, &format!("{m} IP address"));
        ui.add(field(&mut self.cfg.ps5_ip, "192.168.1.24").desired_width(f32::INFINITY));
        let where_ip = if self.pair_ps4 { "PS4: Settings › Network › View Connection Status › IP Address" } else { "PS5: Settings › Network › Connection Status › IPv4 Address" };
        ui.label(RichText::new(where_ip).size(12.0).color(DIM));
        ui.add_space(10.0);
        field_label(ui, "Pairing code");
        pin_boxes(ui, &mut self.pin);
        ui.add_space(10.0);
        lock_note(ui, "ConsoleCast never sees your PlayStation password.");
        self.pair_message(ui);

        ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                if paired && big_button(ui, Vec2::new(96.0, 52.0), "Back", RAISED, LABEL, None, true).clicked() {
                    self.screen = Screen::Consoles;
                    self.pair_msg = None;
                }
                let have_id = config::decode_account_id(&self.account_input).is_ok();
                let ready = have_id && !self.cfg.ps5_ip.trim().is_empty() && self.pin.len() == 8 && self.pair_task.is_none();
                let label = if self.pair_task.is_some() { "Pairing…".to_string() } else { format!("Pair {m}") };
                if big_button(ui, Vec2::new(ui.available_width(), 52.0), &label, ACCENT, BG, None, ready).clicked() {
                    self.save();
                    let host = self.cfg.ps5_ip.clone();
                    let pin: u32 = self.pin.parse().unwrap_or(0);
                    let ps5 = !self.pair_ps4;
                    let account = config::decode_account_id(&self.account_input).unwrap();
                    let hub = self.hub.clone();
                    self.pair_msg = None;
                    self.pair_task = Some(spawn_task(ui.ctx(), move || chiaki::register(&host, account, pin, ps5, hub)));
                }
            });
        });
    }

    fn pair_message(&mut self, ui: &mut egui::Ui) {
        if let Some(msg) = self.pair_msg.clone() {
            ui.add_space(6.0);
            let dismissed = match &msg {
                Ok(m) => banner(ui, m, false),
                Err(e) => banner(ui, e, true),
            };
            if dismissed {
                self.pair_msg = None;
            }
        }
    }
}

// ------------------------------------------------------------------- widgets

/// The banner's close button. Helvetica Neue (macOS) has no "✕", only "×".
const DISMISS_GLYPH: &str = if cfg!(target_os = "macos") { "×" } else { "✕" };

/// The system UI font: (file, index in a .ttc collection) for body and headings.
#[cfg(windows)]
const UI_FONTS: [(&str, u32); 2] = [("C:\\Windows\\Fonts\\segoeui.ttf", 0), ("C:\\Windows\\Fonts\\seguisb.ttf", 0)];
/// Helvetica Neue regular (face 0) and medium (face 10). San Francisco is a
/// variable font that egui would only draw at its default weight.
#[cfg(target_os = "macos")]
const UI_FONTS: [(&str, u32); 2] =
    [("/System/Library/Fonts/HelveticaNeue.ttc", 0), ("/System/Library/Fonts/HelveticaNeue.ttc", 10)];
#[cfg(not(any(windows, target_os = "macos")))]
const UI_FONTS: [(&str, u32); 0] = [];

fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let read = |(path, index): (&str, u32)| {
        std::fs::read(path).ok().map(|b| {
            let mut f = egui::FontData::from_owned(b);
            f.index = index;
            Arc::new(f)
        })
    };
    let mut heading_fonts = Vec::new();
    if let Some(f) = UI_FONTS.first().copied().and_then(read) {
        fonts.font_data.insert("ui".into(), f);
        fonts.families.entry(FontFamily::Proportional).or_default().insert(0, "ui".into());
    }
    if let Some(f) = UI_FONTS.get(1).copied().and_then(read) {
        fonts.font_data.insert("ui-sb".into(), f);
        heading_fonts.push("ui-sb".to_string());
    }
    // Fall back to the body font (and egui's own fonts for symbols).
    heading_fonts.extend(fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default());
    fonts.families.insert(FontFamily::Name("heading".into()), heading_fonts);
    ctx.set_fonts(fonts);
}

fn style(ctx: &egui::Context) {
    ctx.set_visuals(egui::Visuals::dark());
    ctx.global_style_mut(|s| {
        s.visuals.panel_fill = BG;
        s.visuals.window_fill = PANEL;
        s.visuals.window_stroke = Stroke::new(1.0, BORDER);
        s.visuals.extreme_bg_color = BG;
        s.visuals.override_text_color = Some(TEXT);
        s.visuals.selection.bg_fill = Color32::from_rgb(0x3A, 0x47, 0x14);
        s.visuals.selection.stroke = Stroke::new(1.0, ACCENT);
        s.visuals.text_cursor.stroke = Stroke::new(2.0, ACCENT);
        for w in [&mut s.visuals.widgets.inactive, &mut s.visuals.widgets.hovered, &mut s.visuals.widgets.active] {
            w.corner_radius = CornerRadius::same(12);
        }
        s.visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, FIELD_BORDER);
        s.visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, Color32::from_rgb(0x3F, 0x3F, 0x46));
        s.visuals.widgets.active.bg_stroke = Stroke::new(1.0, ACCENT);
        s.spacing.button_padding = Vec2::new(14.0, 8.0);
    });
}

fn field<'a>(text: &'a mut String, hint: &'a str) -> egui::TextEdit<'a> {
    egui::TextEdit::singleline(text)
        .hint_text(hint)
        .margin(egui::Margin::symmetric(14, 12))
        .font(FontId::proportional(15.0))
}

fn field_label(ui: &mut egui::Ui, t: &str) {
    ui.label(RichText::new(t).size(12.0).strong().color(LABEL));
}

fn status_pill(ui: &mut egui::Ui, text: &str, dot: Color32, bg: Color32) {
    pill(ui, text, FontId::proportional(13.0), TEXT, dot, 8.0, bg, Some(FIELD_BORDER), 36.0);
}

fn live_pill(ui: &mut egui::Ui, text: &str) {
    pill(ui, text, heading(13.0), Color32::WHITE, Color32::WHITE, 7.0, LIVE_RED, None, 30.0);
}

/// A rounded pill with a dot before its text, sized to its contents.
#[allow(clippy::too_many_arguments)]
fn pill(ui: &mut egui::Ui, text: &str, font: FontId, fg: Color32, dot: Color32, dot_d: f32, bg: Color32, border: Option<Color32>, h: f32) {
    let g = ui.painter().layout_no_wrap(text.to_string(), font, fg);
    let pad = 14.0;
    let size = Vec2::new(pad + dot_d + 8.0 + g.size().x + pad, h);
    let (r, _) = ui.allocate_exact_size(size, Sense::hover());
    let p = ui.painter();
    p.rect_filled(r, h / 2.0, bg);
    if let Some(b) = border {
        p.rect_stroke(r, h / 2.0, Stroke::new(1.0, b), StrokeKind::Inside);
    }
    p.circle_filled(Pos2::new(r.left() + pad + dot_d / 2.0, r.center().y), dot_d / 2.0, dot);
    p.galley(Pos2::new(r.left() + pad + dot_d + 8.0, r.center().y - g.size().y / 2.0), g, fg);
}

fn platform_color(p: Platform) -> Color32 {
    match p {
        Platform::Facebook => Color32::from_rgb(0x18, 0x77, 0xF2),
        Platform::Twitch => Color32::from_rgb(0x91, 0x46, 0xFF),
        Platform::YouTube => Color32::from_rgb(0xFF, 0x00, 0x33),
        Platform::Kick => Color32::from_rgb(0x53, 0xFC, 0x18),
        Platform::Custom => Color32::from_rgb(0x3F, 0x3F, 0x46),
    }
}

/// The platform's coloured square with its letter.
fn badge(ui: &mut egui::Ui, p: Platform, size: f32) {
    let (r, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    ui.painter().rect_filled(r, size * 0.28, platform_color(p));
    let fg = if p == Platform::Kick { BG } else { Color32::WHITE };
    match p {
        Platform::YouTube => {
            // A play triangle (the font may not have ▶).
            let c = r.center();
            let k = size * 0.18;
            ui.painter().add(egui::Shape::convex_polygon(
                vec![c + Vec2::new(-k * 0.8, -k), c + Vec2::new(k * 1.1, 0.0), c + Vec2::new(-k * 0.8, k)],
                fg,
                Stroke::NONE,
            ));
        }
        Platform::Custom => {
            for dx in [-1.0, 0.0, 1.0] {
                ui.painter().circle_filled(r.center() + Vec2::new(dx * size * 0.2, 0.0), size * 0.06, fg);
            }
        }
        _ => {
            let glyph = match p {
                Platform::Facebook => "f",
                Platform::Twitch => "t",
                _ => "K",
            };
            ui.painter().text(r.center(), Align2::CENTER_CENTER, glyph, heading(size * 0.55), fg);
        }
    }
}

/// An on/off switch; the response is `changed()` when flipped.
fn switch(ui: &mut egui::Ui, on: &mut bool, enabled: bool) -> egui::Response {
    let (r, mut resp) = ui.allocate_exact_size(Vec2::new(40.0, 22.0), if enabled { Sense::click() } else { Sense::hover() });
    if enabled && resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    let t = ui.ctx().animate_bool(resp.id, *on && enabled);
    let track = if enabled { Color32::from_gray(0x3F).lerp_to_gamma(ACCENT, t) } else { RAISED };
    ui.painter().rect_filled(r, 11.0, track);
    let x = egui::lerp((r.left() + 11.0)..=(r.right() - 11.0), t);
    let knob = if !enabled { DIM } else if *on { BG } else { TEXT };
    ui.painter().circle_filled(Pos2::new(x, r.center().y), 8.0, knob);
    if enabled { resp.on_hover_cursor(egui::CursorIcon::PointingHand) } else { resp }
}

/// The keys of a hotkey: click, then press new ones (× clears them). For a
/// right-to-left row. True when cleared.
fn hotkey_button(ui: &mut egui::Ui, keys: &mut String, a: HotkeyAction, capturing: &mut Option<HotkeyAction>) -> bool {
    let mut cleared = false;
    if !keys.is_empty() && ui.add(egui::Button::new(RichText::new(DISMISS_GLYPH).color(MUTED)).frame(false)).on_hover_text("No hotkey").clicked() {
        keys.clear();
        cleared = true;
    }
    let picking = *capturing == Some(a);
    let text = if picking { "Press the keys…".to_string() } else if keys.is_empty() { "None".to_string() } else { hotkeys::display(keys) };
    let b = egui::Button::new(RichText::new(text).size(13.0).color(if picking { BG } else { TEXT }))
        .fill(if picking { ACCENT } else { RAISED })
        .stroke(Stroke::new(1.0, FIELD_BORDER))
        .corner_radius(8)
        .min_size(Vec2::new(110.0, 28.0));
    if ui.add(b).on_hover_text("Hotkey: click, then press the keys (Esc cancels)").clicked() {
        *capturing = if picking { None } else { Some(a) };
    }
    cleared
}

/// A volume slider, 0 to 150%.
fn volume_row(ui: &mut egui::Ui, v: &mut f32) -> bool {
    ui.horizontal(|ui| {
        ui.label(RichText::new("Volume").size(12.0).color(LABEL));
        ui.spacing_mut().slider_width = (ui.available_width() - 60.0).clamp(60.0, 160.0);
        let changed = ui.add(egui::Slider::new(v, 0.0..=1.5).show_value(false)).changed();
        ui.label(RichText::new(format!("{:.0}%", *v * 100.0)).size(12.0).color(MUTED));
        changed
    })
    .inner
}

fn link_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(egui::Label::new(RichText::new(text).size(12.0).strong().color(ACCENT)).sense(Sense::click()))
        .on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Opens a TCP connection to the server of an rtmp(s):// address.
fn reach(url: &str) -> anyhow::Result<()> {
    use std::net::ToSocketAddrs;
    let (secure, rest) = match url.strip_prefix("rtmps://") {
        Some(r) => (true, r),
        None => (false, url.strip_prefix("rtmp://").unwrap_or(url)),
    };
    let hostport = rest.split('/').next().unwrap_or("");
    let (host, port) = match hostport.rsplit_once(':').and_then(|(h, p)| p.parse::<u16>().ok().map(|p| (h, p))) {
        Some(hp) => hp,
        None => (hostport, if secure { 443 } else { 1935 }),
    };
    let addr = (host, port)
        .to_socket_addrs()
        .map_err(|_| anyhow::anyhow!("unknown server name"))?
        .next()
        .ok_or_else(|| anyhow::anyhow!("no address for {host}"))?;
    std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(5)).map_err(|_| anyhow::anyhow!("no answer from {host}"))?;
    Ok(())
}

/// Checks every switched-on destination's server in the background.
fn check_servers(ctx: &egui::Context, cfg: &Config) -> Task<Vec<(usize, bool)>> {
    let urls: Vec<(usize, String)> = cfg
        .destinations
        .iter()
        .enumerate()
        .filter(|(_, d)| d.enabled)
        .filter_map(|(i, d)| d.url().map(|u| (i, u)))
        .collect();
    spawn_task(ctx, move || {
        let handles: Vec<_> = urls.into_iter().map(|(i, u)| std::thread::spawn(move || (i, reach(&u).is_ok()))).collect();
        Ok(handles.into_iter().filter_map(|h| h.join().ok()).collect())
    })
}

fn pill_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(
        egui::Button::new(RichText::new(text).size(13.0).color(LABEL))
            .fill(Color32::TRANSPARENT)
            .stroke(Stroke::new(1.0, FIELD_BORDER))
            .corner_radius(255)
            .min_size(Vec2::new(0.0, 36.0)),
    )
}

/// A large rounded action button, optionally with a coloured dot before the label.
fn big_button(ui: &mut egui::Ui, size: Vec2, text: &str, fill: Color32, fg: Color32, dot: Option<Color32>, enabled: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(size, if enabled { Sense::click() } else { Sense::hover() });
    let (fill, fg) = if !enabled {
        (RAISED, DIM)
    } else if resp.hovered() {
        (fill.gamma_multiply(0.88), fg)
    } else {
        (fill, fg)
    };
    let p = ui.painter();
    p.rect_filled(rect, 16.0, fill);
    let g = p.layout_no_wrap(text.to_string(), heading(17.0), fg);
    let dot_w = if dot.is_some() { 20.0 } else { 0.0 };
    let x0 = rect.center().x - (g.size().x + dot_w) / 2.0;
    if let Some(d) = dot {
        p.circle_filled(Pos2::new(x0 + 5.0, rect.center().y), 5.0, if enabled { d } else { DIM });
    }
    p.galley(Pos2::new(x0 + dot_w, rect.center().y - g.size().y / 2.0), g, fg);
    if enabled { resp.on_hover_cursor(egui::CursorIcon::PointingHand) } else { resp }
}

fn segmented(ui: &mut egui::Ui, labels: &[&str], selected: usize, enabled: bool) -> Option<usize> {
    let (track, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 44.0), Sense::hover());
    ui.painter().rect_filled(track, 12.0, BG);
    ui.painter().rect_stroke(track, 12.0, Stroke::new(1.0, FIELD_BORDER), StrokeKind::Inside);
    let inner = track.shrink(4.0);
    let w = (inner.width() - 4.0 * (labels.len() - 1) as f32) / labels.len() as f32;
    let mut picked = None;
    for (i, l) in labels.iter().enumerate() {
        let r = Rect::from_min_size(Pos2::new(inner.left() + i as f32 * (w + 4.0), inner.top()), Vec2::new(w, inner.height()));
        let resp = ui.interact(r, egui::Id::unique(("lb-seg", track.min.x as i32, track.min.y as i32, i)), if enabled { Sense::click() } else { Sense::hover() });
        let on = i == selected;
        if on {
            ui.painter().rect_filled(r, 9.0, if enabled { TEXT } else { LABEL });
        } else if resp.hovered() && enabled {
            ui.painter().rect_filled(r, 9.0, RAISED);
        }
        let color = if on { BG } else if enabled { MUTED } else { DIM };
        ui.painter().text(r.center(), Align2::CENTER_CENTER, *l, FontId::new(13.0, FontFamily::Name("heading".into())), color);
        if resp.clicked() && !on {
            picked = Some(i);
        }
    }
    picked
}

fn check_row(ui: &mut egui::Ui, c: Check, text: &str) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        let (r, _) = ui.allocate_exact_size(Vec2::splat(18.0), Sense::hover());
        let p = ui.painter();
        match c {
            Check::Ok => {
                p.circle_filled(r.center(), 9.0, OK_BG);
                check_icon(p, r.center(), OK_GREEN, 4.0, 1.8);
            }
            Check::Warn => {
                p.circle_filled(r.center(), 9.0, WARN_BG);
                p.text(r.center(), Align2::CENTER_CENTER, "!", heading(12.0), WARN);
            }
            Check::Wait => {
                p.circle_stroke(r.center(), 8.0, Stroke::new(1.5, FIELD_BORDER));
            }
        }
        ui.label(RichText::new(text).size(13.0).color(LABEL));
    });
}

/// One "Get started" step; true when its button is clicked.
fn guide_row(ui: &mut egui::Ui, n: usize, title: &str, sub: &str, state: RowState, button: Option<&str>) -> bool {
    let mut clicked = false;
    ui.horizontal(|ui| {
        ui.set_min_height(56.0);
        let (r, _) = ui.allocate_exact_size(Vec2::splat(30.0), Sense::hover());
        let p = ui.painter();
        match state {
            RowState::Done => {
                p.rect_filled(r, 10.0, OK_BG);
                check_icon(p, r.center(), OK_GREEN, 6.0, 2.2);
            }
            RowState::Next => {
                p.rect_filled(r, 10.0, ACCENT);
                p.text(r.center(), Align2::CENTER_CENTER, n.to_string(), heading(14.0), BG);
            }
            RowState::Later => {
                p.rect_stroke(r, 10.0, Stroke::new(1.0, FIELD_BORDER), StrokeKind::Inside);
                p.text(r.center(), Align2::CENTER_CENTER, n.to_string(), heading(14.0), MUTED);
            }
        }
        ui.add_space(4.0);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if let Some(b) = button {
                clicked = if state == RowState::Next { filled_pill(ui, b) } else { pill_button(ui, b) }.clicked();
                ui.add_space(8.0);
            }
            // One label, so it is centred next to the number.
            let mut text = egui::text::LayoutJob::default();
            let part = |size: f32, color| egui::TextFormat { font_id: FontId::proportional(size), color, ..Default::default() };
            text.append(title, 0.0, part(14.5, if state == RowState::Done { LABEL } else { TEXT }));
            text.append("\n", 0.0, part(12.0, MUTED));
            text.append(sub, 0.0, part(12.0, MUTED));
            text.wrap.max_width = ui.available_width();
            let size = Vec2::new(ui.available_width(), 56.0);
            let g = ui.painter().layout_job(text);
            let (r, _) = ui.allocate_exact_size(size, Sense::hover());
            ui.painter().galley(Pos2::new(r.left(), r.center().y - g.size().y / 2.0), g, TEXT);
        });
    });
    clicked
}

/// Whether the card `id` was clicked, outside its own buttons. Called before
/// the card is drawn, so its buttons lie on top and get their own clicks;
/// `card_placed` tells where the card is.
fn card_clicked(ui: &egui::Ui, id: egui::Id) -> bool {
    let rect = ui.data(|d| d.get_temp::<Rect>(id));
    rect.is_some_and(|r| ui.interact(r, id, Sense::click()).clicked())
}

fn card_placed(ui: &egui::Ui, id: egui::Id, rect: Rect) {
    ui.data_mut(|d| d.insert_temp(id, rect));
}

/// `pill_button` for the thing to press next.
fn filled_pill(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(egui::Button::new(RichText::new(text).size(13.0).strong().color(BG)).fill(ACCENT).corner_radius(255).min_size(Vec2::new(0.0, 36.0)))
}

fn path_chip(ui: &mut egui::Ui, text: &str) {
    egui::Frame::new().fill(BG).stroke(Stroke::new(1.0, FIELD_BORDER)).corner_radius(255).inner_margin(egui::Margin::symmetric(12, 7)).show(ui, |ui| {
        ui.label(RichText::new(text).size(13.0).color(TEXT));
    });
}

fn lock_note(ui: &mut egui::Ui, text: &str) {
    egui::Frame::new().fill(BG).stroke(Stroke::new(1.0, BORDER)).corner_radius(12).inner_margin(egui::Margin::symmetric(14, 12)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            let (r, _) = ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
            let p = ui.painter();
            let body = Rect::from_min_max(Pos2::new(r.left() + 2.0, r.center().y - 1.0), Pos2::new(r.right() - 2.0, r.bottom()));
            p.rect_stroke(body, 2.0, Stroke::new(1.6, ACCENT), StrokeKind::Inside);
            p.circle_stroke(Pos2::new(r.center().x, r.center().y - 2.0), 4.0, Stroke::new(1.6, ACCENT));
            ui.label(RichText::new(text).size(13.0).color(MUTED));
        });
    });
}

/// 8 digit boxes backed by one text field laid over them.
fn pin_boxes(ui: &mut egui::Ui, pin: &mut String) {
    let n = 8usize;
    let gap = 8.0;
    let bw = ((ui.available_width() - gap * (n - 1) as f32) / n as f32).min(56.0);
    let row = Rect::from_min_size(ui.cursor().min, Vec2::new(bw * n as f32 + gap * (n - 1) as f32, 60.0));
    // Invisible editor covering the boxes; we draw the digits ourselves.
    let id = egui::Id::unique("lb-pin");
    let resp = ui.scope(|ui| {
        ui.visuals_mut().text_cursor.stroke = Stroke::NONE;
        ui.visuals_mut().selection.bg_fill = Color32::TRANSPARENT;
        ui.put(
            row,
            egui::TextEdit::singleline(pin)
                .id(id)
                .frame(egui::Frame::NONE)
                .text_color(Color32::TRANSPARENT)
                .char_limit(n)
                .desired_width(row.width()),
        )
    }).inner;
    pin.retain(|c| c.is_ascii_digit());
    pin.truncate(n);
    let focused = resp.has_focus();
    let digits: Vec<char> = pin.chars().collect();
    let p = ui.painter();
    for i in 0..n {
        let r = Rect::from_min_size(Pos2::new(row.left() + i as f32 * (bw + gap), row.top()), Vec2::new(bw, 60.0));
        p.rect_filled(r, 12.0, BG);
        let current = focused && i == digits.len().min(n - 1);
        let stroke = if current { Stroke::new(2.0, ACCENT) } else { Stroke::new(1.0, FIELD_BORDER) };
        p.rect_stroke(r, 12.0, stroke, StrokeKind::Inside);
        if let Some(d) = digits.get(i) {
            p.text(r.center(), Align2::CENTER_CENTER, d.to_string(), heading(24.0), TEXT);
        }
    }
    if resp.clicked() {
        resp.request_focus();
    }
}

fn chip(painter: &egui::Painter, at: Pos2, text: &str, bg: Color32, fg: Color32, right_aligned: bool) {
    let g = painter.layout_no_wrap(text.to_string(), FontId::new(12.0, FontFamily::Name("heading".into())), fg);
    let size = g.size() + Vec2::new(24.0, 12.0);
    let min = if right_aligned { at - Vec2::new(size.x, 0.0) } else { at };
    let r = Rect::from_min_size(min, size);
    painter.rect_filled(r, 999.0, bg);
    painter.galley(r.min + Vec2::new(12.0, 6.0), g, fg);
}

/// Returns true when the user dismissed the banner.
/// Something to know before going on; not an error.
fn note_box(ui: &mut egui::Ui, text: &str) {
    egui::Frame::new().fill(WARN_BG).stroke(Stroke::new(1.0, Color32::from_rgb(0x6B, 0x5A, 0x12))).corner_radius(12).inner_margin(egui::Margin::symmetric(14, 10)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.add(egui::Label::new(RichText::new(text).size(13.0).color(TEXT)).wrap());
    });
}

fn banner(ui: &mut egui::Ui, text: &str, error: bool) -> bool {
    let (bg, border, fg) = if error { (RED_BG, RED_BORDER, RED_SOFT) } else { (OK_BG, Color32::from_rgb(0x1F, 0x4D, 0x2E), OK_GREEN) };
    let mut dismissed = false;
    egui::Frame::new().fill(bg).stroke(Stroke::new(1.0, border)).corner_radius(12).inner_margin(egui::Margin::symmetric(14, 10)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.add(egui::Label::new(RichText::new(text).size(13.0).color(fg)).wrap());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                if ui.add(egui::Button::new(RichText::new(DISMISS_GLYPH).color(fg)).frame(false)).on_hover_text("Dismiss").clicked() {
                    dismissed = true;
                }
            });
        });
    });
    dismissed
}

// --------------------------------------------------------------------- icons

/// Buttons that send a made-up alert of each kind (to place and check it).
fn test_alert_buttons(ui: &mut egui::Ui, feed: &crate::chat::Feed) {
    use crate::chat::EventKind;
    for (label, kind, text) in [
        ("Sub", EventKind::Resub(6), "Six months already!"),
        ("Gift", EventKind::Gift(5), ""),
        ("Raid", EventKind::Raid(42), ""),
        ("Bits", EventKind::Bits(500), "Great play!"),
    ] {
        if link_button(ui, label).clicked() {
            feed.event(kind, "TestViewer", text);
        }
    }
}

fn draw_icon(p: &egui::Painter, icon: Icon, c: Pos2, color: Color32) {
    let s = Stroke::new(1.8, color);
    match icon {
        Icon::Stream => {
            p.circle_filled(c, 2.2, color);
            for (r, a) in [(6.0f32, 0.9f32), (10.0, 0.95)] {
                for side in [-1.0f32, 1.0] {
                    let pts: Vec<Pos2> = (0..=12)
                        .map(|k| {
                            let t = -a + 2.0 * a * k as f32 / 12.0;
                            c + Vec2::new(side * r * t.cos(), r * t.sin())
                        })
                        .collect();
                    p.add(egui::Shape::line(pts, s));
                }
            }
        }
        Icon::Chat => {
            let body = Rect::from_center_size(c + Vec2::new(0.0, -1.5), Vec2::new(18.0, 13.0));
            p.rect_stroke(body, 4.0, s, StrokeKind::Middle);
            p.add(egui::Shape::line(vec![body.left_bottom() + Vec2::new(4.0, 0.0), body.left_bottom() + Vec2::new(3.0, 4.5), body.left_bottom() + Vec2::new(8.5, 0.0)], s));
            for dx in [-4.0, 0.0, 4.0] {
                p.circle_filled(body.center() + Vec2::new(dx, 0.0), 1.1, color);
            }
        }
        Icon::Note => {
            for dx in [-4.5f32, 6.0] {
                p.circle_stroke(c + Vec2::new(dx - 2.0, 6.0), 2.6, s);
                p.line_segment([c + Vec2::new(dx + 0.6, 6.0), c + Vec2::new(dx + 0.6, -7.5 - dx * 0.15)], s);
            }
            p.line_segment([c + Vec2::new(-3.9, -6.8), c + Vec2::new(6.6, -8.4)], s);
        }
        Icon::Gamepad => {
            let body = Rect::from_center_size(c, Vec2::new(20.0, 12.0));
            p.rect_stroke(body, 6.0, s, StrokeKind::Middle);
            p.line_segment([c + Vec2::new(-7.0, 0.0), c + Vec2::new(-3.0, 0.0)], s);
            p.line_segment([c + Vec2::new(-5.0, -2.0), c + Vec2::new(-5.0, 2.0)], s);
            p.circle_filled(c + Vec2::new(4.0, 1.0), 1.2, color);
            p.circle_filled(c + Vec2::new(6.5, -1.5), 1.2, color);
        }
        Icon::Globe => {
            p.circle_stroke(c, 9.0, s);
            p.line_segment([c + Vec2::new(-9.0, 0.0), c + Vec2::new(9.0, 0.0)], s);
            let pts: Vec<Pos2> = (0..=16)
                .map(|k| {
                    let t = -std::f32::consts::FRAC_PI_2 + std::f32::consts::PI * k as f32 / 16.0;
                    c + Vec2::new(4.0 * t.cos(), 9.0 * t.sin())
                })
                .collect();
            p.add(egui::Shape::line(pts.clone(), s));
            p.add(egui::Shape::line(pts.iter().map(|q| Pos2::new(2.0 * c.x - q.x, q.y)).collect(), s));
        }
        Icon::Camera => {
            let body = Rect::from_center_size(c + Vec2::new(-2.5, 0.0), Vec2::new(13.0, 11.0));
            p.rect_stroke(body, 2.5, s, StrokeKind::Middle);
            p.add(egui::Shape::closed_line(vec![c + Vec2::new(4.0, -1.5), c + Vec2::new(9.0, -4.5), c + Vec2::new(9.0, 4.5), c + Vec2::new(4.0, 1.5)], s));
        }
        Icon::Layers => {
            let top = c + Vec2::new(0.0, -2.5);
            p.add(egui::Shape::closed_line(vec![top + Vec2::new(-9.0, 0.0), top + Vec2::new(0.0, -5.0), top + Vec2::new(9.0, 0.0), top + Vec2::new(0.0, 5.0)], s));
            let low = c + Vec2::new(0.0, 2.5);
            p.add(egui::Shape::line(vec![low + Vec2::new(-9.0, 0.0), low + Vec2::new(0.0, 5.0), low + Vec2::new(9.0, 0.0)], s));
        }
        Icon::Gear => {
            p.circle_stroke(c, 4.0, s);
            for k in 0..8 {
                let a = k as f32 * std::f32::consts::FRAC_PI_4;
                let d = Vec2::new(a.cos(), a.sin());
                p.line_segment([c + d * 6.5, c + d * 9.5], Stroke::new(2.4, color));
            }
            p.circle_stroke(c, 7.0, s);
        }
    }
}

/// A small drawing of the console: an upright body with tall side panels
/// (PS5) or a flat, slanted, two-layer box (PS4). `tile` is the square it
/// sits in.
fn console_icon(p: &egui::Painter, c: Pos2, tile: f32, ps4: bool, color: Color32) {
    let k = tile / 44.0;
    let v = |x: f32, y: f32| c + Vec2::new(x * k, y * k);
    let poly = |pts: Vec<Pos2>, fill: Color32| {
        p.add(egui::Shape::convex_polygon(pts, fill, Stroke::NONE));
    };
    if ps4 {
        // Two slanted slabs with a thin gap, like the console lying flat.
        poly(vec![v(-11.0, -6.5), v(14.0, -6.5), v(11.0, -0.8), v(-14.0, -0.8)], color);
        poly(vec![v(-14.0, 0.8), v(11.0, 0.8), v(8.5, 5.5), v(-16.0, 5.5)], color.gamma_multiply(0.75));
        p.line_segment([v(-5.0, -6.5), v(-8.0, -0.8)], Stroke::new(1.2 * k, Color32::from_rgb(0x14, 0x14, 0x16)));
    } else {
        // Dark centre body between two panels that flare out at the top and
        // bottom and pinch in at the middle.
        let body = Rect::from_center_size(c, Vec2::new(5.0 * k, 22.0 * k));
        p.rect_filled(body, 1.5 * k, color.gamma_multiply(0.45));
        for side in [-1.0f32, 1.0] {
            let x0 = 2.8 * side;
            let x_top = 8.5 * side;
            let x_mid = 6.0 * side;
            let x_bot = 7.5 * side;
            let order = |pts: Vec<Pos2>| if side < 0.0 { pts.into_iter().rev().collect() } else { pts };
            poly(order(vec![v(x0, -13.0), v(x_top, -12.0), v(x_mid, 0.0), v(x0, 0.0)]), color);
            poly(order(vec![v(x0, 0.0), v(x_mid, 0.0), v(x_bot, 12.0), v(x0, 13.0)]), color);
        }
    }
}

fn check_icon(p: &egui::Painter, c: Pos2, color: Color32, size: f32, w: f32) {
    let s = Stroke::new(w, color);
    p.add(egui::Shape::line(
        vec![c + Vec2::new(-size, 0.0), c + Vec2::new(-size * 0.3, size * 0.7), c + Vec2::new(size, -size * 0.7)],
        s,
    ));
}

fn eye_icon(p: &egui::Painter, c: Pos2, color: Color32, slashed: bool) {
    let s = Stroke::new(1.6, color);
    let pts: Vec<Pos2> = (0..=16)
        .map(|k| {
            let t = std::f32::consts::PI * k as f32 / 16.0;
            c + Vec2::new(-8.0 * t.cos(), -4.5 * t.sin())
        })
        .chain((0..=16).map(|k| {
            let t = std::f32::consts::PI * k as f32 / 16.0;
            c + Vec2::new(8.0 * t.cos(), 4.5 * t.sin())
        }))
        .collect();
    p.add(egui::Shape::closed_line(pts, s));
    p.circle_stroke(c, 2.4, s);
    if slashed {
        p.line_segment([c + Vec2::new(-7.0, -6.0), c + Vec2::new(7.0, 6.0)], s);
    }
}

/// Turns ffmpeg's last error lines into something a streamer can act on.
/// Facebook said no to the key itself: retrying won't help.
fn key_rejected(ffmpeg_lines: &str) -> bool {
    let l = ffmpeg_lines.to_lowercase();
    l.contains("publish rejected") || l.contains("server error") || l.contains("operation not permitted")
}

fn friendly_live_error(platform: Platform, ffmpeg_lines: &str) -> String {
    let l = ffmpeg_lines.to_lowercase();
    let name = platform.short();
    let what = if key_rejected(ffmpeg_lines) {
        match platform {
            Platform::Facebook => "Facebook refused the stream key. Copy a fresh key from Facebook → Live Producer → Streaming software \
                 (keys change for each live video unless you turn on \"Use persistent stream key\")."
                .to_string(),
            _ => format!("{name} refused the stream key. Copy it again from {name} and paste it in Platforms."),
        }
    } else if l.contains("error opening output") || l.contains("connection reset") || l.contains("i/o error") {
        format!("Couldn't keep a connection to {name}'s live server. Check your internet connection and that the stream key is current, then try again.")
    } else if l.contains("broken pipe") || l.contains("end of file") || l.contains("10054") || l.contains("10053") {
        format!("{name} closed the connection. The live video may have ended on {name}, or the key was used somewhere else.")
    } else {
        format!("The {name} stream stopped.")
    };
    let detail = hide_stream_key(ffmpeg_lines.lines().last().unwrap_or(""));
    format!("{what}\n\nDetails: {detail}")
}

/// Replaces the stream key (the last path part of any rtmp:// or rtmps://
/// address) in a log line, whatever the platform.
fn hide_stream_key(line: &str) -> String {
    let mut out = String::new();
    let mut rest = line;
    while let Some(i) = rest.find("rtmp") {
        let after = &rest[i..];
        let scheme_len = if after.starts_with("rtmps://") {
            8
        } else if after.starts_with("rtmp://") {
            7
        } else {
            out.push_str(&rest[..i + 4]);
            rest = &rest[i + 4..];
            continue;
        };
        out.push_str(&rest[..i]);
        out.push_str(&after[..scheme_len]);
        let body = &after[scheme_len..];
        // The address ends at whitespace or a quote, or at ':' once past the
        // host (ffmpeg writes "address: error").
        let host_end = body.find(|c: char| c == '/' || c.is_whitespace()).unwrap_or(body.len());
        let end = body[host_end..]
            .find(|c: char| c.is_whitespace() || c == ':' || c == '\'' || c == '"')
            .map_or(body.len(), |e| host_end + e);
        let url = &body[..end];
        match url.rfind('/') {
            Some(slash) if slash + 1 < url.len() => {
                out.push_str(&url[..slash + 1]);
                out.push_str("<stream key>");
            }
            _ => out.push_str(url),
        }
        rest = &body[end..];
    }
    out.push_str(rest);
    out
}

/// How long after each Remote Play connection the PS5's own
/// "Remote Play connected" message is kept off the live stream.
const PS5_MESSAGE_HIDE: Duration = Duration::from_secs(7);
/// After that, the stream stays on the card while the notification is seen
/// in the preview (it can stay up longer, or come late behind another
/// notification), for up to a minute after connecting…
const PS5_MESSAGE_WATCH: Duration = Duration::from_secs(60);
/// …and for this long after it was last seen, as it fades out.
const PS5_MESSAGE_LINGER: Duration = Duration::from_millis(1500);

/// "1080p60 · 15 Mbps" for a `Quality::ps5_levels` entry.
fn level_label((_, h, fps, kbps): (u32, u32, u32, u32)) -> String {
    format!("{h}p{fps} · {} Mbps", kbps / 1000)
}

fn hms(secs: u64) -> String {
    format!("{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60)
}

// ------------------------------------------------------------ camera & mic

fn rgb(c: [u8; 3]) -> Color32 {
    Color32::from_rgb(c[0], c[1], c[2])
}

/// A small drawing of a frame style for its picker tile.
fn paint_frame_tile(p: &egui::Painter, b: Rect, style: FrameStyle, accent: Color32) {
    let cam = Color32::from_rgb(0x2B, 0x2B, 0x33);
    match style {
        FrameStyle::None => {
            p.rect_filled(b, 4.0, cam);
        }
        FrameStyle::Neon => {
            p.rect_stroke(b.expand(2.0), 7.0, Stroke::new(4.0, accent.gamma_multiply(0.25)), StrokeKind::Outside);
            p.rect_filled(b, 5.0, cam);
            p.rect_stroke(b, 5.0, Stroke::new(2.0, accent), StrokeKind::Inside);
        }
        FrameStyle::Hud => {
            p.rect_filled(b, 1.0, cam);
            p.rect_stroke(b, 1.0, Stroke::new(1.0, accent.gamma_multiply(0.45)), StrokeKind::Inside);
            let o = b.expand(3.0);
            let l = 7.0;
            let s = Stroke::new(2.0, accent);
            for (c, dx, dy) in [(o.left_top(), 1.0, 1.0), (o.right_top(), -1.0, 1.0), (o.left_bottom(), 1.0, -1.0), (o.right_bottom(), -1.0, -1.0)] {
                p.line_segment([c, c + Vec2::new(dx * l, 0.0)], s);
                p.line_segment([c, c + Vec2::new(0.0, dy * l)], s);
            }
        }
        FrameStyle::Circle => {
            let r = b.height() / 2.0;
            p.circle_filled(b.center(), r + 3.0, accent.gamma_multiply(0.2));
            p.circle_filled(b.center(), r, cam);
            p.circle_stroke(b.center(), r - 1.0, Stroke::new(2.0, accent));
        }
        FrameStyle::Glitch => {
            p.rect_filled(b.translate(Vec2::new(-3.0, 0.0)), 2.0, Color32::from_rgb(0x22, 0xD3, 0xEE));
            p.rect_filled(b.translate(Vec2::new(3.0, 0.0)), 2.0, Color32::from_rgb(0xF4, 0x3F, 0x5E));
            p.rect_filled(b, 2.0, cam);
            p.rect_stroke(b, 2.0, Stroke::new(1.5, TEXT), StrokeKind::Inside);
        }
        FrameStyle::Arcade => {
            p.rect_filled(b, 0.0, cam);
            p.rect_stroke(b, 0.0, Stroke::new(2.0, accent), StrokeKind::Outside);
            p.rect_stroke(b.expand(4.0), 0.0, Stroke::new(1.0, accent), StrokeKind::Outside);
        }
        FrameStyle::Esports => {
            let top = CornerRadius { nw: 5, ne: 5, sw: 0, se: 0 };
            p.rect_filled(b, top, cam);
            p.rect_stroke(b, top, Stroke::new(1.5, accent), StrokeKind::Inside);
            let bar = Rect::from_min_size(b.left_bottom(), Vec2::new(b.width(), 6.0));
            p.rect_filled(bar, CornerRadius { nw: 0, ne: 0, sw: 3, se: 3 }, accent);
        }
        FrameStyle::Custom => {
            p.rect_filled(b, 4.0, cam);
            let v = Color32::from_rgb(0xA7, 0x8B, 0xFA);
            let pts = [b.left_top(), b.right_top(), b.right_bottom(), b.left_bottom(), b.left_top()];
            for w in pts.windows(2) {
                p.extend(egui::Shape::dashed_line(&[w[0], w[1]], Stroke::new(1.5, v), 4.0, 3.0));
            }
            p.text(b.center(), Align2::CENTER_CENTER, "PNG", heading(10.0), v);
        }
    }
}

/// Level bars from the loudest recent reading.
fn level_bars(ui: &mut egui::Ui, levels: &VecDeque<f32>, on: bool) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 10.0), Sense::hover());
    let n = 24usize;
    let gap = 3.0;
    let w = (rect.width() - gap * (n - 1) as f32) / n as f32;
    let level = levels.iter().rev().take(3).fold(0.0f32, |a, v| a.max(*v));
    let lit = if on { (level.clamp(0.0, 1.0) * n as f32).round() as usize } else { 0 };
    for i in 0..n {
        let r = Rect::from_min_size(Pos2::new(rect.left() + i as f32 * (w + gap), rect.top()), Vec2::new(w, rect.height()));
        let c = if i < lit {
            if i >= 20 { WARN } else { OK_GREEN }
        } else {
            RAISED
        };
        ui.painter().rect_filled(r, 2.0, c);
    }
}

/// A labelled slider with its value on the right; true when moved.
fn fx_slider(ui: &mut egui::Ui, label: &str, value: &str, v: &mut f32, range: std::ops::RangeInclusive<f32>) -> bool {
    ui.horizontal(|ui| {
        ui.label(RichText::new(label).size(12.0).color(LABEL));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.add_space(8.0);
            ui.label(RichText::new(value).size(12.0).color(MUTED));
        });
    });
    ui.spacing_mut().slider_width = ui.available_width() - 8.0;
    ui.add(egui::Slider::new(v, range).show_value(false)).changed()
}

/// A labelled switch on one row; true when flipped.
/// Picks a scene change and how long it takes.
fn transition_row(ui: &mut egui::Ui, t: &mut Transition, w: f32) -> bool {
    use crate::transition::TransitionKind;
    let mut changed = false;
    ui.scope(|ui| {
        ui.set_width(w);
        let cur = TransitionKind::ALL.iter().position(|k| *k == t.kind).unwrap_or(0);
        if let Some(i) = segmented(ui, &TransitionKind::ALL.map(TransitionKind::label), cur, true) {
            t.kind = TransitionKind::ALL[i];
            changed = true;
        }
        if t.kind == TransitionKind::Stinger {
            ui.horizontal(|ui| {
                path_chip(ui, &Some(crate::media::file_name(&t.path)).filter(|n| !n.is_empty()).unwrap_or_else(|| "No video yet".into()));
                if link_button(ui, "Choose…").clicked() {
                    if let Some(p) = rfd::FileDialog::new().add_filter("Video", &crate::media::VIDEO_FILES).set_title("Choose a stinger video").pick_file() {
                        t.path = p.to_string_lossy().into_owned();
                        changed = true;
                    }
                }
            });
            ui.horizontal(|ui| {
                ui.label(RichText::new("Scene changes at").size(12.0).color(LABEL));
                let mut s = t.cut_ms as f32 / 1000.0;
                if ui.add(egui::DragValue::new(&mut s).range(0.0..=10.0).speed(0.02).max_decimals(2).suffix(" s")).changed() {
                    t.cut_ms = (s * 1000.0).round() as u32;
                    changed = true;
                }
            });
            changed |= volume_row(ui, &mut t.volume);
            ui.label(RichText::new("A see-through video that plays over the change. Pick the moment it covers the whole picture; the camera steps aside meanwhile.").size(12.0).color(DIM));
        } else if t.kind != TransitionKind::Cut {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Takes").size(12.0).color(LABEL));
                let mut s = t.ms as f32 / 1000.0;
                if ui.add(egui::Slider::new(&mut s, 0.1..=2.0).suffix(" s").step_by(0.05)).changed() {
                    t.ms = (s * 1000.0).round() as u32;
                    changed = true;
                }
            });
        }
    });
    changed
}

fn switch_row(ui: &mut egui::Ui, text: &str, on: &mut bool, enabled: bool) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.set_min_height(30.0);
        ui.label(RichText::new(text).size(13.0).color(if enabled { LABEL } else { DIM }));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.add_space(8.0);
            changed = switch(ui, on, enabled).changed();
        });
    });
    changed
}

fn device_picker(ui: &mut egui::Ui, id: &str, current: &mut String, list: Option<&[capture::Device]>, none_text: &str) -> bool {
    let mut changed = false;
    let shown = match list.and_then(|l| l.iter().find(|d| d.id == *current)) {
        Some(d) => d.name.clone(),
        None if current.is_empty() => none_text.to_string(),
        None => format!("{current} (not found)"),
    };
    egui::ComboBox::from_id_salt(id)
        .selected_text(RichText::new(shown).size(14.0))
        .width(ui.available_width() - 8.0)
        .height(300.0)
        .show_ui(ui, |ui| match list {
            None => {
                ui.label(RichText::new("Looking for devices…").color(MUTED));
            }
            Some([]) => {
                ui.label(RichText::new("None found. Plug one in and press Refresh.").color(MUTED));
            }
            Some(l) => {
                for d in l {
                    if ui.selectable_label(*current == d.id, &d.name).clicked() && *current != d.id {
                        *current = d.id.clone();
                        changed = true;
                    }
                }
            }
        });
    changed
}

impl ConsoleCastApp {
    /// Copies a PNG into the frames folder and uses it.
    fn add_custom_frame(&mut self, path: &std::path::Path) {
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
        if !matches!(ext.as_str(), "png" | "webp") {
            self.error = Some("Frames must be PNG pictures with a see-through middle.".into());
            return;
        }
        let dir = config::CameraSettings::frames_dir();
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("frame");
        let stem: String = stem.chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).take(40).collect();
        let mut dest = dir.join(format!("{stem}.{ext}"));
        let mut n = 2;
        while dest.exists() {
            dest = dir.join(format!("{stem}-{n}.{ext}"));
            n += 1;
        }
        match std::fs::create_dir_all(&dir).and_then(|_| std::fs::copy(path, &dest)) {
            Ok(_) => {
                let d = dest.to_string_lossy().into_owned();
                self.cfg.camera.custom_frames.push(d.clone());
                self.cfg.camera.custom_frame = d;
                self.cfg.camera.frame = FrameStyle::Custom;
                self.save();
            }
            Err(e) => self.error = Some(format!("Couldn't add that frame: {e}")),
        }
    }

    fn studio_screen(&mut self, ui: &mut egui::Ui) {
        let cam = self.cfg.camera.enabled;
        let muted = self.hub.mic.muted.load(Ordering::Relaxed);
        let mic_text = match (self.cfg.mic.enabled, muted) {
            (false, _) => "Mic off",
            (true, true) => "Mic muted",
            (true, false) => "Mic on",
        };
        let status = format!("{} · {mic_text}", if cam { "Camera on" } else { "Camera off" });
        let dot = if muted && self.cfg.mic.enabled {
            WARN
        } else if cam || self.cfg.mic.enabled {
            OK_GREEN
        } else {
            DIM
        };
        let mut back = false;
        self.header(ui, "Camera & mic", "Put yourself on the stream, framed your way", |ui| {
            back = self.guide_back(ui, cam || self.cfg.mic.enabled);
            status_pill(ui, &status, dot, PANEL);
        });
        if back {
            self.screen = Screen::Main;
        }
        ui.add_space(20.0);

        // PNG frames dropped on the window.
        let dropped: Vec<PathBuf> = ui.ctx().input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).filter(|p| !p.as_os_str().is_empty()).collect());
        for p in dropped {
            self.add_custom_frame(&p);
        }

        if let Some(err) = self.error.clone() {
            if banner(ui, &err, true) {
                self.error = None;
            }
            ui.add_space(12.0);
        }
        if self.live {
            let text = if self.live_cam || !cam {
                "You're live. Frame, colour and gamertag change right away; corner and size apply next time you go live."
            } else {
                "You're live. The camera joins the stream next time you go live."
            };
            banner(ui, text, false);
            ui.add_space(12.0);
        }

        let avail = ui.available_rect_before_wrap();
        let left = Rect::from_min_max(avail.min, Pos2::new(avail.right() - ASIDE_W - 20.0, avail.bottom()));
        let right = Rect::from_min_max(Pos2::new(avail.right() - ASIDE_W, avail.top()), avail.max);

        let mut lui = ui.new_child(egui::UiBuilder::new().max_rect(left).layout(egui::Layout::top_down(egui::Align::LEFT)));
        let max_h = (left.height() - 16.0 - 150.0).max(180.0);
        let h = (left.width() * 9.0 / 16.0).min(max_h);
        self.studio_preview(&mut lui, left.width(), h, false);
        lui.add_space(16.0);
        self.audio_cards(&mut lui, left.width());

        let mut rui = ui.new_child(egui::UiBuilder::new().max_rect(right).layout(egui::Layout::top_down(egui::Align::LEFT)));
        egui::Frame::new()
            .fill(PANEL)
            .stroke(Stroke::new(1.0, BORDER))
            .corner_radius(20)
            .inner_margin(egui::Margin { left: 22, right: 10, top: 22, bottom: 22 })
            .show(&mut rui, |ui| {
                ui.set_width(ASIDE_W - 34.0);
                ui.set_height(right.height() - 46.0);
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    ui.set_width(ASIDE_W - 46.0);
                    self.camera_panel(ui);
                    ui.add_space(18.0);
                    ui.separator();
                    ui.add_space(14.0);
                    self.mic_panel(ui);
                });
            });
    }

    fn studio_preview(&mut self, ui: &mut egui::Ui, w: f32, h: f32, edit_overlays: bool) {
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, h), Sense::click_and_drag());
        let painter = ui.painter_at(rect);
        let radius = 20.0;
        let pic = Rect::from_center_size(rect.center(), Vec2::new(rect.width().min(rect.height() * 16.0 / 9.0), rect.height().min(rect.width() * 9.0 / 16.0)));
        painter.rect_filled(rect, radius, Color32::from_rgb(0x11, 0x13, 0x18));
        match (&self.texture, self.session.is_some()) {
            (Some(t), true) => {
                egui::Image::new((t.id(), pic.size())).paint_at(ui, pic);
            }
            _ => {
                // A stand-in game scene, so the frame can be judged against something.
                let k = |x: f32, y: f32| Pos2::new(pic.left() + pic.width() * x, pic.top() + pic.height() * y);
                painter.rect_filled(pic, radius, Color32::from_rgb(0x13, 0x13, 0x1A));
                let hills: [(Color32, &[(f32, f32)]); 2] = [
                    (Color32::from_rgb(0x1B, 0x1B, 0x24), &[(0.0, 0.69), (0.16, 0.48), (0.29, 0.62), (0.45, 0.4), (0.61, 0.6), (0.76, 0.44), (1.0, 0.67)]),
                    (Color32::from_rgb(0x22, 0x22, 0x2D), &[(0.0, 0.8), (0.21, 0.67), (0.4, 0.78), (0.6, 0.68), (0.8, 0.77), (1.0, 0.71)]),
                ];
                for (c, pts) in hills {
                    // Vertical slices keep every polygon convex.
                    for w2 in pts.windows(2) {
                        let (a, b) = (w2[0], w2[1]);
                        painter.add(egui::Shape::convex_polygon(vec![k(a.0, a.1), k(b.0, b.1), k(b.0, 0.999), k(a.0, 0.999)], c, Stroke::NONE));
                    }
                }
                painter.circle_filled(k(0.78, 0.21), pic.height() * 0.08, Color32::from_rgb(0x2A, 0x2A, 0x36));
                let msg = if self.session.is_some() { "Waiting for the console's picture…" } else { "Connect your console to see your game here" };
                painter.text(k(0.5, 0.3), Align2::CENTER_CENTER, msg, FontId::proportional(13.0), MUTED);
            }
        }
        self.paint_overlays(ui, pic, edit_overlays);
        // The Camera & mic screen always shows the camera, to place it.
        if !edit_overlays || self.shown_scene(true).camera {
            self.paint_camera(ui, pic, 1.0);
        }
        if edit_overlays {
            self.edit_overlays_on(ui, &resp, pic);
        } else {
            self.edit_camera_on(ui, &resp, pic);
        }
        painter.rect_stroke(rect, radius, Stroke::new(1.0, FIELD_BORDER), StrokeKind::Inside);
        let scrim = Color32::from_rgba_unmultiplied(10, 10, 11, 190);
        chip(&painter, rect.left_top() + Vec2::new(16.0, 16.0), "PREVIEW · WHAT VIEWERS SEE", scrim, LABEL, false);
        if self.cfg.camera.enabled && !edit_overlays {
            let note = if self.studio.building() {
                Some("Drawing the frame…")
            } else if self.cfg.camera.device.is_empty() {
                Some("Pick a camera on the right")
            } else if !self.studio.camera_live() && self.studio.cam_error.is_none() {
                Some("Starting the camera…")
            } else {
                None
            };
            if let Some(n) = note {
                chip(&painter, rect.right_top() + Vec2::new(-16.0, 16.0), n, scrim, TEXT, true);
            }
        }
    }

    fn audio_cards(&mut self, ui: &mut egui::Ui, w: f32) {
        let cw = (w - 12.0) / 2.0;
        let mut changed = false;
        let game_on = self.session.is_some();
        let muted = self.hub.mic.muted.load(Ordering::Relaxed);
        let mic_on = self.cfg.mic.enabled && self.studio.mic_live() && !muted;
        let mic_value = if !self.cfg.mic.enabled {
            "Off".to_string()
        } else if muted {
            "Muted".to_string()
        } else {
            format!("{:.0}%", self.cfg.mic.volume * 100.0)
        };
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 12.0;
            for which in 0..2 {
                egui::Frame::new().fill(PANEL).stroke(Stroke::new(1.0, BORDER)).corner_radius(16).inner_margin(egui::Margin::symmetric(16, 14)).show(ui, |ui| {
                    ui.set_width(cw - 34.0);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 8.0;
                        let (title, value, levels, on) = if which == 0 {
                            ("Console game audio", format!("{:.0}%", self.cfg.mic.game_volume * 100.0), &self.meter, game_on)
                        } else {
                            ("Microphone", mic_value.clone(), &self.mic_meter, mic_on)
                        };
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(title).size(13.0).strong().color(LABEL));
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.label(RichText::new(value).size(12.0).color(MUTED));
                            });
                    });
                    level_bars(ui, levels, on);
                    ui.spacing_mut().slider_width = ui.available_width() - 8.0;
                    let r = if which == 0 {
                        ui.add(egui::Slider::new(&mut self.cfg.mic.game_volume, 0.0..=1.0).show_value(false))
                    } else {
                        ui.add_enabled(self.cfg.mic.enabled, egui::Slider::new(&mut self.cfg.mic.volume, 0.0..=2.0).show_value(false))
                    };
                    changed |= r.changed();
                    });
                });
            }
        });
        ui.add_space(8.0);
        let note = if self.cfg.mic.enabled {
            "Your voice and the game are mixed into one track before it goes to every platform."
        } else {
            "Turn on the microphone to talk to your viewers."
        };
        ui.label(RichText::new(note).size(12.0).color(DIM));
        if changed {
            self.settings_dirty = true;
        }
    }

    fn camera_panel(&mut self, ui: &mut egui::Ui) {
        let mut dirty = false;
        let live_locked = self.live;
        ui.spacing_mut().item_spacing.y = 6.0;
        ui.horizontal(|ui| {
            ui.label(RichText::new("Camera").font(heading(20.0)).color(TEXT));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_space(8.0);
                dirty |= switch(ui, &mut self.cfg.camera.enabled, true).changed();
            });
        });
        if !self.cfg.camera.enabled {
            ui.label(RichText::new("Show your webcam over the game, in a frame of your choice.").size(12.0).color(DIM));
            ui.add_space(6.0);
        }

        ui.horizontal(|ui| {
            field_label(ui, "Device");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_space(8.0);
                let label = if self.studio.listing() { "Looking…" } else { "Refresh" };
                if link_button(ui, label).clicked() {
                    self.studio.refresh_devices(self.ffmpeg.as_deref());
                }
            });
        });
        let cams = self.studio.devices.as_ref().map(|d| d.cameras.clone());
        if device_picker(ui, "cam-device", &mut self.cfg.camera.device, cams.as_deref(), "Choose a camera") {
            self.studio.retry();
            dirty = true;
        }
        if let Some(err) = self.studio.cam_error.clone().filter(|_| self.cfg.camera.enabled) {
            ui.label(RichText::new(err).size(12.0).color(RED_SOFT));
            if link_button(ui, "Try again").clicked() {
                self.studio.retry();
            }
        }
        ui.add_space(10.0);

        field_label(ui, "Frame");
        let accent = rgb(self.cfg.camera.accent);
        let cols = 4usize;
        let gap = 6.0;
        let tw = (ui.available_width() - 8.0 - gap * (cols - 1) as f32) / cols as f32;
        for row in FrameStyle::ALL.chunks(cols) {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for style in row {
                    let (r, resp) = ui.allocate_exact_size(Vec2::new(tw, 70.0), Sense::click());
                    let on = self.cfg.camera.frame == *style;
                    let p = ui.painter();
                    p.rect_filled(r, 12.0, BG);
                    let stroke = if on {
                        Stroke::new(2.0, ACCENT)
                    } else if resp.hovered() {
                        Stroke::new(1.0, Color32::from_rgb(0x3F, 0x3F, 0x46))
                    } else {
                        Stroke::new(1.0, FIELD_BORDER)
                    };
                    p.rect_stroke(r, 12.0, stroke, StrokeKind::Inside);
                    let bw = if *style == FrameStyle::Circle { 26.0 } else { 40.0 };
                    let b = Rect::from_center_size(r.center() - Vec2::new(0.0, 10.0), Vec2::new(bw, 26.0));
                    paint_frame_tile(p, b, *style, accent);
                    p.text(Pos2::new(r.center().x, r.bottom() - 13.0), Align2::CENTER_CENTER, style.label(), FontId::proportional(11.0), LABEL);
                    if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() && !on {
                        self.cfg.camera.frame = *style;
                        dirty = true;
                    }
                }
            });
        }
        if let Some(n) = self.studio.art_note().filter(|_| self.cfg.camera.enabled) {
            ui.label(RichText::new(n).size(12.0).color(WARN));
        }
        let style = self.cfg.camera.frame;

        if style == FrameStyle::Custom {
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                field_label(ui, "My frames");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add_space(8.0);
                    if link_button(ui, "+ Add PNG…").clicked() {
                        if let Some(p) = rfd::FileDialog::new().add_filter("PNG picture", &["png", "webp"]).set_title("Choose a frame").pick_file() {
                            self.add_custom_frame(&p);
                        }
                    }
                });
            });
            let mut remove = None;
            let mut pick = None;
            for (i, f) in self.cfg.camera.custom_frames.iter().enumerate() {
                let name = std::path::Path::new(f).file_name().and_then(|n| n.to_str()).unwrap_or(f);
                let on = *f == self.cfg.camera.custom_frame;
                egui::Frame::new()
                    .fill(if on { RAISED } else { BG })
                    .stroke(Stroke::new(1.0, if on { ACCENT } else { FIELD_BORDER }))
                    .corner_radius(10)
                    .inner_margin(egui::Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width() - 8.0);
                        ui.horizontal(|ui| {
                            if ui.add(egui::Label::new(RichText::new(name).size(13.0).color(TEXT)).truncate().sense(Sense::click())).clicked() {
                                pick = Some(i);
                            }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.add(egui::Button::new(RichText::new("✕").color(MUTED)).frame(false)).on_hover_text("Remove this frame").clicked() {
                                    remove = Some(i);
                                }
                                if on {
                                    ui.label(RichText::new("IN USE").size(10.0).strong().color(ACCENT));
                                }
                            });
                        });
                    });
            }
            if self.cfg.camera.custom_frames.is_empty() {
                ui.label(
                    RichText::new("Add a PNG with a see-through middle, or drop one on this window. ConsoleCast fits your camera into the see-through part.")
                        .size(12.0)
                        .color(DIM),
                );
            }
            if let Some(i) = pick {
                self.cfg.camera.custom_frame = self.cfg.camera.custom_frames[i].clone();
                dirty = true;
            }
            if let Some(i) = remove {
                let f = self.cfg.camera.custom_frames.remove(i);
                if std::path::Path::new(&f).starts_with(config::CameraSettings::frames_dir()) {
                    let _ = std::fs::remove_file(&f);
                }
                if self.cfg.camera.custom_frame == f {
                    self.cfg.camera.custom_frame = self.cfg.camera.custom_frames.first().cloned().unwrap_or_default();
                }
                dirty = true;
            }
        }

        if !matches!(style, FrameStyle::None | FrameStyle::Custom) {
            ui.add_space(8.0);
            field_label(ui, "Colour");
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                for c in ACCENTS {
                    let (r, resp) = ui.allocate_exact_size(Vec2::splat(32.0), Sense::click());
                    let on = self.cfg.camera.accent == c;
                    ui.painter().circle_filled(r.center(), 13.0, rgb(c));
                    if on {
                        ui.painter().circle_stroke(r.center(), 15.5, Stroke::new(2.0, TEXT));
                    }
                    if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() && !on {
                        self.cfg.camera.accent = c;
                        dirty = true;
                    }
                }
            });
        }

        if style.has_tag() {
            ui.add_space(6.0);
            dirty |= switch_row(ui, "Show gamertag", &mut self.cfg.camera.show_tag, true);
            if self.cfg.camera.show_tag {
                let w = ui.available_width() - 8.0;
                dirty |= ui.add(field(&mut self.cfg.camera.gamertag, "Your gamertag").char_limit(24).desired_width(w)).changed();
                dirty |= ui.add(field(&mut self.cfg.camera.second_line, "Second line (optional)").char_limit(32).desired_width(w)).changed();
            }
        }
        if matches!(style, FrameStyle::Neon | FrameStyle::Circle) {
            dirty |= switch_row(ui, "Glow brighter when I talk", &mut self.cfg.camera.glow_on_talk, true);
        }

        ui.add_space(8.0);
        ui.horizontal_top(|ui| {
            ui.vertical(|ui| {
                field_label(ui, "Corner");
                let (grid, _) = ui.allocate_exact_size(Vec2::new(92.0, 64.0), Sense::hover());
                for (i, c) in Corner::ALL.iter().enumerate() {
                    let x = grid.left() + if c.left() { 0.0 } else { 48.0 };
                    let y = grid.top() + if c.top() { 0.0 } else { 34.0 };
                    let r = Rect::from_min_size(Pos2::new(x, y), Vec2::new(44.0, 30.0));
                    let resp = ui.interact(r, egui::Id::unique(("cam-corner", i)), if live_locked { Sense::hover() } else { Sense::click() });
                    let on = self.cfg.camera.corner == *c && self.cfg.camera.pos.is_none();
                    let fill = if on { ACCENT.gamma_multiply(0.25) } else { BG };
                    ui.painter().rect_filled(r, 7.0, fill);
                    ui.painter().rect_stroke(r, 7.0, Stroke::new(1.0, if on { ACCENT } else { FIELD_BORDER }), StrokeKind::Inside);
                    if resp.clicked() && !on {
                        self.cfg.camera.corner = *c;
                        self.cfg.camera.pos = None;
                        dirty = true;
                    }
                }
            });
            ui.add_space(12.0);
            ui.vertical(|ui| {
                field_label(ui, "Size");
                let (track, _) = ui.allocate_exact_size(Vec2::new(ui.available_width() - 8.0, 40.0), Sense::hover());
                ui.painter().rect_filled(track, 10.0, BG);
                ui.painter().rect_stroke(track, 10.0, Stroke::new(1.0, FIELD_BORDER), StrokeKind::Inside);
                let inner = track.shrink(3.0);
                let bw = (inner.width() - 6.0) / 3.0;
                for (i, s) in CamSize::ALL.iter().enumerate() {
                    let r = Rect::from_min_size(Pos2::new(inner.left() + i as f32 * (bw + 3.0), inner.top()), Vec2::new(bw, inner.height()));
                    let resp = ui.interact(r, egui::Id::unique(("cam-size", i)), if live_locked { Sense::hover() } else { Sense::click() });
                    let on = self.cfg.camera.size == *s && (self.cfg.camera.scale - 1.0).abs() < 0.01;
                    if on {
                        ui.painter().rect_filled(r, 8.0, if live_locked { LABEL } else { TEXT });
                    }
                    ui.painter().text(r.center(), Align2::CENTER_CENTER, s.label(), heading(13.0), if on { BG } else { MUTED });
                    if resp.clicked() && !on {
                        self.cfg.camera.size = *s;
                        self.cfg.camera.scale = 1.0;
                        dirty = true;
                    }
                }
            });
        });
        let t = if live_locked {
            "Place and size are locked while you're live."
        } else {
            "Or drag the camera on the preview to put it anywhere, and drag its corner to resize it."
        };
        ui.label(RichText::new(t).size(12.0).color(DIM));
        ui.add_space(10.0);
        dirty |= self.camera_effects(ui);
        if dirty {
            self.settings_dirty = true;
        }
    }

    /// Green screen, colour correction and a LUT look for the webcam.
    fn camera_effects(&mut self, ui: &mut egui::Ui) -> bool {
        let mut dirty = false;
        let fx = &mut self.cfg.camera.fx;
        field_label(ui, "Green screen");
        let labels: Vec<&str> = config::KeyMode::ALL.iter().map(|k| k.label()).collect();
        let cur = config::KeyMode::ALL.iter().position(|k| *k == fx.key).unwrap_or(0);
        ui.scope(|ui| {
            ui.set_width(ui.available_width() - 8.0);
            if let Some(i) = segmented(ui, &labels, cur, true) {
                fx.key = config::KeyMode::ALL[i];
                dirty = true;
            }
        });
        if fx.key != config::KeyMode::Off {
            if fx.key == config::KeyMode::Color {
                ui.horizontal(|ui| {
                    field_label(ui, "Colour to remove");
                    dirty |= ui.color_edit_button_srgb(&mut fx.key_color).changed();
                });
            }
            dirty |= fx_slider(ui, "Remove", &format!("{:.0}%", fx.similarity / 0.3 * 100.0), &mut fx.similarity, 0.01..=0.3);
            dirty |= fx_slider(ui, "Soft edge", &format!("{:.0}%", fx.smoothness / 0.3 * 100.0), &mut fx.smoothness, 0.005..=0.3);
            if fx.key != config::KeyMode::Color {
                dirty |= switch_row(ui, "Take the colour cast off edges", &mut fx.spill, true);
            }
            ui.label(RichText::new("Light the screen evenly. With the frame set to None you float over the game.").size(12.0).color(DIM));
        }
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            field_label(ui, "Colour correction");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_space(8.0);
                let plain = fx.brightness.abs() < 0.005 && (fx.contrast - 1.0).abs() < 0.005 && (fx.saturation - 1.0).abs() < 0.005;
                if !plain && link_button(ui, "Reset").clicked() {
                    (fx.brightness, fx.contrast, fx.saturation) = (0.0, 1.0, 1.0);
                    dirty = true;
                }
            });
        });
        dirty |= fx_slider(ui, "Brightness", &format!("{:+.0}", fx.brightness * 200.0), &mut fx.brightness, -0.5..=0.5);
        dirty |= fx_slider(ui, "Contrast", &format!("{:.0}%", fx.contrast * 100.0), &mut fx.contrast, 0.5..=2.0);
        dirty |= fx_slider(ui, "Saturation", &format!("{:.0}%", fx.saturation * 100.0), &mut fx.saturation, 0.0..=2.0);
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            field_label(ui, "Look (LUT)");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_space(8.0);
                if !fx.lut.is_empty() && link_button(ui, "Remove").clicked() {
                    fx.lut.clear();
                    dirty = true;
                }
                if link_button(ui, "Choose .cube…").clicked() {
                    if let Some(p) = rfd::FileDialog::new().add_filter("LUT", &["cube"]).set_title("Choose a colour look").pick_file() {
                        fx.lut = p.to_string_lossy().into_owned();
                        dirty = true;
                    }
                }
            });
        });
        if fx.lut.is_empty() {
            ui.label(RichText::new("Give your camera a colour look from a .cube file.").size(12.0).color(DIM));
        } else {
            let name = std::path::Path::new(&fx.lut).file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
            path_chip(ui, &name);
            dirty |= fx_slider(ui, "Strength", &format!("{:.0}%", fx.lut_mix * 100.0), &mut fx.lut_mix, 0.0..=1.0);
        }
        if let Some(e) = self.studio.fx_error.clone().filter(|_| !self.cfg.camera.fx.lut.is_empty()) {
            ui.label(RichText::new(e).size(12.0).color(RED_SOFT));
        }
        dirty
    }

    fn mic_panel(&mut self, ui: &mut egui::Ui) {
        let mut dirty = false;
        ui.spacing_mut().item_spacing.y = 6.0;
        ui.horizontal(|ui| {
            ui.label(RichText::new("Microphone").font(heading(20.0)).color(TEXT));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_space(8.0);
                dirty |= switch(ui, &mut self.cfg.mic.enabled, true).changed();
            });
        });
        field_label(ui, "Device");
        let mics = self.studio.devices.as_ref().map(|d| d.mics.clone());
        if device_picker(ui, "mic-device", &mut self.cfg.mic.device, mics.as_deref(), "Choose a microphone") {
            self.studio.retry();
            dirty = true;
        }
        if let Some(err) = self.studio.mic_error.clone().filter(|_| self.cfg.mic.enabled) {
            ui.label(RichText::new(err).size(12.0).color(RED_SOFT));
            if link_button(ui, "Try again").clicked() {
                self.studio.retry();
            }
        }
        ui.add_space(6.0);
        let muted = self.hub.mic.muted.load(Ordering::Relaxed);
        ui.horizontal(|ui| {
            let (text, fill, fg) = if muted { ("Unmute", WARN_BG, WARN) } else { ("Mute", RAISED, LABEL) };
            let b = egui::Button::new(RichText::new(text).size(13.0).strong().color(fg))
                .fill(fill)
                .stroke(Stroke::new(1.0, FIELD_BORDER))
                .corner_radius(255)
                .min_size(Vec2::new(88.0, 34.0));
            if ui.add_enabled(self.cfg.mic.enabled, b).clicked() {
                self.hub.mic.muted.store(!muted, Ordering::Relaxed);
            }
            let keys = self.cfg.hotkey(HotkeyAction::MuteMic);
            let hint = if keys.is_empty() { "Set a mute hotkey in Settings".to_string() } else { format!("or {}, even from another app", hotkeys::display(keys)) };
            ui.add(egui::Label::new(RichText::new(hint).size(12.0).color(DIM)).wrap());
        });
        ui.add_space(4.0);
        dirty |= switch_row(ui, "Noise suppression", &mut self.cfg.mic.noise_suppression, true);
        dirty |= switch_row(ui, "Lower game audio while I talk", &mut self.cfg.mic.duck, true);
        dirty |= switch_row(ui, "Noise gate (silence between words)", &mut self.cfg.mic.gate, true);
        dirty |= switch_row(ui, "Compressor (evens out loud and quiet)", &mut self.cfg.mic.compressor, true);
        dirty |= switch_row(ui, "Limiter (never too loud)", &mut self.cfg.mic.limiter, true);
        for (label, v) in [("Bass", &mut self.cfg.mic.bass_db), ("Treble", &mut self.cfg.mic.treble_db)] {
            ui.horizontal(|ui| {
                field_label(ui, label);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add_space(8.0);
                    ui.label(RichText::new(format!("{:+.0} dB", *v)).size(12.0).color(MUTED));
                });
            });
            ui.spacing_mut().slider_width = ui.available_width() - 8.0;
            dirty |= ui.add(egui::Slider::new(v, -10.0..=10.0).step_by(1.0).show_value(false)).changed();
        }
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            field_label(ui, "Voice delay");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_space(8.0);
                ui.label(RichText::new(format!("{} ms", self.cfg.mic.delay_ms)).size(12.0).color(MUTED));
            });
        });
        ui.spacing_mut().slider_width = ui.available_width() - 8.0;
        dirty |= ui.add(egui::Slider::new(&mut self.cfg.mic.delay_ms, 0..=500).step_by(10.0).show_value(false)).changed();
        ui.label(
            RichText::new("Holds your voice back to line up with the console's picture, which arrives a little late over Remote Play.")
                .size(12.0)
                .color(DIM),
        );
        ui.add_space(14.0);
        ui.separator();
        ui.add_space(10.0);
        self.other_sounds(ui, &mut dirty);
        ui.add_space(14.0);
        ui.separator();
        ui.add_space(10.0);
        self.headphones(ui, &mut dirty);
        if dirty {
            self.settings_dirty = true;
        }
    }

    /// Hearing the stream yourself.
    fn headphones(&mut self, ui: &mut egui::Ui, dirty: &mut bool) {
        ui.label(RichText::new("Headphones").font(heading(20.0)).color(TEXT));
        ui.label(RichText::new("Hear what goes into the stream on this computer. Use headphones: from speakers, your mic would pick it up again.").size(12.0).color(DIM));
        *dirty |= switch_row(ui, "Play it for me", &mut self.cfg.monitor.on, true);
        if !self.cfg.monitor.on {
            return;
        }
        let list = self.monitor.devices();
        if list.is_none() && !std::mem::replace(&mut self.monitor_looked, true) {
            self.monitor.refresh();
        }
        let m = &mut self.cfg.monitor;
        let usual = "This computer's usual device";
        egui::ComboBox::from_id_salt("monitor-device")
            .selected_text(RichText::new(if m.device.is_empty() { usual } else { &m.device_name }).size(14.0))
            .width(ui.available_width() - 8.0)
            .truncate()
            .show_ui(ui, |ui| {
                let none = [(String::new(), usual.to_string())];
                for (id, name) in none.iter().chain(list.iter().flatten()) {
                    if ui.selectable_label(m.device == *id, name).clicked() {
                        (m.device, m.device_name) = (id.clone(), name.clone());
                        *dirty = true;
                    }
                }
            });
        if link_button(ui, "Look for devices again").clicked() {
            self.monitor.refresh();
        }
        if let Some(e) = self.monitor.error() {
            ui.label(RichText::new(e).size(12.0).color(RED_SOFT));
        }
        *dirty |= volume_row(ui, &mut m.volume);
        *dirty |= switch_row(ui, "The game", &mut m.game, true);
        *dirty |= switch_row(ui, "My voice", &mut m.voice, true);
        *dirty |= switch_row(ui, "Music, clips and other sounds", &mut m.other, true);
        // Something captured that hears this too.
        let names = self.studio.devices.as_ref().map(|d| d.mics.clone()).unwrap_or_default();
        let name = |id: &str| names.iter().find(|d| d.id == id).map_or(id.to_string(), |d| d.name.clone());
        let mut inputs: Vec<String> = self.cfg.audio_sources.iter().filter(|s| s.enabled && !s.muted).map(|s| name(&s.device)).collect();
        if self.cfg.mic.enabled {
            inputs.push(name(&self.cfg.mic.device));
        }
        if self.cfg.source.kind != config::SourceKind::Console {
            inputs.push(name(&self.cfg.source.audio));
        }
        if let Some(i) = inputs.iter().find(|i| crate::monitor::loops(i, &self.cfg.monitor.device_name)) {
            ui.label(RichText::new(format!("{i} captures what this computer plays, so viewers would hear these sounds twice or echoing. Turn it off, or play this on another device.")).size(12.0).color(WARN));
        }
    }

    /// More sounds mixed into the stream (desktop audio, a music player…).
    fn other_sounds(&mut self, ui: &mut egui::Ui, dirty: &mut bool) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Other sounds").font(heading(20.0)).color(TEXT));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_space(8.0);
                if link_button(ui, "+ Add").clicked() {
                    self.cfg.audio_sources.push(AudioSource::default());
                    self.studio.refresh_devices(self.ffmpeg.as_deref());
                    *dirty = true;
                }
            });
        });
        let how = if cfg!(target_os = "macos") {
            "Mix in another sound. For your Mac's own sound, install BlackHole and pick it here."
        } else {
            "Mix in another sound. For this PC's own sound (Discord, music), turn on Stereo Mix in Windows' sound settings, or install VB-Cable, then pick it here."
        };
        ui.label(RichText::new(how).size(12.0).color(DIM));
        let devices = self.studio.devices.as_ref().map(|d| d.mics.clone());
        let mut remove = None;
        for i in 0..self.cfg.audio_sources.len() {
            ui.add_space(6.0);
            let level = self.aux_levels.get(i).copied().unwrap_or(0.0);
            let err = self.studio.aux_error(i);
            egui::Frame::new().fill(BG).stroke(Stroke::new(1.0, BORDER)).corner_radius(12).inner_margin(10).show(ui, |ui| {
                ui.set_width(ui.available_width() - 8.0);
                let src = &mut self.cfg.audio_sources[i];
                ui.horizontal(|ui| {
                    *dirty |= switch(ui, &mut src.enabled, true).changed();
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.add(egui::Button::new(RichText::new(DISMISS_GLYPH).color(MUTED)).frame(false)).on_hover_text("Remove this sound").clicked() {
                            remove = Some(i);
                        }
                        let (text, fg) = if src.muted { ("Unmute", WARN) } else { ("Mute", LABEL) };
                        if ui.add(egui::Button::new(RichText::new(text).size(12.0).color(fg)).frame(false)).clicked() {
                            src.muted = !src.muted;
                            *dirty = true;
                        }
                    });
                });
                if device_picker(ui, &format!("aux-device-{i}"), &mut src.device, devices.as_deref(), "Choose a sound device") {
                    *dirty = true;
                }
                ui.horizontal(|ui| {
                    ui.spacing_mut().slider_width = ui.available_width() - 60.0;
                    *dirty |= ui.add(egui::Slider::new(&mut src.volume, 0.0..=2.0).show_value(false)).changed();
                    ui.label(RichText::new(format!("{:.0}%", src.volume * 100.0)).size(12.0).color(MUTED));
                });
                let (bar, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 4.0), Sense::hover());
                ui.painter().rect_filled(bar, 2.0, RAISED);
                let mut lit = bar;
                lit.set_width(bar.width() * level.clamp(0.0, 1.0));
                ui.painter().rect_filled(lit, 2.0, if src.muted { DIM } else { OK_GREEN });
                if let Some(e) = err.filter(|_| src.enabled) {
                    ui.label(RichText::new(e).size(12.0).color(RED_SOFT));
                }
            });
        }
        if let Some(i) = remove {
            self.cfg.audio_sources.remove(i);
            *dirty = true;
        }
    }
}

/// A header pill with an optional coloured dot; red-tinted when `active`.
fn dot_pill(ui: &mut egui::Ui, text: &str, dot: Option<Color32>, active: bool, enabled: bool) -> egui::Response {
    let fg = if !enabled { DIM } else if active { TEXT } else { LABEL };
    let g = ui.painter().layout_no_wrap(text.to_string(), FontId::proportional(13.0), fg);
    let dot_w = if dot.is_some() { 16.0 } else { 0.0 };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(g.size().x + dot_w + 28.0, 36.0), if enabled { Sense::click() } else { Sense::hover() });
    let fill = if active {
        RED_BG
    } else if resp.hovered() && enabled {
        PANEL
    } else {
        Color32::TRANSPARENT
    };
    let p = ui.painter();
    p.rect_filled(rect, 18.0, fill);
    p.rect_stroke(rect, 18.0, Stroke::new(1.0, if active { RED_BORDER } else { FIELD_BORDER }), StrokeKind::Inside);
    if let Some(d) = dot {
        p.circle_filled(Pos2::new(rect.left() + 18.0, rect.center().y), 4.0, if enabled { d } else { DIM });
    }
    p.galley(Pos2::new(rect.left() + 14.0 + dot_w, rect.center().y - g.size().y / 2.0), g, fg);
    if enabled { resp.on_hover_cursor(egui::CursorIcon::PointingHand) } else { resp }
}

/// Opens a folder in Explorer / Finder.
fn open_folder(dir: &std::path::Path) {
    let _ = std::fs::create_dir_all(dir);
    let app = if cfg!(target_os = "macos") { "open" } else { "explorer" };
    let _ = std::process::Command::new(app).arg(dir).spawn();
}

/// Title of a section on the settings screens.
fn section(ui: &mut egui::Ui, title: &str, sub: &str) {
    ui.label(RichText::new(title).font(heading(20.0)).color(TEXT));
    if !sub.is_empty() {
        ui.label(RichText::new(sub).size(12.0).color(DIM));
    }
    ui.add_space(6.0);
}

const OVERLAY_COLORS: [[u8; 3]; 6] = [[0xF4, 0xF4, 0xF5], [0xC5, 0xF0, 0x4A], [0x38, 0xBD, 0xF8], [0xF4, 0x72, 0xB6], [0xFA, 0xCC, 0x15], [0xEF, 0x44, 0x44]];

impl ConsoleCastApp {
    fn overlays_screen(&mut self, ui: &mut egui::Ui) {
        let ei = self.edit_index();
        let n = self.cfg.scenes[ei].overlays.len();
        let shown = self.cfg.scenes[ei].overlays.iter().filter(|o| o.visible).count();
        let (status, dot) = if n == 0 {
            ("No overlays yet".to_string(), DIM)
        } else if self.cfg.overlays_hidden {
            ("All hidden".to_string(), WARN)
        } else {
            (format!("{shown} of {n} showing"), OK_GREEN)
        };
        self.capture_keys(ui.ctx());
        self.header(ui, "Scenes", "What viewers see: your game with overlays, or a cover like Starting soon", |ui| status_pill(ui, &status, dot, PANEL));
        ui.add_space(20.0);
        if let Some(err) = self.error.clone() {
            if banner(ui, &err, true) {
                self.error = None;
            }
            ui.add_space(12.0);
        }
        if self.live {
            let text = if self.live_gfx || n == 0 {
                "You're live. Changes to scenes show on the stream right away."
            } else {
                "You're live. Scene covers and overlays join the stream next time you go live (recordings started now include them)."
            };
            banner(ui, text, false);
            ui.add_space(12.0);
        }

        let avail = ui.available_rect_before_wrap();
        let left = Rect::from_min_max(avail.min, Pos2::new(avail.right() - ASIDE_W - 20.0, avail.bottom()));
        let right = Rect::from_min_max(Pos2::new(avail.right() - ASIDE_W, avail.top()), avail.max);
        let mut lui = ui.new_child(egui::UiBuilder::new().max_rect(left).layout(egui::Layout::top_down(egui::Align::LEFT)));
        self.scene_strip(&mut lui, true);
        lui.add_space(12.0);
        let h = (left.width() * 9.0 / 16.0).min((lui.available_height() - 40.0).max(180.0));
        self.studio_preview(&mut lui, left.width(), h, true);
        lui.add_space(10.0);
        let hint = if self.editing_other() {
            "Only you see this scene for now: the stream shows the one marked live until you switch."
        } else {
            "Drag an overlay to move it. Click one to change it on the right."
        };
        lui.label(RichText::new(hint).size(12.0).color(DIM));

        let mut rui = ui.new_child(egui::UiBuilder::new().max_rect(right).layout(egui::Layout::top_down(egui::Align::LEFT)));
        egui::Frame::new()
            .fill(PANEL)
            .stroke(Stroke::new(1.0, BORDER))
            .corner_radius(20)
            .inner_margin(egui::Margin { left: 22, right: 10, top: 22, bottom: 22 })
            .show(&mut rui, |ui| {
                ui.set_width(ASIDE_W - 34.0);
                ui.set_height(right.height() - 46.0);
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    ui.set_width(ASIDE_W - 46.0);
                    self.overlay_panel(ui);
                });
            });
    }

    /// A row of scene buttons. On the Stream screen (and on the Scenes screen
    /// outside studio mode) a click puts the scene on the stream; in studio
    /// mode the Scenes screen's buttons pick the scene to look at.
    fn scene_strip(&mut self, ui: &mut egui::Ui, scenes_screen: bool) {
        let mut clicked = None;
        let mut add = false;
        let edit = self.cfg.scenes[self.edit_index()].id;
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(8.0, 8.0);
            if !scenes_screen {
                ui.label(RichText::new("SCENE").size(11.0).strong().color(MUTED));
            }
            for (i, sc) in self.cfg.scenes.iter().enumerate() {
                let on_air = sc.id == self.cfg.scene;
                let picked = scenes_screen && sc.id == edit;
                let key = if i < 9 && !sc.keys.is_empty() { format!("  {}", hotkeys::display(&sc.keys)) } else { String::new() };
                let font = FontId::proportional(13.0);
                let galley = ui.painter().layout_no_wrap(sc.name.clone(), font.clone(), if on_air { TEXT } else { LABEL });
                let kg = ui.painter().layout_no_wrap(key, FontId::proportional(11.0), DIM);
                let dot = if on_air { 14.0 } else { 0.0 };
                let size = Vec2::new(galley.size().x + kg.size().x + dot + 28.0, 34.0);
                let (r, resp) = ui.allocate_exact_size(size, Sense::click());
                let fill = if on_air { Color32::from_rgba_unmultiplied(220, 38, 38, if self.live { 46 } else { 22 }) } else if resp.hovered() { RAISED } else { PANEL };
                let stroke = if picked { Stroke::new(1.5, ACCENT) } else if on_air { Stroke::new(1.0, LIVE_RED.gamma_multiply(0.7)) } else { Stroke::new(1.0, FIELD_BORDER) };
                ui.painter().rect_filled(r, 255.0, fill);
                ui.painter().rect_stroke(r, 255.0, stroke, StrokeKind::Inside);
                let mut x = r.left() + 14.0;
                if on_air {
                    ui.painter().circle_filled(Pos2::new(x + 4.0, r.center().y), 4.0, if self.live { LIVE_RED } else { LIVE_RED.gamma_multiply(0.6) });
                    x += dot;
                }
                let gw = galley.size().x;
                ui.painter().galley(Pos2::new(x, r.center().y - galley.size().y / 2.0), galley, TEXT);
                ui.painter().galley(Pos2::new(x + gw, r.center().y - kg.size().y / 2.0), kg, DIM);
                let tip = if on_air { "On the stream now".to_string() } else if scenes_screen && self.cfg.studio_mode { "Look at and change this scene".to_string() } else { "Switch to this scene".to_string() };
                if resp.on_hover_text(tip).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                    clicked = Some(sc.id);
                }
            }
            if scenes_screen && ui.add(egui::Button::new(RichText::new("+ New scene").size(13.0).color(LABEL)).fill(Color32::TRANSPARENT).stroke(Stroke::new(1.0, FIELD_BORDER)).corner_radius(255).min_size(Vec2::new(0.0, 34.0))).clicked() {
                add = true;
            }
        });
        if let Some(id) = clicked {
            if scenes_screen {
                self.scene_edit = id;
                self.overlay_sel = None;
                if !self.cfg.studio_mode {
                    self.switch_scene(id);
                }
            } else {
                self.switch_scene(id);
            }
        }
        if add {
            let id = self.cfg.scenes.iter().map(|s| s.id).max().unwrap_or(0) + 1;
            self.cfg.scenes.push(config::Scene { id, name: format!("Scene {}", self.cfg.scenes.len() + 1), ..Default::default() });
            self.scene_edit = id;
            self.scene_rename = Some(id);
            self.overlay_sel = None;
            if !self.cfg.studio_mode {
                self.switch_scene(id);
            }
            self.settings_dirty = true;
        }
    }

    /// The scene's own settings, above its overlays. True when changed.
    fn scene_settings(&mut self, ui: &mut egui::Ui) -> bool {
        let mut dirty = false;
        ui.spacing_mut().item_spacing.y = 6.0;
        let ei = self.edit_index();
        let other = self.editing_other();
        let can_delete = self.cfg.scenes.len() > 1;
        let w = ui.available_width() - 8.0;
        let id = self.cfg.scenes[ei].id;
        let mut delete = false;
        if self.scene_rename == Some(id) {
            let sc = &mut self.cfg.scenes[ei];
            let r = ui.add(field(&mut sc.name, "Scene name").char_limit(40).desired_width(w));
            if !r.has_focus() && !r.lost_focus() && !r.gained_focus() {
                r.request_focus();
            }
            dirty |= r.changed();
            if r.lost_focus() {
                if sc.name.trim().is_empty() {
                    sc.name = "Scene".into();
                }
                self.scene_rename = None;
                dirty = true;
            }
        } else {
            ui.horizontal(|ui| {
                let sc = &self.cfg.scenes[ei];
                ui.label(RichText::new(&sc.name).font(heading(20.0)).color(TEXT));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add_space(8.0);
                    if can_delete && link_button(ui, "Delete").clicked() {
                        delete = true;
                    }
                    if link_button(ui, "Rename").clicked() {
                        self.scene_rename = Some(id);
                    }
                });
            });
        }
        let on_air = !other;
        ui.label(RichText::new(if on_air { "On the stream now" } else { "Not on the stream" }).size(12.0).color(if on_air { LIVE_RED } else { DIM }));
        if other {
            ui.add_space(4.0);
            let name = self.cfg.scenes[ei].name.clone();
            if big_button(ui, Vec2::new(w, 40.0), &format!("Switch to {name}"), ACCENT, BG, None, true).clicked() {
                self.switch_scene(id);
            }
        }
        ui.add_space(6.0);
        let mut studio = self.cfg.studio_mode;
        if switch_row(ui, "Studio mode", &mut studio, true) {
            self.cfg.studio_mode = studio;
            if !studio {
                self.scene_edit = self.cfg.scene;
            }
            dirty = true;
        }
        ui.label(RichText::new("Pick a scene, get it ready, then switch to it. The stream keeps the current scene until you do.").size(12.0).color(DIM));
        ui.add_space(8.0);
        field_label(ui, "Scenes change with");
        dirty |= transition_row(ui, &mut self.cfg.transition, w);
        let mut own = self.cfg.scenes[ei].transition.is_some();
        if switch_row(ui, "This scene comes in its own way", &mut own, true) {
            self.cfg.scenes[ei].transition = own.then(|| self.cfg.transition.clone());
            dirty = true;
        }
        if let Some(t) = &mut self.cfg.scenes[ei].transition {
            dirty |= transition_row(ui, t, w);
        }
        if (self.live || self.recording.is_some() || self.replay.is_some()) && self.cfg.is_smooth() != self.smooth_out {
            ui.label(RichText::new("Fully smooth from the next stream or recording you start.").size(12.0).color(WARN));
        }
        ui.add_space(8.0);

        let sc = &mut self.cfg.scenes[ei];
        field_label(ui, "Behind the overlays");
        let cur = match sc.cover {
            config::Cover::None => 0,
            config::Cover::Color => 1,
            config::Cover::Image => 2,
        };
        ui.scope(|ui| {
            ui.set_width(w);
            if let Some(i) = segmented(ui, &["Game", "Colour", "Picture"], cur, true) {
                sc.cover = [config::Cover::None, config::Cover::Color, config::Cover::Image][i];
                if sc.cover == config::Cover::Image && sc.cover_image.is_empty() {
                    if let Some(p) = rfd::FileDialog::new().add_filter("Picture", &["png", "jpg", "jpeg", "webp", "bmp"]).set_title("Choose a background").pick_file() {
                        sc.cover_image = p.to_string_lossy().into_owned();
                    }
                }
                dirty = true;
            }
        });
        match sc.cover {
            config::Cover::None => {}
            config::Cover::Color => {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Colour").size(12.0).color(LABEL));
                    dirty |= ui.color_edit_button_srgb(&mut sc.cover_color).changed();
                });
            }
            config::Cover::Image => {
                ui.horizontal(|ui| {
                    let name = std::path::Path::new(&sc.cover_image).file_name().and_then(|n| n.to_str()).unwrap_or("No picture").to_string();
                    path_chip(ui, &name);
                    if link_button(ui, "Change…").clicked() {
                        if let Some(p) = rfd::FileDialog::new().add_filter("Picture", &["png", "jpg", "jpeg", "webp", "bmp"]).pick_file() {
                            sc.cover_image = p.to_string_lossy().into_owned();
                            dirty = true;
                        }
                    }
                });
            }
        }
        if sc.cover != config::Cover::None {
            ui.label(RichText::new("Hides your game, for a Starting soon or Be right back screen.").size(12.0).color(DIM));
        }
        dirty |= switch_row(ui, "Show the camera", &mut sc.camera, true);
        dirty |= switch_row(ui, "Viewers hear the game", &mut sc.game_audio, true);
        ui.horizontal(|ui| {
            ui.label(RichText::new("Hotkey").size(13.0).color(LABEL));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_space(8.0);
                dirty |= hotkey_button(ui, &mut sc.keys, HotkeyAction::Scene(id), &mut self.capturing);
            });
        });
        if delete {
            self.cfg.scenes.remove(ei);
            if self.cfg.scene == id {
                self.cfg.scene = self.cfg.scenes[ei.min(self.cfg.scenes.len() - 1)].id;
            }
            self.scene_edit = self.cfg.scene;
            self.overlay_sel = None;
            dirty = true;
        }
        ui.add_space(12.0);
        ui.separator();
        ui.add_space(8.0);
        field_label(ui, "Overlays");
        dirty
    }

    fn overlay_panel(&mut self, ui: &mut egui::Ui) {
        let mut dirty = self.scene_settings(ui);
        let ei = self.edit_index();
        ui.spacing_mut().item_spacing.y = 6.0;
        let mut on = !self.cfg.overlays_hidden;
        if switch_row(ui, "Show overlays", &mut on, true) {
            self.cfg.overlays_hidden = !on;
            dirty = true;
        }
        let keys = self.cfg.hotkey(HotkeyAction::ToggleOverlays);
        if !keys.is_empty() {
            ui.label(RichText::new(format!("{} shows / hides them from any app", hotkeys::display(keys))).size(12.0).color(DIM));
        }
        ui.add_space(8.0);
        field_label(ui, "Add");
        let mut add = None;
        ui.horizontal_wrapped(|ui| {
            if pill_button(ui, "Text").clicked() {
                add = Some(OverlayKind::Text);
            }
            if pill_button(ui, "Clock").clicked() {
                add = Some(OverlayKind::Clock);
            }
            if pill_button(ui, "Picture…").clicked() {
                add = Some(OverlayKind::Image);
            }
            if pill_button(ui, "Video…").clicked() {
                add = Some(OverlayKind::Video);
            }
            if pill_button(ui, "Web page").clicked() {
                add = Some(OverlayKind::Browser);
            }
            if pill_button(ui, "Chat").clicked() {
                add = Some(OverlayKind::Chat);
            }
            if pill_button(ui, "Alerts").clicked() {
                add = Some(OverlayKind::Alert);
            }
        });
        if let Some(kind) = add {
            let id = self.cfg.scenes[ei].overlays.iter().map(|o| o.id).max().unwrap_or(0) + 1;
            let item = match kind {
                OverlayKind::Text => Some(OverlayItem { id, kind, text: "Your text here".into(), x: 0.5, y: 0.1, size: 0.05, ..Default::default() }),
                OverlayKind::Clock => Some(OverlayItem { id, kind, x: 0.92, y: 0.06, size: 0.04, ..Default::default() }),
                OverlayKind::Chat => Some(OverlayItem { id, kind, x: 0.17, y: 0.62, size: 0.024, ..Default::default() }),
                OverlayKind::Alert => Some(OverlayItem { id, kind, x: 0.5, y: 0.2, size: 0.045, ..Default::default() }),
                OverlayKind::Browser => Some(OverlayItem { id, kind, x: 0.5, y: 0.3, size: 0.5, page_w: 800, page_h: 600, plate: false, ..Default::default() }),
                OverlayKind::Video => rfd::FileDialog::new()
                    .add_filter("Video", &crate::media::VIDEO_FILES)
                    .set_title("Choose a video")
                    .pick_file()
                    .map(|p| OverlayItem { id, kind, path: p.to_string_lossy().into_owned(), x: 0.5, y: 0.5, size: 1.0, plate: false, ..Default::default() }),
                OverlayKind::Image => rfd::FileDialog::new()
                    .add_filter("Picture", &["png", "jpg", "jpeg", "webp", "gif", "bmp"])
                    .set_title("Choose a picture")
                    .pick_file()
                    .map(|p| OverlayItem { id, kind, path: p.to_string_lossy().into_owned(), x: 0.85, y: 0.25, size: 0.2, plate: false, ..Default::default() }),
            };
            if let Some(item) = item {
                self.cfg.scenes[ei].overlays.push(item);
                self.overlay_sel = Some(id);
                dirty = true;
            }
        }
        ui.add_space(10.0);

        field_label(ui, "On screen");
        if self.cfg.scenes[ei].overlays.is_empty() {
            ui.label(RichText::new("Nothing yet. Add your socials, a logo or a clock.").size(12.0).color(DIM));
        }
        let mut remove = None;
        let mut select = None;
        let mut swap = None;
        let count = self.cfg.scenes[ei].overlays.len();
        // Last in the list is drawn on top; the list shows the top first.
        for i in (0..count).rev() {
            let o = &mut self.cfg.scenes[ei].overlays[i];
            let sel = self.overlay_sel == Some(o.id);
            egui::Frame::new()
                .fill(if sel { RAISED } else { BG })
                .stroke(Stroke::new(1.0, if sel { ACCENT } else { FIELD_BORDER }))
                .corner_radius(10)
                .inner_margin(egui::Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width() - 8.0);
                    ui.horizontal(|ui| {
                        let (r, eye) = ui.allocate_exact_size(Vec2::new(22.0, 20.0), Sense::click());
                        eye_icon(ui.painter(), r.center(), if o.visible { LABEL } else { DIM }, !o.visible);
                        if eye.on_hover_text(if o.visible { "Hide" } else { "Show" }).clicked() {
                            o.visible = !o.visible;
                            dirty = true;
                        }
                        let kind = match o.kind {
                            OverlayKind::Text => "TEXT",
                            OverlayKind::Clock => "CLOCK",
                            OverlayKind::Image => "PICTURE",
                            OverlayKind::Video => "VIDEO",
                            OverlayKind::Browser => "PAGE",
                            OverlayKind::Chat => "CHAT",
                            OverlayKind::Alert => "ALERT",
                        };
                        ui.label(RichText::new(kind).size(10.0).strong().color(MUTED));
                        if ui.add(egui::Label::new(RichText::new(o.name()).size(13.0).color(TEXT)).truncate().sense(Sense::click())).clicked() {
                            select = Some(o.id);
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.add(egui::Button::new(RichText::new(DISMISS_GLYPH).color(MUTED)).frame(false)).on_hover_text("Remove").clicked() {
                                remove = Some(i);
                            }
                            if i + 1 < count && ui.add(egui::Button::new(RichText::new("Up").size(11.0).color(MUTED)).frame(false)).on_hover_text("Bring forward").clicked() {
                                swap = Some((i, i + 1));
                            }
                        });
                    });
                });
        }
        if let Some(id) = select {
            self.overlay_sel = if self.overlay_sel == Some(id) { None } else { Some(id) };
        }
        if let Some((a, b)) = swap {
            self.cfg.scenes[ei].overlays.swap(a, b);
            dirty = true;
        }
        if let Some(i) = remove {
            let o = self.cfg.scenes[ei].overlays.remove(i);
            if self.overlay_sel == Some(o.id) {
                self.overlay_sel = None;
            }
            dirty = true;
        }

        // The picked overlay's settings.
        let scene_id = self.cfg.scenes[ei].id;
        let chat_status = self.chat_status_text();
        let mut open_chat = false;
        if let Some(o) = self.cfg.scenes[ei].overlays.iter_mut().find(|o| Some(o.id) == self.overlay_sel) {
            ui.add_space(12.0);
            ui.separator();
            ui.add_space(8.0);
            ui.label(RichText::new(o.name()).font(heading(18.0)).color(TEXT));
            let w = ui.available_width() - 8.0;
            if o.kind == OverlayKind::Text {
                field_label(ui, "Text");
                dirty |= ui.add(field(&mut o.text, "What to show").char_limit(80).desired_width(w)).changed();
            }
            if o.kind == OverlayKind::Browser {
                field_label(ui, "Address");
                dirty |= ui.add(field(&mut o.url, "https://… (an alert box or chat widget link)").desired_width(w)).changed();
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Page size").size(12.0).color(LABEL));
                    dirty |= ui.add(egui::DragValue::new(&mut o.page_w).range(100..=3840).suffix(" px")).changed();
                    ui.label(RichText::new("×").size(12.0).color(MUTED));
                    dirty |= ui.add(egui::DragValue::new(&mut o.page_h).range(100..=2160).suffix(" px")).changed();
                    if link_button(ui, "Reload").clicked() {
                        self.pages.reload((scene_id, o.id));
                    }
                });
                if let Some(e) = self.pages.page_error((scene_id, o.id)) {
                    ui.label(RichText::new(e).size(12.0).color(RED_SOFT));
                }
                ui.label(RichText::new("Works with Streamlabs and StreamElements alert boxes and chat widgets, and YouTube or Kick chat popouts. The page's background is see-through; its sound isn't played.").size(12.0).color(DIM));
            }
            if o.kind == OverlayKind::Chat {
                ui.label(RichText::new(&chat_status.0).size(12.0).color(chat_status.1));
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Width").size(12.0).color(LABEL));
                    dirty |= ui.add(egui::Slider::new(&mut o.chat_w, 0.1..=0.6).show_value(false)).changed();
                });
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Lines").size(12.0).color(LABEL));
                    dirty |= ui.add(egui::DragValue::new(&mut o.chat_lines).range(1..=40)).changed();
                    ui.add_space(12.0);
                    ui.label(RichText::new("Hide after").size(12.0).color(LABEL));
                    dirty |= ui.add(egui::DragValue::new(&mut o.fade_secs).range(0..=600).custom_formatter(|v, _| if v == 0.0 { "never".into() } else { format!("{v} s") })).changed();
                });
                if link_button(ui, "Chat settings…").clicked() {
                    open_chat = true;
                }
            }
            if o.kind == OverlayKind::Alert {
                ui.label(RichText::new(&chat_status.0).size(12.0).color(chat_status.1));
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Each shows for").size(12.0).color(LABEL));
                    dirty |= ui.add(egui::DragValue::new(&mut o.alert_secs).range(2..=60).suffix(" s")).changed();
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Try one:").size(12.0).color(LABEL));
                    test_alert_buttons(ui, &self.chat_feed);
                });
                if link_button(ui, "Which alerts show…").clicked() {
                    open_chat = true;
                }
            }
            if o.kind == OverlayKind::Video {
                field_label(ui, "Video");
                ui.horizontal(|ui| {
                    path_chip(ui, &o.name());
                    if link_button(ui, "Change…").clicked() {
                        if let Some(p) = rfd::FileDialog::new().add_filter("Video", &crate::media::VIDEO_FILES).pick_file() {
                            o.path = p.to_string_lossy().into_owned();
                            dirty = true;
                        }
                    }
                });
                if let Some(e) = self.videos.error((scene_id, o.id)) {
                    ui.label(RichText::new(e).size(12.0).color(RED_SOFT));
                }
                dirty |= volume_row(ui, &mut o.volume);
                field_label(ui, "At the end");
                let cur = crate::media::VideoEnd::ALL.iter().position(|e| *e == o.at_end).unwrap_or(0);
                ui.scope(|ui| {
                    ui.set_width(w);
                    if let Some(i) = segmented(ui, &crate::media::VideoEnd::ALL.map(|e| e.label()), cur, true) {
                        o.at_end = crate::media::VideoEnd::ALL[i];
                        dirty = true;
                    }
                });
                dirty |= switch_row(ui, "Start over when its scene shows", &mut o.restart, true);
                ui.label(RichText::new("See-through videos work: WebM (VP8, VP9) or MOV with transparency. You hear it only on the stream.").size(12.0).color(DIM));
            }
            if o.kind == OverlayKind::Image {
                field_label(ui, "Picture");
                ui.horizontal(|ui| {
                    path_chip(ui, &o.name());
                    if link_button(ui, "Change…").clicked() {
                        if let Some(p) = rfd::FileDialog::new().add_filter("Picture", &["png", "jpg", "jpeg", "webp", "gif", "bmp"]).pick_file() {
                            o.path = p.to_string_lossy().into_owned();
                            dirty = true;
                        }
                    }
                });
                if !std::path::Path::new(&o.path).exists() {
                    ui.label(RichText::new("This picture is no longer there.").size(12.0).color(RED_SOFT));
                }
            }
            ui.horizontal(|ui| {
                field_label(ui, "Size");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add_space(8.0);
                    ui.label(RichText::new(format!("{:.0}%", o.size * 100.0)).size(12.0).color(MUTED));
                });
            });
            ui.spacing_mut().slider_width = w;
            let range = if matches!(o.kind, OverlayKind::Image | OverlayKind::Browser | OverlayKind::Video) { 0.04..=1.0 } else if o.kind == OverlayKind::Chat { 0.012..=0.06 } else if o.kind == OverlayKind::Alert { 0.02..=0.1 } else { 0.02..=0.2 };
            dirty |= ui.add(egui::Slider::new(&mut o.size, range).show_value(false)).changed();
            if !matches!(o.kind, OverlayKind::Image | OverlayKind::Browser | OverlayKind::Video) {
                field_label(ui, "Colour");
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    for c in OVERLAY_COLORS {
                        let (r, resp) = ui.allocate_exact_size(Vec2::splat(28.0), Sense::click());
                        ui.painter().circle_filled(r.center(), 11.0, rgb(c));
                        if o.color == c {
                            ui.painter().circle_stroke(r.center(), 13.5, Stroke::new(2.0, TEXT));
                        }
                        if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() && o.color != c {
                            o.color = c;
                            dirty = true;
                        }
                    }
                });
                if o.kind != OverlayKind::Alert {
                    dirty |= switch_row(ui, "Dark backing", &mut o.plate, true);
                }
            }
            if o.kind == OverlayKind::Clock {
                dirty |= switch_row(ui, "24-hour clock", &mut o.clock_24h, true);
                dirty |= switch_row(ui, "Show seconds", &mut o.clock_seconds, true);
            }
            field_label(ui, "Place");
            ui.horizontal_wrapped(|ui| {
                for (label, x, y) in [("Top left", 0.12, 0.08), ("Top", 0.5, 0.08), ("Top right", 0.88, 0.08), ("Bottom left", 0.12, 0.92), ("Bottom", 0.5, 0.92), ("Bottom right", 0.88, 0.92)] {
                    if ui.add(egui::Button::new(RichText::new(label).size(12.0).color(LABEL)).stroke(Stroke::new(1.0, FIELD_BORDER)).corner_radius(8)).clicked() {
                        (o.x, o.y) = (x, y);
                        dirty = true;
                    }
                }
            });
        }
        if open_chat {
            self.screen = Screen::Chat;
        }
        if dirty {
            self.settings_dirty = true;
        }
    }

    /// Picking and dragging overlays on the preview.
    fn edit_overlays_on(&mut self, ui: &egui::Ui, resp: &egui::Response, pic: Rect) {
        let ei = self.edit_index();
        let k = pic.width() / overlays::CANVAS.0 as f32;
        let engine = if self.editing_other() { self.editor.as_ref().unwrap_or(&self.overlays) } else { &self.overlays };
        let boxes = engine.boxes.lock().unwrap().clone();
        let to_screen = |b: [f32; 4]| Rect::from_min_size(pic.min + Vec2::new(b[0], b[1]) * k, Vec2::new(b[2], b[3]) * k);
        let under = |p: Pos2| boxes.iter().rev().find(|(_, b)| to_screen(*b).expand(4.0).contains(p)).map(|(id, _)| *id);
        let pointer = resp.interact_pointer_pos().or(resp.hover_pos());
        if resp.drag_started() {
            self.overlay_drag = ui.input(|i| i.pointer.press_origin()).or(pointer).and_then(under);
            if self.overlay_drag.is_some() {
                self.overlay_sel = self.overlay_drag;
            }
        }
        if let Some(id) = self.overlay_drag {
            if resp.dragged() {
                let d = resp.drag_delta();
                if let Some(o) = self.cfg.scenes[ei].overlays.iter_mut().find(|o| o.id == id) {
                    o.x = (o.x + d.x / pic.width()).clamp(0.0, 1.0);
                    o.y = (o.y + d.y / pic.height()).clamp(0.0, 1.0);
                    self.settings_dirty = true;
                }
            }
            if resp.drag_stopped() {
                self.overlay_drag = None;
            }
        }
        if resp.clicked() {
            self.overlay_sel = pointer.and_then(under);
        }
        let hover = resp.hover_pos().and_then(under);
        if hover.is_some() {
            ui.ctx().set_cursor_icon(if self.overlay_drag.is_some() { egui::CursorIcon::Grabbing } else { egui::CursorIcon::Grab });
        }
        let painter = ui.painter_at(pic);
        for (id, b) in &boxes {
            let r = to_screen(*b).expand(3.0);
            if Some(*id) == self.overlay_sel {
                painter.rect_stroke(r, 4.0, Stroke::new(2.0, ACCENT), StrokeKind::Outside);
            } else if Some(*id) == hover {
                painter.rect_stroke(r, 4.0, Stroke::new(1.0, LABEL), StrokeKind::Outside);
            }
        }
    }

    /// Stats, the log and "Get started".
    fn help_settings(&mut self, ui: &mut egui::Ui) {
        section(ui, "Help", "How the stream is doing, what happened, and the first steps again.");
        ui.horizontal_wrapped(|ui| {
            if pill_button(ui, "Stats").on_hover_text("CPU use, frame rates, bitrates and dropped frames").clicked() {
                self.show_stats = !self.show_stats;
            }
            if pill_button(ui, "Log").on_hover_text("Everything ConsoleCast did since it opened").clicked() {
                self.show_log = !self.show_log;
            }
            if pill_button(ui, "Get started").on_hover_text("Show the first steps on the Stream screen").clicked() {
                self.cfg.guide = Some(true);
                self.save();
                self.screen = Screen::Main;
            }
        });
    }

    fn settings_screen(&mut self, ui: &mut egui::Ui) {
        let profile = if self.cfg.profile.is_empty() { String::new() } else { format!("Profile: {}", self.cfg.profile) };
        self.header(ui, "Settings", "Profiles, recording, replays, encoding and hotkeys", |ui| {
            if !profile.is_empty() {
                status_pill(ui, &profile, ACCENT, PANEL);
            }
        });
        ui.add_space(20.0);
        if let Some(err) = self.error.clone() {
            if banner(ui, &err, true) {
                self.error = None;
            }
            ui.add_space(12.0);
        }
        if let Some((n, _)) = self.notice.clone() {
            if banner(ui, &n, false) {
                self.notice = None;
            }
            ui.add_space(12.0);
        }
        self.capture_keys(ui.ctx());

        let avail = ui.available_rect_before_wrap();
        let col = (avail.width() - 20.0) / 2.0;
        let left = Rect::from_min_size(avail.min, Vec2::new(col, avail.height()));
        let right = Rect::from_min_max(Pos2::new(avail.left() + col + 20.0, avail.top()), avail.max);
        for (n, r) in [(0, left), (1, right)] {
            let mut cui = ui.new_child(egui::UiBuilder::new().max_rect(r).layout(egui::Layout::top_down(egui::Align::LEFT)));
            egui::Frame::new()
                .fill(PANEL)
                .stroke(Stroke::new(1.0, BORDER))
                .corner_radius(20)
                .inner_margin(egui::Margin { left: 22, right: 10, top: 22, bottom: 22 })
                .show(&mut cui, |ui| {
                    ui.set_width(r.width() - 34.0);
                    ui.set_height(r.height() - 46.0);
                    egui::ScrollArea::vertical().id_salt(("settings-col", n)).auto_shrink([false, false]).show(ui, |ui| {
                        ui.set_width(r.width() - 46.0);
                        ui.spacing_mut().item_spacing.y = 6.0;
                        if n == 0 {
                            self.profile_settings(ui);
                            ui.add_space(16.0);
                            ui.separator();
                            ui.add_space(10.0);
                            self.recording_settings(ui);
                        } else {
                            self.help_settings(ui);
                            ui.add_space(16.0);
                            ui.separator();
                            ui.add_space(10.0);
                            self.hotkey_settings(ui);
                            ui.add_space(16.0);
                            ui.separator();
                            ui.add_space(10.0);
                            self.remote_settings(ui);
                            ui.add_space(16.0);
                            ui.separator();
                            ui.add_space(10.0);
                            self.encoding_settings(ui);
                        }
                    });
                });
        }
    }

    fn chat_status_text(&self) -> (String, Color32) {
        use crate::chat::Status;
        if !self.cfg.chat.on || self.cfg.chat.twitch.trim().is_empty() {
            return ("Chat is off. Turn it on under Chat & alerts.".into(), DIM);
        }
        match &*self.chat_feed.status.lock().unwrap() {
            Status::Joined => (format!("Reading twitch.tv/{}", crate::chat::clean_channel(&self.cfg.chat.twitch)), OK_GREEN),
            Status::Connecting | Status::Off => ("Connecting to Twitch chat…".into(), WARN),
            Status::Retrying(why) => (format!("{why}. Trying again…"), WARN),
        }
    }

    fn chat_screen(&mut self, ui: &mut egui::Ui) {
        let (mut status, color) = self.chat_status_text();
        if !self.cfg.chat.on {
            status = "Chat is off".into();
        }
        self.header(ui, "Chat & alerts", "Your Twitch chat here and on stream, and alerts for subs, gifts, raids and bits", |ui| status_pill(ui, &status, color, PANEL));
        ui.add_space(20.0);
        let avail = ui.available_rect_before_wrap();
        let left = Rect::from_min_max(avail.min, Pos2::new(avail.right() - ASIDE_W - 20.0, avail.bottom()));
        let right = Rect::from_min_max(Pos2::new(avail.right() - ASIDE_W, avail.top()), avail.max);

        // Messages, newest at the bottom.
        let mut lui = ui.new_child(egui::UiBuilder::new().max_rect(left).layout(egui::Layout::top_down(egui::Align::LEFT)));
        egui::Frame::new().fill(PANEL).stroke(Stroke::new(1.0, BORDER)).corner_radius(20).inner_margin(18).show(&mut lui, |ui| {
            ui.set_width(left.width() - 36.0);
            ui.set_height(left.height() - 38.0);
            let msgs = self.chat_feed.latest(200);
            if msgs.is_empty() {
                ui.label(RichText::new(if self.cfg.chat.on { "No messages yet." } else { "Turn chat on to see your Twitch chat here." }).size(13.0).color(DIM));
            }
            egui::ScrollArea::vertical().id_salt("messages").auto_shrink([false, false]).stick_to_bottom(true).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                for m in &msgs {
                    let mut job = egui::text::LayoutJob::default();
                    job.wrap.max_width = ui.available_width() - 8.0;
                    let font = FontId::proportional(14.0);
                    job.append(&m.name, 0.0, egui::TextFormat { font_id: heading(14.0), color: rgb(m.color), ..Default::default() });
                    job.append(&format!("  {}", m.text), 0.0, egui::TextFormat { font_id: font, color: TEXT, ..Default::default() });
                    ui.label(job);
                }
            });
        });

        let mut rui = ui.new_child(egui::UiBuilder::new().max_rect(right).layout(egui::Layout::top_down(egui::Align::LEFT)));
        egui::Frame::new()
            .fill(PANEL)
            .stroke(Stroke::new(1.0, BORDER))
            .corner_radius(20)
            .inner_margin(egui::Margin { left: 22, right: 10, top: 22, bottom: 22 })
            .show(&mut rui, |ui| {
                ui.set_width(ASIDE_W - 34.0);
                ui.set_height(right.height() - 46.0);
                egui::ScrollArea::vertical().id_salt("chat-panel").auto_shrink([false, false]).show(ui, |ui| {
                    ui.set_width(ASIDE_W - 46.0);
                    self.chat_panel(ui);
                });
            });
    }

    fn chat_panel(&mut self, ui: &mut egui::Ui) {
        let mut dirty = false;
        ui.spacing_mut().item_spacing.y = 6.0;
        ui.label(RichText::new("Twitch chat").font(heading(18.0)).color(TEXT));
        dirty |= switch_row(ui, "Read my chat", &mut self.cfg.chat.on, true);
        field_label(ui, "Channel");
        let w = ui.available_width() - 8.0;
        dirty |= ui.add(field(&mut self.cfg.chat.twitch, "Your Twitch name or channel link").desired_width(w)).changed();
        ui.label(RichText::new("No login needed: Twitch lets anyone read a channel's chat. Moderators' removals are followed.").size(12.0).color(DIM));
        ui.add_space(10.0);
        field_label(ui, "On stream");
        let program = self.cfg.program().name.clone();
        let mut add = None;
        ui.horizontal_wrapped(|ui| {
            for (kind, what) in [(OverlayKind::Chat, "chat"), (OverlayKind::Alert, "alerts")] {
                if ui.add(egui::Button::new(RichText::new(format!("Add {what} to {program}")).size(13.0).color(LABEL)).stroke(Stroke::new(1.0, FIELD_BORDER)).corner_radius(8)).clicked() {
                    add = Some(kind);
                }
            }
        });
        if let Some(kind) = add {
            let ei = self.cfg.scenes.iter().position(|s| s.id == self.cfg.scene).unwrap_or(0);
            let sc = &mut self.cfg.scenes[ei];
            let id = sc.overlays.iter().map(|o| o.id).max().unwrap_or(0) + 1;
            let (x, y, size) = if kind == OverlayKind::Chat { (0.17, 0.62, 0.024) } else { (0.5, 0.2, 0.045) };
            sc.overlays.push(OverlayItem { id, kind, x, y, size, ..Default::default() });
            self.scene_edit = sc.id;
            self.overlay_sel = Some(id);
            self.screen = Screen::Overlays;
            dirty = true;
        }
        ui.label(RichText::new("For YouTube, Kick or Facebook chat, add their chat popout (or a Streamlabs chat box) as a web page in Scenes.").size(12.0).color(DIM));

        ui.add_space(14.0);
        ui.label(RichText::new("Alerts").font(heading(18.0)).color(TEXT));
        let f = &mut self.cfg.chat.alerts;
        dirty |= switch_row(ui, "New and returning subs", &mut f.subs, true);
        dirty |= switch_row(ui, "Gifted subs", &mut f.gifts, true);
        dirty |= switch_row(ui, "Raids", &mut f.raids, true);
        dirty |= switch_row(ui, "Bits", &mut f.bits, true);
        if f.bits {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Only from").size(12.0).color(LABEL));
                dirty |= ui.add(egui::DragValue::new(&mut f.min_bits).range(1..=100_000).suffix(" bits")).changed();
            });
        }
        field_label(ui, "Their sounds");
        let snd = &mut f.sounds;
        for (label, path) in [("Subs", &mut snd.sub), ("Gifts", &mut snd.gift), ("Raids", &mut snd.raid), ("Bits", &mut snd.bits)] {
            ui.horizontal(|ui| {
                ui.add_sized([44.0, 18.0], egui::Label::new(RichText::new(label).size(12.0).color(LABEL)));
                if link_button(ui, if path.is_empty() { "Choose…" } else { "Change…" }).clicked() {
                    if let Some(p) = rfd::FileDialog::new().add_filter("Sound", &crate::media::SOUND_FILES).set_title("Choose a sound").pick_file() {
                        *path = p.to_string_lossy().into_owned();
                        dirty = true;
                    }
                }
                if !path.is_empty() {
                    if ui.add(egui::Button::new(RichText::new(DISMISS_GLYPH).color(MUTED)).frame(false)).on_hover_text("No sound").clicked() {
                        path.clear();
                        dirty = true;
                    }
                    ui.add(egui::Label::new(RichText::new(crate::media::file_name(path)).size(12.0).color(MUTED)).truncate());
                }
            });
        }
        dirty |= volume_row(ui, &mut snd.volume);
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Try one:").size(12.0).color(LABEL));
            test_alert_buttons(ui, &self.chat_feed);
        });
        ui.label(RichText::new("They show in the Alerts overlay of your scenes, one after another. For follows and donations, add a Streamlabs or StreamElements alert box as a web page.").size(12.0).color(DIM));
        let recent: Vec<String> = self.chat_feed.events.lock().unwrap().iter().rev().take(8).map(|e| e.headline()).collect();
        if !recent.is_empty() {
            field_label(ui, "Recent");
            for r in recent {
                ui.label(RichText::new(r).size(12.0).color(LABEL));
            }
        }
        if dirty {
            self.settings_dirty = true;
        }
    }

    fn sounds_screen(&mut self, ui: &mut egui::Ui) {
        let on = self.conn() == Conn::Connected;
        let (text, color) = if on { ("Viewers can hear these", OK_GREEN) } else { ("Viewers hear these once your console is connected", DIM) };
        self.header(ui, "Sounds and music", "Clips to play with a click, a hotkey or your phone, and music in the background", |ui| status_pill(ui, text, color, PANEL));
        ui.add_space(20.0);
        let avail = ui.available_rect_before_wrap();
        let left = Rect::from_min_max(avail.min, Pos2::new(avail.right() - ASIDE_W - 20.0, avail.bottom()));
        let right = Rect::from_min_max(Pos2::new(avail.right() - ASIDE_W, avail.top()), avail.max);
        for (rect, music) in [(left, false), (right, true)] {
            let mut pui = ui.new_child(egui::UiBuilder::new().max_rect(rect).layout(egui::Layout::top_down(egui::Align::LEFT)));
            egui::Frame::new()
                .fill(PANEL)
                .stroke(Stroke::new(1.0, BORDER))
                .corner_radius(20)
                .inner_margin(egui::Margin { left: 22, right: 10, top: 22, bottom: 22 })
                .show(&mut pui, |ui| {
                    ui.set_width(rect.width() - 34.0);
                    ui.set_height(rect.height() - 46.0);
                    egui::ScrollArea::vertical().id_salt(music).auto_shrink([false, false]).show(ui, |ui| {
                        ui.set_width(rect.width() - 46.0);
                        ui.spacing_mut().item_spacing.y = 6.0;
                        if music { self.music_panel(ui) } else { self.board_panel(ui) }
                    });
                });
        }
    }

    fn board_panel(&mut self, ui: &mut egui::Ui) {
        let mut dirty = false;
        ui.horizontal(|ui| {
            ui.label(RichText::new("Soundboard").font(heading(18.0)).color(TEXT));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_space(8.0);
                if link_button(ui, "+ Add sounds").clicked() {
                    for p in rfd::FileDialog::new().add_filter("Sound", &crate::media::SOUND_FILES).set_title("Choose sounds").pick_files().unwrap_or_default() {
                        let id = self.cfg.sounds.iter().map(|s| s.id).max().unwrap_or(0) + 1;
                        let name = p.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                        self.cfg.sounds.push(config::Sound { id, name, path: p.to_string_lossy().into_owned(), ..Default::default() });
                        dirty = true;
                    }
                }
                if self.board.any() {
                    ui.add_space(10.0);
                    if link_button(ui, "Stop all").clicked() {
                        self.board.stop_all();
                    }
                }
            });
        });
        if self.cfg.sounds.is_empty() {
            ui.label(RichText::new("Add sound files (MP3, WAV, OGG…) to play during your stream. Each gets its own volume and hotkey.").size(13.0).color(DIM));
        }
        let (mut remove, mut play) = (None, None);
        for (i, s) in self.cfg.sounds.iter_mut().enumerate() {
            let playing = self.board.is_playing(s.id);
            egui::Frame::new()
                .fill(BG)
                .stroke(Stroke::new(1.0, if playing { ACCENT } else { BORDER }))
                .corner_radius(12)
                .inner_margin(egui::Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width() - 8.0);
                    ui.horizontal(|ui| {
                        let b = egui::Button::new(RichText::new(if playing { "Stop" } else { "Play" }).size(13.0).color(if playing { TEXT } else { BG }))
                            .fill(if playing { RAISED } else { ACCENT })
                            .corner_radius(8)
                            .min_size(Vec2::new(54.0, 40.0));
                        if ui.add(b).clicked() {
                            play = Some((s.id, !playing));
                        }
                        dirty |= ui.add(field(&mut s.name, "Name").char_limit(40).desired_width((ui.available_width() - 350.0).max(80.0))).changed();
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.add(egui::Button::new(RichText::new(DISMISS_GLYPH).color(MUTED)).frame(false)).on_hover_text("Remove this sound").clicked() {
                                remove = Some(i);
                            }
                            dirty |= hotkey_button(ui, &mut s.keys, HotkeyAction::Sound(s.id), &mut self.capturing);
                            ui.label(RichText::new(format!("{:.0}%", s.volume * 100.0)).size(12.0).color(MUTED));
                            ui.spacing_mut().slider_width = 90.0;
                            if ui.add(egui::Slider::new(&mut s.volume, 0.0..=1.5).show_value(false)).changed() {
                                self.board.set_volume(s.id, s.volume);
                                dirty = true;
                            }
                        });
                    });
                    if let Some(e) = self.board.errors.get(&s.id) {
                        ui.label(RichText::new(format!("Couldn't play it: {e}")).size(12.0).color(RED_SOFT));
                    }
                });
        }
        match play {
            Some((id, true)) => self.play_sound(id),
            Some((id, false)) => self.board.stop(id),
            None => {}
        }
        if let Some(i) = remove {
            let s = self.cfg.sounds.remove(i);
            self.board.stop(s.id);
            dirty = true;
        }
        if dirty {
            self.settings_dirty = true;
        }
    }

    fn music_panel(&mut self, ui: &mut egui::Ui) {
        let mut dirty = false;
        ui.label(RichText::new("Music").font(heading(18.0)).color(TEXT));
        let ff = self.ffmpeg.clone();
        let playing = self.jukebox.playing();
        let song = self.jukebox.song().map(String::from);
        if let Some(s) = &song {
            ui.add(egui::Label::new(RichText::new(crate::media::file_name(s)).size(13.0).color(if playing { TEXT } else { MUTED })).truncate());
        }
        if let (Some(ff), false) = (&ff, self.cfg.music.files.is_empty()) {
            ui.horizontal(|ui| {
                if pill_button(ui, if playing { "Pause" } else { "Play" }).clicked() {
                    self.jukebox.toggle(ff, &self.files, &self.cfg.music);
                }
                if song.is_some() {
                    if pill_button(ui, "Next").clicked() {
                        self.jukebox.next(ff, &self.files, &self.cfg.music);
                    }
                    if pill_button(ui, "Stop").clicked() {
                        self.jukebox.stop();
                    }
                }
            });
        }
        if let Some(e) = &self.jukebox.error {
            ui.label(RichText::new(e).size(12.0).color(RED_SOFT));
        }
        let m = &mut self.cfg.music;
        dirty |= volume_row(ui, &mut m.volume);
        dirty |= switch_row(ui, "Shuffle", &mut m.shuffle, true);
        dirty |= switch_row(ui, "Turn down while I talk", &mut m.duck, true);
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            field_label(ui, "Songs");
            if link_button(ui, "+ Files").clicked() {
                for p in rfd::FileDialog::new().add_filter("Sound", &crate::media::SOUND_FILES).set_title("Choose songs").pick_files().unwrap_or_default() {
                    m.add(p);
                    dirty = true;
                }
            }
            if link_button(ui, "+ Folder").clicked() {
                if let Some(d) = rfd::FileDialog::new().set_title("Choose a folder of songs").pick_folder() {
                    m.add_folder(&d);
                    dirty = true;
                }
            }
        });
        let (mut remove, mut pick) = (None, None);
        for (i, f) in m.files.iter().enumerate() {
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add_space(8.0);
                    if ui.add(egui::Button::new(RichText::new(DISMISS_GLYPH).color(MUTED)).frame(false)).on_hover_text("Remove from the list").clicked() {
                        remove = Some(i);
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        let c = if song.as_deref() == Some(f) { ACCENT } else { LABEL };
                        let l = egui::Label::new(RichText::new(crate::media::file_name(f)).size(13.0).color(c)).truncate().sense(Sense::click());
                        if ui.add(l).on_hover_text("Click to play").clicked() {
                            pick = Some(f.clone());
                        }
                    });
                });
            });
        }
        if let Some(i) = remove {
            m.files.remove(i);
            dirty = true;
        }
        if let (Some(p), Some(ff)) = (pick, &ff) {
            self.jukebox.pick(ff, &self.files, &self.cfg.music, &p);
        }
        ui.label(RichText::new("Copyrighted music can get a stream muted or taken down. Use music you're allowed to stream.").size(12.0).color(DIM));
        if dirty {
            self.settings_dirty = true;
        }
    }

    fn profile_settings(&mut self, ui: &mut egui::Ui) {
        section(ui, "Profiles", "Save this setup and switch back to it later, one per game or per set of platforms. A profile keeps your scenes, camera, mic, sounds, quality, video source, recording, encoding, hotkeys and which platforms are on. Stream keys and consoles are shared.");
        let busy = self.live || self.session.is_some() || self.recording.is_some();
        let mut use_it = None;
        let mut update = None;
        let mut delete = None;
        let changed = self.cfg.profile_changed();
        for p in &self.cfg.profiles {
            let current = p.name == self.cfg.profile;
            egui::Frame::new()
                .fill(BG)
                .stroke(Stroke::new(1.0, if current { ACCENT } else { BORDER }))
                .corner_radius(12)
                .inner_margin(egui::Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width() - 8.0);
                    ui.horizontal(|ui| {
                        ui.add(egui::Label::new(RichText::new(&p.name).size(14.0).color(TEXT)).truncate());
                        if current {
                            let (t, c) = if changed { ("Changed", WARN) } else { ("In use", OK_GREEN) };
                            ui.label(RichText::new(t).size(11.0).strong().color(c));
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.add(egui::Button::new(RichText::new(DISMISS_GLYPH).color(MUTED)).frame(false)).on_hover_text("Delete this profile").clicked() {
                                delete = Some(p.name.clone());
                            }
                            if current && changed && link_button(ui, "Save changes").clicked() {
                                update = Some(p.name.clone());
                            }
                            if (!current || changed) && !busy && link_button(ui, if current { "Undo changes" } else { "Use" }).clicked() {
                                use_it = Some(p.name.clone());
                            }
                        });
                    });
                });
            ui.add_space(2.0);
        }
        if self.cfg.profiles.is_empty() {
            ui.label(RichText::new("No profiles yet.").size(12.0).color(DIM));
        }
        ui.add_space(4.0);
        let mut add = false;
        ui.horizontal(|ui| {
            let r = ui.add(field(&mut self.profile_name, "Name, like Racing or Just chatting").char_limit(40).desired_width(ui.available_width() - 120.0));
            add = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let can = !self.profile_name.trim().is_empty();
            if ui.add_enabled(can, egui::Button::new(RichText::new("Save setup").size(13.0).color(if can { BG } else { DIM })).fill(if can { ACCENT } else { RAISED }).corner_radius(8).min_size(Vec2::new(100.0, 32.0))).clicked() {
                add = true;
            }
        });
        if busy {
            ui.label(RichText::new("Stop streaming, recording and disconnect to switch profiles.").size(12.0).color(DIM));
        }
        let name = self.profile_name.trim().to_string();
        if add && !name.is_empty() {
            let existed = self.cfg.profiles.iter().any(|p| p.name == name);
            self.cfg.save_profile(&name);
            self.profile_name.clear();
            self.say(if existed { format!("Profile {name} updated") } else { format!("Saved this setup as {name}") });
            self.save();
        }
        if let Some(n) = update {
            self.cfg.save_profile(&n);
            self.say(format!("Profile {n} updated"));
            self.save();
        }
        if let Some(n) = use_it {
            if let Some(c) = self.cfg.with_profile(&n) {
                self.cfg = c;
                self.scene_edit = self.cfg.scene;
                self.overlay_sel = None;
                self.recheck_servers();
                self.say(format!("Using profile {n}"));
                self.save();
            }
        }
        if let Some(n) = delete {
            self.cfg.profiles.retain(|p| p.name != n);
            if self.cfg.profile == n {
                self.cfg.profile.clear();
            }
            self.save();
        }
    }

    fn recording_settings(&mut self, ui: &mut egui::Ui) {
        let mut dirty = false;
        section(ui, "Recording", "A copy of what viewers see, saved on this computer. Record works with or without going live.");
        field_label(ui, "Save to");
        let folder = self.cfg.recording.folder();
        ui.horizontal(|ui| {
            path_chip(ui, &folder.display().to_string());
        });
        ui.horizontal(|ui| {
            if link_button(ui, "Change…").clicked() {
                if let Some(p) = rfd::FileDialog::new().set_directory(&folder).set_title("Where should recordings go?").pick_folder() {
                    self.cfg.recording.folder = p.to_string_lossy().into_owned();
                    dirty = true;
                }
            }
            ui.add_space(12.0);
            if link_button(ui, "Open folder").clicked() {
                open_folder(&folder);
            }
        });
        ui.add_space(6.0);
        field_label(ui, "Format");
        let labels: Vec<&str> = RecFormat::ALL.iter().map(|f| f.label()).collect();
        let cur = RecFormat::ALL.iter().position(|f| *f == self.cfg.recording.format).unwrap_or(0);
        if let Some(i) = segmented(ui, &labels, cur, true) {
            self.cfg.recording.format = RecFormat::ALL[i];
            dirty = true;
        }
        let hint = match self.cfg.recording.format {
            RecFormat::Mp4 => "Plays everywhere. Kept even if the computer stops suddenly.",
            RecFormat::Mkv => "Best for video editors. Kept even if the computer stops suddenly.",
        };
        ui.label(RichText::new(hint).size(12.0).color(DIM));
        ui.add_space(6.0);
        field_label(ui, "Quality");
        let labels: Vec<&str> = RecQuality::ALL.iter().map(|q| q.label()).collect();
        let cur = RecQuality::ALL.iter().position(|q| *q == self.cfg.recording.quality).unwrap_or(0);
        if let Some(i) = segmented(ui, &labels, cur, true) {
            self.cfg.recording.quality = RecQuality::ALL[i];
            dirty = true;
        }
        let q = self.cfg.recording.quality;
        ui.label(
            RichText::new(format!(
                "{} Mbps at {} · about {:.1} GB an hour",
                q.kbps(self.cfg.quality) / 1000,
                self.cfg.quality.label(),
                q.gb_per_hour(self.cfg.quality)
            ))
            .size(12.0)
            .color(DIM),
        );
        ui.add_space(6.0);
        dirty |= switch_row(ui, "Separate sound tracks", &mut self.cfg.recording.tracks, true);
        ui.label(RichText::new("For editing: track 1 has everything, then the game, your voice, and other sounds each on their own. Replays get them too. Players play track 1; streams aren't changed.").size(12.0).color(DIM));
        if self.recording.is_some() {
            ui.label(RichText::new("Changes apply to the next recording.").size(12.0).color(WARN));
        }

        ui.add_space(16.0);
        ui.separator();
        ui.add_space(10.0);
        section(ui, "Replay buffer", "Keeps the last moments in memory, so you can save a great play after it happened.");
        field_label(ui, "Keep the last");
        let lens = RecordingSettings::REPLAY_LENGTHS;
        let labels: Vec<String> = lens.iter().map(|s| if *s < 60 { format!("{s} s") } else { format!("{} min", s / 60) }).collect();
        let labels: Vec<&str> = labels.iter().map(String::as_str).collect();
        let cur = lens.iter().position(|s| *s == self.cfg.recording.replay_secs).unwrap_or(1);
        if let Some(i) = segmented(ui, &labels, cur, true) {
            self.cfg.recording.replay_secs = lens[i];
            dirty = true;
        }
        dirty |= switch_row(ui, "Turn it on whenever a console connects", &mut self.cfg.recording.replay_auto, true);
        let keys = self.cfg.hotkey(HotkeyAction::SaveReplay);
        let how = if keys.is_empty() {
            "Save a replay with the Save replay button on the Stream screen.".to_string()
        } else {
            format!("Save a replay with {} from any app, or the Save replay button on the Stream screen.", hotkeys::display(keys))
        };
        ui.label(RichText::new(how).size(12.0).color(DIM));
        if self.replay.is_some() {
            ui.label(RichText::new("The buffer is on; a new length applies once it's turned off and on again.").size(12.0).color(DIM));
        }
        if dirty {
            self.save();
        }
    }

    fn encoding_settings(&mut self, ui: &mut egui::Ui) {
        let mut dirty = false;
        let enc = match &self.encoder_ready {
            Some(Ok(e)) => e.label().split(" · ").next().unwrap_or("").to_string(),
            _ => "the video encoder".to_string(),
        };
        section(ui, "Video encoding", &format!("How {enc} turns the picture into video, for streams and recordings."));
        field_label(ui, "Encoder");
        let labels: Vec<&str> = config::EncSpeed::ALL.iter().map(|s| s.label()).collect();
        let cur = config::EncSpeed::ALL.iter().position(|s| *s == self.cfg.encoding.speed).unwrap_or(1);
        if let Some(i) = segmented(ui, &labels, cur, true) {
            self.cfg.encoding.speed = config::EncSpeed::ALL[i];
            dirty = true;
        }
        let hint = match self.cfg.encoding.speed {
            config::EncSpeed::Quality => "Sharpest picture. Uses more of the graphics card.",
            config::EncSpeed::Balanced => "A good picture without working the computer hard.",
            config::EncSpeed::Fast => "Lightest on the computer. Pick this if Stats shows dropped frames.",
        };
        ui.label(RichText::new(hint).size(12.0).color(DIM));
        ui.add_space(6.0);
        field_label(ui, "Keyframe every");
        let gops = [1u32, 2, 3, 4];
        let labels = ["1 s", "2 s", "3 s", "4 s"];
        let cur = gops.iter().position(|g| *g == self.cfg.encoding.keyframe_secs).unwrap_or(1);
        if let Some(i) = segmented(ui, &labels, cur, true) {
            self.cfg.encoding.keyframe_secs = gops[i];
            dirty = true;
        }
        let hint = if self.cfg.encoding.keyframe_secs == 2 { "What Facebook, Twitch, YouTube and Kick ask for." } else { "Most platforms ask for 2 s; Facebook may warn about anything else." };
        ui.label(RichText::new(hint).size(12.0).color(if self.cfg.encoding.keyframe_secs == 2 { DIM } else { WARN }));
        ui.add_space(6.0);
        field_label(ui, "Recording codec");
        let mut pick = None;
        ui.horizontal(|ui| {
            for c in config::Codec::ALL {
                let ok = self.codecs.contains(&c);
                let on = self.cfg.encoding.rec_codec == c;
                let b = egui::Button::new(RichText::new(c.label()).size(13.0).color(if on { BG } else if ok { LABEL } else { DIM }))
                    .fill(if on { TEXT } else { RAISED })
                    .stroke(Stroke::new(1.0, FIELD_BORDER))
                    .corner_radius(8)
                    .min_size(Vec2::new(72.0, 32.0));
                let r = ui.add_enabled(ok, b);
                let r = if ok { r } else { r.on_disabled_hover_text("This computer's encoder can't make it") };
                if r.clicked() && !on {
                    pick = Some(c);
                }
            }
        });
        if let Some(c) = pick {
            self.cfg.encoding.rec_codec = c;
            dirty = true;
        }
        let hint = match self.cfg.encoding.rec_codec {
            config::Codec::H264 => "Plays everywhere.",
            config::Codec::Hevc => "Same picture in a smaller file. Plays on most recent devices.",
            config::Codec::Av1 => "Smallest files. Needs a recent player or editor.",
        };
        ui.label(RichText::new(format!("{hint} Streams always use H.264, which every platform takes; replays too.")).size(12.0).color(DIM));
        if self.live || self.recording.is_some() {
            ui.label(RichText::new("Changes apply to the next stream or recording.").size(12.0).color(WARN));
        }
        if dirty {
            self.save();
        }
    }

    /// A key combination being picked (Settings or a scene).
    fn capture_keys(&mut self, ctx: &egui::Context) {
        let Some(a) = self.capturing else { return };
        let ev = ctx.input(|i| {
            i.events.iter().find_map(|e| match e {
                egui::Event::Key { key, pressed: true, modifiers, .. } => Some((*key, *modifiers)),
                _ => None,
            })
        });
        if let Some((key, m)) = ev {
            if key == egui::Key::Escape {
                self.capturing = None;
            } else if let Some(c) = hotkeys::Combo::from_press(key, m) {
                self.cfg.set_hotkey(a, c.to_keys());
                self.capturing = None;
                self.save();
            }
        }
    }

    fn remote_settings(&mut self, ui: &mut egui::Ui) {
        section(ui, "Phone remote", "Switch scenes, record, save replays, mute and go live from your phone's browser, on the same Wi-Fi.");
        let mut dirty = false;
        let was = self.cfg.remote.on;
        dirty |= switch_row(ui, "Phone remote", &mut self.cfg.remote.on, true);
        if self.cfg.remote.on && !was && self.cfg.remote.password.is_empty() {
            self.cfg.remote.password = crate::remote::new_password();
        }
        if self.cfg.remote.on {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Password").size(13.0).color(LABEL));
                dirty |= ui.add(field(&mut self.cfg.remote.password, "Password").desired_width(130.0)).changed();
                if link_button(ui, "New").clicked() {
                    self.cfg.remote.password = crate::remote::new_password();
                    dirty = true;
                }
                ui.add_space(10.0);
                ui.label(RichText::new("Port").size(13.0).color(LABEL));
                dirty |= ui.add(egui::DragValue::new(&mut self.cfg.remote.port).range(1024..=65535)).changed();
            });
            if let Some((_, _, e)) = &self.remote_error {
                ui.label(RichText::new(e).size(12.0).color(WARN));
            } else if self.cfg.remote.password.is_empty() {
                ui.label(RichText::new("Set a password to switch it on.").size(12.0).color(WARN));
            } else if let Some(m) = &self.remote {
                let ip = crate::remote::local_ip().unwrap_or_else(|| "this computer's address".into());
                ui.label(RichText::new("On your phone, open").size(12.0).color(DIM));
                ui.label(RichText::new(format!("http://{ip}:{}", m.port)).font(heading(18.0)).color(ACCENT));
                let n = m.clients();
                ui.label(RichText::new(match n {
                    0 => "No phone connected yet. If Windows asks, allow ConsoleCast on private networks.".to_string(),
                    1 => "1 phone connected".to_string(),
                    n => format!("{n} phones connected"),
                }).size(12.0).color(if n > 0 { OK_GREEN } else { DIM }));
                ui.label(RichText::new("Programs can use it too: a WebSocket on the same port (see src/remote.rs).").size(12.0).color(DIM));
            }
        }
        if dirty {
            self.settings_dirty = true;
        }
    }

    fn hotkey_settings(&mut self, ui: &mut egui::Ui) {
        section(ui, "Hotkeys", "Work from any app, even while you play. Click one and press the keys; Esc cancels.");
        let mut clear = None;
        let mut capture = None;
        for h in &self.cfg.hotkeys {
            let a = h.action;
            egui::Frame::new().fill(BG).stroke(Stroke::new(1.0, BORDER)).corner_radius(12).inner_margin(egui::Margin::symmetric(12, 8)).show(ui, |ui| {
                ui.set_width(ui.available_width() - 8.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new(a.label()).size(13.0).color(LABEL));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if !h.keys.is_empty() && ui.add(egui::Button::new(RichText::new(DISMISS_GLYPH).color(MUTED)).frame(false)).on_hover_text("No hotkey").clicked() {
                            clear = Some(a);
                        }
                        let picking = self.capturing == Some(a);
                        let text = if picking { "Press the keys…".to_string() } else { hotkeys::display(&h.keys) };
                        let b = egui::Button::new(RichText::new(text).size(13.0).color(if picking { BG } else { TEXT }))
                            .fill(if picking { ACCENT } else { RAISED })
                            .stroke(Stroke::new(1.0, FIELD_BORDER))
                            .corner_radius(8)
                            .min_size(Vec2::new(120.0, 30.0));
                        if ui.add(b).clicked() {
                            capture = Some(a);
                        }
                    });
                });
                if self.hotkeys.taken(a) && !h.keys.is_empty() {
                    let t = if cfg!(target_os = "macos") { "Another app uses these keys; pick others." } else { "Another app uses these keys too; both will react." };
                    ui.label(RichText::new(t).size(12.0).color(WARN));
                }
            });
            ui.add_space(2.0);
        }
        if let Some(a) = capture {
            self.capturing = if self.capturing == Some(a) { None } else { Some(a) };
        }
        if let Some(a) = clear {
            if let Some(h) = self.cfg.hotkeys.iter_mut().find(|h| h.action == a) {
                h.keys.clear();
            }
            self.save();
        }
        ui.add_space(6.0);
        let mods = if cfg!(target_os = "macos") { "Control, Option or Command" } else { "Ctrl or Alt" };
        ui.label(RichText::new(format!("Use {mods} with a letter or number, or an F-key on its own.")).size(12.0).color(DIM));
    }

    fn stats_window(&mut self, ui: &mut egui::Ui) {
        let inc = self.hub.incoming.lock().unwrap();
        let console = match inc.size {
            Some((w, h)) => format!("{w}×{h} · {:.0} fps · {:.1} lost/s", inc.fps, inc.lost_per_sec),
            None => "not connected".into(),
        };
        drop(inc);
        let lost = self.hub.frames_lost_total.load(Ordering::Relaxed);
        let cpu = self.cpu.percent.map_or("measuring…".to_string(), |p| format!("{p:.0}%"));
        let enc = match &self.encoder_ready {
            Some(Ok(e)) => e.label(),
            _ => "—".into(),
        };
        ui.horizontal_wrapped(|ui| {
            for (l, v) in [("CPU", cpu), ("Console", console), ("Lost on the network", lost.to_string()), ("Encoder", enc.to_string())] {
                ui.label(RichText::new(l).size(12.0).color(MUTED));
                ui.label(RichText::new(v).size(13.0).strong().color(TEXT));
                ui.add_space(14.0);
            }
        });
        ui.add_space(8.0);
        let mut rows: Vec<(String, u32, Stats, Option<String>)> = Vec::new();
        for o in &self.outs {
            rows.push((o.platform.short().to_string(), o.kbps, o.stats.lock().unwrap().clone(), o.ended.clone()));
        }
        if let Some(f) = &self.recording {
            rows.push(("Recording".into(), f.kbps, f.stats.lock().unwrap().clone(), None));
        }
        if let Some(f) = &self.replay {
            rows.push(("Replay buffer".into(), f.kbps, f.stats.lock().unwrap().clone(), None));
        }
        if rows.is_empty() {
            ui.label(RichText::new("Nothing is being streamed or recorded right now.").size(13.0).color(DIM));
            return;
        }
        let target_fps = self.cfg.quality.fps() as f32;
        egui::Grid::new("stats-grid").striped(true).spacing([18.0, 6.0]).show(ui, |ui| {
            for h in ["Output", "Frames per second", "Bitrate (target)", "Dropped", "Repeated", "Speed"] {
                ui.label(RichText::new(h).size(12.0).strong().color(MUTED));
            }
            ui.end_row();
            for (name, kbps, s, ended) in rows {
                ui.label(RichText::new(name).size(13.0).strong().color(TEXT));
                if let Some(why) = ended {
                    ui.label(RichText::new(format!("stopped: {}", why.lines().next().unwrap_or(""))).size(12.0).color(DIM));
                    ui.end_row();
                    continue;
                }
                let warn = |bad: bool| if bad { WARN } else { LABEL };
                let settled = s.started.is_some_and(|t| t.elapsed() > Duration::from_secs(5));
                ui.label(RichText::new(format!("{:.0}", s.fps_now)).color(warn(settled && s.fps_now < target_fps * 0.9)));
                ui.label(RichText::new(format!("{:.1} Mbps ({:.1})", s.upload_kbps / 1000.0, kbps as f32 / 1000.0)).color(warn(settled && s.upload_kbps < kbps as f32 * 0.6)));
                let pct = if s.frames > 0 { s.dropped as f32 * 100.0 / s.frames as f32 } else { 0.0 };
                ui.label(RichText::new(format!("{} · {pct:.1}%", s.dropped)).color(warn(pct > 1.0)));
                ui.label(RichText::new(s.duplicated.to_string()).color(LABEL));
                ui.label(RichText::new(format!("{:.2}×", s.speed)).color(warn(settled && s.speed < 0.97)));
                ui.end_row();
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_step_leads_to_live() {
        // A new user, whatever they did first.
        assert_eq!(step_after(false, false, false), Step::SetUp);
        assert_eq!(step_after(false, false, true), Step::SetUp);
        assert_eq!(step_after(true, false, false), Step::Start);
        assert_eq!(step_after(true, true, false), Step::Platform);
        assert_eq!(step_after(true, true, true), Step::GoLive);
        // Connected already: setup changed since doesn't matter.
        assert_eq!(step_after(false, true, true), Step::GoLive);
    }

    #[test]
    fn stream_key_is_hidden_and_errors_are_friendly() {
        let line = "Error opening output rtmps://live-api-s.facebook.com:443/rtmp/FB-123-0-AbC: I/O error";
        let hidden = hide_stream_key(line);
        assert!(!hidden.contains("FB-123"));
        assert!(hidden.ends_with("/rtmp/<stream key>: I/O error"));
        let msg = friendly_live_error(Platform::Facebook, "[rtmps @ 0] Server error: Publish Rejected: Invalid URL\nError opening output files: Operation not permitted");
        assert!(msg.starts_with("Facebook refused the stream key"));
        assert!(friendly_live_error(Platform::Facebook, line).starts_with("Couldn't keep a connection to Facebook"));
        assert!(!friendly_live_error(Platform::Facebook, line).contains("FB-123"));
        let eof = "[vost#0:0/h264_videotoolbox @ 0] Error submitting a packet to the muxer: End of file";
        assert!(friendly_live_error(Platform::Facebook, eof).starts_with("Facebook closed the connection"));
        assert!(friendly_live_error(Platform::Twitch, "x\nbroken pipe").starts_with("Twitch closed the connection"));
        for (line, key, kept) in [
            ("[flv] Error: rtmps://ingest.global-contribute.live-video.net/app/live_123_abc: I/O error", "live_123", "/app/<stream key>: I/O error"),
            ("Opening 'rtmps://a.rtmps.youtube.com/live2/abcd-efgh-ijkl' for writing", "abcd", "/live2/<stream key>' for writing"),
            ("rtmp://my.server:1935/live/secret1 and rtmp://other/x/secret2", "secret", "rtmp://other/x/<stream key>"),
        ] {
            let h = hide_stream_key(line);
            assert!(!h.contains(key), "{h}");
            assert!(h.contains(kept), "{h}");
        }
        assert_eq!(hide_stream_key("rtmp is fine"), "rtmp is fine");
    }

    /// Connects to the PS5 saved in ConsoleCast's config.json and
    /// checks that video reaches the preview. Needs the PS5 on and no other
    /// Remote Play session open:  cargo test --release real_ps5 -- --ignored --nocapture
    #[test]
    #[ignore]
    fn real_ps5_video_reaches_preview() {
        config::migrate_from_livebridge();
        let cfg = Config::load();
        let pairing = cfg.pairing().expect("pair the PS5 in the app first");
        let account = cfg.account_id().expect("account id");
        let ffmpeg = streamer::find_ffmpeg(&cfg.ffmpeg_path).expect("ffmpeg");
        let hub = Arc::new(Hub::new(egui::Context::default()));
        let preview = Arc::new(Mutex::new(Preview::default()));
        let stats = Arc::new(Mutex::new(Stats::default()));
        let log: streamer::LogFn = { let h = hub.clone(); Arc::new(move |l| h.push_log(l)) };
        let pipe = Pipeline::start(&ffmpeg, &Mode::Preview, cfg.quality, Encoder::X264, (2, 48_000), preview.clone(), stats, log).unwrap();
        *hub.pipeline.lock().unwrap() = Some(pipe);
        // LB_LEVEL picks an automatic-quality level (0 = as chosen in the app).
        let levels = cfg.quality.ps5_levels();
        let level: usize = std::env::var("LB_LEVEL").ok().and_then(|v| v.parse().ok()).unwrap_or(0).min(levels.len() - 1);
        let (width, height, fps, bitrate_kbps) = levels[level];
        println!("asking the PS5 for {}", level_label(levels[level]));
        let profile = VideoProfile { width, height, fps, bitrate_kbps };
        let session = Session::start(&cfg.host(), &pairing, account, &profile, hub.clone()).unwrap();
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(15) {
            std::thread::sleep(Duration::from_secs(1));
            let waiting = hub.pipeline.lock().unwrap().as_ref().is_some_and(|p| p.waiting_for_keyframe());
            if waiting {
                session.request_keyframe();
            }
            if preview.lock().unwrap().seq > 150 {
                break;
            }
        }
        let seq = preview.lock().unwrap().seq;
        let frames = hub.frames_seen.load(Ordering::Relaxed);
        let secs = start.elapsed().as_secs_f32();
        if let Ok(path) = std::env::var("LB_DUMP_PREVIEW") {
            // Raw RGBA frame; convert with: ffmpeg -f rawvideo -pix_fmt rgba -s 1280x720 -i <file> out.png
            std::fs::write(path, &preview.lock().unwrap().rgba).unwrap();
        }
        drop(session);
        hub.pipeline.lock().unwrap().take();
        for l in hub.log.lock().unwrap().iter() {
            println!("{l}");
        }
        println!("PS5 frames: {frames}, preview frames: {seq} in {secs:.1} s, preview size {PREVIEW_W}x{PREVIEW_H}");
        assert!(frames > 0, "no video from the PS5");
        assert!(seq > 0, "video arrived but never reached the preview");
    }

    /// Real PS5 → Live pipeline → a local RTMP receiver (never Facebook), with
    /// one line of numbers per second, to see where frames go missing.
    ///   cargo test --release real_ps5_live -- --ignored --nocapture
    /// LB_SECS sets the length (default 60).
    #[test]
    #[ignore]
    fn real_ps5_live_to_local_rtmp() {
        config::migrate_from_livebridge();
        let cfg = Config::load();
        let pairing = cfg.pairing().expect("pair the PS5 in the app first");
        let account = cfg.account_id().expect("account id");
        let ffmpeg = streamer::find_ffmpeg(&cfg.ffmpeg_path).expect("ffmpeg");
        let secs: u64 = std::env::var("LB_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(60);
        let dir = std::env::temp_dir().join("consolecast-test");
        std::fs::create_dir_all(&dir).unwrap();
        let received = dir.join("ps5-live-received.flv");
        let _ = std::fs::remove_file(&received);
        let url = "rtmp://127.0.0.1:19351/rtmp/test-key";
        let mut server = std::process::Command::new(&ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-y", "-listen", "1", "-i", url, "-c", "copy", "-f", "flv"])
            .arg(&received)
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(800));

        let hub = Arc::new(Hub::new(egui::Context::default()));
        let preview = Arc::new(Mutex::new(Preview::default()));
        let stats = Arc::new(Mutex::new(Stats::default()));
        let log: streamer::LogFn = { let h = hub.clone(); Arc::new(move |l| h.push_log(l)) };
        let q = cfg.quality;
        let encoder = streamer::detect_encoder(&ffmpeg);
        let (width, height) = q.size();
        let profile = VideoProfile { width, height, fps: q.fps(), bitrate_kbps: q.ps5_bitrate_kbps() };
        let session = Session::start(&cfg.host(), &pairing, account, &profile, hub.clone()).unwrap();
        // Wait for the audio format before starting ffmpeg, as the app does.
        std::thread::sleep(Duration::from_secs(3));
        let fmt = *hub.audio_fmt.lock().unwrap();
        let pipe = Pipeline::start(&ffmpeg, &Mode::Live { url: url.into(), kbps: q.upload_bitrate_kbps(), cam: None, gfx: None, container: streamer::Container::Flv, opts: streamer::VideoOpts::default() }, q, encoder, fmt, preview.clone(), stats.clone(), log).unwrap();
        *hub.pipeline.lock().unwrap() = Some(pipe);
        println!("quality {} encoder {encoder:?} audio {fmt:?}", q.label());

        let start = Instant::now();
        let mut last_idr = Instant::now() - Duration::from_secs(5);
        let mut next_print = Instant::now() + Duration::from_secs(1);
        let mut prev_frames = hub.frames_seen.load(Ordering::Relaxed);
        let mut prev_out = 0u64;
        let mut prev_seq = 0u64;
        while start.elapsed() < Duration::from_secs(secs) {
            std::thread::sleep(Duration::from_millis(50));
            let waiting = hub.pipeline.lock().unwrap().as_ref().is_some_and(|p| p.waiting_for_keyframe());
            if (hub.keyframe_needed.swap(false, Ordering::Relaxed) || waiting) && last_idr.elapsed() > Duration::from_secs(1) {
                session.request_keyframe();
                last_idr = Instant::now();
            }
            if matches!(*hub.conn.lock().unwrap(), Conn::Ended(_)) {
                println!("session ended after {:.0} s", start.elapsed().as_secs_f32());
                break;
            }
            if Instant::now() >= next_print {
                next_print += Duration::from_secs(1);
                let f = hub.frames_seen.load(Ordering::Relaxed);
                let s = stats.lock().unwrap().clone();
                let seq = preview.lock().unwrap().seq;
                println!(
                    "t={:>3}s ps5={:>3}/s lost={:>4} out={:>3}/s (ffmpeg fps {:>5.1} speed {:>4.2} drop {:>4}) preview={:>2}/s fell_behind={} discarded={} waiting={waiting}",
                    start.elapsed().as_secs(),
                    f - prev_frames,
                    hub.frames_lost_total.load(Ordering::Relaxed),
                    s.frames.saturating_sub(prev_out),
                    s.out_fps,
                    s.speed,
                    s.dropped,
                    seq - prev_seq,
                    hub.fell_behind.load(Ordering::Relaxed),
                    hub.discarded.load(Ordering::Relaxed),
                );
                prev_frames = f;
                prev_out = s.frames;
                prev_seq = seq;
                if let Some(e) = s.exited {
                    println!("ffmpeg exited: {e:?}");
                    break;
                }
            }
        }
        drop(session);
        hub.pipeline.lock().unwrap().take();
        let _ = server.kill(); // it waits forever if ffmpeg never connected
        let _ = server.wait();
        for l in hub.log.lock().unwrap().iter().filter(|l| !l.contains("Video frame")) {
            println!("{l}");
        }
    }

    /// Drops a working Remote Play session and opens a new one the way the
    /// app does while live (attempts 8 s apart), timing how long until video
    /// is back:  cargo test --release real_ps5_reconnect -- --ignored --nocapture
    #[test]
    #[ignore]
    fn real_ps5_reconnects_after_session_drop() {
        config::migrate_from_livebridge();
        let cfg = Config::load();
        let pairing = cfg.pairing().expect("pair the PS5 in the app first");
        let account = cfg.account_id().expect("account id");
        let q = cfg.quality;
        let (width, height) = q.size();
        let profile = VideoProfile { width, height, fps: q.fps(), bitrate_kbps: q.ps5_bitrate_kbps() };
        let hub = Arc::new(Hub::new(egui::Context::default()));
        let wait_video = |hub: &Arc<Hub>, secs: u64| {
            let t = Instant::now();
            while t.elapsed() < Duration::from_secs(secs) {
                if hub.frames_seen.load(Ordering::Relaxed) > 30 {
                    return true;
                }
                if matches!(*hub.conn.lock().unwrap(), Conn::Ended(_)) {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            false
        };
        let first = Session::start(&cfg.host(), &pairing, account, &profile, hub.clone()).unwrap();
        assert!(wait_video(&hub, 15), "no video from the first session");
        println!("first session: video flowing");
        let dropped = Instant::now();
        std::thread::spawn(move || drop(first));
        let mut attempts = 0;
        let back = loop {
            attempts += 1;
            hub.frames_seen.store(0, Ordering::Relaxed);
            *hub.conn.lock().unwrap() = Conn::Connecting;
            let attempt_start = Instant::now();
            let s = Session::start(&cfg.host(), &pairing, account, &profile, hub.clone()).unwrap();
            if wait_video(&hub, 8) {
                drop(s);
                break Some(dropped.elapsed());
            }
            println!("attempt {attempts} failed: {:?}", match &*hub.conn.lock().unwrap() { Conn::Ended(e) => format!("{e:?}"), _ => "no video".into() });
            std::thread::spawn(move || drop(s));
            if attempts >= 10 {
                break None;
            }
            let left = Duration::from_secs(8).saturating_sub(attempt_start.elapsed());
            std::thread::sleep(left);
        };
        println!("video back after {back:?} ({attempts} attempts)");
        assert!(back.is_some(), "couldn't reconnect to the PS5");
    }
}
