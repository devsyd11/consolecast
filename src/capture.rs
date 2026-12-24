//! Webcam and microphone, read through ffmpeg's DirectShow input (Windows)
//! or AVFoundation input (macOS).
//!
//! The webcam comes back as raw RGBA at exactly the size of the frame's
//! camera window; the microphone as 48 kHz stereo PCM, which is mixed into
//! the console's game audio (`MicBus::mix`) before it goes to each platform.

use crate::media::Bank;
use crate::transition::Glide;
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// The id of the built-in test picture (for trying frames without a webcam).
pub const TEST_CAMERA: &str = "lavfi:testsrc2";

pub fn command(ffmpeg: &Path) -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(ffmpeg);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    c
}

#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    /// What the user sees.
    pub name: String,
    /// What ffmpeg is given after `video=` / `audio=`.
    pub id: String,
}

#[derive(Clone, Debug, Default)]
pub struct Devices {
    pub cameras: Vec<Device>,
    pub mics: Vec<Device>,
}

/// ffmpeg's capture input on this system.
const INPUT: &str = if cfg!(target_os = "macos") { "avfoundation" } else { "dshow" };

/// Asks ffmpeg for the computer's cameras and microphones.
pub fn list_devices(ffmpeg: &Path) -> Devices {
    let dummy = if cfg!(target_os = "macos") { "" } else { "dummy" };
    let out = command(ffmpeg)
        .args(["-hide_banner", "-list_devices", "true", "-f", INPUT, "-i", dummy])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .output();
    let parse = if cfg!(target_os = "macos") { parse_avfoundation_devices } else { parse_devices };
    let mut d = out
        .map(|o| parse(&String::from_utf8_lossy(&o.stderr)))
        .unwrap_or_default();
    d.cameras.push(Device {
        name: "Test picture (no webcam needed)".into(),
        id: TEST_CAMERA.into(),
    });
    d
}

/// Reads ffmpeg's dshow device list:
/// `[dshow @ 0x..] "Name" (video)` then `[dshow @ 0x..]   Alternative name "@device_..."`.
pub fn parse_devices(text: &str) -> Devices {
    let mut d = Devices::default();
    let mut last: Option<(bool, usize)> = None; // (is_camera, index)
    for line in text.lines() {
        let Some(start) = line.find('"') else {
            continue;
        };
        let Some(end) = line.rfind('"').filter(|e| *e > start) else {
            continue;
        };
        let quoted = &line[start + 1..end];
        let rest = line[end + 1..].trim();
        if line.contains("Alternative name") {
            // Names with ':' or quotes can't go after video=/audio=; use the alternative.
            if let Some((cam, i)) = last {
                let list = if cam { &mut d.cameras } else { &mut d.mics };
                if list[i].id.contains(':') || list[i].id.contains('"') {
                    list[i].id = quoted.to_string();
                }
            }
            continue;
        }
        let cam = match rest {
            "(video)" | "(none)" => true,
            "(audio)" => false,
            _ => continue,
        };
        let list = if cam { &mut d.cameras } else { &mut d.mics };
        list.push(Device {
            name: quoted.to_string(),
            id: quoted.to_string(),
        });
        last = Some((cam, list.len() - 1));
    }
    d
}

/// Reads ffmpeg's AVFoundation device list:
/// `[AVFoundation indev @ 0x..] AVFoundation video devices:` then
/// `[AVFoundation indev @ 0x..] [0] MacBook Pro Camera`, and the same for audio.
/// Screen capture entries are left out. The id is the name (stable when
/// devices are plugged in or out), or the index when the name has a ':'.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn parse_avfoundation_devices(text: &str) -> Devices {
    let mut d = Devices::default();
    let mut cam = None;
    for line in text.lines() {
        if line.contains("AVFoundation video devices:") {
            cam = Some(true);
            continue;
        }
        if line.contains("AVFoundation audio devices:") {
            cam = Some(false);
            continue;
        }
        let Some(is_cam) = cam else { continue };
        let Some(rest) = line.split_once("] [").map(|(_, r)| r) else { continue };
        let Some((index, name)) = rest.split_once("] ") else { continue };
        if index.parse::<u32>().is_err() || name.trim().is_empty() {
            continue;
        }
        let name = name.trim();
        if is_cam && name.starts_with("Capture screen") {
            continue;
        }
        let id = if name.contains(':') { index.to_string() } else { name.to_string() };
        let list = if is_cam { &mut d.cameras } else { &mut d.mics };
        list.push(Device { name: name.to_string(), id });
    }
    d
}

/// The latest webcam picture.
#[derive(Default)]
pub struct CamFrame {
    pub seq: u64,
    pub w: u32,
    pub h: u32,
    pub rgba: Vec<u8>,
}

/// A running ffmpeg reading one webcam.
pub struct Camera {
    child: Child,
    threads: Vec<JoinHandle<()>>,
    pub frame: Arc<Mutex<CamFrame>>,
    /// ffmpeg's last error lines once it stops.
    pub error: Arc<Mutex<Option<String>>>,
    pub size: (u32, u32),
    pub device: String,
}

impl Camera {
    /// Opens `device` and delivers 30 fps pictures of exactly `w`×`h`
    /// (cropped to fill, never stretched).
    pub fn start(ffmpeg: &Path, device: &str, w: u32, h: u32) -> anyhow::Result<Camera> {
        let mut c = command(ffmpeg);
        c.args(["-hide_banner", "-loglevel", "error"]);
        if device == TEST_CAMERA {
            c.args(["-re", "-f", "lavfi", "-i", "testsrc2=s=1280x720:r=30"]);
        } else {
            if cfg!(target_os = "macos") {
                c.args(["-f", "avfoundation", "-framerate", "30", "-i"]).arg(format!("{device}:none"));
            } else {
                c.args(["-f", "dshow", "-rtbufsize", "64M", "-i"])
                    .arg(format!("video={device}"));
            }
        }
        c.args(["-an", "-vf"])
            .arg(format!("fps=30,scale={w}:{h}:force_original_aspect_ratio=increase:flags=bicubic,crop={w}:{h}"))
            .args(["-pix_fmt", "rgba", "-f", "rawvideo", "pipe:1"]);
        let mut child = c
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let frame = Arc::new(Mutex::new(CamFrame::default()));
        let error = Arc::new(Mutex::new(None));
        let mut stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let f2 = frame.clone();
        let reader = std::thread::spawn(move || {
            let mut buf = vec![0u8; (w * h * 4) as usize];
            while stdout.read_exact(&mut buf).is_ok() {
                let mut f = f2.lock().unwrap();
                std::mem::swap(&mut f.rgba, &mut buf);
                f.w = w;
                f.h = h;
                f.seq += 1;
                if buf.len() != (w * h * 4) as usize {
                    buf = vec![0u8; (w * h * 4) as usize];
                }
            }
        });
        let e2 = error.clone();
        let errs = std::thread::spawn(move || *e2.lock().unwrap() = Some(last_lines(stderr)));
        Ok(Camera {
            child,
            threads: vec![reader, errs],
            frame,
            error,
            size: (w, h),
            device: device.to_string(),
        })
    }

    /// Why the camera stopped, if it did.
    pub fn failed(&self) -> Option<String> {
        self.error.lock().unwrap().clone()
    }
}

impl Drop for Camera {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

pub fn last_lines(stderr: impl Read) -> String {
    let mut lines: VecDeque<String> = VecDeque::new();
    for l in BufReader::new(stderr).lines().map_while(Result::ok) {
        if !l.trim().is_empty() {
            lines.push_back(l.trim().to_string());
            if lines.len() > 3 {
                lines.pop_front();
            }
        }
    }
    let s = lines.into_iter().collect::<Vec<_>>().join("\n");
    if s.is_empty() {
        "The device stopped sending.".into()
    } else {
        s
    }
}

/// A plain explanation of why a webcam or mic didn't open.
pub fn friendly_device_error(what: &str, ffmpeg_lines: &str) -> String {
    let l = ffmpeg_lines.to_ascii_lowercase();
    if l.contains("could not run graph")
        || l.contains("i/o error")
        || l.contains("device already in use")
    {
        format!(
            "The {what} is busy. Close other apps using it (Discord, OBS, Teams) and try again."
        )
    } else if l.contains("could not find") || l.contains("no such") || l.contains("not found") {
        format!("The {what} isn't connected. Plug it in or pick another one.")
    } else if l.contains("permission") || l.contains("access is denied") || l.contains("not authorized") {
        if cfg!(target_os = "macos") {
            format!(
                "macOS blocked the {what}. Allow ConsoleCast in System Settings → Privacy & Security → Camera / Microphone."
            )
        } else {
            format!("Windows blocked the {what}. Allow it in Settings → Privacy → Camera / Microphone.")
        }
    } else {
        format!(
            "The {what} stopped: {}",
            ffmpeg_lines.lines().last().unwrap_or("")
        )
    }
}

// ------------------------------------------------------------------ mic

/// Settings the mixer reads on the audio thread.
#[derive(Clone, Copy)]
pub struct MixSettings {
    pub volume: f32,
    pub game_volume: f32,
    pub duck: bool,
    pub delay_ms: u32,
}

/// The parts of a mix, each as loud as in it.
#[derive(Default)]
pub struct Stems {
    pub game: Vec<i16>,
    pub voice: Vec<i16>,
    /// Other sounds, clips, music, videos and alerts.
    pub other: Vec<i16>,
}

/// Microphone samples waiting to be mixed into the game audio.
pub struct MicBus {
    /// Interleaved 48 kHz stereo.
    buf: Mutex<VecDeque<i16>>,
    /// A microphone is running (mixing happens only then).
    pub active: AtomicBool,
    pub muted: AtomicBool,
    settings: Mutex<MixSettings>,
    duck_gain: Mutex<f32>,
    /// The game's volume in the scene on the stream (1, or 0 in a scene
    /// that mutes it), and where the last mix left it.
    pub scene_gain: Glide,
    scene_was: Mutex<f32>,
    /// Peak level since the UI last looked (f32 bits, 0..1).
    peak: AtomicU32,
    /// Smoothed level for the talking glow (f32 bits, 0..1).
    level: AtomicU32,
    warned_format: AtomicBool,
    /// Other sounds (desktop audio, Discord…), each read into its own bus
    /// and mixed in at its own volume after the same voice delay.
    pub aux: Mutex<Vec<Arc<MicBus>>>,
    /// Sound and video files playing.
    pub files: OnceLock<Arc<Bank>>,
}

const RATE: usize = 48_000;
const MAX_BUFFER: usize = RATE * 2; // 1 s of stereo

impl Default for MicBus {
    fn default() -> Self {
        MicBus {
            buf: Mutex::new(VecDeque::new()),
            active: AtomicBool::new(false),
            muted: AtomicBool::new(false),
            settings: Mutex::new(MixSettings {
                volume: 1.0,
                game_volume: 1.0,
                duck: false,
                delay_ms: 120,
            }),
            duck_gain: Mutex::new(1.0),
            scene_gain: Glide::new(1.0),
            scene_was: Mutex::new(1.0),
            peak: AtomicU32::new(0),
            level: AtomicU32::new(0),
            warned_format: AtomicBool::new(false),
            aux: Mutex::new(Vec::new()),
            files: OnceLock::new(),
        }
    }
}

impl MicBus {
    pub fn set(&self, s: MixSettings) {
        *self.settings.lock().unwrap() = s;
    }

    fn push(&self, pcm: &[i16]) {
        let peak = pcm.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0) as f32 / 32768.0;
        let peak = if self.muted.load(Ordering::Relaxed) {
            0.0
        } else {
            peak
        };
        if peak > f32::from_bits(self.peak.load(Ordering::Relaxed)) {
            self.peak.store(peak.to_bits(), Ordering::Relaxed);
        }
        let prev = f32::from_bits(self.level.load(Ordering::Relaxed));
        let lvl = if peak > prev {
            prev + (peak - prev) * 0.6
        } else {
            prev * 0.85
        };
        self.level.store(lvl.to_bits(), Ordering::Relaxed);
        let mut b = self.buf.lock().unwrap();
        b.extend(pcm.iter().copied());
        while b.len() > MAX_BUFFER {
            b.pop_front();
        }
    }

    pub fn take_peak(&self) -> f32 {
        f32::from_bits(self.peak.swap(0, Ordering::Relaxed))
    }

    /// 0..1, follows your voice (for the frame glow).
    pub fn level(&self) -> f32 {
        f32::from_bits(self.level.load(Ordering::Relaxed))
    }

    pub fn clear(&self) {
        self.buf.lock().unwrap().clear();
        self.level.store(0, Ordering::Relaxed);
    }

    /// The game audio with the microphone mixed in (and the game volume
    /// applied). `fmt` is the console's (channels, rate); the microphone is
    /// only mixed into 48 kHz stereo, which is what consoles send.
    /// `stems` gets each part on its own too.
    pub fn mix(&self, game: &[i16], fmt: (u32, u32), stems: Option<&mut Stems>) -> Option<Vec<i16>> {
        let s = *self.settings.lock().unwrap();
        let active = self.active.load(Ordering::Relaxed);
        let aux: Vec<Arc<MicBus>> =
            self.aux.lock().unwrap().iter().filter(|a| a.active.load(Ordering::Relaxed)).cloned().collect();
        // The scene's volume glides across the chunk, so it never clicks.
        let scene = self.scene_gain.now();
        let was = std::mem::replace(&mut *self.scene_was.lock().unwrap(), scene);
        if stems.is_none() && !active && aux.is_empty() && (s.game_volume - 1.0).abs() < 0.001 && was == 1.0 && scene == 1.0 && self.files.get().is_none_or(|f| f.idle()) {
            return None;
        }
        let fits = fmt == (2, RATE as u32);
        if active && !fits && !self.warned_format.swap(true, Ordering::Relaxed) {
            eprintln!("console audio is {fmt:?}; the microphone is only mixed into 48 kHz stereo");
        }
        let n = game.len();
        let mut mic: Vec<i16> = Vec::new();
        if active && fits {
            let delay = (s.delay_ms as usize * RATE / 1000) * 2;
            let mut b = self.buf.lock().unwrap();
            // Keep about `delay` samples queued: drop extra (clock drift),
            // wait while there's too little.
            if b.len() > delay + n + RATE / 5 {
                let extra = b.len() - (delay + n);
                b.drain(..extra);
            }
            if b.len() >= delay + n {
                mic = b.drain(..n).collect();
            }
        }
        let muted = self.muted.load(Ordering::Relaxed);
        let talking = !mic.is_empty()
            && !muted
            && mic.iter().map(|v| v.unsigned_abs()).max().unwrap_or(0) as f32 / 32768.0 * s.volume
                > 0.06;
        let mut duck = self.duck_gain.lock().unwrap();
        let target = if talking { 0.45 } else { 1.0 };
        // Fast down (~30 ms), slow back up (~400 ms), per 10 ms chunk.
        *duck += (target - *duck) * if target < *duck { 0.35 } else { 0.03 };
        let voice_duck = *duck;
        let gg = s.game_volume * if s.duck { voice_duck } else { 1.0 };
        let mv = if muted { 0.0 } else { s.volume };
        drop(duck);
        let mut out: Vec<i16> = game
            .iter()
            .enumerate()
            .map(|(i, g)| {
                let m = mic.get(i).copied().unwrap_or(0) as f32 * mv;
                let sg = was + (scene - was) * (i as f32 / n as f32);
                (*g as f32 * gg * sg + m).clamp(-32768.0, 32767.0) as i16
            })
            .collect();
        let mut other = vec![0i16; if fits { n } else { 0 }];
        if fits {
            for a in &aux {
                a.add_into(&mut other, s.delay_ms);
            }
            if let Some(f) = self.files.get().and_then(|f| f.pull(n, voice_duck)) {
                for (o, x) in other.iter_mut().zip(f) {
                    *o = (*o as f32 + x).clamp(-32768.0, 32767.0) as i16;
                }
            }
            for (o, x) in out.iter_mut().zip(&other) {
                *o = o.saturating_add(*x);
            }
        }
        if let Some(st) = stems {
            // (The game not turned down under your voice: that can be done
            // when editing.)
            st.game = game.iter().enumerate().map(|(i, g)| (*g as f32 * s.game_volume * (was + (scene - was) * (i as f32 / n as f32))).clamp(-32768.0, 32767.0) as i16).collect();
            st.voice = mic.iter().map(|m| (*m as f32 * mv).clamp(-32768.0, 32767.0) as i16).collect();
            st.voice.resize(n, 0);
            st.other = other;
            st.other.resize(n, 0);
        }
        Some(out)
    }

    /// Mixes this (other) sound into `out` at its own volume, `delay_ms`
    /// late like the voice. Waits (adds nothing) until enough is queued.
    fn add_into(&self, out: &mut [i16], delay_ms: u32) {
        let s = *self.settings.lock().unwrap();
        let n = out.len();
        // At least 40 ms queued, so uneven arrival never leaves gaps.
        let delay = ((delay_ms.max(40)) as usize * RATE / 1000) * 2;
        let mut b = self.buf.lock().unwrap();
        if b.len() > delay + n + RATE / 5 {
            let extra = b.len() - (delay + n);
            b.drain(..extra);
        }
        if b.len() < delay + n {
            return;
        }
        let v = if self.muted.load(Ordering::Relaxed) { 0.0 } else { s.volume };
        for (o, x) in out.iter_mut().zip(b.drain(..n)) {
            *o = (*o as f32 + x as f32 * v).clamp(-32768.0, 32767.0) as i16;
        }
    }
}

/// A running ffmpeg reading one microphone into a `MicBus`.
pub struct Mic {
    child: Child,
    threads: Vec<JoinHandle<()>>,
    pub error: Arc<Mutex<Option<String>>>,
    pub device: String,
    /// The ffmpeg audio filters it runs with (see `MicSettings::filters`).
    pub filters: String,
}

impl Mic {
    pub fn start(
        ffmpeg: &Path,
        device: &str,
        filters: &str,
        bus: Arc<MicBus>,
    ) -> anyhow::Result<Mic> {
        let mut c = command(ffmpeg);
        c.args(["-hide_banner", "-loglevel", "error"]);
        if cfg!(target_os = "macos") {
            c.args(["-f", "avfoundation", "-i"]).arg(format!(":{device}"));
        } else {
            c.args(["-f", "dshow", "-audio_buffer_size", "20", "-i"]).arg(format!("audio={device}"));
        }
        c.arg("-vn");
        if !filters.is_empty() {
            c.args(["-af", filters]);
        }
        c.args(["-ac", "2", "-ar", "48000", "-f", "s16le", "pipe:1"]);
        let mut child = c
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let error = Arc::new(Mutex::new(None));
        let mut stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        bus.clear();
        let reader = std::thread::spawn(move || {
            let mut buf = [0u8; 1920]; // 10 ms
            let mut pcm = vec![0i16; 960];
            while stdout.read_exact(&mut buf).is_ok() {
                for (i, s) in pcm.iter_mut().enumerate() {
                    *s = i16::from_le_bytes([buf[i * 2], buf[i * 2 + 1]]);
                }
                bus.push(&pcm);
            }
        });
        let e2 = error.clone();
        let errs = std::thread::spawn(move || *e2.lock().unwrap() = Some(last_lines(stderr)));
        Ok(Mic {
            child,
            threads: vec![reader, errs],
            error,
            device: device.to_string(),
            filters: filters.to_string(),
        })
    }

    pub fn failed(&self) -> Option<String> {
        self.error.lock().unwrap().clone()
    }
}

impl Drop for Mic {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_avfoundation_device_list() {
        let text = "[AVFoundation indev @ 0x80f020140] AVFoundation video devices:
[AVFoundation indev @ 0x80f020140] [0] MacBook Pro Camera
[AVFoundation indev @ 0x80f020140] [1] Cam: Studio
[AVFoundation indev @ 0x80f020140] [2] Capture screen 0
[AVFoundation indev @ 0x80f020140] AVFoundation audio devices:
[AVFoundation indev @ 0x80f020140] [0] MacBook Pro Microphone
[in#0 @ 0x80f020000] Error opening input: Input/output error";
        let d = parse_avfoundation_devices(text);
        assert_eq!(d.cameras.len(), 2);
        assert_eq!((d.cameras[0].name.as_str(), d.cameras[0].id.as_str()), ("MacBook Pro Camera", "MacBook Pro Camera"));
        assert_eq!(d.cameras[1].id, "1");
        assert_eq!(d.mics.len(), 1);
        assert_eq!(d.mics[0].id, "MacBook Pro Microphone");
    }

    #[test]
    fn reads_dshow_device_list() {
        let text = r#"[dshow @ 000001] "HD Pro Webcam C920" (video)
[dshow @ 000001]   Alternative name "@device_pnp_\\?\usb#vid_046d"
[dshow @ 000001] "OBS Virtual Camera" (none)
[dshow @ 000001]   Alternative name "@device_sw_{860BB310}"
[dshow @ 000001] "Mic: Studio" (audio)
[dshow @ 000001]   Alternative name "@device_cm_{33D9A762}\wave_{DD9F}"
Error opening input file dummy."#;
        let d = parse_devices(text);
        assert_eq!(d.cameras.len(), 2);
        assert_eq!(
            d.cameras[0],
            Device {
                name: "HD Pro Webcam C920".into(),
                id: "HD Pro Webcam C920".into()
            }
        );
        assert_eq!(d.cameras[1].name, "OBS Virtual Camera");
        assert_eq!(d.mics.len(), 1);
        assert_eq!(d.mics[0].name, "Mic: Studio");
        assert_eq!(
            d.mics[0].id, r"@device_cm_{33D9A762}\wave_{DD9F}",
            "a name with ':' uses the alternative name"
        );
    }

    /// The test picture comes through at exactly the asked size, and so
    /// does a real microphone when `CONSOLECAST_TEST_MIC` names one.
    /// Needs ffmpeg on PATH: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn camera_and_mic_capture() {
        let ffmpeg = crate::streamer::find_ffmpeg("").expect("ffmpeg on PATH");
        let devices = list_devices(&ffmpeg);
        eprintln!("cameras: {:?}\nmics: {:?}", devices.cameras, devices.mics);
        assert!(devices.cameras.iter().any(|d| d.id == TEST_CAMERA));
        let cam = Camera::start(&ffmpeg, TEST_CAMERA, 496, 278).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(2));
        let (seq, w, h, len) = {
            let f = cam.frame.lock().unwrap();
            (f.seq, f.w, f.h, f.rgba.len())
        };
        assert!(cam.failed().is_none(), "{:?}", cam.failed());
        assert!(seq >= 40, "only {seq} pictures in 2 s");
        assert_eq!((w, h, len), (496, 278, 496 * 278 * 4));
        drop(cam);

        let Ok(name) = std::env::var("CONSOLECAST_TEST_MIC") else {
            return;
        };
        let dev = devices
            .mics
            .iter()
            .find(|d| d.name == name)
            .expect("that microphone");
        let bus = Arc::new(MicBus::default());
        let mic = Mic::start(&ffmpeg, &dev.id, "highpass=f=80,afftdn=nf=-25", bus.clone()).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(2));
        assert!(mic.failed().is_none(), "{:?}", mic.failed());
        let queued = bus.buf.lock().unwrap().len();
        eprintln!("mic: {queued} samples queued, peak {:.3}", bus.take_peak());
        assert!(
            queued > 48_000,
            "the microphone sent only {queued} samples in 2 s"
        );
    }

    #[test]
    fn mic_is_delayed_mixed_and_muted() {
        let bus = MicBus::default();
        bus.set(MixSettings {
            volume: 1.0,
            game_volume: 0.5,
            duck: false,
            delay_ms: 10,
        });
        bus.active.store(true, Ordering::Relaxed);
        let game = vec![1000i16; 960];
        // Nothing from the mic yet: game at half volume only.
        assert!(
            bus.mix(&game, (2, 48_000), None)
                .unwrap()
                .iter()
                .all(|s| *s == 500)
        );
        bus.push(&vec![2000i16; 960]);
        // 10 ms delay: 960 samples must stay queued first.
        assert!(
            bus.mix(&game, (2, 48_000), None)
                .unwrap()
                .iter()
                .all(|s| *s == 500)
        );
        bus.push(&vec![2000i16; 960]);
        assert!(
            bus.mix(&game, (2, 48_000), None)
                .unwrap()
                .iter()
                .all(|s| *s == 2500)
        );
        bus.muted.store(true, Ordering::Relaxed);
        bus.push(&vec![2000i16; 960]);
        bus.push(&vec![2000i16; 960]);
        assert!(
            bus.mix(&game, (2, 48_000), None)
                .unwrap()
                .iter()
                .all(|s| *s == 500)
        );
        // Off with full game volume: audio passes untouched.
        bus.active.store(false, Ordering::Relaxed);
        bus.set(MixSettings {
            volume: 1.0,
            game_volume: 1.0,
            duck: false,
            delay_ms: 10,
        });
        assert!(bus.mix(&game, (2, 48_000), None).is_none());
    }
}
