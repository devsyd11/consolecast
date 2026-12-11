//! The ffmpeg side: takes the PS5's H.264 + PCM audio and
//!  * in Preview mode, only decodes a small RGBA preview for the window;
//!  * in Live mode, also re-encodes to Facebook's 1080p settings and pushes RTMPS.
//!
//! Video goes in on ffmpeg's stdin, audio through a localhost TCP socket that
//! ffmpeg connects to, the preview comes back on stdout and progress on stderr.
//!
//! Timing: ConsoleCast stamps each video frame and audio chunk the moment it
//! arrives from the PS5, relative to the pipeline's start (`t0`). Video goes to
//! ffmpeg as FLV, which carries those stamps; audio is raw PCM whose clock is
//! its sample count, kept in step with `t0` by filling gaps with silence. Both
//! inputs therefore share one timeline that starts at zero (-copyts keeps it).

use crate::config::Quality;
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
pub const FACEBOOK_RTMPS: &str = "rtmps://live-api-s.facebook.com:443/rtmp/";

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

    fn args(self, kbps: u32, fps: u32) -> Vec<String> {
        let b = format!("{kbps}k");
        let buf = format!("{}k", kbps * 2);
        let gop = (fps * 2).to_string(); // Facebook wants a keyframe every 2 s
        let mut a: Vec<&str> = match self {
            Encoder::Nvenc => vec![
                "-c:v", "h264_nvenc", "-preset", "p5", "-tune", "hq", "-rc", "cbr", "-profile:v",
                "high", "-bf", "2", "-forced-idr", "1",
            ],
            Encoder::Amf => vec!["-c:v", "h264_amf", "-usage", "transcoding", "-rc", "cbr", "-profile:v", "high"],
            Encoder::Qsv => vec!["-c:v", "h264_qsv", "-preset", "medium", "-profile:v", "high"],
            Encoder::VideoToolbox => vec![
                "-c:v", "h264_videotoolbox", "-profile:v", "high", "-realtime", "1", "-allow_sw", "0",
                "-constant_bit_rate", "1",
            ],
            Encoder::VideoToolboxAbr => {
                vec!["-c:v", "h264_videotoolbox", "-profile:v", "high", "-realtime", "1", "-allow_sw", "0"]
            }
            Encoder::X264 => vec![
                "-c:v", "libx264", "-preset", "veryfast", "-profile:v", "high", "-x264-params", "nal-hrd=cbr",
            ],
        };
        a.extend(["-b:v", &b, "-maxrate", &b, "-bufsize", &buf, "-g", &gop, "-keyint_min", &gop]);
        if matches!(self, Encoder::VideoToolbox | Encoder::VideoToolboxAbr) {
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
            if name.is_empty() { enc.args(4_000, 30) } else { vec!["-c:v".into(), name.into()] };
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

#[derive(Clone)]
pub enum Mode {
    Preview,
    /// `url` is normally `FACEBOOK_RTMPS` + stream key; tests use a file path.
    Live { url: String },
}

impl Mode {
    pub fn facebook(stream_key: &str) -> Mode {
        Mode::Live { url: format!("{FACEBOOK_RTMPS}{}", stream_key.trim()) }
    }
}

#[derive(Default)]
pub struct Preview {
    pub seq: u64,
    pub rgba: Vec<u8>,
}

#[derive(Default, Clone)]
pub struct Stats {
    pub live: bool,
    pub started: Option<Instant>,
    pub out_fps: f32,
    pub bitrate_kbps: f32,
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
    /// Time zero of the stream's timestamps.
    t0: Instant,
    video_tx: Option<SyncSender<(u32, Vec<u8>)>>,
    audio_tx: Option<SyncSender<(Instant, Vec<u8>)>>,
    got_keyframe: AtomicBool,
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
            args.extend([
                "-thread_queue_size".into(), "1024".into(),
                "-f".into(), "s16le".into(),
                "-ar".into(), rate.to_string(),
                "-ch_layout".into(), (if ch == 1 { "mono" } else { "stereo" }).into(),
                "-i".into(), format!("tcp://127.0.0.1:{port}"),
            ]);
            Some(l)
        } else {
            None
        };

        if let Mode::Live { url } = mode {
            let (w, h) = quality.size();
            let fps = quality.fps();
            args.extend(["-map", "0:v:0", "-map", "1:a:0"].map(String::from));
            args.extend(["-vf".into(), format!("scale={w}:{h}:flags=bicubic,format=yuv420p")]);
            args.extend(["-fps_mode".into(), "cfr".into(), "-r".into(), fps.to_string()]);
            args.extend(encoder.args(quality.upload_bitrate_kbps(), fps));
            args.extend(
                ["-af".to_string(), "aresample=async=1000".to_string()]);
            args.extend(["-c:a", "aac", "-b:a", "160k", "-ar", "48000", "-ac", "2"].map(String::from));
            args.extend(["-f", "flv", "-flvflags", "no_duration_filesize"].map(String::from));
            args.push(url.clone());
        }

        // Preview output (always last, so progress stats describe the Facebook output when live).
        args.extend(["-map".into(), "0:v:0".into()]);
        args.extend(["-vf".into(), format!("fps=30,scale={PREVIEW_W}:{PREVIEW_H}:flags=lanczos")]);
        args.extend(["-pix_fmt", "rgba", "-f", "rawvideo", "pipe:1"].map(String::from));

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
        let (video_tx, video_rx) = sync_channel::<(u32, Vec<u8>)>(120);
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

        // Preview ← stdout. Never wait for the UI here: ffmpeg writes the
        // preview and the Facebook stream from one process, so if this thread
        // stops reading, the Facebook output stops too. When the UI is busy
        // with the last frame (macOS slows hidden windows down), skip a frame.
        let mut stdout = child.stdout.take().unwrap();
        threads.push(std::thread::spawn(move || {
            let mut frame = vec![0u8; PREVIEW_W * PREVIEW_H * 4];
            while stdout.read_exact(&mut frame).is_ok() {
                let Ok(mut p) = preview.try_lock() else { continue };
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

        Ok(Pipeline {
            child,
            t0,
            video_tx: Some(video_tx),
            audio_tx,
            got_keyframe: AtomicBool::new(false),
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
            Some(Ok(())) => true,
            Some(Err(TrySendError::Full(_))) => {
                // ffmpeg is falling behind: restart from the next keyframe.
                self.got_keyframe.store(false, Ordering::Relaxed);
                false
            }
            _ => true,
        }
    }

    pub fn send_audio(&self, pcm: &[i16]) {
        if let Some(tx) = &self.audio_tx {
            let mut bytes = Vec::with_capacity(pcm.len() * 2);
            for s in pcm {
                bytes.extend_from_slice(&s.to_le_bytes());
            }
            let _ = tx.try_send((Instant::now(), bytes));
        }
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
        let src = dir.join(format!("ps5-{secs}s.h264"));
        let ok = command(ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", &format!("testsrc2=s=1920x1080:r=60:d={secs}")])
            .args(["-pix_fmt", "yuv420p", "-c:v", "libx264", "-preset", "ultrafast", "-g", "60"])
            .args(["-bsf:v", "h264_metadata=aud=insert", "-f", "h264"])
            .arg(&src)
            .status()
            .unwrap()
            .success();
        assert!(ok, "generating test video failed");
        split_access_units(&std::fs::read(&src).unwrap())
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
            prev.send_audio(&silence);
        }

        let live_stats = Arc::new(Mutex::new(Stats::default()));
        let encoder = detect_encoder(&ffmpeg);
        let live = Pipeline::start(&ffmpeg, &Mode::Live { url: url.into() }, Quality::P1080_60, encoder, (2, 48_000), preview.clone(), live_stats.clone(), log).unwrap();
        std::thread::spawn(move || drop(prev));

        for (n, au) in frames {
            pace(n);
            live.send_video(au, None);
            live.send_audio(&silence);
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

    /// The window's preview is drawn on the UI thread, which macOS slows down
    /// when the window is hidden (App Nap). If reading preview frames waits on
    /// the UI, ffmpeg's preview output blocks and takes the Facebook output
    /// with it: the stream froze and Facebook dropped it. Simulates a UI that
    /// holds the preview for a second at a time. Uses a local RTMP receiver.
    #[test]
    #[ignore]
    fn slow_ui_does_not_stall_live() {
        let ffmpeg = find_ffmpeg("").expect("ffmpeg on PATH");
        let dir = std::env::temp_dir().join("consolecast-test");
        std::fs::create_dir_all(&dir).unwrap();
        let secs = 10;
        let aus = ps5_like_stream(&ffmpeg, &dir, secs);
        let url = "rtmp://127.0.0.1:19353/rtmp/test-key";
        let mut server = command(&ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-y", "-listen", "1", "-i", url, "-c", "copy", "-f", "null", "-"])
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(800));
        let preview = Arc::new(Mutex::new(Preview::default()));
        let stats = Arc::new(Mutex::new(Stats::default()));
        let p = Pipeline::start(&ffmpeg, &Mode::Live { url: url.into() }, Quality::P1080_60, detect_encoder(&ffmpeg), (2, 48_000), preview.clone(), stats.clone(), Arc::new(|l| eprintln!("{l}"))).unwrap();

        let done = Arc::new(AtomicBool::new(false));
        let slow_ui = {
            let (preview, done) = (preview.clone(), done.clone());
            std::thread::spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    let guard = preview.lock().unwrap();
                    std::thread::sleep(Duration::from_millis(1000));
                    drop(guard);
                    std::thread::sleep(Duration::from_millis(50));
                }
            })
        };

        let start = Instant::now();
        let chunk = vec![0i16; 480 * 2];
        let mut drops = 0;
        for (n, au) in aus.iter().enumerate() {
            let due = start + Duration::from_micros(n as u64 * 16_667);
            while Instant::now() < due {
                std::thread::sleep(Duration::from_millis(1));
            }
            if !p.send_video(au, None) {
                drops += 1;
            }
            if n % 5 == 0 {
                for _ in 0..8 {
                    p.send_audio(&chunk);
                }
            }
        }
        done.store(true, Ordering::Relaxed);
        slow_ui.join().unwrap();
        let (dropped, duplicated, frames) = { let s = stats.lock().unwrap(); (s.dropped, s.duplicated, s.frames) };
        let previews = preview.lock().unwrap().seq;
        drop(p);
        let _ = server.kill();
        let _ = server.wait();
        eprintln!("ConsoleCast drops: {drops}, ffmpeg dropped: {dropped}, duplicated: {duplicated}, frames: {frames}, preview frames: {previews}");
        assert_eq!(drops, 0, "the live stream stalled behind the slow preview");
        let limit = (secs * 60 / 50) as u64;
        assert!(dropped + duplicated <= limit, "ffmpeg dropped {dropped} and duplicated {duplicated} frames (limit {limit})");
        assert!(previews > 5, "the preview should still update ({previews} frames)");
    }

    /// When the server closes the connection mid-stream, ffmpeg keeps running
    /// for the preview output; the pipeline must still report the failure so
    /// the app stops showing "live". Uses a local RTMP receiver.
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
        let p = Pipeline::start(&ffmpeg, &Mode::Live { url: url.into() }, Quality::P1080_60, detect_encoder(&ffmpeg), (2, 48_000), preview, stats.clone(), Arc::new(|l| eprintln!("{l}"))).unwrap();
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
                    p.send_audio(&chunk);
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
        let p = Pipeline::start(&ffmpeg, &Mode::Live { url: url.into() }, Quality::P1080_60, encoder, (2, 48_000), preview, stats.clone(), Arc::new(|l| eprintln!("{l}"))).unwrap();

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
                    p.send_audio(&chunk);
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
            &Mode::Live { url: out.to_string_lossy().into_owned() },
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
                p.send_audio(&silence);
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
        assert!(preview_frames > 30, "preview produced only {preview_frames} frames");
    }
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
                    s.frames = v.parse().unwrap_or(s.frames);
                    true
                }
                "fps" => {
                    s.out_fps = v.parse().unwrap_or(0.0);
                    true
                }
                "bitrate" => {
                    let kbps = v.trim_end_matches("kbits/s").parse().unwrap_or(0.0);
                    s.bitrate_kbps = kbps;
                    if s.live {
                        s.bitrate_history.push_back(kbps);
                        while s.bitrate_history.len() > 60 {
                            s.bitrate_history.pop_front();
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
                "out_time_us" | "out_time_ms" | "out_time" | "total_size" | "progress"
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
