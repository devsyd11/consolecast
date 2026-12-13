//! Video from something other than a PS5: a capture card (any video
//! device, so also an Xbox, Switch or PC through one) or a screen of this
//! computer. One ffmpeg captures and encodes the picture to H.264, which is
//! handed over frame by frame exactly like Remote Play's video, and another
//! (optional) reads a sound device as the "game" audio. Everything after
//! that (preview, streams, recordings, scenes) works as with a console.

use crate::chiaki::{LogLevel, SessionEvent, SessionSink};
use crate::config::{SourceKind, VideoSource};
use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;

/// Sample rate and channels of the audio handed on (what consoles send).
const RATE: u32 = 48_000;
/// How much the intermediate encode may use: plenty, it never leaves this computer.
const KBPS: u32 = 24_000;

pub struct CaptureSource {
    children: Vec<Child>,
    threads: Vec<JoinHandle<()>>,
    stop: Arc<AtomicBool>,
}

fn command(ffmpeg: &Path) -> Command {
    let mut c = Command::new(ffmpeg);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000);
    }
    c.args(["-hide_banner", "-loglevel", "error", "-nostdin"]);
    c
}

/// ffmpeg's arguments for reading the picture.
fn video_input(src: &VideoSource, fps: u32) -> Vec<String> {
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    match src.kind {
        SourceKind::Screen if cfg!(target_os = "macos") => {
            let mut a = s(&["-f", "avfoundation", "-capture_cursor", "1", "-framerate", &fps.to_string(), "-i"]);
            a.push(format!("Capture screen {}:none", src.screen));
            a
        }
        SourceKind::Screen => {
            let mut a = s(&["-f", "lavfi", "-i"]);
            a.push(format!("ddagrab=output_idx={}:framerate={fps}:draw_mouse=1,hwdownload,format=bgra", src.screen));
            a
        }
        _ if cfg!(target_os = "macos") => {
            let mut a = s(&["-f", "avfoundation", "-framerate", &fps.to_string(), "-i"]);
            a.push(format!("{}:none", src.device));
            a
        }
        _ => {
            let mut a = s(&["-f", "dshow", "-rtbufsize", "256M", "-i"]);
            a.push(format!("video={}", src.device));
            a
        }
    }
}

/// The whole command line for the picture: captured, fitted into `w`×`h`
/// (black bars rather than stretching), H.264 with an access unit delimiter
/// before every frame, a keyframe every second, on stdout.
fn video_args(src: &VideoSource, (w, h): (u32, u32), fps: u32) -> Vec<String> {
    let mut a = video_input(src, fps);
    let vf = format!(
        "fps={fps},scale={w}:{h}:force_original_aspect_ratio=decrease:flags=bicubic,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2,format=yuv420p"
    );
    let rest = [
        "-an", "-vf", &vf, "-c:v", "libx264", "-preset", "ultrafast", "-tune", "zerolatency", "-profile:v", "high",
        "-bf", "0", "-g", &fps.to_string(), "-keyint_min", &fps.to_string(),
        "-b:v", &format!("{KBPS}k"), "-maxrate", &format!("{KBPS}k"), "-bufsize", &format!("{}k", KBPS / 2),
        "-bsf:v", "h264_metadata=aud=insert", "-f", "h264", "pipe:1",
    ];
    a.extend(rest.iter().map(|x| x.to_string()));
    a
}

fn audio_args(device: &str) -> Vec<String> {
    let mut a: Vec<String> = if cfg!(target_os = "macos") {
        vec!["-f".into(), "avfoundation".into(), "-i".into(), format!(":{device}")]
    } else {
        vec!["-f".into(), "dshow".into(), "-audio_buffer_size".into(), "20".into(), "-i".into(), format!("audio={device}")]
    };
    a.extend(["-vn", "-ac", "2", "-ar", &RATE.to_string(), "-f", "s16le", "pipe:1"].iter().map(|x| x.to_string()));
    a
}

impl CaptureSource {
    pub fn start(ffmpeg: &Path, src: &VideoSource, size: (u32, u32), fps: u32, sink: Arc<dyn SessionSink>) -> anyhow::Result<CaptureSource> {
        if src.kind == SourceKind::Capture && src.device.is_empty() {
            anyhow::bail!("Pick your capture card first");
        }
        let stop = Arc::new(AtomicBool::new(false));
        let mut children = Vec::new();
        let mut threads = Vec::new();

        let args = video_args(src, size, fps);
        sink.log(LogLevel::Info, &format!("Capturing {}", describe(src)));
        let mut v = command(ffmpeg).args(&args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
        let out = v.stdout.take().unwrap();
        let err = v.stderr.take().unwrap();
        children.push(v);
        {
            let (sink, stop) = (sink.clone(), stop.clone());
            threads.push(std::thread::spawn(move || video_thread(out, err, sink, stop)));
        }

        sink.audio_format(2, RATE);
        let mut sound = false;
        if !src.audio.is_empty() {
            match command(ffmpeg).args(audio_args(&src.audio)).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn() {
                Ok(mut a) => {
                    let out = a.stdout.take().unwrap();
                    children.push(a);
                    let (sink, stop) = (sink.clone(), stop.clone());
                    threads.push(std::thread::spawn(move || audio_thread(out, sink, stop)));
                    sound = true;
                }
                Err(e) => sink.log(LogLevel::Warning, &format!("Couldn't open the sound device: {e}")),
            }
        }
        if !sound {
            // Streams and recordings need audio to keep going (their muxer
            // waits for it), and the mic is mixed into it: silence it is.
            let (sink, stop) = (sink.clone(), stop.clone());
            threads.push(std::thread::spawn(move || silence_thread(sink, stop)));
        }
        Ok(CaptureSource { children, threads, stop })
    }
}

impl Drop for CaptureSource {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for c in &mut self.children {
            let _ = c.kill();
            let _ = c.wait();
        }
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

pub fn describe(src: &VideoSource) -> String {
    match src.kind {
        SourceKind::Console => "the console".into(),
        SourceKind::Capture => format!("“{}”", src.device),
        SourceKind::Screen => format!("screen {}", src.screen + 1),
    }
}

/// Where each access unit starts: at every access unit delimiter (NAL type 9).
fn aud_positions(buf: &[u8], from: usize) -> Vec<usize> {
    let mut v = Vec::new();
    let mut i = from;
    while i + 3 < buf.len() {
        if buf[i] == 0 && buf[i + 1] == 0 && buf[i + 2] == 1 && buf[i + 3] & 0x1F == 9 {
            // Include a leading zero of a 4-byte start code.
            v.push(if i > 0 && buf[i - 1] == 0 { i - 1 } else { i });
            i += 4;
        } else {
            i += 1;
        }
    }
    v
}

fn video_thread(mut out: impl Read, err: impl Read + Send + 'static, sink: Arc<dyn SessionSink>, stop: Arc<AtomicBool>) {
    let errors = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = std::io::BufReader::new(err).read_to_string(&mut s);
        s
    });
    let mut buf: Vec<u8> = Vec::with_capacity(1 << 20);
    let mut chunk = vec![0u8; 1 << 16];
    let mut scanned = 0;
    let mut started = false;
    let mut synced = false;
    loop {
        let n = match out.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        buf.extend_from_slice(&chunk[..n]);
        // Hand on every complete access unit (from one delimiter to the
        // next); anything before the first delimiter is dropped.
        let starts = aud_positions(&buf, scanned);
        let mut used = 0;
        for &s in &starts {
            if synced && s > used {
                if !started {
                    started = true;
                    sink.event(SessionEvent::Connected);
                }
                sink.video(&buf[used..s], 0);
            }
            synced = true;
            used = s;
        }
        if !synced {
            used = buf.len().saturating_sub(4);
        }
        buf.drain(..used);
        // The first delimiter left is at 0 (already seen): look after it.
        scanned = if synced { 1 } else { 0 };
        if buf.len() > 16 << 20 {
            buf.clear(); // no delimiters: not what was asked for
            scanned = 0;
        }
    }
    let why = errors.join().unwrap_or_default();
    if !stop.load(Ordering::Relaxed) {
        let reason = why.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("The capture stopped").trim().to_string();
        sink.log(LogLevel::Error, &format!("Capture ended: {}", why.trim()));
        sink.event(SessionEvent::Quit { error: true, reason: friendly(&reason) });
    }
}

/// ffmpeg's last words, said for people.
fn friendly(reason: &str) -> String {
    let r = reason.to_ascii_lowercase();
    if r.contains("could not find video device") || r.contains("i/o error") || r.contains("no such") {
        "The capture card isn't there. Check it's plugged in, then try again.".into()
    } else if r.contains("could not run graph") || r.contains("busy") || r.contains("in use") {
        "The capture card is busy. Close other apps using it (OBS, its own app) and try again.".into()
    } else if r.contains("ddagrab") || r.contains("dxgi") || r.contains("duplicat") {
        "Couldn't capture that screen. Pick another screen number.".into()
    } else {
        reason.to_string()
    }
}

/// 10 ms of silence every 10 ms.
fn silence_thread(sink: Arc<dyn SessionSink>, stop: Arc<AtomicBool>) {
    let pcm = vec![0i16; (RATE / 100 * 2) as usize];
    let t0 = std::time::Instant::now();
    let mut sent: u32 = 0;
    while !stop.load(Ordering::Relaxed) {
        let due = (t0.elapsed().as_millis() / 10) as u32;
        while sent < due {
            sink.audio(&pcm);
            sent += 1;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

fn audio_thread(mut out: impl Read, sink: Arc<dyn SessionSink>, stop: Arc<AtomicBool>) {
    // 10 ms of stereo 16-bit.
    let mut bytes = vec![0u8; (RATE / 100 * 2 * 2) as usize];
    let mut pcm = vec![0i16; bytes.len() / 2];
    while !stop.load(Ordering::Relaxed) && out.read_exact(&mut bytes).is_ok() {
        for (i, s) in bytes.chunks_exact(2).enumerate() {
            pcm[i] = i16::from_le_bytes([s[0], s[1]]);
        }
        sink.audio(&pcm);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Got {
        frames: Mutex<Vec<Vec<u8>>>,
        events: Mutex<Vec<String>>,
        audio: Mutex<usize>,
    }

    impl SessionSink for Got {
        fn log(&self, _: LogLevel, m: &str) {
            eprintln!("{m}");
        }
        fn video(&self, annexb: &[u8], _: i32) -> bool {
            self.frames.lock().unwrap().push(annexb.to_vec());
            false
        }
        fn audio_format(&self, _: u32, _: u32) {}
        fn audio(&self, pcm: &[i16]) {
            *self.audio.lock().unwrap() += pcm.len();
        }
        fn event(&self, e: SessionEvent) {
            self.events.lock().unwrap().push(format!("{e:?}"));
        }
    }

    #[test]
    fn access_units_split_at_delimiters() {
        let s = [0, 0, 0, 1, 9, 0xF0, 0, 0, 1, 0x65, 1, 2, 0, 0, 0, 1, 9, 0xF0, 0, 0, 1, 0x41, 3];
        assert_eq!(aud_positions(&s, 0), vec![0, 12]);
    }

    /// Screen capture end to end: real pictures come out as H.264 frames.
    /// Needs ffmpeg and a screen. `cargo test -- --ignored screen_capture`
    #[test]
    #[ignore]
    fn screen_capture_gives_frames() {
        let ffmpeg = crate::streamer::find_ffmpeg("").expect("ffmpeg");
        let got = Arc::new(Got::default());
        let src = VideoSource { kind: SourceKind::Screen, ..Default::default() };
        let c = CaptureSource::start(&ffmpeg, &src, (1280, 720), 30, got.clone()).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(4));
        drop(c);
        let frames = got.frames.lock().unwrap();
        assert!(frames.len() > 60, "{} frames; events {:?}", frames.len(), got.events.lock().unwrap());
        assert_eq!(crate::h264::sps_resolution(&frames[0]), Some((1280, 720)));
        assert_eq!(got.events.lock().unwrap().as_slice(), ["Connected"]);
        // No sound device: silence keeps the audio going (~4 s of it).
        let samples = *got.audio.lock().unwrap();
        assert!((300_000..450_000).contains(&samples), "{samples}");
    }
}
