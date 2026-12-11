//! The ffmpeg side: takes the PS5's H.264 + PCM audio and
//!  * in Preview mode, decodes a small RGBA preview for the window;
//!  * in Live mode, re-encodes to 1080p H.264/AAC and pushes RTMP(S) to one
//!    platform. Each platform gets its own Live pipeline (own bitrate, own
//!    connection), so trouble on one doesn't stall the others.
//!
//! Video goes in on ffmpeg's stdin, audio through a localhost TCP socket that
//! ffmpeg connects to, the preview comes back on stdout and progress on stderr.

use crate::config::{Corner, Quality};
use crate::h264;
use anyhow::{Context, Result};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoder {
    Nvenc,
    Amf,
    Qsv,
    X264,
}

impl Encoder {
    pub fn label(self) -> &'static str {
        match self {
            Encoder::Nvenc => "NVENC · H.264",
            Encoder::Amf => "AMD AMF · H.264",
            Encoder::Qsv => "Intel QSV · H.264",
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
            Encoder::X264 => vec![
                "-c:v", "libx264", "-preset", "veryfast", "-profile:v", "high", "-x264-params", "nal-hrd=cbr",
            ],
        };
        a.extend(["-b:v", &b, "-maxrate", &b, "-bufsize", &buf, "-g", &gop, "-keyint_min", &gop]);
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
        let p = exe.with_file_name("ffmpeg.exe");
        if p.is_file() {
            return Some(p);
        }
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join("ffmpeg.exe"))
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
    c
}

/// Picks the best hardware H.264 encoder that actually works on this PC.
pub fn detect_encoder(ffmpeg: &Path) -> Encoder {
    for enc in [Encoder::Nvenc, Encoder::Amf, Encoder::Qsv] {
        let name = match enc {
            Encoder::Nvenc => "h264_nvenc",
            Encoder::Amf => "h264_amf",
            _ => "h264_qsv",
        };
        // Encode one tiny frame; listing encoders isn't enough (driver/GPU may be missing).
        let ok = command(ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "color=black:s=256x144:d=0.1"])
            .args(["-frames:v", "1", "-c:v", name, "-f", "null", "-"])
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

/// One H.264 keyframe (SPS+PPS+IDR) of a "Reconnecting to the PS5" card.
/// While the PS5's video is missing, the live pipeline sends this instead,
/// so Facebook keeps getting video and doesn't end the live video.
pub fn make_slate(ffmpeg: &Path, w: u32, h: u32) -> Option<Vec<u8>> {
    let big = (h / 16).max(16);
    let small = (h / 36).max(12);
    let font = "fontfile='C\\:/Windows/Fonts/segoeui.ttf'";
    let with_text = format!(
        "drawtext={font}:text='Reconnecting to the console':fontcolor=0xF5F5F5:fontsize={big}:x=(w-tw)/2:y=(h/2)-th,\
         drawtext={font}:text='The stream will continue in a moment':fontcolor=0xC5F04A:fontsize={small}:x=(w-tw)/2:y=(h/2)+{small}"
    );
    for vf in [Some(with_text), None] {
        let mut c = command(ffmpeg);
        c.args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", &format!("color=c=0x0A0A0B:s={w}x{h}:r=30:d=1")]);
        if let Some(vf) = &vf {
            c.args(["-vf", vf]);
        }
        let out = c
            .args(["-frames:v", "1", "-pix_fmt", "yuv420p", "-c:v", "libx264", "-preset", "veryfast", "-tune", "stillimage"])
            .args(["-x264-params", "keyint=1", "-f", "h264", "pipe:1"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output();
        if let Ok(out) = out {
            if out.status.success() && h264::is_keyframe(&out.stdout) && h264::has_sps(&out.stdout) {
                return Some(out.stdout);
            }
        }
    }
    None
}

#[derive(Clone)]
pub enum Mode {
    Preview,
    /// `url` is a platform's ingest URL with the stream key (tests use a
    /// file path); `kbps` is the video bitrate for that platform; `cam`
    /// puts the framed webcam over the game.
    Live {
        url: String,
        kbps: u32,
        cam: Option<CamOverlay>,
    },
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

/// The webcam layer of a live stream. `size` is the sprite's size in 1080p
/// pixels; it is scaled with the stream and put in `corner`.
#[derive(Clone)]
pub struct CamOverlay {
    pub size: (u32, u32),
    pub corner: Corner,
    pub sprite: SpriteSlot,
}

impl CamOverlay {
    /// (width, height, x, y) of the webcam layer on a `w`×`h` stream.
    pub fn placement(&self, w: u32, h: u32) -> (u32, u32, u32, u32) {
        let k = w as f32 / 1920.0;
        let ow = ((self.size.0 as f32 * k).round() as u32) & !1;
        let oh = ((self.size.1 as f32 * k).round() as u32) & !1;
        let m = (w as f32 * 0.012).round() as u32;
        let x = if self.corner.left() { m } else { w - ow - m };
        let y = if self.corner.top() { m } else { h - oh - m };
        (ow, oh, x, y)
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
    pub frames: u64,
    pub speed: f32,
    pub bitrate_history: VecDeque<f32>,
    /// Set when ffmpeg exits; holds its last error lines if it failed.
    pub exited: Option<Result<(), String>>,
}

pub type LogFn = Arc<dyn Fn(String) + Send + Sync>;

pub struct Pipeline {
    child: Child,
    video_tx: Option<SyncSender<Vec<u8>>>,
    audio_tx: Option<SyncSender<Vec<u8>>>,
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
        let stop = Arc::new(AtomicBool::new(false));

        let mut args: Vec<String> = ["-hide_banner", "-loglevel", "warning", "-nostats", "-progress", "pipe:2", "-stats_period", "1"]
            .map(String::from)
            .to_vec();
        args.extend(
            ["-fflags", "+genpts", "-use_wallclock_as_timestamps", "1", "-thread_queue_size", "1024", "-probesize", "2M", "-f", "h264", "-i", "pipe:0"]
                .map(String::from),
        );

        let listener = if live {
            let l = TcpListener::bind("127.0.0.1:0").context("opening the audio socket")?;
            let port = l.local_addr()?.port();
            let (ch, rate) = audio_fmt;
            args.extend([
                "-use_wallclock_as_timestamps".into(), "1".into(),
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

        // The framed webcam: raw RGBA pictures on another local socket.
        let cam_listener = match mode {
            Mode::Live { cam: Some(cam), .. } => {
                let l = TcpListener::bind("127.0.0.1:0").context("opening the camera socket")?;
                let port = l.local_addr()?.port();
                args.extend([
                    "-use_wallclock_as_timestamps".into(),
                    "1".into(),
                    "-thread_queue_size".into(),
                    "64".into(),
                    "-f".into(),
                    "rawvideo".into(),
                    "-pix_fmt".into(),
                    "rgba".into(),
                    "-video_size".into(),
                    format!("{}x{}", cam.size.0, cam.size.1),
                    "-framerate".into(),
                    CAM_FPS.to_string(),
                    "-i".into(),
                    format!("tcp://127.0.0.1:{port}"),
                ]);
                Some((l, cam.clone()))
            }
            _ => None,
        };

        if let Mode::Live { url, kbps, cam } = mode {
            let (w, h) = quality.size();
            let fps = quality.fps();
            match cam {
                Some(cam) => {
                    let (ow, oh, x, y) = cam.placement(w, h);
                    args.extend([
                        "-filter_complex".into(),
                        format!(
                            "[0:v]scale={w}:{h}:flags=bicubic[base];[2:v]scale={ow}:{oh}:flags=bicubic[cam];\
                             [base][cam]overlay=x={x}:y={y}:eof_action=repeat,format=yuv420p[v]"
                        ),
                        "-map".into(), "[v]".into(), "-map".into(), "1:a:0".into(),
                    ]);
                }
                None => {
                    args.extend(["-map", "0:v:0", "-map", "1:a:0"].map(String::from));
                    args.extend([
                        "-vf".into(),
                        format!("scale={w}:{h}:flags=bicubic,format=yuv420p"),
                    ]);
                }
            }
            args.extend(["-fps_mode".into(), "cfr".into(), "-r".into(), fps.to_string()]);
            args.extend(encoder.args(*kbps, fps));
            args.extend(
                ["-af", "aresample=async=1000", "-c:a", "aac", "-b:a", "160k", "-ar", "48000", "-ac", "2"]
                    .map(String::from),
            );
            args.extend(["-f", "flv", "-flvflags", "no_duration_filesize"].map(String::from));
            if url.contains("://") {
                // Give up (and let the app reconnect) if Facebook stops taking
                // data for 10 s, instead of hanging forever on a dead socket.
                args.extend(["-rw_timeout", "10000000"].map(String::from));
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

        // Video → stdin.
        // ~10 s of video: room for the few seconds Facebook takes to answer.
        let (video_tx, video_rx) = sync_channel::<Vec<u8>>(600);
        let mut stdin = child.stdin.take().unwrap();
        threads.push(std::thread::spawn(move || {
            while let Ok(buf) = video_rx.recv() {
                if stdin.write_all(&buf).is_err() {
                    break;
                }
            }
        }));

        // Audio → TCP (ffmpeg connects to us).
        let audio_tx = if let Some(listener) = listener {
            let (tx, rx) = sync_channel::<Vec<u8>>(400);
            let stop2 = stop.clone();
            let log2 = log.clone();
            threads.push(std::thread::spawn(move || audio_thread(listener, rx, stop2, log2)));
            Some(tx)
        } else {
            None
        };

        // Framed webcam → TCP, 30 times a second whatever the webcam does,
        // so the overlay never waits on it.
        if let Some((listener, cam)) = cam_listener {
            let stop2 = stop.clone();
            let log2 = log.clone();
            threads.push(std::thread::spawn(move || cam_thread(listener, cam, stop2, log2)));
        }

        // Preview ← stdout.
        let mut stdout = child.stdout.take().unwrap();
        threads.push(std::thread::spawn(move || {
            let mut frame = vec![0u8; PREVIEW_W * PREVIEW_H * 4];
            while stdout.read_exact(&mut frame).is_ok() {
                let mut p = preview.lock().unwrap();
                std::mem::swap(&mut p.rgba, &mut frame);
                if frame.len() != PREVIEW_W * PREVIEW_H * 4 {
                    frame = vec![0u8; PREVIEW_W * PREVIEW_H * 4];
                }
                p.seq += 1;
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
                    let _ = tx.try_send(card.to_vec());
                }
            }));
        }

        Ok(Pipeline {
            child,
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
        match self.video_tx.as_ref().map(|tx| tx.try_send(data)) {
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

    pub fn send_audio(&self, pcm: &[i16]) {
        if let Some(tx) = &self.audio_tx {
            let mut bytes = Vec::with_capacity(pcm.len() * 2);
            for s in pcm {
                bytes.extend_from_slice(&s.to_le_bytes());
            }
            let _ = tx.try_send(bytes);
        }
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
        let ffprobe = ffmpeg.with_file_name("ffprobe.exe");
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
        let p = Pipeline::start(&ffmpeg, &Mode::Live { url: out.to_string_lossy().into_owned(), kbps: 8_000, cam: None }, Quality::P1080_60, detect_encoder(&ffmpeg),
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
                    p.send_audio(&silence);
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
                p.send_audio(&silence);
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
        let p = Pipeline::start(&ffmpeg, &Mode::Live { url, kbps: 8_000, cam: None }, Quality::P1080_60, Encoder::X264, (2, 48_000),
            Arc::new(Mutex::new(Preview::default())), stats.clone(), Arc::new(|l| eprintln!("{l}"))).unwrap();
        let start = Instant::now();
        let silence = vec![0i16; 480 * 2];
        let mut n = 0;
        while stats.lock().unwrap().exited.is_none() && start.elapsed() < Duration::from_secs(20) {
            p.send_video(&aus[n % aus.len()], None);
            p.send_audio(&silence);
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
            prev.send_audio(&silence);
        }

        let live_stats = Arc::new(Mutex::new(Stats::default()));
        let encoder = detect_encoder(&ffmpeg);
        let live = Pipeline::start(&ffmpeg, &Mode::Live { url: url.into(), kbps: 8_000, cam: None }, Quality::P1080_60, encoder, (2, 48_000), preview.clone(), live_stats.clone(), log).unwrap();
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
            Pipeline::start(&ffmpeg, &Mode::Live { url: format!("rtmp://127.0.0.1:{port}/app/key"), kbps, cam: None }, Quality::P1080_60, encoder, (2, 48_000),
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
                p.send_audio(&silence);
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
            corner: Corner::BottomRight,
            sprite,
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
                p.send_audio(&silence);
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
            &Mode::Live { url: out.to_string_lossy().into_owned(), kbps: 8_000, cam: None },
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
        let key_times: Vec<f64> = keys.lines().filter_map(|l| l.trim_end_matches(',').parse().ok()).collect();
        assert!(key_times.len() >= 3, "expected a keyframe every 2 s, got {key_times:?}");
        for w in key_times.windows(2) {
            assert!((w[1] - w[0] - 2.0).abs() < 0.1, "keyframe gap {:.2}s", w[1] - w[0]);
        }
        assert_eq!(preview_frames, 0, "live pipelines leave the preview to the preview pipeline");
    }
}

const CAM_FPS: u32 = 30;

fn cam_thread(listener: TcpListener, cam: CamOverlay, stop: Arc<AtomicBool>, log: LogFn) {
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
                log(format!("camera socket: {e}"));
                return;
            }
        }
    };
    let _ = sock.set_nonblocking(false);
    let (w, h) = cam.size;
    let blank = Arc::new(vec![0u8; (w * h * 4) as usize]);
    let step = Duration::from_secs_f64(1.0 / CAM_FPS as f64);
    let mut next = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        let pic = {
            let s = cam.sprite.lock().unwrap();
            if s.w == w && s.h == h && s.rgba.len() == blank.len() {
                s.rgba.clone()
            } else {
                blank.clone()
            }
        };
        if sock.write_all(&pic).is_err() {
            break;
        }
        next += step;
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        } else if now - next > Duration::from_millis(250) {
            next = now; // fell behind (upload stalled): don't burst to catch up
        }
    }
}

fn audio_thread(listener: TcpListener, rx: Receiver<Vec<u8>>, stop: Arc<AtomicBool>, log: LogFn) {
    let _ = listener.set_nonblocking(true);
    let mut sock = loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        match listener.accept() {
            Ok((s, _)) => break s,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                // Drop audio that arrives before ffmpeg is ready for it.
                while rx.try_recv().is_ok() {}
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                log(format!("audio socket: {e}"));
                return;
            }
        }
    };
    let _ = sock.set_nonblocking(false);
    let _ = sock.set_nodelay(true);
    while let Ok(buf) = rx.recv() {
        if sock.write_all(&buf).is_err() {
            break;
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
                "speed" => {
                    s.speed = v.trim_end_matches('x').parse().unwrap_or(0.0);
                    true
                }
                "out_time_us" | "out_time_ms" | "out_time" | "dup_frames" | "progress"
                | "stream_0_0_q" | "stream_1_0_q" => true,
                _ => k.starts_with("stream_"),
            };
            if handled {
                continue;
            }
        }
        if !line.is_empty() {
            recent_errors.push_back(line.clone());
            if recent_errors.len() > 6 {
                recent_errors.pop_front();
            }
            log(format!("ffmpeg: {line}"));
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
