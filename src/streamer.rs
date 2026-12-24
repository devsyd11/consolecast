//! The ffmpeg side: takes the PS5's H.264 + PCM audio and
//!  * in Preview mode, decodes a small RGBA preview for the window;
//!  * in Live mode, re-encodes to 1080p H.264/AAC and pushes RTMP(S) to one
//!    platform. Each platform gets its own Live pipeline (own bitrate, own
//!    connection), so trouble on one doesn't stall the others.
//!
//! Video goes in on ffmpeg's stdin, audio through a localhost TCP socket that
//! ffmpeg connects to, the preview comes back on stdout and progress on stderr.
//!
//! Timing: ConsoleCast stamps each video frame and audio chunk the moment it
//! arrives from the PS5, relative to the pipeline's start (`t0`). Video goes to
//! ffmpeg as FLV, which carries those stamps; audio is raw PCM whose clock is
//! its sample count, kept in step with `t0` by filling gaps with silence. Both
//! inputs therefore share one timeline that starts at zero (-copyts keeps it).

use crate::capture::Stems;
use crate::transition::Glide;
use crate::config::{Codec, EncSpeed, Quality};
use crate::flv;
use crate::h264;
use anyhow::{Context, Result};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const PREVIEW_W: usize = 1280;
pub const PREVIEW_H: usize = 720;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// ffmpeg's file name on this OS.
pub const FFMPEG_EXE: &str = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
#[cfg(target_os = "macos")]
pub const FFMPEG_MISSING: &str = "ffmpeg wasn't found. Install it with Homebrew (brew install ffmpeg) or set its path in config.json.";
#[cfg(target_os = "macos")]
pub const FFMPEG_HINT: &str = "brew install ffmpeg";
#[cfg(not(target_os = "macos"))]
pub const FFMPEG_MISSING: &str = "ffmpeg.exe wasn't found. Put it next to ConsoleCast.exe or on your PATH.";
#[cfg(not(target_os = "macos"))]
pub const FFMPEG_HINT: &str = "Put ffmpeg.exe next to the app";
#[cfg(test)]
const FFPROBE_EXE: &str = if cfg!(windows) { "ffprobe.exe" } else { "ffprobe" };

/// Where package managers put ffmpeg on macOS. Apps opened from Finder get a
/// bare PATH (/usr/bin:/bin:…) without these, so look there too.
#[cfg(target_os = "macos")]
const EXTRA_FFMPEG_DIRS: &[&str] = &["/opt/homebrew/bin", "/usr/local/bin", "/opt/local/bin"];
#[cfg(not(target_os = "macos"))]
const EXTRA_FFMPEG_DIRS: &[&str] = &[];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoder {
    Nvenc,
    Amf,
    Qsv,
    /// Apple's hardware encoder (macOS), in constant-bitrate mode.
    VideoToolbox,
    /// VideoToolbox on Macs/macOS versions without its CBR mode: average
    /// bitrate capped by -maxrate instead.
    VideoToolboxAbr,
    X264,
}

impl Encoder {
    pub fn label(self) -> &'static str {
        match self {
            Encoder::Nvenc => "NVENC · H.264",
            Encoder::Amf => "AMD AMF · H.264",
            Encoder::Qsv => "Intel QSV · H.264",
            Encoder::VideoToolbox | Encoder::VideoToolboxAbr => "VideoToolbox · H.264",
            Encoder::X264 => "x264 (CPU) · H.264",
        }
    }

    /// The ffmpeg encoder name for `codec` (None: this encoder can't make it).
    fn codec_name(self, codec: Codec) -> Option<&'static str> {
        Some(match (self, codec) {
            (Encoder::Nvenc, Codec::H264) => "h264_nvenc",
            (Encoder::Nvenc, Codec::Hevc) => "hevc_nvenc",
            (Encoder::Nvenc, Codec::Av1) => "av1_nvenc",
            (Encoder::Amf, Codec::H264) => "h264_amf",
            (Encoder::Amf, Codec::Hevc) => "hevc_amf",
            (Encoder::Amf, Codec::Av1) => "av1_amf",
            (Encoder::Qsv, Codec::H264) => "h264_qsv",
            (Encoder::Qsv, Codec::Hevc) => "hevc_qsv",
            (Encoder::Qsv, Codec::Av1) => "av1_qsv",
            (Encoder::VideoToolbox | Encoder::VideoToolboxAbr, Codec::H264) => "h264_videotoolbox",
            (Encoder::VideoToolbox | Encoder::VideoToolboxAbr, Codec::Hevc) => "hevc_videotoolbox",
            (Encoder::X264, Codec::H264) => "libx264",
            _ => return None,
        })
    }

    fn args(self, kbps: u32, fps: u32, opts: VideoOpts) -> Vec<String> {
        let codec = if self.codec_name(opts.codec).is_some() { opts.codec } else { Codec::H264 };
        let name = self.codec_name(codec).unwrap_or("libx264");
        let h264 = codec == Codec::H264;
        let b = format!("{kbps}k");
        let buf = format!("{}k", kbps * 2);
        let gop = (fps * opts.gop_secs.clamp(1, 10)).to_string();
        let speed = opts.speed;
        let mut a: Vec<&str> = vec!["-c:v", name];
        match self {
            Encoder::Nvenc => {
                let preset = match speed {
                    EncSpeed::Quality => "p6",
                    EncSpeed::Balanced => "p5",
                    EncSpeed::Fast => "p3",
                };
                a.extend(["-preset", preset, "-tune", "hq", "-rc", "cbr", "-forced-idr", "1"]);
                if codec != Codec::Av1 {
                    a.extend(["-bf", "2"]);
                }
            }
            Encoder::Amf => {
                let q = match speed {
                    EncSpeed::Quality => "quality",
                    EncSpeed::Balanced => "balanced",
                    EncSpeed::Fast => "speed",
                };
                a.extend(["-usage", "transcoding", "-rc", "cbr", "-quality", q]);
            }
            Encoder::Qsv => {
                let preset = match speed {
                    EncSpeed::Quality => "slower",
                    EncSpeed::Balanced => "medium",
                    EncSpeed::Fast => "veryfast",
                };
                a.extend(["-preset", preset]);
            }
            Encoder::VideoToolbox | Encoder::VideoToolboxAbr => {
                a.extend(["-realtime", "1", "-allow_sw", "0"]);
                // HEVC has no constant-bitrate mode in VideoToolbox.
                if self == Encoder::VideoToolbox && h264 {
                    a.extend(["-constant_bit_rate", "1"]);
                }
            }
            Encoder::X264 => {
                let preset = match speed {
                    EncSpeed::Quality => "medium",
                    EncSpeed::Balanced => "veryfast",
                    EncSpeed::Fast => "superfast",
                };
                a.extend(["-preset", preset, "-x264-params", "nal-hrd=cbr"]);
            }
        }
        match codec {
            Codec::H264 => a.extend(["-profile:v", "high"]),
            Codec::Hevc => a.extend(["-profile:v", "main", "-tag:v", "hvc1"]),
            Codec::Av1 => {}
        }
        a.extend(["-b:v", &b, "-maxrate", &b, "-bufsize", &buf, "-g", &gop, "-keyint_min", &gop]);
        if matches!(self, Encoder::VideoToolbox | Encoder::VideoToolboxAbr) && h264 {
            // VideoToolbox picks level 4.0 on its own, which only allows
            // 1080p30: a 1080p60 stream labelled 4.0 breaks Facebook's ingest.
            // 4.2 covers 1080p60 and 720p60, 4.1 covers 1080p30.
            a.extend(["-level", if fps > 30 { "4.2" } else { "4.1" }]);
            // Tag the colours as standard HD video (otherwise "unknown").
            a.extend(["-color_range", "tv", "-colorspace", "bt709", "-color_primaries", "bt709", "-color_trc", "bt709"]);
        }
        a.into_iter().map(String::from).collect()
    }
}

/// Finds ffmpeg: the configured path, next to our exe, then PATH.
pub fn find_ffmpeg(configured: &str) -> Option<PathBuf> {
    if !configured.trim().is_empty() {
        let p = PathBuf::from(configured.trim());
        return p.is_file().then_some(p);
    }
    if let Ok(exe) = std::env::current_exe() {
        let p = exe.with_file_name(FFMPEG_EXE);
        if p.is_file() {
            return Some(p);
        }
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(EXTRA_FFMPEG_DIRS.iter().map(PathBuf::from))
        .map(|d| d.join(FFMPEG_EXE))
        .find(|p| p.is_file())
}

fn command(ffmpeg: &Path) -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(ffmpeg);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(unix)]
    {
        // libchiaki opens its PS5 sockets without close-on-exec, so ffmpeg
        // would inherit them and keep the PS5 connection half open after
        // ConsoleCast ends the session (the next connect then fails with
        // "Unknown Session Request Error"). Mark every inherited descriptor
        // past stdin/stdout/stderr close-on-exec in the child before exec.
        use std::os::unix::process::CommandExt;
        unsafe {
            c.pre_exec(|| {
                let max = match libc::sysconf(libc::_SC_OPEN_MAX) {
                    n if n > 0 => n.min(65_536) as libc::c_int,
                    _ => 4096,
                };
                for fd in 3..max {
                    // Only fcntl: async-signal-safe, fine between fork and exec.
                    libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                }
                Ok(())
            });
        }
    }
    c
}

/// Hardware encoders to try on this OS, best first.
const HW_ENCODERS: &[Encoder] = if cfg!(target_os = "macos") {
    &[Encoder::VideoToolbox, Encoder::VideoToolboxAbr]
} else {
    &[Encoder::Nvenc, Encoder::Amf, Encoder::Qsv]
};

/// Picks the best hardware H.264 encoder that actually works on this computer.
pub fn detect_encoder(ffmpeg: &Path) -> Encoder {
    for &enc in HW_ENCODERS {
        let name = match enc {
            Encoder::Nvenc => "h264_nvenc",
            Encoder::Amf => "h264_amf",
            Encoder::Qsv => "h264_qsv",
            // VideoToolbox: try the real options, since CBR mode depends on
            // the Mac and macOS version.
            _ => "",
        };
        let codec: Vec<String> =
            if name.is_empty() { enc.args(4_000, 30, VideoOpts::default()) } else { vec!["-c:v".into(), name.into()] };
        // Encode one tiny frame; listing encoders isn't enough (driver/GPU may be missing).
        // 640x360: VideoToolbox refuses very small frames on some Macs.
        let ok = command(ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "color=black:s=640x360:d=0.1"])
            .args(["-frames:v", "1", "-pix_fmt", "yuv420p"])
            .args(&codec)
            .args(["-f", "null", "-"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            return enc;
        }
    }
    Encoder::X264
}

/// The codecs `enc` can actually encode on this computer (H.264 always).
pub fn codecs(ffmpeg: &Path, enc: Encoder) -> Vec<Codec> {
    let mut list = vec![Codec::H264];
    for codec in [Codec::Hevc, Codec::Av1] {
        if enc.codec_name(codec).is_none() {
            continue;
        }
        let opts = VideoOpts { codec, ..VideoOpts::default() };
        let ok = command(ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "color=black:s=1280x720:d=0.1"])
            .args(["-frames:v", "1", "-pix_fmt", "yuv420p"])
            .args(enc.args(4_000, 30, opts))
            .args(["-f", "null", "-"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            list.push(codec);
        }
    }
    list
}

/// One H.264 keyframe (SPS+PPS+IDR) of a "Reconnecting to the PS5" card.
/// While the PS5's video is missing, the live pipeline sends this instead,
/// so Facebook keeps getting video and doesn't end the live video.
///
/// The text is drawn by ffmpeg's drawtext filter when this ffmpeg has it.
/// Homebrew's ffmpeg is built without it, so otherwise ConsoleCast draws the
/// card itself and hands ffmpeg the picture; a plain card is the last resort.
pub fn make_slate(ffmpeg: &Path, w: u32, h: u32) -> Option<Vec<u8>> {
    let big = (h / 16).max(16);
    let small = (h / 36).max(12);
    let font = "fontfile='C\\:/Windows/Fonts/segoeui.ttf'";
    let with_text = format!(
        "drawtext={font}:text='{SLATE_TITLE}':fontcolor=0xF5F5F5:fontsize={big}:x=(w-tw)/2:y=(h/2)-th,\
         drawtext={font}:text='{SLATE_SUBTITLE}':fontcolor=0xC5F04A:fontsize={small}:x=(w-tw)/2:y=(h/2)+{small}"
    );
    let encode = |c: &mut Command, stdin: Option<Vec<u8>>| -> Option<Vec<u8>> {
        c.args(["-frames:v", "1", "-pix_fmt", "yuv420p", "-c:v", "libx264", "-preset", "veryfast", "-tune", "stillimage"])
            .args(["-x264-params", "keyint=1", "-f", "h264", "pipe:1"])
            .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = c.spawn().ok()?;
        let feeder = stdin.map(|data| {
            let mut pipe = child.stdin.take().unwrap();
            std::thread::spawn(move || {
                let _ = pipe.write_all(&data);
            })
        });
        let out = child.wait_with_output().ok()?;
        if let Some(f) = feeder {
            let _ = f.join();
        }
        (out.status.success() && h264::is_keyframe(&out.stdout) && h264::has_sps(&out.stdout)).then_some(out.stdout)
    };
    let lavfi = |c: &mut Command| {
        c.args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", &format!("color=c=0x0A0A0B:s={w}x{h}:r=30:d=1")]);
    };

    if cfg!(windows) {
        let mut c = command(ffmpeg);
        lavfi(&mut c);
        c.args(["-vf", &with_text]);
        if let Some(card) = encode(&mut c, None) {
            return Some(card);
        }
    }
    if let Some(rgba) = slate_picture(w, h) {
        let mut c = command(ffmpeg);
        c.args(["-hide_banner", "-loglevel", "error", "-f", "rawvideo", "-pix_fmt", "rgba", "-s", &format!("{w}x{h}"), "-i", "pipe:0"]);
        if let Some(card) = encode(&mut c, Some(rgba)) {
            return Some(card);
        }
    }
    let mut c = command(ffmpeg);
    lavfi(&mut c);
    encode(&mut c, None)
}

const SLATE_TITLE: &str = "Reconnecting to the console";
const SLATE_SUBTITLE: &str = "The stream will continue in a moment";

/// System fonts for the reconnect card: (file, face index in a collection).
const SLATE_FONTS: &[(&str, u32)] = &[
    ("/System/Library/Fonts/HelveticaNeue.ttc", 0),
    ("/System/Library/Fonts/Helvetica.ttc", 0),
    ("C:/Windows/Fonts/segoeui.ttf", 0),
    ("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf", 0),
];

/// Draws the reconnect card (same look as the drawtext version) as RGBA.
fn slate_picture(w: u32, h: u32) -> Option<Vec<u8>> {
    use ab_glyph::{Font, FontRef, PxScale, ScaleFont};
    let data = SLATE_FONTS.iter().find_map(|(path, i)| std::fs::read(path).ok().map(|d| (d, *i)))?;
    let font = FontRef::try_from_slice_and_index(&data.0, data.1).ok()?;
    let (w, h) = (w as usize, h as usize);
    let mut px = vec![0u8; w * h * 4];
    for p in px.chunks_exact_mut(4) {
        p.copy_from_slice(&[0x0A, 0x0A, 0x0B, 0xFF]);
    }
    let big = (h / 16).max(16) as f32;
    let small = (h / 36).max(12) as f32;
    let mut draw = |text: &str, size: f32, color: [u8; 3], top: f32| {
        let sf = font.as_scaled(PxScale::from(size));
        let width: f32 = text.chars().map(|c| sf.h_advance(sf.glyph_id(c))).sum();
        let mut x = (w as f32 - width) / 2.0;
        let baseline = top + sf.ascent();
        for ch in text.chars() {
            let id = sf.glyph_id(ch);
            let g = id.with_scale_and_position(PxScale::from(size), ab_glyph::point(x, baseline));
            x += sf.h_advance(id);
            let Some(outline) = font.outline_glyph(g) else { continue };
            let b = outline.px_bounds();
            outline.draw(|gx, gy, cov| {
                let (px_x, px_y) = (b.min.x as i64 + gx as i64, b.min.y as i64 + gy as i64);
                if px_x < 0 || px_y < 0 || px_x >= w as i64 || px_y >= h as i64 {
                    return;
                }
                let i = (px_y as usize * w + px_x as usize) * 4;
                let a = cov.clamp(0.0, 1.0);
                for c in 0..3 {
                    px[i + c] = (px[i + c] as f32 * (1.0 - a) + color[c] as f32 * a).round() as u8;
                }
            });
        }
        sf.height()
    };
    // Like the drawtext layout: title ends at the middle, subtitle starts just below.
    let title_h = font.as_scaled(PxScale::from(big)).height();
    draw(SLATE_TITLE, big, [0xF5, 0xF5, 0xF5], h as f32 / 2.0 - title_h);
    draw(SLATE_SUBTITLE, small, [0xC5, 0xF0, 0x4A], h as f32 / 2.0 + small);
    Some(px)
}

#[derive(Clone)]
pub enum Mode {
    Preview,
    /// `url` is a platform's ingest URL with the stream key, a file to record
    /// to, or a segment file pattern (see `Container`); `kbps` is the video
    /// bitrate; `gfx` (overlays, the whole picture) and then `cam` (the
    /// framed webcam) are laid over the game.
    Live {
        url: String,
        kbps: u32,
        cam: Option<CamOverlay>,
        gfx: Option<Layer>,
        container: Container,
        opts: VideoOpts,
    },
}

/// Encoding choices for a Live pipeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoOpts {
    pub codec: Codec,
    pub speed: EncSpeed,
    /// Seconds between keyframes.
    pub gop_secs: u32,
    /// Four sound tracks (see `TRACKS`) instead of only the mix.
    pub tracks: bool,
}

/// The sound tracks of a recording that keeps them apart.
pub const TRACKS: [&str; 4] = ["Everything", "Game", "Voice", "Other sounds"];

/// ffmpeg arguments naming them.
pub fn track_names() -> Vec<String> {
    let mut v = Vec::new();
    for (i, t) in TRACKS.iter().enumerate() {
        // (MP4 only keeps the handler's name.)
        v.extend([format!("-metadata:s:a:{i}"), format!("title={t}"), format!("-metadata:s:a:{i}"), format!("handler_name={t}")]);
        v.extend([format!("-disposition:a:{i}"), if i == 0 { "default" } else { "0" }.to_string()]);
    }
    v
}

impl Default for VideoOpts {
    fn default() -> Self {
        // Facebook wants a keyframe every 2 s.
        VideoOpts { codec: Codec::H264, speed: EncSpeed::Balanced, gop_secs: 2, tracks: false }
    }
}

/// What a Live pipeline writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Container {
    /// An RTMP(S) live stream.
    Flv,
    /// A recording. MP4 is written in fragments, so a crash or power cut
    /// leaves a playable file; MKV is the same in a Matroska file.
    Mp4,
    Mkv,
    /// The replay buffer: `secs`-long MPEG-TS pieces, `keep` of them reused
    /// in turn (see `replay`).
    Segments { secs: u32, keep: u32 },
}

/// A picture laid over the game: `sprite` holds straight-alpha RGBA of
/// `size` pixels, sent `fps` times a second. It is scaled into `rect`
/// ((x, y, width, height) as fractions of the picture), or covers the whole
/// picture without one.
#[derive(Clone)]
pub struct Layer {
    pub size: (u32, u32),
    pub fps: u32,
    pub rect: Option<[f32; 4]>,
    pub sprite: SpriteSlot,
    /// How solid it is, 0..1 (0 in a scene without it).
    pub shown: Option<Arc<Glide>>,
}

impl Layer {
    /// (width, height, x, y) of the layer on a `w`×`h` stream.
    pub fn placement(&self, w: u32, h: u32) -> (u32, u32, u32, u32) {
        let Some([fx, fy, fw, fh]) = self.rect else {
            return (w, h, 0, 0);
        };
        let ow = (((fw * w as f32).round() as u32) & !1).clamp(2, w);
        let oh = (((fh * h as f32).round() as u32) & !1).clamp(2, h);
        // Measured from the nearer edge, so a layer in a corner keeps its
        // exact margin after the size is rounded to even pixels.
        let edge = |f: f32, fs: f32, total: u32, size: u32| -> u32 {
            let start = if f + fs / 2.0 > 0.5 { ((f + fs) * total as f32).round() as u32 - size.min(((f + fs) * total as f32).round() as u32) } else { (f * total as f32).round() as u32 };
            start.min(total - size)
        };
        let (x, y) = (edge(fx, fw, w, ow), edge(fy, fh, h, oh));
        (ow, oh, x, y)
    }
}

/// The latest framed-webcam picture (straight-alpha RGBA).
#[derive(Default)]
pub struct Sprite {
    pub seq: u64,
    pub w: u32,
    pub h: u32,
    pub rgba: Arc<Vec<u8>>,
}

pub type SpriteSlot = Arc<Mutex<Sprite>>;

/// The webcam layer of a live stream: a sprite of `size` pixels, put in
/// `rect` (fractions of the picture; see `CameraSettings::rect`).
#[derive(Clone)]
pub struct CamOverlay {
    pub size: (u32, u32),
    pub rect: [f32; 4],
    pub sprite: SpriteSlot,
    pub shown: Option<Arc<Glide>>,
}

impl CamOverlay {
    pub fn layer(&self) -> Layer {
        Layer { size: self.size, fps: CAM_FPS, rect: Some(self.rect), sprite: self.sprite.clone(), shown: self.shown.clone() }
    }

    /// (width, height, x, y) of the webcam layer on a `w`×`h` stream.
    #[cfg(test)]
    pub fn placement(&self, w: u32, h: u32) -> (u32, u32, u32, u32) {
        self.layer().placement(w, h)
    }
}

#[derive(Default)]
pub struct Preview {
    pub seq: u64,
    pub rgba: Vec<u8>,
    /// Last time a picture showed the console's "Remote Play connected"
    /// notification (see `toast`).
    pub toast_seen: Option<Instant>,
}

#[derive(Default, Clone)]
pub struct Stats {
    pub live: bool,
    pub started: Option<Instant>,
    pub out_fps: f32,
    /// ffmpeg's own figure: bytes written per second of *video time*. It
    /// stays on target even when the upload is stuck, so the UI uses
    /// `upload_kbps` (bytes actually leaving per real second) instead.
    pub bitrate_kbps: f32,
    pub upload_kbps: f32,
    /// Output frames in the last real second (ffmpeg's `fps` is an average
    /// over the whole stream, so one early stall keeps it low for minutes).
    pub fps_now: f32,
    frame_mark: Option<(Instant, u64)>,
    /// Last time the output frame count went up (stall watchdog).
    pub last_progress: Option<Instant>,
    size_mark: Option<(Instant, u64)>,
    pub dropped: u64,
    /// Frames ffmpeg repeated to keep a constant frame rate.
    pub duplicated: u64,
    pub frames: u64,
    pub speed: f32,
    pub bitrate_history: VecDeque<f32>,
    /// Set when ffmpeg exits; holds its last error lines if it failed.
    pub exited: Option<Result<(), String>>,
}

pub type LogFn = Arc<dyn Fn(String) + Send + Sync>;

pub struct Pipeline {
    child: Child,
    /// Takes the mix and its parts (see `VideoOpts::tracks`).
    tracks: bool,
    /// Time zero of the stream's timestamps.
    t0: Instant,
    video_tx: Option<SyncSender<(u32, Vec<u8>)>>,
    audio_tx: Option<SyncSender<(Instant, Vec<u8>)>>,
    got_keyframe: Arc<AtomicBool>,
    /// Last time a real PS5 frame went to ffmpeg (the filler watches it).
    last_real: Arc<Mutex<Instant>>,
    slate: Arc<Mutex<Option<Arc<Vec<u8>>>>>,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl Pipeline {
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        ffmpeg: &Path,
        mode: &Mode,
        quality: Quality,
        encoder: Encoder,
        audio_fmt: (u32, u32),
        preview: Arc<Mutex<Preview>>,
        stats: Arc<Mutex<Stats>>,
        log: LogFn,
    ) -> Result<Pipeline> {
        let live = matches!(mode, Mode::Live { .. });
        // Apart, the four tracks go in as one 8-channel sound.
        let tracks = matches!(mode, Mode::Live { opts, .. } if opts.tracks) && audio_fmt == (2, 48_000);
        let audio_fmt = if tracks { (8, audio_fmt.1) } else { audio_fmt };
        let stop = Arc::new(AtomicBool::new(false));
        // Time zero for both inputs' timestamps (see the module comment).
        let t0 = Instant::now();

        let mut args: Vec<String> =
            ["-hide_banner", "-loglevel", "warning", "-nostats", "-progress", "pipe:2", "-stats_period", "1", "-copyts"]
                .map(String::from)
                .to_vec();
        args.extend(
            // The FLV starts with the SPS/PPS, so a short probe is enough and
            // ffmpeg opens the audio input without waiting seconds first.
            ["-thread_queue_size", "1024", "-probesize", "256k", "-analyzeduration", "0", "-f", "flv", "-i", "pipe:0"]
                .map(String::from),
        );

        let listener = if live {
            let l = TcpListener::bind("127.0.0.1:0").context("opening the audio socket")?;
            let port = l.local_addr()?.port();
            let (ch, rate) = audio_fmt;
            // Raw PCM needs no analysing: without these ffmpeg reads ~4 s of
            // it before opening the next input, holding the stream (and the
            // camera, which connects after) back that long.
            args.extend([
                "-thread_queue_size".into(), "1024".into(),
                "-probesize".into(), "32".into(), "-analyzeduration".into(), "0".into(),
                "-f".into(), "s16le".into(),
                "-ar".into(), rate.to_string(),
                "-ch_layout".into(), (match ch { 1 => "mono", 8 => "7.1", _ => "stereo" }).into(),
                "-i".into(), format!("tcp://127.0.0.1:{port}"),
            ]);
            Some(l)
        } else {
            None
        };

        // Pictures laid over the game (overlays, then the framed webcam): raw
        // RGBA on more local sockets, inputs 2, 3, …
        let layers: Vec<Layer> = match mode {
            Mode::Live { cam, gfx, .. } => gfx.iter().cloned().chain(cam.iter().map(CamOverlay::layer)).collect(),
            Mode::Preview => Vec::new(),
        };
        let mut layer_listeners = Vec::new();
        for layer in &layers {
            let l = TcpListener::bind("127.0.0.1:0").context("opening a picture socket")?;
            let port = l.local_addr()?.port();
            // Timed by frame count (`fps` from t0, see layer_thread), so it
            // shares the other inputs' timeline under -copyts.
            args.extend([
                "-thread_queue_size".into(),
                "64".into(),
                "-probesize".into(),
                "32".into(),
                "-analyzeduration".into(),
                "0".into(),
                "-f".into(),
                "rawvideo".into(),
                "-pix_fmt".into(),
                "rgba".into(),
                "-video_size".into(),
                format!("{}x{}", layer.size.0, layer.size.1),
                "-framerate".into(),
                layer.fps.to_string(),
                "-i".into(),
                format!("tcp://127.0.0.1:{port}"),
            ]);
            layer_listeners.push((l, layer.clone()));
        }

        if let Mode::Live { url, kbps, container, opts, .. } = mode {
            let (w, h) = quality.size();
            let fps = quality.fps();
            if layers.is_empty() {
                args.extend(["-map", "0:v:0"].map(String::from));
                args.extend(["-vf".into(), format!("scale={w}:{h}:flags=bicubic,format=yuv420p")]);
            } else {
                args.extend(["-filter_complex".into(), overlay_graph(&layers, w, h)]);
                args.extend(["-map", "[v]"].map(String::from));
            }
            args.extend(["-fps_mode".into(), "cfr".into(), "-r".into(), fps.to_string()]);
            args.extend(encoder.args(*kbps, fps, *opts));
            if tracks {
                let mut g = "[1:a:0]aresample=async=1000,asplit=4[s0][s1][s2][s3]".to_string();
                for i in 0..4 {
                    g.push_str(&format!(";[s{i}]pan=stereo|c0=c{}|c1=c{}[t{i}]", i * 2, i * 2 + 1));
                }
                args.extend(["-filter_complex".into(), g]);
                args.extend((0..4).flat_map(|i| ["-map".to_string(), format!("[t{i}]")]));
                args.extend(track_names());
            } else {
                args.extend(["-map", "1:a:0", "-af", "aresample=async=1000"].map(String::from));
            }
            args.extend(["-c:a", "aac", "-b:a", "160k", "-ar", "48000", "-ac", "2"].map(String::from));
            match container {
                Container::Flv => {
                    args.extend(["-f", "flv", "-flvflags", "no_duration_filesize"].map(String::from));
                    if url.contains("://") {
                        // Give up (and let the app reconnect) if Facebook stops taking
                        // data for 10 s, instead of hanging forever on a dead socket.
                        args.extend(["-rw_timeout", "10000000"].map(String::from));
                    }
                }
                Container::Mp4 => {
                    args.extend(["-f", "mp4", "-movflags", "+frag_keyframe+empty_moov+default_base_moof"].map(String::from));
                }
                Container::Mkv => args.extend(["-f", "matroska"].map(String::from)),
                Container::Segments { secs, keep } => {
                    args.extend(["-f", "segment", "-segment_format", "mpegts"].map(String::from));
                    args.extend(["-segment_time".into(), secs.to_string(), "-segment_wrap".into(), keep.to_string()]);
                }
            }
            args.push(url.clone());
        }

        if !live {
            args.extend(["-map".into(), "0:v:0".into()]);
            args.extend(["-vf".into(), format!("fps=30,scale={PREVIEW_W}:{PREVIEW_H}:flags=lanczos")]);
            args.extend(["-pix_fmt", "rgba", "-f", "rawvideo", "pipe:1"].map(String::from));
        }

        let mut child = command(ffmpeg)
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("starting {}", ffmpeg.display()))?;

        {
            let mut s = stats.lock().unwrap();
            *s = Stats { live, started: Some(Instant::now()), ..Default::default() };
        }

        let mut threads = Vec::new();

        // Video → stdin, as FLV with each frame's arrival time.
        // ~10 s of video: room for the few seconds Facebook takes to answer.
        let (video_tx, video_rx) = sync_channel::<(u32, Vec<u8>)>(600);
        let mut stdin = child.stdin.take().unwrap();
        threads.push(std::thread::spawn(move || {
            let mut writer = flv::VideoWriter::default();
            if stdin.write_all(&flv::header()).is_err() {
                return;
            }
            while let Ok((ms, frame)) = video_rx.recv() {
                let tags = writer.frame(&frame, ms);
                if !tags.is_empty() && stdin.write_all(&tags).is_err() {
                    break;
                }
            }
        }));

        // Audio → TCP (ffmpeg connects to us).
        let audio_tx = if let Some(listener) = listener {
            let (tx, rx) = sync_channel::<(Instant, Vec<u8>)>(400);
            let stop2 = stop.clone();
            let log2 = log.clone();
            threads.push(std::thread::spawn(move || audio_thread(listener, rx, t0, audio_fmt, stop2, log2)));
            Some(tx)
        } else {
            None
        };

        // Overlays and webcam → TCP, steadily whatever their makers do, so
        // the overlay filter never waits on them.
        for (listener, layer) in layer_listeners {
            let stop2 = stop.clone();
            let log2 = log.clone();
            threads.push(std::thread::spawn(move || layer_thread(listener, layer, t0, stop2, log2)));
        }

        // Preview ← stdout. Never wait for the UI here: ffmpeg writes the
        // preview and the Facebook stream from one process, so if this thread
        // stops reading, the Facebook output stops too. When the UI is busy
        // with the last frame (macOS slows hidden windows down), skip a frame.
        let mut stdout = child.stdout.take().unwrap();
        threads.push(std::thread::spawn(move || {
            let mut frame = vec![0u8; PREVIEW_W * PREVIEW_H * 4];
            while stdout.read_exact(&mut frame).is_ok() {
                let toast = crate::toast::visible(&frame, PREVIEW_W, PREVIEW_H);
                let Ok(mut p) = preview.try_lock() else { continue };
                if toast {
                    p.toast_seen = Some(Instant::now());
                }
                std::mem::swap(&mut p.rgba, &mut frame);
                p.seq += 1;
                drop(p);
                if frame.len() != PREVIEW_W * PREVIEW_H * 4 {
                    frame = vec![0u8; PREVIEW_W * PREVIEW_H * 4];
                }
            }
        }));

        // Progress + warnings ← stderr.
        let stderr = child.stderr.take().unwrap();
        threads.push(std::thread::spawn(move || stderr_thread(stderr, stats, log)));

        let got_keyframe = Arc::new(AtomicBool::new(false));
        let last_real = Arc::new(Mutex::new(Instant::now()));
        let slate: Arc<Mutex<Option<Arc<Vec<u8>>>>> = Arc::new(Mutex::new(None));

        // Live only: if the PS5's video stops for over a second, keep Facebook
        // fed with the reconnect card (30 fps) until real video is back.
        if live {
            let (tx, stop, got_keyframe, last_real, slate) =
                (video_tx.clone(), stop.clone(), got_keyframe.clone(), last_real.clone(), slate.clone());
            threads.push(std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(33));
                    if last_real.lock().unwrap().elapsed() < Duration::from_millis(1000) {
                        continue;
                    }
                    let Some(card) = slate.lock().unwrap().clone() else { continue };
                    // Real video must restart from a keyframe after the card.
                    got_keyframe.store(false, Ordering::Relaxed);
                    let _ = tx.try_send((t0.elapsed().as_millis() as u32, card.to_vec()));
                }
            }));
        }

        Ok(Pipeline {
            child,
            tracks,
            t0,
            video_tx: Some(video_tx),
            audio_tx,
            got_keyframe,
            last_real,
            slate,
            stop,
            threads,
        })
    }

    /// Returns false when the frame had to be dropped (caller asks for a keyframe).
    /// `param_sets` is the latest SPS/PPS seen from the PS5; it is put in
    /// front of the first keyframe if that frame doesn't carry its own.
    pub fn send_video(&self, annexb: &[u8], param_sets: Option<&[u8]>) -> bool {
        let mut data = None;
        if !self.got_keyframe.load(Ordering::Relaxed) {
            if !h264::is_keyframe(annexb) {
                return true; // wait silently for the keyframe we asked for
            }
            self.got_keyframe.store(true, Ordering::Relaxed);
            if !h264::has_sps(annexb) {
                if let Some(ps) = param_sets {
                    let mut v = ps.to_vec();
                    v.extend_from_slice(annexb);
                    data = Some(v);
                }
            }
        }
        let data = data.unwrap_or_else(|| annexb.to_vec());
        let ms = self.t0.elapsed().as_millis() as u32;
        match self.video_tx.as_ref().map(|tx| tx.try_send((ms, data))) {
            Some(Ok(())) => {
                *self.last_real.lock().unwrap() = Instant::now();
                true
            }
            Some(Err(TrySendError::Full(_))) => {
                // ffmpeg is falling behind: restart from the next keyframe.
                self.got_keyframe.store(false, Ordering::Relaxed);
                false
            }
            _ => true,
        }
    }

    /// `stems`: its parts, for one that `keeps_tracks`.
    pub fn send_audio(&self, pcm: &[i16], stems: Option<&Stems>) {
        if let Some(tx) = &self.audio_tx {
            let mut bytes = Vec::with_capacity(pcm.len() * if self.tracks { 8 } else { 2 });
            if self.tracks {
                let none = Stems::default();
                let st = stems.unwrap_or(&none);
                for i in (0..pcm.len() & !1).step_by(2) {
                    for part in [pcm, &st.game, &st.voice, &st.other] {
                        for c in 0..2 {
                            bytes.extend_from_slice(&part.get(i + c).copied().unwrap_or(0).to_le_bytes());
                        }
                    }
                }
            } else {
                for s in pcm {
                    bytes.extend_from_slice(&s.to_le_bytes());
                }
            }
            let _ = tx.try_send((Instant::now(), bytes));
        }
    }

    pub fn keeps_tracks(&self) -> bool {
        self.tracks
    }

    /// Gives a live pipeline the reconnect card to show during PS5 dropouts.
    pub fn set_slate(&self, card: Arc<Vec<u8>>) {
        *self.slate.lock().unwrap() = Some(card);
    }

    pub fn waiting_for_keyframe(&self) -> bool {
        !self.got_keyframe.load(Ordering::Relaxed)
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Closing the inputs lets ffmpeg finish the FLV stream cleanly.
        self.video_tx.take();
        self.audio_tx.take();
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => break,
                _ if Instant::now() > deadline => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    break;
                }
                _ => std::thread::sleep(Duration::from_millis(50)),
            }
        }
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split_access_units(es: &[u8]) -> Vec<Vec<u8>> {
        // Split on access-unit delimiters (NAL type 9), which we ask ffmpeg to insert.
        let mut cuts = Vec::new();
        let mut i = 0;
        while i + 4 < es.len() {
            if es[i] == 0 && es[i + 1] == 0 && es[i + 2] == 0 && es[i + 3] == 1 && es[i + 4] & 0x1f == 9 {
                cuts.push(i);
            }
            i += 1;
        }
        cuts.push(es.len());
        cuts.windows(2).map(|w| es[w[0]..w[1]].to_vec()).collect()
    }

    fn probe(ffmpeg: &Path, file: &Path, args: &[&str]) -> String {
        let ffprobe = ffmpeg.with_file_name(FFPROBE_EXE);
        let out = command(&ffprobe).args(["-v", "error"]).args(args).arg(file).output().unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn ps5_like_stream(ffmpeg: &Path, dir: &Path, secs: u32) -> Vec<Vec<u8>> {
        ps5_like_stream_sized(ffmpeg, dir, secs, "1920x1080")
    }

    fn ps5_like_stream_sized(ffmpeg: &Path, dir: &Path, secs: u32, size: &str) -> Vec<Vec<u8>> {
        let src = dir.join(format!("ps5-{secs}s-{size}.h264"));
        let ok = command(ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", &format!("testsrc2=s={size}:r=60:d={secs}")])
            .args(["-pix_fmt", "yuv420p", "-c:v", "libx264", "-preset", "ultrafast", "-g", "60"])
            .args(["-bsf:v", "h264_metadata=aud=insert", "-f", "h264"])
            .arg(&src)
            .status()
            .unwrap()
            .success();
        assert!(ok, "generating test video failed");
        split_access_units(&std::fs::read(&src).unwrap())
    }

    /// The PS5 goes quiet for 6 s mid-stream (Wi-Fi dropout). The live output
    /// must keep running on the reconnect card, then take real video again.
    #[test]
    #[ignore]
    fn ps5_dropout_keeps_live_output_going() {
        let ffmpeg = find_ffmpeg("").expect("ffmpeg on PATH");
        let dir = std::env::temp_dir().join("consolecast-test");
        std::fs::create_dir_all(&dir).unwrap();
        let card = make_slate(&ffmpeg, 1920, 1080).expect("reconnect card");
        std::fs::write(dir.join("slate.h264"), &card).unwrap();
        let aus = ps5_like_stream(&ffmpeg, &dir, 4);
        let aus720 = ps5_like_stream_sized(&ffmpeg, &dir, 4, "1280x720");
        let out = dir.join("dropout.flv");
        let _ = std::fs::remove_file(&out);
        let stats = Arc::new(Mutex::new(Stats::default()));
        let p = Pipeline::start(&ffmpeg, &Mode::Live { url: out.to_string_lossy().into_owned(), kbps: 8_000, cam: None, gfx: None, container: Container::Flv, opts: VideoOpts::default() }, Quality::P1080_60, detect_encoder(&ffmpeg),
            (2, 48_000), Arc::new(Mutex::new(Preview::default())), stats.clone(), Arc::new(|l| eprintln!("{l}"))).unwrap();
        p.set_slate(Arc::new(card));
        let silence = vec![0i16; 480 * 2];
        let start = Instant::now();
        let audio = std::cell::Cell::new(0u32);
        let feed = |p: &Pipeline, frames: &[Vec<u8>], from: Duration| {
            for (n, au) in frames.iter().enumerate() {
                let due = start + from + Duration::from_micros(n as u64 * 16_667);
                while Instant::now() < due {
                    std::thread::sleep(Duration::from_millis(1));
                }
                while audio.get() * 10 < start.elapsed().as_millis() as u32 {
                    p.send_audio(&silence, None);
                    audio.set(audio.get() + 1);
                }
                p.send_video(au, None);
            }
        };
        feed(&p, &aus[..180], Duration::ZERO); // 3 s of video
        let before = stats.lock().unwrap().frames;
        // 6 s dropout: no video, audio keeps coming (the PS5 is gone, but ffmpeg's audio input stays open).
        while start.elapsed() < Duration::from_secs(9) {
            std::thread::sleep(Duration::from_millis(10));
            while audio.get() * 10 < start.elapsed().as_millis() as u32 {
                p.send_audio(&silence, None);
                audio.set(audio.get() + 1);
            }
        }
        let during = stats.lock().unwrap().frames;
        // PS5 is back: its stream restarts with a keyframe (frame 0 of the test clip).
        // It comes back one quality level lower, at 720p (automatic quality).
        feed(&p, &aus720[..180], Duration::from_secs(9));
        std::thread::sleep(Duration::from_millis(500));
        let after = stats.lock().unwrap().frames;
        let exited = stats.lock().unwrap().exited.clone();
        drop(p);
        let dur = probe(&ffmpeg, &out, &["-show_entries", "format=duration", "-of", "csv=p=0"]);
        eprintln!("frames: before gap {before}, end of gap {during}, after {after}; file duration {dur} s; exited {exited:?}");
        assert!(exited.is_none(), "ffmpeg exited: {exited:?}");
        assert!(during - before > 250, "output stalled during the dropout ({before} -> {during})");
        assert!(after - during > 120, "real video didn't come back ({during} -> {after})");
        assert!(dur.parse::<f64>().unwrap_or(0.0) > 11.0, "file only {dur} s long");
    }

    /// A server that accepts the connection but never answers (what a dead
    /// Facebook socket looks like): ffmpeg must give up on its own within
    /// ~10 s so the app can reconnect, not hang "live" forever.
    #[test]
    #[ignore]
    fn dead_server_makes_ffmpeg_exit() {
        let ffmpeg = find_ffmpeg("").expect("ffmpeg on PATH");
        let dir = std::env::temp_dir().join("consolecast-test");
        std::fs::create_dir_all(&dir).unwrap();
        let aus = ps5_like_stream(&ffmpeg, &dir, 2);
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        let hold = std::thread::spawn(move || {
            let conns: Vec<_> = server.incoming().take(1).collect();
            std::thread::sleep(Duration::from_secs(25));
            drop(conns);
        });
        let stats = Arc::new(Mutex::new(Stats::default()));
        let url = format!("rtmp://127.0.0.1:{port}/rtmp/test-key");
        let p = Pipeline::start(&ffmpeg, &Mode::Live { url, kbps: 8_000, cam: None, gfx: None, container: Container::Flv, opts: VideoOpts::default() }, Quality::P1080_60, Encoder::X264, (2, 48_000),
            Arc::new(Mutex::new(Preview::default())), stats.clone(), Arc::new(|l| eprintln!("{l}"))).unwrap();
        let start = Instant::now();
        let silence = vec![0i16; 480 * 2];
        let mut n = 0;
        while stats.lock().unwrap().exited.is_none() && start.elapsed() < Duration::from_secs(20) {
            p.send_video(&aus[n % aus.len()], None);
            p.send_audio(&silence, None);
            n += 1;
            std::thread::sleep(Duration::from_millis(16));
        }
        let took = start.elapsed();
        let exited = stats.lock().unwrap().exited.clone();
        drop(p);
        let _ = hold.join();
        eprintln!("exited after {:.1} s: {exited:?}", took.as_secs_f32());
        assert!(matches!(exited, Some(Err(_))), "ffmpeg never gave up on the dead server");
        assert!(took < Duration::from_secs(16), "took {:.1} s", took.as_secs_f32());
    }

    /// The Go live sequence: preview running, then a Live pipeline replaces it
    /// (the preview is shut down on another thread, as the app does). The
    /// preview's exit must not show up in the Live pipeline's stats - when they
    /// shared one Stats, Go live stopped itself within a second.
    /// Streams to a local RTMP receiver (ffmpeg -listen), never to Facebook.
    #[test]
    #[ignore]
    fn switching_preview_to_live_keeps_live_running() {
        let ffmpeg = find_ffmpeg("").expect("ffmpeg on PATH");
        let dir = std::env::temp_dir().join("consolecast-test");
        std::fs::create_dir_all(&dir).unwrap();
        let aus = ps5_like_stream(&ffmpeg, &dir, 7);
        let received = dir.join("rtmp-received.flv");
        let _ = std::fs::remove_file(&received);
        let url = "rtmp://127.0.0.1:19350/rtmp/test-key";
        let mut server = command(&ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-y", "-listen", "1", "-i", url, "-c", "copy", "-f", "flv"])
            .arg(&received)
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(800));

        let preview = Arc::new(Mutex::new(Preview::default()));
        let log: LogFn = Arc::new(|l| eprintln!("{l}"));
        let preview_stats = Arc::new(Mutex::new(Stats::default()));
        let prev = Pipeline::start(&ffmpeg, &Mode::Preview, Quality::P1080_60, Encoder::X264, (2, 48_000), preview.clone(), preview_stats.clone(), log.clone()).unwrap();

        let start = Instant::now();
        let pace = |n: usize| {
            let due = start + Duration::from_micros(n as u64 * 16_667);
            while Instant::now() < due {
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        let silence = vec![0i16; 480 * 2];
        let mut frames = aus.iter().enumerate();
        for (n, au) in frames.by_ref().take(60) {
            pace(n);
            prev.send_video(au, None);
            prev.send_audio(&silence, None);
        }

        let live_stats = Arc::new(Mutex::new(Stats::default()));
        let encoder = detect_encoder(&ffmpeg);
        let live = Pipeline::start(&ffmpeg, &Mode::Live { url: url.into(), kbps: 8_000, cam: None, gfx: None, container: Container::Flv, opts: VideoOpts::default() }, Quality::P1080_60, encoder, (2, 48_000), preview.clone(), live_stats.clone(), log).unwrap();
        std::thread::spawn(move || drop(prev));

        for (n, au) in frames {
            pace(n);
            live.send_video(au, None);
            live.send_audio(&silence, None);
            if let Some(e) = live_stats.lock().unwrap().exited.clone() {
                panic!("live pipeline reported exit at frame {n}: {e:?}");
            }
        }
        let live_frames = live_stats.lock().unwrap().frames;
        let preview_exit = preview_stats.lock().unwrap().exited.clone();
        drop(live);
        let _ = server.wait();

        eprintln!("live frames={live_frames}, preview exit={preview_exit:?}");
        assert!(preview_exit.is_some(), "the replaced preview should have exited (into its own stats)");
        assert!(live_frames > 200, "live pipeline only encoded {live_frames} frames");
        let v = probe(&ffmpeg, &received, &["-select_streams", "v:0", "-show_entries", "stream=codec_name,width,height", "-of", "csv=p=0"]);
        assert_eq!(v, "h264,1920,1080");
    }

    /// When the server closes the connection mid-stream, the pipeline must
    /// report the failure quickly so the app reconnects. Uses a local RTMP
    /// receiver.
    #[test]
    #[ignore]
    fn server_closing_the_stream_is_reported() {
        let ffmpeg = find_ffmpeg("").expect("ffmpeg on PATH");
        let dir = std::env::temp_dir().join("consolecast-test");
        std::fs::create_dir_all(&dir).unwrap();
        let aus = ps5_like_stream(&ffmpeg, &dir, 12);
        let url = "rtmp://127.0.0.1:19352/rtmp/test-key";
        let mut server = command(&ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-y", "-listen", "1", "-i", url, "-c", "copy", "-f", "null", "-"])
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(800));
        let preview = Arc::new(Mutex::new(Preview::default()));
        let stats = Arc::new(Mutex::new(Stats::default()));
        let p = Pipeline::start(&ffmpeg, &Mode::Live { url: url.into(), kbps: 8_000, cam: None, gfx: None, container: Container::Flv, opts: VideoOpts::default() }, Quality::P1080_60, detect_encoder(&ffmpeg), (2, 48_000), preview, stats.clone(), Arc::new(|l| eprintln!("{l}"))).unwrap();
        let start = Instant::now();
        let chunk = vec![0i16; 480 * 2];
        let mut killed_at = None;
        let mut reported_after = None;
        for (n, au) in aus.iter().enumerate() {
            let due = start + Duration::from_micros(n as u64 * 16_667);
            while Instant::now() < due {
                std::thread::sleep(Duration::from_millis(1));
            }
            p.send_video(au, None);
            if n % 5 == 0 {
                for _ in 0..8 {
                    p.send_audio(&chunk, None);
                }
            }
            if killed_at.is_none() && start.elapsed() > Duration::from_secs(3) {
                let _ = server.kill();
                let _ = server.wait();
                killed_at = Some(Instant::now());
            }
            if let (Some(k), None) = (killed_at, reported_after) {
                if matches!(stats.lock().unwrap().exited, Some(Err(_))) {
                    reported_after = Some(k.elapsed());
                }
            }
        }
        drop(p);
        eprintln!("failure reported {reported_after:?} after the server closed");
        let after = reported_after.expect("the closed connection was never reported");
        assert!(after < Duration::from_secs(6), "took {after:?} to notice");
    }

    /// Real PS5 audio doesn't arrive like the clean 10 ms ticks of the other
    /// tests: it starts after the video and comes in uneven bursts with pauses.
    /// ffmpeg used to stamp audio with the time it read it, so it stalled
    /// waiting for audio, stopped reading video, and ConsoleCast had to drop
    /// frames (Facebook showed the stream freezing). Streams to a local RTMP
    /// receiver, never to Facebook.
    #[test]
    #[ignore]
    fn bursty_late_audio_does_not_stall_video() {
        let ffmpeg = find_ffmpeg("").expect("ffmpeg on PATH");
        let dir = std::env::temp_dir().join("consolecast-test");
        std::fs::create_dir_all(&dir).unwrap();
        let secs = 15;
        let aus = ps5_like_stream(&ffmpeg, &dir, secs);
        let received = dir.join("rtmp-bursty.flv");
        let _ = std::fs::remove_file(&received);
        let url = "rtmp://127.0.0.1:19351/rtmp/test-key";
        let mut server = command(&ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-y", "-listen", "1", "-i", url, "-c", "copy", "-f", "flv"])
            .arg(&received)
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(800));

        let preview = Arc::new(Mutex::new(Preview::default()));
        let stats = Arc::new(Mutex::new(Stats::default()));
        let encoder = detect_encoder(&ffmpeg);
        let p = Pipeline::start(&ffmpeg, &Mode::Live { url: url.into(), kbps: 8_000, cam: None, gfx: None, container: Container::Flv, opts: VideoOpts::default() }, Quality::P1080_60, encoder, (2, 48_000), preview, stats.clone(), Arc::new(|l| eprintln!("{l}"))).unwrap();

        let start = Instant::now();
        let chunk = vec![0i16; 480 * 2]; // 10 ms of stereo
        let mut chunks_due = 0u64;
        let mut chunks_sent = 0u64;
        let mut drops = 0;
        for (n, au) in aus.iter().enumerate() {
            let due = start + Duration::from_micros(n as u64 * 16_667);
            while Instant::now() < due {
                std::thread::sleep(Duration::from_millis(1));
            }
            if !p.send_video(au, None) {
                drops += 1;
            }
            // Audio: nothing for the first 2 s, then bursts every ~80 ms, and a
            // 400 ms pause every 3 s that the PS5 catches up on afterwards.
            let ms = start.elapsed().as_millis() as u64;
            chunks_due = ms / 10;
            let paused = ms % 3_000 > 2_600;
            if ms > 2_000 && !paused && n % 5 == 0 {
                while chunks_sent < chunks_due {
                    p.send_audio(&chunk, None);
                    chunks_sent += 1;
                }
            }
        }
        let _ = chunks_due;
        drop(p);
        let _ = server.wait();

        let video_packets = probe(&ffmpeg, &received, &["-select_streams", "v:0", "-count_packets", "-show_entries", "stream=nb_read_packets", "-of", "csv=p=0"]);
        let video_packets: u32 = video_packets.trim_end_matches(',').parse().unwrap_or(0);
        let (dropped, duplicated) = { let s = stats.lock().unwrap(); (s.dropped, s.duplicated) };
        eprintln!("frames ConsoleCast had to drop: {drops}, ffmpeg dropped: {dropped}, duplicated: {duplicated}, video packets received: {video_packets}");
        assert_eq!(drops, 0, "ffmpeg stopped taking video, so frames were dropped");
        // Frames that share a timestamp get dropped and the gaps duplicated:
        // on Facebook that is the picture freezing and skipping.
        let limit = (secs * 60 / 50) as u64;
        assert!(dropped + duplicated <= limit, "ffmpeg dropped {dropped} and duplicated {duplicated} frames (limit {limit})");
        assert!(video_packets >= (secs * 60 * 9 / 10), "only {video_packets} video frames reached the server");
    }

    /// Going live on two platforms: one ffmpeg each, at its own bitrate.
    /// Platform B's server goes away after 3 s; its ffmpeg must exit on its
    /// own while platform A keeps receiving the whole stream. Both are local
    /// RTMP receivers (ffmpeg -listen), never a real platform.
    #[test]
    #[ignore]
    fn one_platform_dropping_leaves_the_other_live() {
        let ffmpeg = find_ffmpeg("").expect("ffmpeg on PATH");
        let dir = std::env::temp_dir().join("consolecast-test");
        std::fs::create_dir_all(&dir).unwrap();
        let aus = ps5_like_stream(&ffmpeg, &dir, 10);
        let listen = |port: u16, out: &Path| {
            let _ = std::fs::remove_file(out);
            command(&ffmpeg)
                .args(["-hide_banner", "-loglevel", "error", "-y", "-listen", "1", "-i", &format!("rtmp://127.0.0.1:{port}/app/key"), "-c", "copy", "-f", "flv"])
                .arg(out)
                .spawn()
                .unwrap()
        };
        let (a_out, b_out) = (dir.join("platform-a.flv"), dir.join("platform-b.flv"));
        let mut a_server = listen(19361, &a_out);
        let mut b_server = listen(19362, &b_out);
        std::thread::sleep(Duration::from_millis(800));

        let encoder = detect_encoder(&ffmpeg);
        let preview = Arc::new(Mutex::new(Preview::default()));
        let start_out = |port: u16, kbps: u32, stats: &Arc<Mutex<Stats>>| {
            let name = format!("platform {port}");
            Pipeline::start(&ffmpeg, &Mode::Live { url: format!("rtmp://127.0.0.1:{port}/app/key"), kbps, cam: None, gfx: None, container: Container::Flv, opts: VideoOpts::default() }, Quality::P1080_60, encoder, (2, 48_000),
                preview.clone(), stats.clone(), Arc::new(move |l| eprintln!("[{name}] {l}"))).unwrap()
        };
        let (a_stats, b_stats) = (Arc::new(Mutex::new(Stats::default())), Arc::new(Mutex::new(Stats::default())));
        let a = start_out(19361, 8_000, &a_stats);
        let b = start_out(19362, 6_000, &b_stats);

        let start = Instant::now();
        let silence = vec![0i16; 480 * 2];
        let mut b_exit_at = None;
        for (n, au) in aus.iter().enumerate() {
            let due = start + Duration::from_micros(n as u64 * 16_667);
            while Instant::now() < due {
                std::thread::sleep(Duration::from_millis(1));
            }
            if n == 180 {
                let _ = b_server.kill(); // platform B goes away
            }
            for p in [&a, &b] {
                p.send_video(au, None);
                p.send_audio(&silence, None);
            }
            if b_exit_at.is_none() && b_stats.lock().unwrap().exited.is_some() {
                b_exit_at = Some(start.elapsed());
            }
            assert!(a_stats.lock().unwrap().exited.is_none(), "platform A stopped at frame {n}");
        }
        let a_frames = a_stats.lock().unwrap().frames;
        drop(a);
        drop(b);
        let _ = a_server.wait();
        let _ = b_server.wait();
        eprintln!("A frames={a_frames}, B exited after {b_exit_at:?}: {:?}", b_stats.lock().unwrap().exited);
        assert!(b_exit_at.is_some(), "platform B's ffmpeg never noticed its server was gone");
        assert!(a_frames > 500, "platform A only encoded {a_frames} frames");
        let dur = probe(&ffmpeg, &a_out, &["-show_entries", "format=duration", "-of", "csv=p=0"]);
        assert!(dur.parse::<f64>().unwrap_or(0.0) > 9.0, "platform A got only {dur} s");
    }

    /// The framed webcam is laid over the game in its corner, scaled with
    /// the stream (720p here), and the stream keeps its specs.
    #[test]
    #[ignore]
    fn live_pipeline_puts_the_camera_in_its_corner() {
        let ffmpeg = find_ffmpeg("").expect("ffmpeg on PATH");
        let dir = std::env::temp_dir().join("consolecast-test");
        std::fs::create_dir_all(&dir).unwrap();
        let aus = ps5_like_stream_sized(&ffmpeg, &dir, 4, "1280x720");
        let out = dir.join("camera.flv");
        let _ = std::fs::remove_file(&out);
        // A solid red 300×200 sprite with a see-through left half.
        let (sw, sh) = (300u32, 200u32);
        let mut rgba = Vec::new();
        for _y in 0..sh {
            for x in 0..sw {
                rgba.extend_from_slice(if x < sw / 2 {
                    &[0, 0, 0, 0]
                } else {
                    &[255, 0, 0, 255]
                });
            }
        }
        let sprite: SpriteSlot = Arc::new(Mutex::new(Sprite {
            seq: 1,
            w: sw,
            h: sh,
            rgba: Arc::new(rgba),
        }));
        let cam = CamOverlay {
            size: (sw, sh),
            rect: crate::config::CameraSettings { corner: crate::config::Corner::BottomRight, ..Default::default() }.rect((sw, sh)),
            sprite,
            shown: None,
        };
        let (ow, oh, x, y) = cam.placement(1280, 720);
        assert_eq!((ow, oh), (200, 132));
        assert_eq!((x + ow, y + oh), (1280 - 15, 720 - 15), "{x},{y}");
        let stats = Arc::new(Mutex::new(Stats::default()));
        let p = Pipeline::start(
            &ffmpeg,
            &Mode::Live {
                url: out.to_string_lossy().into_owned(),
                kbps: 4_500,
                cam: Some(cam),
                gfx: None,
                container: Container::Flv,
                opts: VideoOpts::default(),
            },
            Quality::P720_60,
            detect_encoder(&ffmpeg),
            (2, 48_000),
            Arc::new(Mutex::new(Preview::default())),
            stats.clone(),
            Arc::new(|l| eprintln!("{l}")),
        )
        .unwrap();
        let start = Instant::now();
        let silence = vec![0i16; 480 * 2];
        let mut audio = 0u32;
        for (n, au) in aus.iter().enumerate() {
            let due = start + Duration::from_micros(n as u64 * 16_667);
            while Instant::now() < due {
                std::thread::sleep(Duration::from_millis(1));
            }
            while audio * 10 < start.elapsed().as_millis() as u32 {
                p.send_audio(&silence, None);
                audio += 1;
            }
            assert!(p.send_video(au, None), "fell behind at frame {n}");
        }
        std::thread::sleep(Duration::from_millis(500));
        let exited = stats.lock().unwrap().exited.clone();
        drop(p);
        assert!(exited.is_none(), "ffmpeg exited: {exited:?}");
        let v = probe(
            &ffmpeg,
            &out,
            &[
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=codec_name,width,height,r_frame_rate",
                "-of",
                "csv=p=0",
            ],
        );
        assert_eq!(v, "h264,1280,720,60/1");
        let frames: u32 = probe(
            &ffmpeg,
            &out,
            &[
                "-count_frames",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=nb_read_frames",
                "-of",
                "csv=p=0",
            ],
        )
        .parse()
        .unwrap_or(0);
        assert!(
            frames >= 230,
            "only {frames} of 240 frames reached the file"
        );
        // One picture from the middle: the red half of the sprite is there.
        let rgb = command(&ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-ss", "2", "-i"])
            .arg(&out)
            .args([
                "-frames:v",
                "1",
                "-pix_fmt",
                "rgb24",
                "-f",
                "rawvideo",
                "pipe:1",
            ])
            .output()
            .unwrap()
            .stdout;
        assert_eq!(rgb.len(), 1280 * 720 * 3);
        let at = |px: u32, py: u32| {
            let i = ((py * 1280 + px) * 3) as usize;
            (rgb[i], rgb[i + 1], rgb[i + 2])
        };
        let red = at(x + ow * 3 / 4, y + oh / 2);
        assert!(
            red.0 > 200 && red.1 < 60 && red.2 < 60,
            "camera layer missing: {red:?}"
        );
        let game = at(x + ow / 4, y + oh / 2);
        assert!(
            !(game.0 > 200 && game.1 < 60 && game.2 < 60),
            "see-through part covered the game: {game:?}"
        );
    }

    /// Feeds 6 s of synthetic 1080p60 "PS5" video + silence through the real
    /// Live pipeline into an FLV file and checks it matches Facebook's specs.
    /// Needs ffmpeg/ffprobe on PATH: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn live_pipeline_produces_facebook_1080p60() {
        let ffmpeg = find_ffmpeg("").expect("ffmpeg on PATH");
        let dir = std::env::temp_dir().join("consolecast-test");
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("ps5.h264");
        let out = dir.join("out.flv");
        let _ = std::fs::remove_file(&out);

        // Stand-in for the PS5 stream: H.264 1080p60, few keyframes, like Remote Play.
        let ok = command(&ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc2=s=1920x1080:r=60:d=6"])
            .args(["-pix_fmt", "yuv420p", "-c:v", "libx264", "-preset", "ultrafast", "-g", "600"])
            .args(["-bsf:v", "h264_metadata=aud=insert", "-f", "h264"])
            .arg(&src)
            .status()
            .unwrap()
            .success();
        assert!(ok, "generating test video failed");
        let aus = split_access_units(&std::fs::read(&src).unwrap());
        assert!(aus.len() >= 300, "expected ~360 frames, got {}", aus.len());

        let preview = Arc::new(Mutex::new(Preview::default()));
        let stats = Arc::new(Mutex::new(Stats::default()));
        let encoder = detect_encoder(&ffmpeg);
        let p = Pipeline::start(
            &ffmpeg,
            &Mode::Live { url: out.to_string_lossy().into_owned(), kbps: 8_000, cam: None, gfx: None, container: Container::Flv, opts: VideoOpts::default() },
            Quality::P1080_60,
            encoder,
            (2, 48_000),
            preview.clone(),
            stats.clone(),
            Arc::new(|l| eprintln!("{l}")),
        )
        .unwrap();

        // Pace like a real PS5: one frame every 1/60 s, 10 ms audio chunks.
        let start = Instant::now();
        let silence = vec![0i16; 480 * 2];
        let mut audio_sent = 0u32;
        for (n, au) in aus.iter().enumerate() {
            let due = start + Duration::from_micros(n as u64 * 16_667);
            while Instant::now() < due {
                std::thread::sleep(Duration::from_millis(1));
            }
            while audio_sent * 10 < start.elapsed().as_millis() as u32 {
                p.send_audio(&silence, None);
                audio_sent += 1;
            }
            assert!(p.send_video(au, None), "pipeline fell behind at frame {n}");
        }
        std::thread::sleep(Duration::from_millis(500));
        let preview_frames = preview.lock().unwrap().seq;
        drop(p);

        let v = probe(&ffmpeg, &out, &["-select_streams", "v:0", "-show_entries", "stream=codec_name,width,height,r_frame_rate", "-of", "csv=p=0"]);
        let a = probe(&ffmpeg, &out, &["-select_streams", "a:0", "-show_entries", "stream=codec_name,sample_rate,channels", "-of", "csv=p=0"]);
        let keys = probe(&ffmpeg, &out, &["-select_streams", "v:0", "-skip_frame", "nokey", "-show_entries", "frame=pts_time", "-of", "csv=p=0"]);
        eprintln!("encoder={encoder:?} video={v} audio={a} keyframes={keys:?} preview_frames={preview_frames}");

        assert_eq!(v, "h264,1920,1080,60/1");
        assert_eq!(a, "aac,48000,2");
        // 1080p60 needs H.264 level 4.2; a lower label breaks Facebook's ingest.
        let level: u32 = probe(&ffmpeg, &out, &["-select_streams", "v:0", "-show_entries", "stream=level", "-of", "csv=p=0"])
            .parse()
            .unwrap_or(0);
        assert!(level >= 42, "H.264 level {level} is too low for 1080p60");
        // Audio and video must share one timeline that starts near zero.
        let first = |sel: &str| -> f64 {
            probe(&ffmpeg, &out, &["-select_streams", sel, "-show_entries", "packet=pts_time", "-read_intervals", "%+#1", "-of", "csv=p=0"])
                .lines()
                .next()
                .and_then(|l| l.trim_end_matches(',').parse().ok())
                .unwrap_or(f64::MAX)
        };
        let (v0, a0) = (first("v:0"), first("a:0"));
        assert!(v0 < 10.0 && a0 < 10.0, "streams start at video {v0:.3}s, audio {a0:.3}s");
        assert!((v0 - a0).abs() < 1.0, "audio and video start {:.3}s apart", (v0 - a0).abs());
        let key_times: Vec<f64> = keys.lines().filter_map(|l| l.trim_end_matches(',').parse().ok()).collect();
        assert!(key_times.len() >= 3, "expected a keyframe every 2 s, got {key_times:?}");
        for w in key_times.windows(2) {
            assert!((w[1] - w[0] - 2.0).abs() < 0.1, "keyframe gap {:.2}s", w[1] - w[0]);
        }
        assert_eq!(preview_frames, 0, "live pipelines leave the preview to the preview pipeline");
    }

    /// Feeds `aus` (60 fps) plus silence to `p` in real time.
    fn feed_realtime(p: &Pipeline, aus: &[Vec<u8>]) {
        let start = Instant::now();
        let silence = vec![0i16; 480 * 2];
        let mut audio = 0u32;
        for (n, au) in aus.iter().enumerate() {
            let due = start + Duration::from_micros(n as u64 * 16_667);
            while Instant::now() < due {
                std::thread::sleep(Duration::from_millis(1));
            }
            while audio * 10 < start.elapsed().as_millis() as u32 {
                p.send_audio(&silence, None);
                audio += 1;
            }
            assert!(p.send_video(au, None), "fell behind at frame {n}");
        }
    }

    /// A recording (fragmented MP4) with an overlay layer covering the whole
    /// picture, and the replay buffer at the same time: the overlay is in
    /// the recording, and a saved replay is a playable MP4 of the last
    /// seconds. Needs ffmpeg/ffprobe on PATH: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn recording_and_replay_buffer() {
        let ffmpeg = find_ffmpeg("").expect("ffmpeg on PATH");
        let dir = std::env::temp_dir().join("consolecast-test");
        std::fs::create_dir_all(&dir).unwrap();
        let aus = ps5_like_stream(&ffmpeg, &dir, 8);
        // Overlay layer: a green box in the top-left quarter, see-through elsewhere.
        let (cw, ch) = (1920u32, 1080u32);
        let mut rgba = vec![0u8; (cw * ch * 4) as usize];
        for y in 100..300 {
            for x in 100..500 {
                let i = ((y * cw + x) * 4) as usize;
                rgba[i..i + 4].copy_from_slice(&[0, 255, 0, 255]);
            }
        }
        let gfx = Layer {
            size: (cw, ch),
            fps: 2,
            rect: None,
            sprite: Arc::new(Mutex::new(Sprite { seq: 1, w: cw, h: ch, rgba: Arc::new(rgba) })),
            shown: None,
        };
        let rec = dir.join("recording.mp4");
        let _ = std::fs::remove_file(&rec);
        let pieces = crate::replay::buffer_dir().unwrap();
        let encoder = detect_encoder(&ffmpeg);
        let start = |mode: Mode| {
            let stats = Arc::new(Mutex::new(Stats::default()));
            let p = Pipeline::start(&ffmpeg, &mode, Quality::P1080_60, encoder, (2, 48_000), Arc::new(Mutex::new(Preview::default())), stats.clone(), Arc::new(|l| eprintln!("{l}"))).unwrap();
            (p, stats)
        };
        let (recorder, rec_stats) = start(Mode::Live { url: rec.to_string_lossy().into_owned(), kbps: 20_000, cam: None, gfx: Some(gfx), container: Container::Mp4, opts: VideoOpts { tracks: true, ..Default::default() } });
        let segs = Container::Segments { secs: crate::replay::PIECE_SECS, keep: crate::replay::pieces(4) };
        let (buffer, buf_stats) = start(Mode::Live { url: crate::replay::pattern(&pieces), kbps: 20_000, cam: None, gfx: None, container: segs, opts: VideoOpts { tracks: true, ..Default::default() } });
        // Both fed alike, as the hub does.
        let start_t = Instant::now();
        // Each part is a tone of its own.
        let tone = |k: u32, hz: f32| -> Vec<i16> {
            (0..960).map(|i| ((((k * 480 + i / 2) as f32) * hz * std::f32::consts::TAU / 48_000.0).sin() * 4000.0) as i16).collect()
        };
        let mut audio = 0u32;
        for (n, au) in aus.iter().enumerate() {
            let due = start_t + Duration::from_micros(n as u64 * 16_667);
            while Instant::now() < due {
                std::thread::sleep(Duration::from_millis(1));
            }
            while audio * 10 < start_t.elapsed().as_millis() as u32 {
                let st = Stems { game: tone(audio, 400.0), voice: tone(audio, 1000.0), other: tone(audio, 2500.0) };
                let all: Vec<i16> = (0..960).map(|i| st.game[i] + st.voice[i] + st.other[i]).collect();
                recorder.send_audio(&all, Some(&st));
                buffer.send_audio(&all, Some(&st));
                audio += 1;
            }
            assert!(recorder.send_video(au, None) && buffer.send_video(au, None), "fell behind at frame {n}");
        }
        std::thread::sleep(Duration::from_millis(500));
        let saved = dir.join("replay.mp4");
        let _ = std::fs::remove_file(&saved);
        crate::replay::save(&ffmpeg, &pieces, 4, &saved, true).unwrap();
        assert!(rec_stats.lock().unwrap().exited.is_none() && buf_stats.lock().unwrap().exited.is_none());
        drop(recorder);
        drop(buffer);
        let _ = feed_realtime; // (shared helper for other tests)

        let v = probe(&ffmpeg, &rec, &["-select_streams", "v:0", "-show_entries", "stream=codec_name,width,height", "-of", "csv=p=0"]);
        assert_eq!(v, "h264,1920,1080");
        let dur: f64 = probe(&ffmpeg, &rec, &["-show_entries", "format=duration", "-of", "csv=p=0"]).parse().unwrap_or(0.0);
        assert!(dur > 7.0, "recording only {dur} s");
        let rgb = command(&ffmpeg).args(["-hide_banner", "-loglevel", "error", "-ss", "4", "-i"]).arg(&rec)
            .args(["-frames:v", "1", "-pix_fmt", "rgb24", "-f", "rawvideo", "pipe:1"]).output().unwrap().stdout;
        assert_eq!(rgb.len(), (cw * ch * 3) as usize);
        let at = |x: u32, y: u32| {
            let i = ((y * cw + x) * 3) as usize;
            (rgb[i], rgb[i + 1], rgb[i + 2])
        };
        let g = at(300, 200);
        assert!(g.1 > 200 && g.0 < 60 && g.2 < 60, "overlay missing from the recording: {g:?}");
        let game = at(1400, 800);
        assert_ne!(game, g, "the overlay covered more than its box");

        let a = probe(&ffmpeg, &saved, &["-select_streams", "a:0", "-show_entries", "stream=codec_name", "-of", "csv=p=0"]);
        assert_eq!(a, "aac");
        // Every track holds its own part only, in both files.
        for file in [&rec, &saved] {
            let names = probe(&ffmpeg, file, &["-select_streams", "a", "-show_entries", "stream_tags=handler_name", "-of", "csv=p=0"]);
            assert_eq!(names.lines().map(|l| l.trim().trim_matches('"')).collect::<Vec<_>>(), TRACKS);
            let heard: Vec<Vec<bool>> = (0..4)
                .map(|t| {
                    let raw = command(&ffmpeg).args(["-v", "error", "-ss", "2", "-t", "1", "-i"]).arg(file)
                        .args(["-map", &format!("0:a:{t}"), "-ac", "1", "-ar", "48000", "-f", "s16le", "pipe:1"]).output().unwrap().stdout;
                    let pcm: Vec<f32> = raw.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]]) as f32).collect();
                    [400.0f32, 1000.0, 2500.0]
                        .map(|hz| {
                            let (mut re, mut im) = (0f64, 0f64);
                            for (i, s) in pcm.iter().enumerate() {
                                let a = i as f64 * hz as f64 * std::f64::consts::TAU / 48_000.0;
                                re += *s as f64 * a.cos();
                                im += *s as f64 * a.sin();
                            }
                            re.hypot(im) * 2.0 / pcm.len().max(1) as f64 > 1500.0
                        })
                        .to_vec()
                })
                .collect();
            assert_eq!(heard, [[true, true, true], [true, false, false], [false, true, false], [false, false, true]], "{}", file.display());
        }
        let rdur: f64 = probe(&ffmpeg, &saved, &["-show_entries", "format=duration", "-of", "csv=p=0"]).parse().unwrap_or(0.0);
        assert!((3.5..=9.0).contains(&rdur), "replay is {rdur} s long, wanted about 4-6 s");
        let _ = std::fs::remove_dir_all(&pieces);
    }


    /// Every encoder speed works with every codec this computer offers, and
    /// HEVC recordings are tagged so Apple players open them.
    /// Needs ffmpeg/ffprobe on PATH: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn every_encoder_choice_works() {
        let ffmpeg = find_ffmpeg("").expect("ffmpeg on PATH");
        let enc = detect_encoder(&ffmpeg);
        let codecs = codecs(&ffmpeg, enc);
        eprintln!("{enc:?} makes {codecs:?}");
        let dir = std::env::temp_dir().join("consolecast-test");
        std::fs::create_dir_all(&dir).unwrap();
        for codec in &codecs {
            for speed in EncSpeed::ALL {
                let opts = VideoOpts { codec: *codec, speed, gop_secs: 4, ..Default::default() };
                let out = dir.join(format!("enc-{codec:?}-{speed:?}.mp4"));
                let ok = command(&ffmpeg)
                    .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc2=s=1920x1080:r=60:d=1"])
                    .args(["-pix_fmt", "yuv420p"])
                    .args(enc.args(8_000, 60, opts))
                    .arg(&out)
                    .status()
                    .unwrap()
                    .success();
                assert!(ok, "{enc:?} {codec:?} {speed:?} failed");
                let v = probe(&ffmpeg, &out, &["-select_streams", "v:0", "-show_entries", "stream=codec_name,codec_tag_string", "-of", "csv=p=0"]);
                let want = match codec {
                    Codec::H264 => "h264",
                    Codec::Hevc => "hevc,hvc1",
                    Codec::Av1 => "av1",
                };
                assert!(v.starts_with(want), "{codec:?}: got {v}");
            }
        }
    }
}

const CAM_FPS: u32 = 30;

/// The filter graph laying `layers` (ffmpeg inputs 2, 3, …) over the game,
/// in order, on a `w`×`h` picture; its output is `[v]`.
fn overlay_graph(layers: &[Layer], w: u32, h: u32) -> String {
    let mut g = format!("[0:v]scale={w}:{h}:flags=bicubic[b0]");
    for (i, l) in layers.iter().enumerate() {
        let (ow, oh, x, y) = l.placement(w, h);
        let input = i + 2;
        g.push_str(&format!(
            ";[{input}:v]scale={ow}:{oh}:flags=bicubic[l{i}];[b{i}][l{i}]overlay=x={x}:y={y}:eof_action=repeat[b{}]",
            i + 1
        ));
    }
    g.push_str(&format!(";[b{}]format=yuv420p[v]", layers.len()));
    g
}

/// Feeds one overlay picture to ffmpeg. Raw video is timed by counting
/// frames, so picture n is at n/fps s from `t0`: the pictures between `t0` and
/// ffmpeg connecting are sent first (blank), and after a stall the missing
/// ones are caught up, keeping the layer on the game's timeline.
fn layer_thread(listener: TcpListener, cam: Layer, t0: Instant, stop: Arc<AtomicBool>, log: LogFn) {
    let _ = listener.set_nonblocking(true);
    let mut sock = loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        match listener.accept() {
            Ok((s, _)) => break s,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(10))
            }
            Err(e) => {
                log(format!("picture socket: {e}"));
                return;
            }
        }
    };
    let _ = sock.set_nonblocking(false);
    let (w, h) = cam.size;
    let blank = Arc::new(vec![0u8; (w * h * 4) as usize]);
    let fps = cam.fps.max(1) as f64;
    // Pictures are taken at their own time, here, and written by another
    // thread: when ffmpeg stops reading for a moment, those that wait still
    // land where they belong. With the queue full, a picture stands in for
    // the slots missed before it.
    let (tx, rx) = std::sync::mpsc::sync_channel::<(Arc<Vec<u8>>, u32)>((fps / 2.0).ceil() as usize);
    let halt = stop.clone();
    let writer = std::thread::spawn(move || {
        while let Ok((pic, slots)) = rx.recv() {
            for _ in 0..slots {
                if halt.load(Ordering::Relaxed) || sock.write_all(&pic).is_err() {
                    return;
                }
            }
        }
    });
    let mut taken: u64 = 0;
    let mut missed: u32 = 0;
    while !stop.load(Ordering::Relaxed) {
        let due = (t0.elapsed().as_secs_f64() * fps) as u64 + 1;
        if due > taken {
            let first = taken == 0;
            let shown = cam.shown.as_ref().map_or(1.0, |g| g.now());
            let mut pic = if first || shown <= 0.0 {
                blank.clone()
            } else {
                let s = cam.sprite.lock().unwrap();
                if s.w == w && s.h == h && s.rgba.len() == blank.len() { s.rgba.clone() } else { blank.clone() }
            };
            if shown > 0.0 && shown < 1.0 && !first {
                let k = (shown * 256.0) as u32;
                for a in Arc::make_mut(&mut pic).iter_mut().skip(3).step_by(4) {
                    *a = ((*a as u32 * k) >> 8) as u8;
                }
            }
            let slots = missed + (due - taken) as u32;
            taken = due;
            match tx.try_send((pic, slots)) {
                Ok(()) => missed = 0,
                Err(std::sync::mpsc::TrySendError::Full(_)) => missed = slots,
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => break,
            }
        }
        let next = t0 + Duration::from_secs_f64(taken as f64 / fps);
        std::thread::sleep(next.saturating_duration_since(Instant::now()));
    }
    drop(tx);
    let _ = writer.join();
}

/// Feeds PCM to ffmpeg's audio input. ffmpeg times raw PCM by counting
/// samples, so the byte stream itself is the clock: sample 0 is `t0`. Each
/// chunk is placed by the time it arrived. When the PS5 pauses audio (or
/// before its first chunk), the gap is filled with silence; a chunk that would
/// land too far ahead of its arrival time is dropped. Audio that arrives
/// before ffmpeg connects is kept, so nothing is lost while ffmpeg starts.
fn audio_thread(
    listener: TcpListener,
    rx: Receiver<(Instant, Vec<u8>)>,
    t0: Instant,
    (channels, rate): (u32, u32),
    stop: Arc<AtomicBool>,
    log: LogFn,
) {
    let frame_bytes = 2 * channels.max(1) as u64;
    let rate = rate as u64;
    let gap_fill = rate * 120 / 1000; // fill gaps longer than 120 ms
    let max_ahead = rate * 250 / 1000; // drop audio more than 250 ms early
    let max_pending = (rate * 30 * frame_bytes) as usize; // 30 s before ffmpeg connects
    let _ = listener.set_nonblocking(true);
    let mut sock: Option<TcpStream> = None;
    let mut pending: Vec<u8> = Vec::new();
    let mut written: u64 = 0; // sample frames on the timeline so far

    loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        if sock.is_none() {
            match listener.accept() {
                Ok((s, _)) => {
                    let _ = s.set_nonblocking(false);
                    let _ = s.set_nodelay(true);
                    sock = Some(s);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => {
                    log(format!("audio socket: {e}"));
                    return;
                }
            }
        }
        match rx.recv_timeout(Duration::from_millis(10)) {
            Ok((at, pcm)) => {
                let n = pcm.len() as u64 / frame_bytes;
                let end = (at.saturating_duration_since(t0).as_secs_f64() * rate as f64) as u64;
                let start = end.saturating_sub(n);
                if start > written + gap_fill {
                    let gap = start - written;
                    pending.resize(pending.len() + (gap * frame_bytes) as usize, 0);
                    written += gap;
                } else if written > start + max_ahead {
                    continue;
                }
                if sock.is_none() && pending.len() + pcm.len() > max_pending {
                    continue;
                }
                pending.extend_from_slice(&pcm);
                written += n;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
        }
        if let Some(s) = sock.as_mut() {
            if !pending.is_empty() {
                if s.write_all(&pending).is_err() {
                    return;
                }
                pending.clear();
            }
        }
    }
}

fn stderr_thread(stderr: impl Read, stats: Arc<Mutex<Stats>>, log: LogFn) {
    let mut recent_errors: VecDeque<String> = VecDeque::new();
    for line in BufReader::new(stderr).lines() {
        let Ok(line) = line else { break };
        let line = line.trim().to_string();
        if let Some((k, v)) = line.split_once('=') {
            let v = v.trim();
            let mut s = stats.lock().unwrap();
            let handled = match k {
                "frame" => {
                    let f = v.parse().unwrap_or(s.frames);
                    if f > s.frames || s.last_progress.is_none() {
                        s.last_progress = Some(Instant::now());
                    }
                    s.frames = f;
                    let now = Instant::now();
                    match s.frame_mark {
                        Some((t, prev)) if now.duration_since(t) >= Duration::from_millis(900) => {
                            s.fps_now = f.saturating_sub(prev) as f32 / now.duration_since(t).as_secs_f32();
                            s.frame_mark = Some((now, f));
                        }
                        Some(_) => {}
                        None => s.frame_mark = Some((now, f)),
                    }
                    true
                }
                "fps" => {
                    s.out_fps = v.parse().unwrap_or(0.0);
                    true
                }
                "bitrate" => {
                    s.bitrate_kbps = v.trim_end_matches("kbits/s").parse().unwrap_or(0.0);
                    true
                }
                "total_size" => {
                    if let Ok(size) = v.parse::<u64>() {
                        let now = Instant::now();
                        match s.size_mark {
                            Some((t, prev)) if now.duration_since(t) >= Duration::from_millis(900) => {
                                let kbps = size.saturating_sub(prev) as f32 * 8.0 / 1000.0 / now.duration_since(t).as_secs_f32();
                                s.upload_kbps = kbps;
                                s.size_mark = Some((now, size));
                                if s.live {
                                    s.bitrate_history.push_back(kbps);
                                    while s.bitrate_history.len() > 60 {
                                        s.bitrate_history.pop_front();
                                    }
                                }
                            }
                            Some(_) => {}
                            None => s.size_mark = Some((now, size)),
                        }
                    }
                    true
                }
                "drop_frames" => {
                    s.dropped = v.parse().unwrap_or(s.dropped);
                    true
                }
                "dup_frames" => {
                    s.duplicated = v.parse().unwrap_or(s.duplicated);
                    true
                }
                "speed" => {
                    s.speed = v.trim_end_matches('x').parse().unwrap_or(0.0);
                    true
                }
                "out_time_us" | "out_time_ms" | "out_time" | "progress"
                | "stream_0_0_q" | "stream_1_0_q" => true,
                _ => k.starts_with("stream_"),
            };
            if handled {
                continue;
            }
        }
        // ffmpeg can't estimate the input frame rate from a short probe; it
        // doesn't need to, because every frame carries its own timestamp.
        if line.contains("not enough frames to estimate rate") {
            continue;
        }
        if !line.is_empty() {
            recent_errors.push_back(line.clone());
            if recent_errors.len() > 6 {
                recent_errors.pop_front();
            }
            log(format!("ffmpeg: {line}"));
            // The Facebook output failed (Facebook closed the connection), but
            // ffmpeg keeps running for the preview output, so it won't exit
            // on its own: report the failure now so the app stops going live.
            if line.contains("Error submitting a packet to the muxer") || line.contains("Error muxing a packet") {
                let mut s = stats.lock().unwrap();
                if s.live && s.exited.is_none() {
                    s.exited = Some(Err(recent_errors.iter().cloned().collect::<Vec<_>>().join("\n")));
                }
            }
        }
    }
    let mut s = stats.lock().unwrap();
    let failed = !recent_errors.is_empty();
    s.exited = Some(if failed {
        Err(recent_errors.into_iter().collect::<Vec<_>>().join("\n"))
    } else {
        Ok(())
    });
}
