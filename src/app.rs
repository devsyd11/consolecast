//! The window: pairing wizard, "ready to go live" screen and the live screen.
//! Visual design follows the "Modern redesign" row of the mockup canvas.

use crate::chiaki::{self, LogLevel, Pairing, Session, SessionEvent, SessionSink, VideoProfile};
use crate::config::{self, Config, Quality};
use crate::h264;
use crate::psn;
use crate::streamer::{self, Encoder, Mode, Pipeline, Preview, Stats, PREVIEW_H, PREVIEW_W};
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

const SIDEBAR_W: f32 = 72.0;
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

/// Shared between the UI thread and libchiaki's callback threads.
struct Hub {
    ctx: egui::Context,
    log: Mutex<VecDeque<String>>,
    conn: Mutex<Conn>,
    nickname: Mutex<String>,
    incoming: Mutex<Incoming>,
    pipeline: Mutex<Option<Pipeline>>,
    audio_fmt: Mutex<(u32, u32)>,
    /// Peak audio level since the UI last looked (f32 bits, 0..1).
    audio_peak: AtomicU32,
    keyframe_needed: AtomicBool,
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
    /// The "Reconnecting to the PS5" keyframe for this size, made once.
    slate: Mutex<Option<((u32, u32), Arc<Vec<u8>>)>>,
    log_file: Mutex<Option<std::fs::File>>,
}

impl Hub {
    fn new(ctx: egui::Context) -> Hub {
        // Fresh log file each run: %APPDATA%\ConsoleCast\consolecast.log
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
            audio_fmt: Mutex::new((2, 48_000)),
            audio_peak: AtomicU32::new(0),
            keyframe_needed: AtomicBool::new(false),
            param_sets: Mutex::new(None),
            frames_seen: AtomicU32::new(0),
            frames_lost_total: AtomicU32::new(0),
            fell_behind: AtomicU32::new(0),
            discarded: AtomicU32::new(0),
            session_gen: AtomicU32::new(0),
            bad_moments: Mutex::new(VecDeque::new()),
            hide_until: Mutex::new(None),
            slate: Mutex::new(None),
            log_file: Mutex::new(log_file),
        }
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
    fn video(&self, annexb: &[u8], frames_lost: i32) {
        if self.current() {
            self.hub.video(annexb, frames_lost);
        }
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

    fn video(&self, annexb: &[u8], frames_lost: i32) {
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
        if let Some(p) = self.pipeline.lock().unwrap().as_ref() {
            if p.is_live() && self.hide_until.lock().unwrap().is_some_and(|t| now < t) {
                return; // "Remote Play connected" is on screen: viewers get the card
            }
            let waiting = p.waiting_for_keyframe();
            let ps = self.param_sets.lock().unwrap().clone();
            if !p.send_video(annexb, ps.as_deref()) {
                self.keyframe_needed.store(true, Ordering::Relaxed);
                let k = self.fell_behind.fetch_add(1, Ordering::Relaxed) + 1;
                if k <= 5 || k % 20 == 0 {
                    self.push_log(format!("ffmpeg fell behind (queue full, {k} times so far): skipping to the next keyframe"));
                }
            } else if waiting && p.waiting_for_keyframe() {
                self.discarded.fetch_add(1, Ordering::Relaxed);
            } else if waiting && !p.waiting_for_keyframe() {
                self.push_log(format!("Keyframe found at frame {n} ({}), video flowing to ffmpeg", h264::describe(annexb)));
            }
        }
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
        if let Some(p) = self.pipeline.lock().unwrap().as_ref() {
            p.send_audio(pcm);
        }
    }

    fn event(&self, event: SessionEvent) {
        match event {
            SessionEvent::Connected => {
                *self.hide_until.lock().unwrap() = Some(Instant::now() + PS5_MESSAGE_HIDE);
                *self.conn.lock().unwrap() = Conn::Connected;
                self.push_log("Connected to PS5".into());
            }
            SessionEvent::Nickname(n) => *self.nickname.lock().unwrap() = n,
            SessionEvent::LoginPinRequested => {
                self.push_log("The PS5 asked for its console login PIN; turn that off on the PS5.".into());
                *self.conn.lock().unwrap() =
                    Conn::Ended(Some("Your PS5 asks for a login passcode. Turn it off in the PS5's user settings and try again.".into()));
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
    session: Option<Session>,
    live: bool,
    /// When Go live was pressed; survives automatic reconnects.
    live_since: Option<Instant>,
    /// Automatic Facebook reconnects in a row (reset after a healthy minute).
    reconnects: u32,
    last_reconnect: Option<Instant>,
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
    texture: Option<egui::TextureHandle>,
    logo: Option<egui::TextureHandle>,
    stats: Arc<Mutex<Stats>>,
    ffmpeg: Option<PathBuf>,
    encoder: Option<Task<Encoder>>,
    encoder_ready: Option<Result<Encoder, String>>,
    fb_check: Option<Task<()>>,
    fb_ok: Option<Result<(), String>>,
    last_idr_request: Instant,
    idr_requests: u32,
    show_key: bool,
    show_log: bool,
    error: Option<String>,
    meter: VecDeque<f32>,
    last_meter: Instant,
    // pairing wizard
    redo_sign_in: bool,
    redirect_input: String,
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
        let ffmpeg = streamer::find_ffmpeg(&cfg.ffmpeg_path);
        let encoder = ffmpeg.clone().map(|f| spawn_task(&ctx, move || Ok(streamer::detect_encoder(&f))));
        let fb_check = Some(spawn_task(&ctx, || {
            use std::net::ToSocketAddrs;
            let addr = ("live-api-s.facebook.com", 443)
                .to_socket_addrs()?
                .next()
                .ok_or_else(|| anyhow::anyhow!("no address"))?;
            std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(5))?;
            Ok(())
        }));
        let screen = if cfg.pairing().is_some() && cfg.account_id().is_ok() { Screen::Main } else { Screen::Pairing };
        let account_input = cfg.psn_account_id.clone();
        ConsoleCastApp {
            cfg,
            hub,
            screen,
            session: None,
            live: false,
            live_since: None,
            reconnects: 0,
            last_reconnect: None,
            ps5_lost_since: None,
            ps5_retry_at: None,
            ps5_level: 0,
            level_changed: Instant::now(),
            upgrade_backoff: 0,
            stepped_up_last: false,
            stop_requested: false,
            preview: Arc::new(Mutex::new(Preview::default())),
            preview_seq: 0,
            texture: None,
            logo: None,
            stats: Arc::new(Mutex::new(Stats::default())),
            ffmpeg,
            encoder,
            encoder_ready: None,
            fb_check,
            fb_ok: None,
            last_idr_request: Instant::now(),
            idr_requests: 0,
            show_key: false,
            show_log: false,
            error: None,
            meter: VecDeque::from(vec![0.0; 8]),
            last_meter: Instant::now(),
            redo_sign_in: false,
            redirect_input: String::new(),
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
        if self.cfg.pairing().is_none() || self.cfg.account_id().is_err() {
            self.screen = Screen::Pairing;
            return;
        }
        let Some(ffmpeg) = self.ffmpeg.clone() else {
            self.error = Some("ffmpeg.exe wasn't found. Put it next to ConsoleCast.exe or on your PATH.".into());
            return;
        };
        self.ps5_level = 0;
        self.upgrade_backoff = 0;
        self.level_changed = Instant::now();
        self.hub.bad_moments.lock().unwrap().clear();
        // Preview pipeline first, so the first keyframe isn't missed.
        let stats = Arc::new(Mutex::new(Stats::default()));
        match Pipeline::start(&ffmpeg, &Mode::Preview, self.cfg.quality, Encoder::X264, (2, 48_000), self.preview.clone(), stats.clone(), self.log_fn()) {
            Ok(p) => {
                *self.hub.pipeline.lock().unwrap() = Some(p);
                self.stats = stats;
            }
            Err(e) => self.hub.push_log(format!("preview: {e:#}")),
        }
        if !self.start_session() {
            self.replace_pipeline(None);
        }
    }

    /// Opens a Remote Play session to the saved PS5 (also used to reconnect
    /// while live). On failure `hub.conn` is `Ended` with the reason.
    fn start_session(&mut self) -> bool {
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
        let host = self.cfg.ps5_ip.clone();
        self.hub.push_log(format!("Connecting to {host} at {}…", level_label(levels[self.ps5_level.min(levels.len() - 1)])));
        let id = self.hub.session_gen.fetch_add(1, Ordering::Relaxed) + 1;
        let tap = Arc::new(SessionTap { hub: self.hub.clone(), id });
        match Session::start(&host, &pairing, account, &profile, tap) {
            Ok(s) => {
                self.session = Some(s);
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
        self.replace_pipeline(None);
        self.hub.session_gen.fetch_add(1, Ordering::Relaxed); // ignore the old session from now on
        if let Some(s) = self.session.take() {
            std::thread::spawn(move || drop(s)); // stopping joins threads; keep the UI responsive
        }
        *self.hub.conn.lock().unwrap() = Conn::Idle;
        self.texture = None;
    }

    /// Swaps the ffmpeg pipeline; the old one is shut down off the UI thread.
    fn replace_pipeline(&self, new: Option<Pipeline>) {
        let old = std::mem::replace(&mut *self.hub.pipeline.lock().unwrap(), new);
        if let Some(old) = old {
            std::thread::spawn(move || drop(old));
        }
        if let Some(s) = &self.session {
            s.request_keyframe();
        }
    }

    fn go_live(&mut self) {
        self.error = None;
        if self.start_live_pipeline() {
            self.live_since = Some(Instant::now());
            self.reconnects = 0;
            self.last_reconnect = None;
            self.ps5_lost_since = None;
            self.ps5_retry_at = None;
        }
    }

    /// Starts (or restarts) the Facebook ffmpeg. Returns false on failure.
    fn start_live_pipeline(&mut self) -> bool {
        let (Some(ffmpeg), Some(Ok(encoder))) = (self.ffmpeg.clone(), self.encoder_ready.clone()) else {
            self.error = Some("The video encoder isn't ready yet.".into());
            return false;
        };
        let audio = *self.hub.audio_fmt.lock().unwrap();
        let mode = Mode::facebook(&self.cfg.stream_key);
        // Every ffmpeg gets its own Stats. They used to share one, so the
        // preview ffmpeg exiting (it is replaced when going live) looked like
        // the Facebook stream ending, and Go live stopped itself at once.
        let stats = Arc::new(Mutex::new(Stats::default()));
        match Pipeline::start(&ffmpeg, &mode, self.cfg.quality, encoder, audio, self.preview.clone(), stats.clone(), self.log_fn()) {
            Ok(p) => {
                self.stats = stats;
                self.replace_pipeline(Some(p));
                self.live = true;
                self.stop_requested = false;
                self.hub.push_log(format!("Going live with {}", encoder.label()));
                self.give_slate(&ffmpeg);
                true
            }
            Err(e) => {
                self.error = Some(format!("Couldn't start streaming: {e:#}"));
                false
            }
        }
    }

    /// Hands the live pipeline the reconnect card, making it first if needed
    /// (in the background: it takes ffmpeg a moment).
    fn give_slate(&self, ffmpeg: &std::path::Path) {
        let size = self.cfg.quality.size();
        let cached = self.hub.slate.lock().unwrap().as_ref().filter(|(s, _)| *s == size).map(|(_, c)| c.clone());
        if let Some(card) = cached {
            if let Some(p) = self.hub.pipeline.lock().unwrap().as_ref() {
                p.set_slate(card);
            }
            return;
        }
        let (hub, ffmpeg) = (self.hub.clone(), ffmpeg.to_path_buf());
        std::thread::spawn(move || match streamer::make_slate(&ffmpeg, size.0, size.1) {
            Some(card) => {
                let card = Arc::new(card);
                *hub.slate.lock().unwrap() = Some((size, card.clone()));
                if let Some(p) = hub.pipeline.lock().unwrap().as_ref() {
                    p.set_slate(card);
                }
            }
            None => hub.push_log("Couldn't make the reconnect card; PS5 dropouts will pause the stream".into()),
        });
    }

    /// The Facebook connection dropped or stalled: start a fresh ffmpeg on the
    /// same stream key (Facebook resumes the same live video), up to 5 times
    /// in a row before giving up and showing `why`.
    fn reconnect_live(&mut self, why: String) {
        if self.last_reconnect.is_some_and(|t| t.elapsed() > Duration::from_secs(90)) {
            self.reconnects = 0;
        }
        if self.reconnects >= 5 {
            self.hub.push_log(format!("Giving up after {} reconnects: {why}", self.reconnects));
            self.error = Some(why);
            self.stop_live();
            return;
        }
        self.reconnects += 1;
        self.last_reconnect = Some(Instant::now());
        self.hub.push_log(format!("Reconnecting to Facebook (attempt {}): {}", self.reconnects, why.lines().next().unwrap_or("")));
        if !self.start_live_pipeline() {
            self.stop_live();
        }
    }

    fn stop_live(&mut self) {
        self.stop_requested = true;
        self.live = false;
        self.live_since = None;
        self.ps5_lost_since = None;
        self.ps5_retry_at = None;
        let Some(ffmpeg) = self.ffmpeg.clone() else { return };
        let stats = Arc::new(Mutex::new(Stats::default()));
        let preview = Pipeline::start(&ffmpeg, &Mode::Preview, self.cfg.quality, Encoder::X264, (2, 48_000), self.preview.clone(), stats.clone(), self.log_fn()).ok();
        if preview.is_some() {
            self.stats = stats;
        }
        self.replace_pipeline(preview);
        self.hub.push_log("Stream stopped".into());
    }

    // ------------------------------------------------------------ background

    /// Automatic quality while live: repeated frame loss steps the PS5 down a
    /// level (less data on a weak home network); a long clean stretch steps
    /// it back up. Changing level reopens Remote Play (~5-10 s on the
    /// reconnect card), so it only reacts to repeated trouble.
    fn adapt_ps5_quality(&mut self) {
        if self.ps5_lost_since.is_some() || !matches!(self.conn(), Conn::Connected) {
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
            format!("Weak PS5 connection ({recent_bad} glitches in 30 s): lowering quality {from} -> {to}")
        } else {
            format!("PS5 connection clean for {} min: raising quality {from} -> {to}", clean_for.as_secs() / 60)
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
                    self.hub.push_log(format!("PS5 back after {} s", t.elapsed().as_secs()));
                    self.ps5_retry_at = None;
                }
            }
            return;
        }
        let since = *self.ps5_lost_since.get_or_insert_with(|| {
            self.hub.push_log(match &conn {
                Conn::Ended(Some(r)) => format!("PS5 connection lost ({r}); reconnecting while staying live"),
                _ => "No video from the PS5 for 5 s; reconnecting while staying live".into(),
            });
            now
        });
        if since.elapsed() > Duration::from_secs(180) {
            self.hub.push_log("Gave up reconnecting to the PS5 after 3 minutes".into());
            self.error = Some("Lost the connection to the PS5 and couldn't get it back, so the stream was stopped. \
                               A network cable on the PS5 avoids most dropouts."
                .into());
            self.disconnect();
            *self.hub.conn.lock().unwrap() = Conn::Ended(Some("Lost the connection to the PS5".into()));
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
            self.encoder_ready = Some(r);
        }
        if let Some(r) = take_task(&mut self.fb_check) {
            self.fb_ok = Some(r);
        }
        if let Some(r) = take_task(&mut self.account_task) {
            match r {
                Ok(id) => {
                    self.cfg.psn_account_id = config::encode_account_id(id);
                    self.account_input = self.cfg.psn_account_id.clone();
                    self.redo_sign_in = false;
                    self.save();
                    self.pair_msg = Some(Ok("Signed in. Your account ID is saved.".into()));
                }
                Err(e) => self.pair_msg = Some(Err(e)),
            }
        }
        if let Some(r) = take_task(&mut self.pair_task) {
            match r {
                Ok(p) => {
                    self.cfg.set_pairing(&p);
                    self.save();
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

        // ffmpeg died while live (bad stream key, Facebook closed the stream…).
        if self.live {
            let (exited, last_progress, started) = {
                let s = self.stats.lock().unwrap();
                (s.exited.clone(), s.last_progress, s.started)
            };
            let ps5_flowing = self.hub.incoming.lock().unwrap().last_frame.is_some_and(|t| t.elapsed() < Duration::from_secs(2));
            let stalled_since = last_progress.or(started).map(|t| t.elapsed()).unwrap_or_default();
            if let Some(Err(msg)) = exited {
                self.hub.push_log("The Facebook ffmpeg exited with an error".into());
                if key_rejected(&msg) {
                    self.error = Some(friendly_live_error(&msg));
                    self.stop_live();
                } else {
                    self.reconnect_live(friendly_live_error(&msg));
                }
            } else if exited.is_some() {
                self.hub.push_log("The Facebook ffmpeg exited".into());
                self.reconnect_live("The Facebook stream ended unexpectedly. Press Go live to start again.".into());
            } else if ps5_flowing && stalled_since > Duration::from_secs(12) {
                self.hub.push_log(format!("No video went out for {} s", stalled_since.as_secs()));
                self.reconnect_live("Facebook stopped accepting the stream. Check your internet connection, then press Go live.".into());
            }
        }

        let waiting = self.hub.pipeline.lock().unwrap().as_ref().is_some_and(|p| p.waiting_for_keyframe());
        if (self.hub.keyframe_needed.swap(false, Ordering::Relaxed) || waiting)
            && self.last_idr_request.elapsed() > Duration::from_secs(1)
        {
            if let Some(s) = &self.session {
                s.request_keyframe();
                self.last_idr_request = Instant::now();
                self.idr_requests += 1;
                if self.idr_requests <= 5 || self.idr_requests % 30 == 0 {
                    self.hub.push_log(format!("Asking the PS5 for a keyframe (request {})", self.idr_requests));
                }
            }
        }

        // Audio meter: one bar every ~80 ms.
        if self.last_meter.elapsed() >= Duration::from_millis(80) {
            self.last_meter = Instant::now();
            let level = if self.session.is_some() { self.hub.take_audio_peak().sqrt() } else { 0.0 };
            self.meter.push_back(level);
            while self.meter.len() > 8 {
                self.meter.pop_front();
            }
        }

        // Preview frame → texture.
        let p = self.preview.lock().unwrap();
        if p.seq != self.preview_seq && p.rgba.len() == PREVIEW_W * PREVIEW_H * 4 {
            self.preview_seq = p.seq;
            let img = egui::ColorImage::from_rgba_unmultiplied([PREVIEW_W, PREVIEW_H], &p.rgba);
            match &mut self.texture {
                Some(t) => t.set(img, PREVIEW_TEXTURE),
                None => self.texture = Some(ctx.load_texture("preview", img, PREVIEW_TEXTURE)),
            }
        }
        drop(p);

        if self.session.is_some() || self.encoder.is_some() || self.fb_check.is_some() {
            ctx.request_repaint_after(Duration::from_millis(33));
        }
    }
}

impl eframe::App for ConsoleCastApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll(&ctx);

        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(BG))
            .show(ui, |ui| {
                let full = ui.available_rect_before_wrap();
                let side = Rect::from_min_size(full.min, Vec2::new(SIDEBAR_W, full.height()));
                self.sidebar(ui, side);
                let content = Rect::from_min_max(Pos2::new(side.right(), full.top()), full.max).shrink(28.0);
                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(content).layout(egui::Layout::top_down(egui::Align::LEFT)));
                let ui = &mut child;
                match self.screen {
                    Screen::Pairing => self.pairing_screen(ui),
                    Screen::Main => self.main_screen(ui),
                }
            });

        if self.show_log {
            let mut open = true;
            egui::Window::new("Log").open(&mut open).default_size([640.0, 320.0]).show(&ctx, |ui| {
                egui::ScrollArea::vertical().stick_to_bottom(true).show(ui, |ui| {
                    for l in self.hub.log.lock().unwrap().iter() {
                        ui.label(RichText::new(l).monospace().size(12.0).color(LABEL));
                    }
                });
            });
            self.show_log = open;
        }
    }

    fn on_exit(&mut self) {
        self.live = false;
        self.replace_pipeline(None);
        self.session.take();
    }
}

// -------------------------------------------------------------------- shell

#[derive(Clone, Copy)]
enum Icon {
    Stream,
    Gamepad,
    Log,
}

impl ConsoleCastApp {
    fn sidebar(&mut self, ui: &mut egui::Ui, rect: Rect) {
        let painter = ui.painter_at(rect);
        painter.line_segment([rect.right_top(), rect.right_bottom()], Stroke::new(1.0, BORDER));

        // Logo: the app icon
        let logo = Rect::from_center_size(Pos2::new(rect.center().x, rect.top() + 40.0), Vec2::splat(44.0));
        let tex = self.logo.get_or_insert_with(|| {
            let icon = eframe::icon_data::from_png_bytes(crate::ICON_PNG).unwrap_or_default();
            let img = egui::ColorImage::from_rgba_unmultiplied([icon.width as usize, icon.height as usize], &icon.rgba);
            ui.ctx().load_texture("logo", img, PREVIEW_TEXTURE)
        });
        egui::Image::new((tex.id(), logo.size())).paint_at(ui, logo);
        ui.interact(logo, egui::Id::unique("lb-logo"), Sense::hover()).on_hover_text("ConsoleCast");

        let busy = self.live || self.session.is_some();
        let items = [
            (Icon::Stream, "Stream", self.screen == Screen::Main),
            (Icon::Gamepad, "Pair PS5", self.screen == Screen::Pairing),
            (Icon::Log, "Log", self.show_log),
        ];
        for (i, (icon, tip, active)) in items.into_iter().enumerate() {
            let r = Rect::from_center_size(Pos2::new(rect.center().x, rect.top() + 108.0 + i as f32 * 54.0), Vec2::splat(44.0));
            let resp = ui.interact(r, egui::Id::unique(("lb-nav", i)), Sense::click()).on_hover_text(tip);
            let bg = if active { RAISED } else if resp.hovered() { PANEL } else { Color32::TRANSPARENT };
            painter.rect_filled(r, 12.0, bg);
            let color = if active { ACCENT } else { MUTED };
            draw_icon(&painter, icon, r.center(), color);
            if matches!(icon, Icon::Stream) && self.live {
                painter.circle_filled(r.right_top() + Vec2::new(-10.0, 10.0), 5.0, RAISED);
                painter.circle_filled(r.right_top() + Vec2::new(-10.0, 10.0), 3.5, Color32::from_rgb(0xEF, 0x44, 0x44));
            }
            if resp.clicked() {
                match icon {
                    Icon::Stream if self.cfg.pairing().is_some() => self.screen = Screen::Main,
                    Icon::Gamepad if !busy => self.screen = Screen::Pairing,
                    Icon::Log => self.show_log = !self.show_log,
                    _ => {}
                }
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
            });
        } else {
            let ip = self.cfg.ps5_ip.clone();
            let mut disconnect = false;
            self.header(ui, "Stream", "PS5 → Facebook Live", |ui| {
                if matches!(conn, Conn::Connected | Conn::Connecting) && pill_button(ui, "Disconnect").clicked() {
                    disconnect = true;
                }
                let (text, dot) = match &conn {
                    Conn::Idle => ("PS5 not connected".to_string(), DIM),
                    Conn::Connecting => (format!("Connecting to {ip}…"), WARN),
                    Conn::Connected => (format!("PS5 connected · {ip}"), OK_GREEN),
                    Conn::Ended(Some(_)) => ("Connection lost".to_string(), LIVE_RED),
                    Conn::Ended(None) => ("PS5 disconnected".to_string(), DIM),
                };
                status_pill(ui, &text, dot, PANEL);
            });
            if disconnect {
                self.disconnect();
            }
        }
        ui.add_space(20.0);
        if let Some(err) = self.error.clone() {
            if banner(ui, &err, true) {
                self.error = None;
            }
            ui.add_space(12.0);
        }
        if let Conn::Ended(Some(reason)) = &conn {
            banner(ui, &format!("The PS5 connection ended: {reason}"), true);
            ui.add_space(12.0);
        }

        let avail = ui.available_rect_before_wrap();
        let left = Rect::from_min_max(avail.min, Pos2::new(avail.right() - ASIDE_W - 20.0, avail.bottom()));
        let right = Rect::from_min_max(Pos2::new(avail.right() - ASIDE_W, avail.top()), avail.max);

        let mut lui = ui.new_child(egui::UiBuilder::new().max_rect(left).layout(egui::Layout::top_down(egui::Align::LEFT)));
        self.preview_area(&mut lui, left.width());
        lui.add_space(16.0);
        if self.live {
            self.bitrate_chart(&mut lui);
        } else {
            self.stat_cards(&mut lui, left.width());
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

    fn health(&self) -> (String, Option<bool>) {
        let s = self.stats.lock().unwrap().clone();
        let q = self.cfg.quality;
        let target_kbps = q.upload_bitrate_kbps() as f32;
        let target_fps = q.fps() as f32;
        let (ps5_fps, ps5_alive, recent_loss) = {
            let inc = self.hub.incoming.lock().unwrap();
            let recent = |t: Option<Instant>, secs| t.is_some_and(|t| t.elapsed() < Duration::from_secs(secs));
            (inc.fps, recent(inc.last_frame, 2), recent(inc.last_loss, 5))
        };
        let settled = s.started.is_some_and(|t| t.elapsed() > Duration::from_secs(5));
        if self.ps5_lost_since.is_some() {
            ("Reconnecting to the PS5… viewers see a reconnect card".into(), Some(false))
        } else if self.last_reconnect.is_some_and(|t| t.elapsed() < Duration::from_secs(15)) {
            ("Reconnecting to Facebook…".into(), Some(false))
        } else if s.frames == 0 {
            ("Starting the stream…".into(), None)
        } else if !ps5_alive {
            ("No video from the PS5".into(), Some(false))
        } else if self.ps5_level > 0 {
            let levels = q.ps5_levels();
            let l = levels[self.ps5_level.min(levels.len() - 1)];
            (format!("Lower quality ({}): weak PS5 connection", level_label(l)), Some(false))
        } else if recent_loss || ps5_fps < target_fps * 0.75 {
            ("Weak PS5 connection: use a cable or 5 GHz Wi-Fi".into(), Some(false))
        } else if settled && s.upload_kbps < target_kbps * 0.6 {
            ("Upload to Facebook is slow".into(), Some(false))
        } else if settled && s.fps_now < target_fps * 0.85 {
            ("Struggling: this PC can't keep up".into(), Some(false))
        } else {
            ("Stream health: Excellent".into(), Some(true))
        }
    }

    fn preview_area(&mut self, ui: &mut egui::Ui, w: f32) {
        let size = Vec2::new(w, w * 9.0 / 16.0);
        let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
        let painter = ui.painter_at(rect.expand(6.0));
        let radius = 20.0;
        if self.live {
            painter.rect_stroke(rect.expand(3.0), radius + 3.0, Stroke::new(4.0, Color32::from_rgba_unmultiplied(220, 38, 38, 40)), StrokeKind::Outside);
        }
        painter.rect_filled(rect, radius, Color32::from_rgb(0x11, 0x13, 0x18));
        let has_video = self.texture.is_some() && self.session.is_some();
        if let (true, Some(t)) = (has_video, &self.texture) {
            egui::Image::new((t.id(), rect.size()))
                .corner_radius(radius as u8)
                .paint_at(ui, rect);
        } else {
            let (title, sub) = match self.conn() {
                Conn::Connecting => ("Connecting to your PS5…", "This usually takes a few seconds"),
                Conn::Connected => ("Waiting for video…", "Asking the PS5 for a keyframe"),
                _ => ("PS5 not connected", "Press Connect PS5 to see your game here"),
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
            let msg = if self.live { "This is what your viewers see on Facebook." } else { "Not live yet. Only you can see this preview." };
            painter.text(bar.left_center() + Vec2::new(14.0, 0.0), Align2::LEFT_CENTER, msg, FontId::proportional(13.0), LABEL);
            for (i, v) in self.meter.iter().enumerate() {
                let h = (v.clamp(0.0, 1.0) * 16.0).max(2.0);
                let x = bar.right() - 14.0 - (self.meter.len() - i) as f32 * 6.0;
                let r = Rect::from_min_max(Pos2::new(x, bar.center().y + 8.0 - h), Pos2::new(x + 3.0, bar.center().y + 8.0));
                painter.rect_filled(r, 1.5, ACCENT);
            }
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
            None if self.ffmpeg.is_none() => ("No ffmpeg".into(), "Put ffmpeg.exe next to the app".into()),
            None => ("Checking…".into(), String::new()),
        };
        let cards = [
            ("From PS5", ps5, format!("{} Mbps requested", q.ps5_bitrate_kbps() / 1000)),
            ("Encoder", enc, enc_hint),
            ("To Facebook", format!("{} Mbps", q.upload_bitrate_kbps() as f32 / 1000.0), "Keyframe every 2 s".into()),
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
        let stats = self.stats.lock().unwrap().clone();
        let target = self.cfg.quality.upload_bitrate_kbps() as f32;
        egui::Frame::new().fill(PANEL).stroke(Stroke::new(1.0, BORDER)).corner_radius(16).inner_margin(egui::Margin::symmetric(18, 16)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(RichText::new("Upload bitrate · last 60 s").size(12.0).strong().color(LABEL));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(RichText::new(format!("Mbps · target {:.1}", target / 1000.0)).size(12.0).color(MUTED));
                    ui.label(RichText::new(format!("{:.1}", stats.upload_kbps / 1000.0)).font(heading(18.0)).color(TEXT));
                });
            });
            ui.add_space(10.0);
            let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 44.0), Sense::hover());
            let n = 60usize;
            let bw = rect.width() / n as f32;
            let pad = n - stats.bitrate_history.len().min(n);
            for i in 0..n {
                let x = rect.left() + i as f32 * bw;
                let (h, color) = if i >= pad {
                    let v = stats.bitrate_history[i - pad];
                    ((v / (target * 1.4)).clamp(0.04, 1.0) * rect.height(), ACCENT)
                } else {
                    (3.0, RAISED)
                };
                let r = Rect::from_min_max(Pos2::new(x + 1.5, rect.bottom() - h), Pos2::new(x + bw - 1.5, rect.bottom()));
                ui.painter().rect_filled(r, 3.0, color);
            }
        });
    }

    fn checks(&self) -> Vec<(Check, String)> {
        let conn = self.conn();
        let inc = self.hub.incoming.lock().unwrap();
        let (qw, qh) = self.cfg.quality.size();
        let want_fps = self.cfg.quality.fps() as f32;
        let video = match (&conn, inc.size) {
            (Conn::Connected, Some((w, h))) if w == qw && h == qh && inc.fps >= want_fps * 0.85 => {
                (Check::Ok, format!("PS5 sending {w}×{h} at {:.0} fps", inc.fps))
            }
            (Conn::Connected, Some((w, h))) if w == qw && h == qh => (Check::Wait, format!("PS5 sending {w}×{h}, measuring fps…")),
            (Conn::Connected, Some((w, h))) => (Check::Warn, format!("PS5 only sending {w}×{h}")),
            (Conn::Connected, None) => (Check::Wait, "Waiting for the PS5's video…".into()),
            _ => (Check::Wait, format!("Connect to check PS5 sends {qh}p")),
        };
        drop(inc);
        let enc = match (&self.ffmpeg, &self.encoder_ready) {
            (None, _) => (Check::Warn, "ffmpeg.exe not found".to_string()),
            (_, Some(Ok(e))) => (Check::Ok, format!("GPU encoder ready ({})", e.label().split(" · ").next().unwrap_or(""))),
            (_, Some(Err(e))) => (Check::Warn, format!("Encoder problem: {e}")),
            _ => (Check::Wait, "Checking the video encoder…".into()),
        };
        let fb = match &self.fb_ok {
            Some(Ok(())) => (Check::Ok, "Facebook server reachable".to_string()),
            Some(Err(_)) => (Check::Warn, "Can't reach Facebook's live server".to_string()),
            None => (Check::Wait, "Checking Facebook's live server…".into()),
        };
        let key = if self.cfg.stream_key.trim().is_empty() {
            (Check::Warn, "Add your Facebook stream key".to_string())
        } else {
            (Check::Ok, "Stream key added".to_string())
        };
        vec![video, enc, fb, key]
    }

    fn ready_panel(&mut self, ui: &mut egui::Ui) {
        let conn = self.conn();
        let connected = conn == Conn::Connected;
        let busy = matches!(conn, Conn::Connecting | Conn::Connected);
        let checks = self.checks();
        let ok = checks.iter().filter(|(c, _)| *c == Check::Ok).count();

        ui.spacing_mut().item_spacing.y = 4.0;
        ui.label(RichText::new("Go live").font(heading(20.0)).color(TEXT));
        let sub = if ok == checks.len() { "Everything checks out. You're ready." } else if connected { "Almost there. Finish the checks below." } else { "Connect your PS5 to get started." };
        ui.label(RichText::new(sub).size(13.0).color(MUTED));
        ui.add_space(14.0);

        if !busy {
            field_label(ui, "PS5 IP address");
            let r = ui.add(field(&mut self.cfg.ps5_ip, "192.168.1.24").desired_width(f32::INFINITY));
            if r.lost_focus() {
                self.save();
            }
            ui.add_space(12.0);
        }

        field_label(ui, "Facebook stream key");
        egui::Frame::new().fill(BG).stroke(Stroke::new(1.0, FIELD_BORDER)).corner_radius(12).inner_margin(egui::Margin { left: 4, right: 4, top: 2, bottom: 2 }).show(ui, |ui| {
            ui.horizontal(|ui| {
                let edit = egui::TextEdit::singleline(&mut self.cfg.stream_key)
                    .hint_text("FB-…")
                    .password(!self.show_key)
                    .frame(egui::Frame::NONE)
                    .margin(egui::Margin::symmetric(10, 10))
                    .font(FontId::proportional(14.0))
                    .desired_width(ui.available_width() - 40.0);
                if ui.add(edit).changed() {
                    self.save();
                }
                let (r, resp) = ui.allocate_exact_size(Vec2::splat(32.0), Sense::click());
                let resp = resp.on_hover_text(if self.show_key { "Hide key" } else { "Show key" });
                if resp.hovered() {
                    ui.painter().rect_filled(r, 8.0, RAISED);
                }
                eye_icon(ui.painter(), r.center(), MUTED, !self.show_key);
                if resp.clicked() {
                    self.show_key = !self.show_key;
                }
            });
        });
        ui.label(RichText::new("Facebook → Live Producer → Streaming software").size(12.0).color(DIM));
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
                Quality::P1080_60 => "8 Mbps upload · best for fast games",
                Quality::P1080_30 => "6 Mbps upload · for slower connections",
                Quality::P720_60 => "4.5 Mbps upload · smooth on weak upload",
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

        // Bottom action
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Center), |ui| {
            let size = Vec2::new(ui.available_width(), 54.0);
            match conn {
                Conn::Connected => {
                    let can = !self.cfg.stream_key.trim().is_empty() && matches!(self.encoder_ready, Some(Ok(_)));
                    if big_button(ui, size, "Go live", ACCENT, BG, Some(LIVE_RED), can).clicked() {
                        self.go_live();
                    }
                }
                Conn::Connecting => {
                    if big_button(ui, size, "Cancel", RAISED, LABEL, None, true).clicked() {
                        self.disconnect();
                    }
                }
                _ => {
                    let can = !self.cfg.ps5_ip.trim().is_empty();
                    if big_button(ui, size, "Connect PS5", ACCENT, BG, None, can).clicked() {
                        self.save();
                        self.connect();
                    }
                }
            }
        });
    }

    fn live_panel(&mut self, ui: &mut egui::Ui) {
        let stats = self.stats.lock().unwrap().clone();
        ui.label(RichText::new("Stream stats").font(heading(20.0)).color(TEXT));
        ui.add_space(12.0);

        let inc = self.hub.incoming.lock().unwrap();
        let from_ps5 = inc.size.map(|(_, h)| format!("{h}p · {:.0}", inc.fps)).unwrap_or("—".into());
        drop(inc);
        let (_, oh) = self.cfg.quality.size();
        let drop_pct = if stats.frames > 0 { stats.dropped as f32 * 100.0 / stats.frames as f32 } else { 0.0 };
        let enc = match &self.encoder_ready {
            Some(Ok(e)) => e.label().split(" · ").next().unwrap_or("—").to_string(),
            _ => "—".into(),
        };
        let cells = [
            ("Output", format!("{oh}p · {:.0}", stats.fps_now)),
            ("Upload", format!("{:.1} Mbps", stats.upload_kbps / 1000.0)),
            ("From PS5", from_ps5),
            ("Dropped", format!("{} · {drop_pct:.1}%", stats.dropped)),
            ("Encoder", enc),
            ("Audio", "AAC 160k".into()),
        ];
        let cw = (ui.available_width() - 10.0) / 2.0;
        for pair in cells.chunks(2) {
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                for (l, v) in pair {
                    egui::Frame::new().fill(BG).stroke(Stroke::new(1.0, BORDER)).corner_radius(14).inner_margin(egui::Margin::symmetric(14, 12)).show(ui, |ui| {
                        ui.set_width(cw - 30.0);
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 4.0;
                            ui.label(RichText::new(*l).size(12.0).color(MUTED));
                            ui.add(egui::Label::new(RichText::new(v).font(heading(17.0)).color(TEXT)).truncate());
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
            let g = ui.painter().layout_no_wrap("End stream".into(), heading(17.0), RED_SOFT);
            let total = 12.0 + 10.0 + g.size().x;
            let x0 = rect.center().x - total / 2.0;
            ui.painter().rect_filled(Rect::from_center_size(Pos2::new(x0 + 6.0, rect.center().y), Vec2::splat(12.0)), 3.0, RED_SOFT);
            ui.painter().galley(Pos2::new(x0 + 22.0, rect.center().y - g.size().y / 2.0), g, RED_SOFT);
            if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                self.stop_live();
            }
        });
    }

    // ---------------------------------------------------------------- pairing

    fn pairing_screen(&mut self, ui: &mut egui::Ui) {
        let have_id = config::decode_account_id(&self.account_input).is_ok();
        let paired = self.cfg.pairing().is_some();
        let step = if !have_id || self.redo_sign_in { 1 } else { 2 };

        self.header(ui, "Link your PS5", "One-time setup. Takes about two minutes.", |_| {});
        ui.add_space(22.0);

        // Step cards
        let w = ui.available_width();
        let cw = (w - 24.0) / 3.0;
        let steps = [
            ("PlayStation sign-in", if have_id { "Account ID saved" } else { "Sign in on Sony's page" }, if have_id && step != 1 { 0 } else if step == 1 { 1 } else { 2 }),
            ("Link your PS5", "IP address and pairing code", if paired && step != 2 { 0 } else if step == 2 { 1 } else { 2 }),
            ("Facebook stream key", "Then you're ready to go live", 2),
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
        ui.label(RichText::new("Sign in to PlayStation").font(heading(20.0)).color(TEXT));
        ui.label(RichText::new(
            "ConsoleCast needs your PSN account ID to pair with the PS5. You sign in on Sony's own page in your browser, \
             then paste the address you land on.",
        ).size(14.0).color(MUTED));
        ui.horizontal_wrapped(|ui| {
            for s in ["Open sign-in", "Sign in", "Copy the address", "Paste it here"] {
                path_chip(ui, s);
            }
        });
        lock_note(ui, "ConsoleCast never sees your PlayStation password.");
    }

    fn sign_in_form(&mut self, ui: &mut egui::Ui) {
        ui.spacing_mut().item_spacing.y = 8.0;
        if big_button(ui, Vec2::new(ui.available_width(), 48.0), "Open PlayStation sign-in", RAISED, TEXT, None, true).clicked() {
            let _ = open::that(psn::login_url());
        }
        ui.add_space(10.0);
        field_label(ui, "Address of the page you land on");
        ui.add(field(&mut self.redirect_input, "https://remoteplay.dl.playstation.net/…").desired_width(f32::INFINITY));
        ui.label(RichText::new("It starts with remoteplay.dl.playstation.net").size(12.0).color(DIM));
        ui.add_space(8.0);
        egui::CollapsingHeader::new(RichText::new("I already have my account ID").size(12.0).color(MUTED)).default_open(false).show(ui, |ui| {
            if ui.add(field(&mut self.account_input, "Base64, e.g. AbCdEfGhIjk=").desired_width(f32::INFINITY)).changed()
                && config::decode_account_id(&self.account_input).is_ok()
            {
                self.cfg.psn_account_id = self.account_input.trim().to_string();
                self.save();
            }
        });
        self.pair_message(ui);
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Center), |ui| {
            let busy = self.account_task.is_some();
            let label = if busy { "Checking…" } else { "Get account ID" };
            let can = !busy && !self.redirect_input.trim().is_empty();
            if big_button(ui, Vec2::new(ui.available_width(), 52.0), label, ACCENT, BG, None, can).clicked() {
                let input = self.redirect_input.clone();
                self.pair_msg = None;
                self.account_task = Some(spawn_task(ui.ctx(), move || psn::account_id_from_redirect(&input)));
            }
            if self.redo_sign_in && config::decode_account_id(&self.account_input).is_ok() {
                ui.add_space(6.0);
                if pill_button(ui, "Keep my saved account").clicked() {
                    self.redo_sign_in = false;
                }
            }
        });
    }

    fn ps5_info(&self, ui: &mut egui::Ui) {
        ui.spacing_mut().item_spacing.y = 14.0;
        ui.label(RichText::new("On your PS5").font(heading(20.0)).color(TEXT));
        ui.label(RichText::new("Make sure Remote Play is turned on, then open Link Device. Your PS5 shows an 8-digit code for about 5 minutes.").size(14.0).color(MUTED));
        ui.horizontal_wrapped(|ui| {
            for s in ["Settings", "System", "Remote Play", "Link Device"] {
                path_chip(ui, s);
            }
        });
        egui::Frame::new().fill(BG).stroke(Stroke::new(1.0, BORDER)).corner_radius(16).inner_margin(22).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.vertical_centered(|ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                ui.label(RichText::new("YOUR PS5 SCREEN SHOWS").size(12.0).color(DIM));
                ui.label(RichText::new("4820 1739").font(heading(34.0)).color(TEXT));
                ui.label(RichText::new("Example code").size(12.0).color(DIM));
            });
        });
    }

    fn pair_form(&mut self, ui: &mut egui::Ui, paired: bool) {
        ui.spacing_mut().item_spacing.y = 8.0;
        field_label(ui, "PS5 IP address");
        ui.add(field(&mut self.cfg.ps5_ip, "192.168.1.24").desired_width(f32::INFINITY));
        ui.label(RichText::new("PS5: Settings › Network › Connection Status › IPv4 Address").size(12.0).color(DIM));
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
                    self.screen = Screen::Main;
                    self.pair_msg = None;
                }
                let have_id = config::decode_account_id(&self.account_input).is_ok();
                let ready = have_id && !self.cfg.ps5_ip.trim().is_empty() && self.pin.len() == 8 && self.pair_task.is_none();
                let label = if self.pair_task.is_some() { "Pairing…" } else { "Pair PS5" };
                if big_button(ui, Vec2::new(ui.available_width(), 52.0), label, ACCENT, BG, None, ready).clicked() {
                    self.save();
                    let host = self.cfg.ps5_ip.clone();
                    let pin: u32 = self.pin.parse().unwrap_or(0);
                    let account = config::decode_account_id(&self.account_input).unwrap();
                    let hub = self.hub.clone();
                    self.pair_msg = None;
                    self.pair_task = Some(spawn_task(ui.ctx(), move || chiaki::register(&host, account, pin, hub)));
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

fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let read = |name: &str| std::fs::read(format!("C:\\Windows\\Fonts\\{name}")).ok();
    let mut heading_fonts = Vec::new();
    if let Some(b) = read("segoeui.ttf") {
        fonts.font_data.insert("segoe".into(), Arc::new(egui::FontData::from_owned(b)));
        fonts.families.entry(FontFamily::Proportional).or_default().insert(0, "segoe".into());
    }
    if let Some(b) = read("seguisb.ttf") {
        fonts.font_data.insert("segoe-sb".into(), Arc::new(egui::FontData::from_owned(b)));
        heading_fonts.push("segoe-sb".to_string());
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
        let resp = ui.interact(r, egui::Id::unique(("lb-seg", i)), if enabled { Sense::click() } else { Sense::hover() });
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
fn banner(ui: &mut egui::Ui, text: &str, error: bool) -> bool {
    let (bg, border, fg) = if error { (RED_BG, RED_BORDER, RED_SOFT) } else { (OK_BG, Color32::from_rgb(0x1F, 0x4D, 0x2E), OK_GREEN) };
    let mut dismissed = false;
    egui::Frame::new().fill(bg).stroke(Stroke::new(1.0, border)).corner_radius(12).inner_margin(egui::Margin::symmetric(14, 10)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.add(egui::Label::new(RichText::new(text).size(13.0).color(fg)).wrap());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                if ui.add(egui::Button::new(RichText::new("✕").color(fg)).frame(false)).on_hover_text("Dismiss").clicked() {
                    dismissed = true;
                }
            });
        });
    });
    dismissed
}

// --------------------------------------------------------------------- icons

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
        Icon::Gamepad => {
            let body = Rect::from_center_size(c, Vec2::new(20.0, 12.0));
            p.rect_stroke(body, 6.0, s, StrokeKind::Middle);
            p.line_segment([c + Vec2::new(-7.0, 0.0), c + Vec2::new(-3.0, 0.0)], s);
            p.line_segment([c + Vec2::new(-5.0, -2.0), c + Vec2::new(-5.0, 2.0)], s);
            p.circle_filled(c + Vec2::new(4.0, 1.0), 1.2, color);
            p.circle_filled(c + Vec2::new(6.5, -1.5), 1.2, color);
        }
        Icon::Log => {
            for (dy, w) in [(-5.0, 16.0), (0.0, 10.0), (5.0, 13.0)] {
                p.line_segment([c + Vec2::new(-8.0, dy), c + Vec2::new(-8.0 + w, dy)], s);
            }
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

fn friendly_live_error(ffmpeg_lines: &str) -> String {
    let l = ffmpeg_lines.to_lowercase();
    let what = if key_rejected(ffmpeg_lines) {
        "Facebook refused the stream key. Copy a fresh key from Facebook → Live Producer → Streaming software \
         (keys change for each live video unless you turn on \"Use persistent stream key\")."
    } else if l.contains("error opening output") || l.contains("connection reset") || l.contains("i/o error") {
        "Couldn't keep a connection to Facebook's live server. Check your internet connection and that the stream key is current, then try again."
    } else if l.contains("broken pipe") || l.contains("10054") || l.contains("10053") {
        "Facebook closed the connection. The live video may have ended on Facebook, or the key was used somewhere else."
    } else {
        "The Facebook stream stopped."
    };
    let detail = hide_stream_key(ffmpeg_lines.lines().last().unwrap_or(""));
    format!("{what}\n\nDetails: {detail}")
}

/// Never show the stream key on screen (people stream their screen).
fn hide_stream_key(line: &str) -> String {
    match line.find("/rtmp/") {
        Some(i) => {
            let rest = &line[i + 6..];
            let end = rest.find(|c: char| c.is_whitespace() || c == ':').unwrap_or(rest.len());
            format!("{}/rtmp/<stream key>{}", &line[..i], &rest[end..])
        }
        None => line.to_string(),
    }
}

/// How long after each Remote Play connection the PS5's own
/// "Remote Play connected" message is kept off the live stream.
const PS5_MESSAGE_HIDE: Duration = Duration::from_secs(7);

/// "1080p60 · 15 Mbps" for a `Quality::ps5_levels` entry.
fn level_label((_, h, fps, kbps): (u32, u32, u32, u32)) -> String {
    format!("{h}p{fps} · {} Mbps", kbps / 1000)
}

fn hms(secs: u64) -> String {
    format!("{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_key_is_hidden_and_errors_are_friendly() {
        let line = "Error opening output rtmps://live-api-s.facebook.com:443/rtmp/FB-123-0-AbC: I/O error";
        let hidden = hide_stream_key(line);
        assert!(!hidden.contains("FB-123"));
        assert!(hidden.ends_with("/rtmp/<stream key>: I/O error"));
        let msg = friendly_live_error("[rtmps @ 0] Server error: Publish Rejected: Invalid URL\nError opening output files: Operation not permitted");
        assert!(msg.starts_with("Facebook refused the stream key"));
        assert!(friendly_live_error(line).starts_with("Couldn't keep a connection"));
        assert!(!friendly_live_error(line).contains("FB-123"));
    }

    /// Connects to the PS5 saved in %APPDATA%\ConsoleCast\config.json and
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
        let session = Session::start(&cfg.ps5_ip, &pairing, account, &profile, hub.clone()).unwrap();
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
        let session = Session::start(&cfg.ps5_ip, &pairing, account, &profile, hub.clone()).unwrap();
        // Wait for the audio format before starting ffmpeg, as the app does.
        std::thread::sleep(Duration::from_secs(3));
        let fmt = *hub.audio_fmt.lock().unwrap();
        let pipe = Pipeline::start(&ffmpeg, &Mode::Live { url: url.into() }, q, encoder, fmt, preview.clone(), stats.clone(), log).unwrap();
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
        let first = Session::start(&cfg.ps5_ip, &pairing, account, &profile, hub.clone()).unwrap();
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
            let s = Session::start(&cfg.ps5_ip, &pairing, account, &profile, hub.clone()).unwrap();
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
