//! Hearing the stream in your headphones: the mix (or parts of it) played on
//! one of this computer's sound devices.

use crate::capture::Stems;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

const RATE: f64 = 48_000.0;
/// Sound kept waiting, so uneven arrival leaves no gaps (stereo pairs).
const WAITING: usize = 48 * 60;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MonitorSettings {
    pub on: bool,
    /// The device's id (empty = the computer's usual one) and name.
    pub device: String,
    pub device_name: String,
    pub volume: f32,
    /// What's heard.
    pub game: bool,
    pub voice: bool,
    pub other: bool,
}

impl Default for MonitorSettings {
    fn default() -> Self {
        // Not your own voice: hearing it late is hard to talk over.
        MonitorSettings { on: false, device: String::new(), device_name: String::new(), volume: 1.0, game: true, voice: false, other: true }
    }
}

/// Where the sound for the headphones goes. Always there; takes nothing
/// while monitoring is off.
#[derive(Default)]
pub struct Feed {
    on: AtomicBool,
    settings: Mutex<MonitorSettings>,
    /// 48 kHz stereo pairs.
    buf: Mutex<VecDeque<[f32; 2]>>,
}

impl Feed {
    pub fn on(&self) -> bool {
        self.on.load(Ordering::Relaxed)
    }

    /// Sound on its way to viewers: the mix, and its parts.
    pub fn push(&self, mix: &[i16], st: &Stems) {
        if !self.on() {
            return;
        }
        let s = self.settings.lock().unwrap().clone();
        if s.game && s.voice && s.other {
            return self.add(mix.iter().map(|v| *v as f32));
        }
        let part = |on: bool, p: &[i16], i: usize| if on { p.get(i).copied().unwrap_or(0) as f32 } else { 0.0 };
        self.add((0..mix.len()).map(|i| part(s.game, &st.game, i) + part(s.voice, &st.voice, i) + part(s.other, &st.other, i)));
    }

    /// Clips and music while no console is connected.
    pub fn push_files(&self, pcm: &[f32]) {
        if self.on() && self.settings.lock().unwrap().other {
            self.add(pcm.iter().copied());
        }
    }

    fn add(&self, mut pcm: impl Iterator<Item = f32>) {
        let mut b = self.buf.lock().unwrap();
        while let (Some(l), Some(r)) = (pcm.next(), pcm.next()) {
            b.push_back([l / 32768.0, r / 32768.0]);
        }
        // Too much waiting (the device stopped for a moment): catch up.
        if b.len() > WAITING * 5 {
            let extra = b.len() - WAITING;
            b.drain(..extra);
        }
    }
}

/// Takes the feed at the device's own rate. The computer's and the console's
/// clocks differ a little, so it plays a touch faster or slower to keep the
/// same amount waiting.
struct Player {
    feed: Arc<Feed>,
    step: f64,
    /// Between `a` and `b`, how far.
    at: f64,
    a: [f32; 2],
    b: [f32; 2],
    playing: bool,
    volume: f32,
}

impl Player {
    fn new(feed: Arc<Feed>, rate: u32) -> Player {
        Player { feed, step: RATE / rate as f64, at: 0.0, a: [0.0; 2], b: [0.0; 2], playing: false, volume: 0.0 }
    }

    fn fill<T: SizedSample + FromSample<f32>>(&mut self, out: &mut [T], channels: usize) {
        let feed = self.feed.clone();
        let volume = feed.settings.lock().unwrap().volume;
        let mut b = feed.buf.lock().unwrap();
        let frames = (out.len() / channels.max(1)).max(1);
        // Starts (again) once enough waits.
        if !self.playing && b.len() >= WAITING.max(frames * 3 / 2) {
            self.playing = true;
        }
        let off = (b.len() as f64 / WAITING as f64 - 1.0).clamp(-1.0, 1.0);
        let step = self.step * (1.0 + off * 0.004);
        for f in out.chunks_mut(channels.max(1)) {
            self.volume += (volume - self.volume) * 0.002;
            let mut s = [0.0; 2];
            if self.playing {
                while self.at >= 1.0 {
                    self.at -= 1.0;
                    self.a = self.b;
                    self.b = b.pop_front().unwrap_or_else(|| {
                        self.playing = false;
                        [0.0; 2]
                    });
                }
                let t = self.at as f32;
                s = [0, 1].map(|c| (self.a[c] + (self.b[c] - self.a[c]) * t) * self.volume);
                self.at += step;
            }
            for (c, o) in f.iter_mut().enumerate() {
                let v = match (channels, c) {
                    (1, _) => (s[0] + s[1]) / 2.0,
                    (_, 0 | 1) => s[c],
                    _ => 0.0,
                };
                *o = T::from_sample(v.clamp(-1.0, 1.0));
            }
        }
    }
}

/// This computer's playback devices: (id, name).
pub fn devices() -> Vec<(String, String)> {
    let Ok(list) = cpal::default_host().output_devices() else { return Vec::new() };
    list.filter_map(|d| Some((d.id().ok()?.to_string(), d.to_string()))).collect()
}

/// Plays the feed on the chosen device, for as long as it's kept.
struct Playing {
    device: String,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Playing {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[derive(Default)]
pub struct Monitor {
    pub feed: Arc<Feed>,
    playing: Option<Playing>,
    error: Arc<Mutex<Option<String>>>,
    list: Arc<Mutex<Option<Vec<(String, String)>>>>,
}

impl Monitor {
    pub fn new(feed: Arc<Feed>) -> Monitor {
        Monitor { feed, ..Default::default() }
    }

    /// Follows the settings. Called every UI frame.
    pub fn sync(&mut self, s: &MonitorSettings) {
        {
            let mut have = self.feed.settings.lock().unwrap();
            if *have != *s {
                *have = s.clone();
            }
        }
        if self.playing.as_ref().map(|p| &p.device) == s.on.then_some(&s.device) {
            return;
        }
        self.playing = None;
        self.feed.on.store(false, Ordering::Relaxed);
        self.feed.buf.lock().unwrap().clear();
        *self.error.lock().unwrap() = None;
        if s.on {
            let stop = Arc::new(AtomicBool::new(false));
            let (feed, error, device, halt) = (self.feed.clone(), self.error.clone(), s.device.clone(), stop.clone());
            let thread = std::thread::spawn(move || run(&feed, &device, &halt, &error));
            self.playing = Some(Playing { device: s.device.clone(), stop, thread: Some(thread) });
        }
    }

    pub fn error(&self) -> Option<String> {
        self.error.lock().unwrap().clone()
    }

    /// The devices to pick from (None while they're being looked up).
    pub fn devices(&self) -> Option<Vec<(String, String)>> {
        self.list.lock().unwrap().clone()
    }

    pub fn refresh(&self) {
        let list = self.list.clone();
        std::thread::spawn(move || {
            let l = devices();
            *list.lock().unwrap() = Some(l);
        });
    }
}

/// Keeps the device playing; when it goes away, tries again until it's back.
fn run(feed: &Arc<Feed>, device: &str, stop: &AtomicBool, error: &Mutex<Option<String>>) {
    while !stop.load(Ordering::Relaxed) {
        let broken = Arc::new(AtomicBool::new(false));
        match open(feed, device, &broken) {
            Ok(stream) => {
                *error.lock().unwrap() = None;
                feed.on.store(true, Ordering::Relaxed);
                while !stop.load(Ordering::Relaxed) && !broken.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(50));
                }
                feed.on.store(false, Ordering::Relaxed);
                drop(stream);
                feed.buf.lock().unwrap().clear();
            }
            Err(e) => *error.lock().unwrap() = Some(e),
        }
        for _ in 0..20 {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn open(feed: &Arc<Feed>, device: &str, broken: &Arc<AtomicBool>) -> Result<cpal::Stream, String> {
    let host = cpal::default_host();
    let dev = if device.is_empty() {
        host.default_output_device().ok_or("This computer has no sound device.")?
    } else {
        device.parse().ok().and_then(|id| host.device_by_id(&id)).ok_or("These headphones aren't connected. Trying again…")?
    };
    let conf = dev.default_output_config().map_err(|e| format!("Couldn't use this device: {e}"))?;
    let stream = match conf.sample_format() {
        SampleFormat::F32 => build::<f32>(&dev, conf.into(), feed, broken),
        SampleFormat::I16 => build::<i16>(&dev, conf.into(), feed, broken),
        SampleFormat::I32 => build::<i32>(&dev, conf.into(), feed, broken),
        SampleFormat::U16 => build::<u16>(&dev, conf.into(), feed, broken),
        f => return Err(format!("This device's sound format ({f}) isn't supported.")),
    }?;
    stream.play().map_err(|e| format!("Couldn't play on this device: {e}"))?;
    Ok(stream)
}

fn build<T: SizedSample + FromSample<f32> + Send + 'static>(dev: &cpal::Device, conf: cpal::StreamConfig, feed: &Arc<Feed>, broken: &Arc<AtomicBool>) -> Result<cpal::Stream, String> {
    let channels = conf.channels as usize;
    let mut p = Player::new(feed.clone(), conf.sample_rate);
    let broken = broken.clone();
    dev.build_output_stream(
        conf,
        move |out: &mut [T], _: &cpal::OutputCallbackInfo| p.fill(out, channels),
        move |e| {
            use cpal::ErrorKind::*;
            if !matches!(e.kind(), DeviceChanged | Xrun | RealtimeDenied) {
                broken.store(true, Ordering::Relaxed);
            }
        },
        None,
    )
    .map_err(|e| format!("Couldn't use this device: {e}"))
}

/// A captured sound that would hear the headphones' own: viewers would get
/// everything twice, or an echo that builds up.
pub fn loops(input: &str, output: &str) -> bool {
    let (i, o) = (input.to_lowercase(), output.to_lowercase());
    // These hear whatever this computer plays.
    if ["stereo mix", "what u hear", "wave out", "loopback"].iter().any(|n| i.contains(n)) {
        return true;
    }
    // A virtual cable passes on only what's played into it.
    ["cable", "blackhole", "voicemeeter"].iter().any(|n| i.contains(n) && o.contains(n))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spots_loops() {
        assert!(loops("Stereo Mix (Realtek(R) Audio)", "Headphones (USB)"));
        assert!(loops("CABLE Output (VB-Audio Virtual Cable)", "CABLE Input (VB-Audio Virtual Cable)"));
        assert!(!loops("CABLE Output (VB-Audio Virtual Cable)", "Headphones (USB)"));
        assert!(!loops("Microphone (USB)", "Speakers (USB)"));
    }

    /// Plays what's chosen without gaps, at the device's rate, keeping a
    /// steady amount waiting though the clocks differ.
    #[test]
    fn keeps_up_with_the_device() {
        let feed = Arc::new(Feed::default());
        feed.on.store(true, Ordering::Relaxed);
        *feed.settings.lock().unwrap() = MonitorSettings { on: true, voice: false, ..Default::default() };
        let mut p = Player::new(feed.clone(), 44_100);
        let (n, tone) = (960usize, |k: usize, hz: f32| ((k as f32 / 48_000.0 * hz * std::f32::consts::TAU).sin() * 8000.0) as i16);
        let mut heard = Vec::new();
        let mut lens = Vec::new();
        for c in 0..3000usize {
            let part = |hz: f32| -> Vec<i16> { (0..n).map(|i| tone(c * 480 + i / 2, hz)).collect() };
            // Your voice is loud here, and mustn't be heard.
            let st = Stems { game: part(441.0), voice: vec![20_000; n], other: vec![0; n] };
            feed.push(&vec![0; n], &st);
            // The device runs 0.1% fast.
            let mut out = vec![0f32; (441.0 * 1.001) as usize / 2 * 2 * 2 + 2 * (c % 2)];
            p.fill(&mut out, 2);
            heard.extend(out.chunks_exact(2).map(|f| f[0]));
            lens.push(feed.buf.lock().unwrap().len());
        }
        let late = &heard[heard.len() / 2..];
        let peak = late.iter().fold(0f32, |m, v| m.max(v.abs()));
        assert!((0.22..0.27).contains(&peak), "{peak}");
        // No jumps: a 441 Hz tone moves at most 6.3% of its peak a sample.
        let jump = late.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0f32, f32::max);
        assert!(jump < 0.02, "{jump}");
        let tail = &lens[2000..];
        assert!(tail.iter().all(|l| (1500..5000).contains(l)), "{:?}..{:?}", tail.iter().min(), tail.iter().max());
    }

    /// On this computer's real sound device: a quiet tone goes in, and what
    /// the device plays is listened to.
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn plays_on_the_real_device() {
        eprintln!("{:#?}", devices().iter().map(|d| &d.1).collect::<Vec<_>>());
        let dev = cpal::default_host().default_output_device().unwrap();
        let conf = dev.default_output_config().unwrap();
        let (rate, ch) = (conf.sample_rate() as f64, conf.channels() as usize);
        assert_eq!(conf.sample_format(), SampleFormat::F32);
        let got = Arc::new(Mutex::new(Vec::<f32>::new()));
        let g = got.clone();
        // Capturing an output device hears what it plays.
        let ear = dev.build_input_stream(conf.into(), move |d: &[f32], _: &cpal::InputCallbackInfo| g.lock().unwrap().extend(d.iter().step_by(ch)), |e| eprintln!("{e}"), None).unwrap();
        ear.play().unwrap();
        let mut m = Monitor::default();
        m.sync(&MonitorSettings { on: true, volume: 0.02, ..Default::default() });
        let t0 = std::time::Instant::now();
        let mut k = 0usize;
        while t0.elapsed() < Duration::from_secs(3) {
            if (k as u128) < t0.elapsed().as_millis() / 10 {
                let game = (0..960).map(|i| (((k * 480 + i / 2) as f32 / 48_000.0 * 3210.0 * std::f32::consts::TAU).sin() * 16_000.0) as i16).collect();
                m.feed.push(&vec![0; 960], &Stems { game, ..Default::default() });
                k += 1;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(m.error(), None);
        let pcm = got.lock().unwrap().clone();
        let level = |from: f64| {
            let n = (rate * 0.5) as usize;
            let s = &pcm[pcm.len() - n - (from * rate) as usize..][..n];
            let (mut re, mut im) = (0f64, 0f64);
            for (i, v) in s.iter().enumerate() {
                let a = i as f64 * 3210.0 * std::f64::consts::TAU / rate;
                re += *v as f64 * a.cos();
                im += *v as f64 * a.sin();
            }
            re.hypot(im) * 2.0 / n as f64
        };
        let l = level(0.3);
        eprintln!("{:.1} s heard at {rate} Hz, tone at {l:.5} (0.00977 sent)", pcm.len() as f64 / rate);
        assert!((0.005..0.013).contains(&l));
    }
}
