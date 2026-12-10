//! The ffmpeg side: takes the PS5's H.264 + PCM audio and
//!  * in Preview mode, only decodes a small RGBA preview for the window;
//!  * in Live mode, also re-encodes to Facebook's 1080p settings and pushes RTMPS.
//!
//! Video goes in on ffmpeg's stdin, audio through a localhost TCP socket that
//! ffmpeg connects to, the preview comes back on stdout and progress on stderr.

use crate::config::Quality;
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
pub const FACEBOOK_RTMPS: &str = "rtmps://live-api-s.facebook.com:443/rtmp/";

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

        if let Mode::Live { url } = mode {
            let (w, h) = quality.size();
            let fps = quality.fps();
            args.extend(["-map", "0:v:0", "-map", "1:a:0"].map(String::from));
            args.extend(["-vf".into(), format!("scale={w}:{h}:flags=bicubic,format=yuv420p")]);
            args.extend(["-fps_mode".into(), "cfr".into(), "-r".into(), fps.to_string()]);
            args.extend(encoder.args(quality.upload_bitrate_kbps(), fps));
            args.extend(
                ["-af", "aresample=async=1000", "-c:a", "aac", "-b:a", "160k", "-ar", "48000", "-ac", "2"]
                    .map(String::from),
            );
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

        // Video → stdin.
        let (video_tx, video_rx) = sync_channel::<Vec<u8>>(120);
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

        Ok(Pipeline {
            child,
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
        match self.video_tx.as_ref().map(|tx| tx.try_send(data)) {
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
            let _ = tx.try_send(bytes);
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
        let ffprobe = ffmpeg.with_file_name("ffprobe.exe");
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
        let key_times: Vec<f64> = keys.lines().filter_map(|l| l.trim_end_matches(',').parse().ok()).collect();
        assert!(key_times.len() >= 3, "expected a keyframe every 2 s, got {key_times:?}");
        for w in key_times.windows(2) {
            assert!((w[1] - w[0] - 2.0).abs() < 0.1, "keyframe gap {:.2}s", w[1] - w[0]);
        }
        assert!(preview_frames > 30, "preview produced only {preview_frames} frames");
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
                "speed" => {
                    s.speed = v.trim_end_matches('x').parse().unwrap_or(0.0);
                    true
                }
                "out_time_us" | "out_time_ms" | "out_time" | "total_size" | "dup_frames" | "progress"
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
