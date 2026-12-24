//! Video and sound files. ffmpeg decodes them; sounds become `Voice`s in the
//! `Bank`, which is mixed into what viewers hear, and videos become pictures
//! the overlay layer draws (see `Videos`), in step with their sound.

use crate::browser::Key;
use crate::capture::{command, last_lines};
use crate::overlays::Img;
use crate::transition::{Glide, Transition};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const RATE: usize = 48_000;
/// Sound decoded ahead (samples; half a second of stereo).
const AHEAD: usize = RATE;
/// Videos play at this many pictures a second (the overlay layer's most).
const VIDEO_FPS: u32 = crate::overlays::SMOOTH_FPS;

/// One sound file playing.
pub struct Voice {
    /// Decoded 48 kHz stereo, waiting.
    buf: Mutex<VecDeque<i16>>,
    /// 0..2, as f32 bits.
    volume: AtomicU32,
    /// Fades it out at the end.
    gain: Glide,
    /// The volume the last mix ended on.
    was: Mutex<f32>,
    /// Stereo samples played so far, and to wait (see `follow`).
    played: AtomicU64,
    wait: AtomicU64,
    /// Turned down while you talk.
    duck: AtomicBool,
    pub paused: AtomicBool,
    ending: AtomicBool,
    eof: AtomicBool,
    done: AtomicBool,
    error: Mutex<Option<String>>,
}

impl Voice {
    /// Starts decoding `path`; `paused` until told otherwise.
    fn start(ffmpeg: &Path, path: &str, volume: f32, looped: bool, duck: bool, paused: bool) -> Arc<Voice> {
        let v = Arc::new(Voice {
            buf: Mutex::new(VecDeque::new()),
            volume: AtomicU32::new(volume.to_bits()),
            gain: Glide::new(1.0),
            was: Mutex::new(volume),
            played: AtomicU64::new(0),
            wait: AtomicU64::new(0),
            duck: AtomicBool::new(duck),
            paused: AtomicBool::new(paused),
            ending: AtomicBool::new(false),
            eof: AtomicBool::new(false),
            done: AtomicBool::new(false),
            error: Mutex::new(None),
        });
        let mut c = command(ffmpeg);
        c.args(["-hide_banner", "-loglevel", "error"]);
        if looped {
            c.args(["-stream_loop", "-1"]);
        }
        // Gaps (a video's sound may be shorter than its picture) are filled.
        c.args(["-i", path, "-map", "0:a:0", "-af", "aresample=48000:async=1:min_hard_comp=0.01:first_pts=0", "-ac", "2", "-f", "s16le", "pipe:1"]);
        c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        match c.spawn() {
            Ok(child) => {
                let v = v.clone();
                std::thread::spawn(move || v.decode(child));
            }
            Err(e) => {
                *v.error.lock().unwrap() = Some(format!("Couldn't start ffmpeg: {e}"));
                v.eof.store(true, Ordering::Relaxed);
            }
        }
        v
    }

    fn decode(&self, mut child: Child) {
        let mut out = child.stdout.take().unwrap();
        let err = child.stderr.take().unwrap();
        let errs = std::thread::spawn(move || last_lines(err));
        let mut bytes = [0u8; 3840]; // 20 ms
        let mut any = false;
        while !self.done.load(Ordering::Relaxed) {
            if self.buf.lock().unwrap().len() >= AHEAD {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            let mut n = 0;
            while n < bytes.len() {
                match out.read(&mut bytes[n..]) {
                    Ok(k) if k > 0 => n += k,
                    _ => break,
                }
            }
            any |= n > 0;
            self.buf.lock().unwrap().extend(bytes[..n & !3].chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])));
            if n < bytes.len() {
                break;
            }
        }
        let _ = child.kill();
        let _ = child.wait();
        let why = errs.join().unwrap_or_default();
        if !any && !self.done.load(Ordering::Relaxed) {
            let why = if why.contains("No such file") { "it's no longer there" } else { why.lines().last().unwrap_or("there's no sound in it") };
            *self.error.lock().unwrap() = Some(why.to_string());
        }
        self.eof.store(true, Ordering::Relaxed);
    }

    pub fn set_volume(&self, v: f32) {
        self.volume.store(v.to_bits(), Ordering::Relaxed);
    }

    /// Fades out over `over`, then stops.
    pub fn end(&self, over: Duration) {
        self.ending.store(true, Ordering::Relaxed);
        self.gain.to(0.0, over);
    }

    /// Played to its end (or stopped, or it couldn't be played).
    pub fn over(&self) -> bool {
        self.done.load(Ordering::Relaxed)
    }

    pub fn error(&self) -> Option<String> {
        self.error.lock().unwrap().clone()
    }

    /// Enough decoded to start without a gap.
    fn primed(&self) -> bool {
        self.eof.load(Ordering::Relaxed) || self.buf.lock().unwrap().len() >= RATE / 5
    }

    /// Keeps a video's sound with its picture, which is at `at`: past a
    /// tenth of a second apart, it skips ahead or waits.
    fn follow(&self, at: Duration) {
        let apart = at.as_secs_f64() - self.played.load(Ordering::Relaxed) as f64 / RATE as f64;
        if apart > 0.1 {
            let mut b = self.buf.lock().unwrap();
            let skip = ((apart * RATE as f64) as usize * 2).min(b.len());
            b.drain(..skip);
            self.played.fetch_add(skip as u64 / 2, Ordering::Relaxed);
        } else if apart < -0.1 {
            self.wait.store((-apart * RATE as f64) as u64, Ordering::Relaxed);
        }
    }

    /// Adds the next `out.len()` samples. False once it's over.
    fn add_into(&self, out: &mut [f32], duck: f32) -> bool {
        if self.done.load(Ordering::Relaxed) {
            return false;
        }
        let gain = self.gain.now();
        if self.ending.load(Ordering::Relaxed) && gain <= 0.0 {
            return false;
        }
        if self.paused.load(Ordering::Relaxed) {
            return true;
        }
        let wait = self.wait.load(Ordering::Relaxed);
        if wait > 0 {
            self.wait.store(wait.saturating_sub(out.len() as u64 / 2), Ordering::Relaxed);
            return true;
        }
        let to = gain * f32::from_bits(self.volume.load(Ordering::Relaxed)) * if self.duck.load(Ordering::Relaxed) { duck } else { 1.0 };
        let from = std::mem::replace(&mut *self.was.lock().unwrap(), to);
        let eof = self.eof.load(Ordering::Relaxed);
        let mut b = self.buf.lock().unwrap();
        if b.len() < out.len() && !eof {
            return true; // still being decoded
        }
        let (k, n) = (b.len().min(out.len()), out.len() as f32);
        self.played.fetch_add(k as u64 / 2, Ordering::Relaxed);
        for (i, (o, s)) in out.iter_mut().zip(b.drain(..k)).enumerate() {
            *o += s as f32 * (from + (to - from) * i as f32 / n);
        }
        !(eof && b.is_empty())
    }
}

impl Drop for Voice {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Relaxed);
    }
}

/// Every sound file playing now.
pub struct Bank {
    voices: Mutex<Vec<Arc<Voice>>>,
    last_pull: Mutex<Instant>,
    /// Your headphones, for what's played while nothing pulls.
    phones: Arc<crate::monitor::Feed>,
}

impl Bank {
    pub fn new(phones: Arc<crate::monitor::Feed>) -> Arc<Bank> {
        let b = Arc::new(Bank { voices: Mutex::new(Vec::new()), last_pull: Mutex::new(Instant::now()), phones });
        let weak = Arc::downgrade(&b);
        std::thread::spawn(move || keep_time(weak));
        b
    }

    pub fn play(&self, ffmpeg: &Path, path: &str, volume: f32, looped: bool, duck: bool, paused: bool) -> Arc<Voice> {
        let v = Voice::start(ffmpeg, path, volume, looped, duck, paused);
        self.voices.lock().unwrap().push(v.clone());
        v
    }

    pub fn idle(&self) -> bool {
        self.voices.lock().unwrap().is_empty()
    }

    /// The next `n` samples (48 kHz stereo) of everything playing, for the
    /// stream; None with nothing playing. `duck`: how far down your voice
    /// turns the sounds that follow it.
    pub fn pull(&self, n: usize, duck: f32) -> Option<Vec<f32>> {
        *self.last_pull.lock().unwrap() = Instant::now();
        self.mix(n, duck)
    }

    fn mix(&self, n: usize, duck: f32) -> Option<Vec<f32>> {
        let mut voices = self.voices.lock().unwrap();
        if voices.is_empty() {
            return None;
        }
        let mut out = vec![0f32; n];
        voices.retain(|v| {
            let more = v.add_into(&mut out, duck);
            if !more {
                v.done.store(true, Ordering::Relaxed);
            }
            more
        });
        Some(out)
    }
}

/// While nothing is live or recording nobody pulls: sounds play on at normal
/// speed all the same, so they aren't saved up for later.
fn keep_time(bank: Weak<Bank>) {
    let mut at = Instant::now();
    loop {
        std::thread::sleep(Duration::from_millis(10));
        let Some(b) = bank.upgrade() else { return };
        if b.last_pull.lock().unwrap().elapsed() < Duration::from_millis(150) {
            at = Instant::now();
            continue;
        }
        let frames = (at.elapsed().as_secs_f64() * RATE as f64) as usize;
        at += Duration::from_secs_f64(frames as f64 / RATE as f64);
        if frames > 0 {
            if let Some(pcm) = b.mix(frames.min(RATE / 5) * 2, 1.0) {
                b.phones.push_files(&pcm);
            }
        }
    }
}

/// The soundboard's clips playing now.
#[derive(Default)]
pub struct Board {
    playing: HashMap<u64, Arc<Voice>>,
    pub errors: HashMap<u64, String>,
}

impl Board {
    /// Plays a clip, from the start if it's already playing.
    pub fn play(&mut self, ffmpeg: &Path, bank: &Bank, id: u64, path: &str, volume: f32) {
        self.stop(id);
        self.errors.remove(&id);
        self.playing.insert(id, bank.play(ffmpeg, path, volume, false, false, false));
    }

    pub fn stop(&mut self, id: u64) {
        if let Some(v) = self.playing.remove(&id) {
            v.end(Duration::from_millis(80));
        }
    }

    pub fn stop_all(&mut self) {
        for (_, v) in self.playing.drain() {
            v.end(Duration::from_millis(80));
        }
    }

    pub fn is_playing(&self, id: u64) -> bool {
        self.playing.contains_key(&id)
    }

    pub fn any(&self) -> bool {
        !self.playing.is_empty()
    }

    pub fn set_volume(&self, id: u64, volume: f32) {
        if let Some(v) = self.playing.get(&id) {
            v.set_volume(volume);
        }
    }

    /// Lets go of finished clips. Called every UI frame.
    pub fn tidy(&mut self) {
        let errors = &mut self.errors;
        self.playing.retain(|id, v| {
            if let Some(e) = v.error().filter(|_| v.over()) {
                errors.insert(*id, e);
            }
            !v.over()
        });
    }
}

/// Background music: the songs, and how they play.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Music {
    pub files: Vec<String>,
    pub shuffle: bool,
    pub volume: f32,
    /// Turned down while you talk.
    pub duck: bool,
}

impl Default for Music {
    fn default() -> Self {
        Music { files: Vec::new(), shuffle: false, volume: 0.3, duck: true }
    }
}

impl Music {
    pub fn add(&mut self, p: PathBuf) {
        let p = p.to_string_lossy().into_owned();
        if !self.files.contains(&p) {
            self.files.push(p);
        }
    }

    /// Adds the sound files of a folder (not of folders in it), by name.
    pub fn add_folder(&mut self, dir: &Path) {
        let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| SOUND_FILES.iter().any(|s| x.eq_ignore_ascii_case(s))))
            .collect();
        found.sort();
        for p in found {
            self.add(p);
        }
    }
}

/// Plays the `Music` list, over and over.
#[derive(Default)]
pub struct Jukebox {
    /// The songs in playing order, and which is on.
    order: Vec<String>,
    at: usize,
    shuffled: bool,
    voice: Option<Arc<Voice>>,
    paused: bool,
    /// Songs in a row that couldn't be played.
    failed: usize,
    pub error: Option<String>,
}

impl Jukebox {
    pub fn playing(&self) -> bool {
        self.voice.is_some() && !self.paused
    }

    /// The song that's on (playing or paused).
    pub fn song(&self) -> Option<&str> {
        self.voice.as_ref().and_then(|_| self.order.get(self.at)).map(|s| s.as_str())
    }

    pub fn toggle(&mut self, ffmpeg: &Path, bank: &Bank, m: &Music) {
        match &self.voice {
            Some(v) => {
                self.paused = !self.paused;
                v.paused.store(self.paused, Ordering::Relaxed);
            }
            None => {
                self.error = None;
                self.failed = 0;
                self.order.clear();
                self.arrange(m);
                self.start(ffmpeg, bank, m);
            }
        }
    }

    pub fn stop(&mut self) {
        if let Some(v) = self.voice.take() {
            v.paused.store(false, Ordering::Relaxed);
            v.end(Duration::from_millis(if self.paused { 0 } else { 400 }));
        }
        self.paused = false;
    }

    /// Plays this song of the list now.
    pub fn pick(&mut self, ffmpeg: &Path, bank: &Bank, m: &Music, path: &str) {
        self.error = None;
        self.failed = 0;
        self.arrange(m);
        if let Some(i) = self.order.iter().position(|p| p == path) {
            self.at = i;
            self.start(ffmpeg, bank, m);
        }
    }

    pub fn next(&mut self, ffmpeg: &Path, bank: &Bank, m: &Music) {
        self.arrange(m);
        self.at += 1;
        if self.at >= self.order.len() {
            // Round again, in a new order when shuffling.
            let last = self.order.last().cloned();
            self.order.clear();
            self.arrange(m);
            if self.order.len() > 1 && self.order.first() == last.as_ref() {
                self.order.rotate_left(1);
            }
        }
        self.start(ffmpeg, bank, m);
    }

    fn start(&mut self, ffmpeg: &Path, bank: &Bank, m: &Music) {
        self.stop();
        if let Some(p) = self.order.get(self.at) {
            self.voice = Some(bank.play(ffmpeg, p, m.volume, false, m.duck, false));
        }
    }

    /// Brings the order in line with the list, staying on the current song.
    fn arrange(&mut self, m: &Music) {
        let same = self.shuffled == m.shuffle && self.order.len() == m.files.len() && {
            let (mut a, mut b): (Vec<_>, Vec<_>) = (self.order.iter().collect(), m.files.iter().collect());
            if m.shuffle {
                a.sort();
                b.sort();
            }
            a == b
        };
        if same {
            return;
        }
        let now = self.order.get(self.at).cloned();
        self.order = m.files.clone();
        self.shuffled = m.shuffle;
        if m.shuffle {
            let mut r = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(1, |d| d.as_nanos() as u64) | 1;
            for i in (1..self.order.len()).rev() {
                r ^= r << 13;
                r ^= r >> 7;
                r ^= r << 17;
                self.order.swap(i, (r % (i as u64 + 1)) as usize);
            }
        }
        self.at = now.and_then(|n| self.order.iter().position(|p| *p == n)).unwrap_or(0).min(self.order.len());
    }

    /// Goes on to the next song at the end of one, and follows the settings.
    /// Called every UI frame.
    pub fn sync(&mut self, ffmpeg: &Path, bank: &Bank, m: &Music) {
        let Some(v) = &self.voice else { return };
        v.set_volume(m.volume);
        v.duck.store(m.duck, Ordering::Relaxed);
        if m.files.is_empty() {
            self.stop();
            return;
        }
        let removed = self.song().is_some_and(|s| !m.files.iter().any(|f| f == s));
        if v.over() {
            match v.error() {
                Some(e) => {
                    self.failed += 1;
                    self.error = Some(format!("Couldn't play {}: {e}", file_name(self.song().unwrap_or(""))));
                    if self.failed >= m.files.len() {
                        self.voice = None;
                        return;
                    }
                }
                None => self.failed = 0,
            }
            self.next(ffmpeg, bank, m);
        } else if removed {
            let at = self.at;
            self.arrange(m);
            self.at = at.min(self.order.len() - 1);
            self.start(ffmpeg, bank, m);
        } else {
            self.arrange(m);
        }
    }
}

/// What a video does at its end.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum VideoEnd {
    #[default]
    Loop,
    Hide,
    /// Keeps showing its last picture.
    Hold,
}

impl VideoEnd {
    pub const ALL: [VideoEnd; 3] = [VideoEnd::Loop, VideoEnd::Hide, VideoEnd::Hold];
    pub fn label(self) -> &'static str {
        match self {
            VideoEnd::Loop => "Start over",
            VideoEnd::Hide => "Disappear",
            VideoEnd::Hold => "Stay",
        }
    }
}

/// A video as wanted now.
#[derive(Clone, Debug, PartialEq)]
pub struct Video {
    pub path: String,
    /// How tall it's drawn on the 1080p layer.
    pub h: u32,
    pub end: VideoEnd,
    /// Starts from the beginning when its scene shows (else it pauses while
    /// its scene is away).
    pub restart: bool,
    pub volume: f32,
    /// Its scene is on the stream (only then it's heard).
    pub on_air: bool,
    /// …or being looked at on the Scenes screen.
    pub shown: bool,
}

#[derive(Default)]
struct Shared {
    frames: Mutex<HashMap<Key, Arc<Img>>>,
    /// Width / height of each video, once known.
    shapes: Mutex<HashMap<Key, f32>>,
    errors: Mutex<HashMap<Key, String>>,
    version: AtomicU64,
}

/// What the overlay layer needs from `Videos`.
#[derive(Clone, Default)]
pub struct VideoFrames(Arc<Shared>);

impl VideoFrames {
    pub fn get(&self, k: Key) -> Option<Arc<Img>> {
        self.0.frames.lock().unwrap().get(&k).cloned()
    }
    /// Width / height (16:9 until it's known).
    pub fn shape(&self, k: Key) -> f32 {
        self.0.shapes.lock().unwrap().get(&k).copied().unwrap_or(16.0 / 9.0)
    }
    /// It couldn't be played.
    pub fn failed(&self, k: Key) -> bool {
        self.0.errors.lock().unwrap().contains_key(&k)
    }
    pub fn version(&self) -> u64 {
        self.0.version.load(Ordering::Relaxed)
    }
}

struct Player {
    video: Video,
    /// Changed settings that restart it wait until they stay put.
    changed: Option<(Video, Instant)>,
    /// Its scene is gone: it's kept a moment, for the picture the scene
    /// change starts from.
    gone: Option<Instant>,
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    voice: Arc<Mutex<Option<Arc<Voice>>>>,
}

impl Player {
    fn silence(&self, over: Duration) {
        if let Some(v) = self.voice.lock().unwrap().as_ref() {
            v.end(over.max(Duration::from_millis(60)));
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.silence(Duration::ZERO);
    }
}

/// The videos of every scene.
#[derive(Default)]
pub struct Videos {
    shared: Arc<Shared>,
    players: HashMap<Key, Player>,
    /// The last scene change's video.
    sting: Option<(Key, Player)>,
}

impl Videos {
    pub fn frames(&self) -> VideoFrames {
        VideoFrames(self.shared.clone())
    }

    /// Plays a scene change's video, once.
    pub fn sting(&mut self, ffmpeg: &Path, bank: &Arc<Bank>, k: Key, t: &Transition) {
        if let Some((old, p)) = self.sting.take() {
            drop(p);
            self.clear(old);
            self.shared.shapes.lock().unwrap().remove(&old);
        }
        let v = Video { path: t.path.clone(), h: 1080, end: VideoEnd::Hide, restart: true, volume: t.volume, on_air: true, shown: true };
        self.sting = Some((k, self.start(ffmpeg, bank, k, &v)));
    }

    pub fn error(&self, k: Key) -> Option<String> {
        self.shared.errors.lock().unwrap().get(&k).cloned()
    }

    /// Follows the settings. Called every UI frame, after the overlay layer
    /// got its scene. `over`: how long the scene change takes.
    pub fn sync(&mut self, ffmpeg: Option<&Path>, bank: &Arc<Bank>, want: &[(Key, Video)], over: Duration) {
        let Some(ffmpeg) = ffmpeg else { return };
        let gone: Vec<Key> = self.players.keys().filter(|k| !want.iter().any(|(w, _)| w == *k)).copied().collect();
        for k in gone {
            self.players.remove(&k);
            self.clear(k);
        }
        for (k, v) in want {
            let Some(p) = self.players.get_mut(k) else {
                if v.shown {
                    let p = self.start(ffmpeg, bank, *k, v);
                    self.players.insert(*k, p);
                }
                continue;
            };
            if !v.shown {
                p.video.on_air = false;
                if v.restart {
                    let since = *p.gone.get_or_insert_with(|| {
                        if let Some(v) = p.voice.lock().unwrap().as_ref() {
                            v.end(over.max(Duration::from_millis(60)));
                        }
                        Instant::now()
                    });
                    if since.elapsed() > over.max(Duration::from_millis(200)) {
                        self.players.remove(k);
                        self.clear(*k);
                    }
                } else {
                    p.paused.store(true, Ordering::Relaxed);
                    if let Some(v) = p.voice.lock().unwrap().as_ref() {
                        v.paused.store(true, Ordering::Relaxed);
                    }
                }
                continue;
            }
            // Back, or on the stream after being looked at: from the start.
            let again = p.gone.is_some() || (v.restart && v.on_air && !p.video.on_air);
            // A new file at once; a new size once it stays put.
            let same = |a: &Video, b: &Video| a.path == b.path && a.h == b.h && a.end == b.end;
            let changed = if same(&p.video, v) {
                p.changed = None;
                false
            } else if p.video.path != v.path {
                true
            } else {
                if p.changed.as_ref().is_none_or(|(c, _)| !same(c, v)) {
                    p.changed = Some((v.clone(), Instant::now()));
                }
                p.changed.as_ref().is_some_and(|(_, t)| t.elapsed() > Duration::from_millis(400))
            };
            if again || changed {
                let p = self.start(ffmpeg, bank, *k, v);
                self.players.insert(*k, p);
                continue;
            }
            p.video.on_air = v.on_air;
            p.video.volume = v.volume;
            p.paused.store(false, Ordering::Relaxed);
            if let Some(voice) = p.voice.lock().unwrap().as_ref() {
                voice.set_volume(if v.on_air { v.volume } else { 0.0 });
            }
        }
    }

    fn clear(&self, k: Key) {
        self.shared.frames.lock().unwrap().remove(&k);
        self.shared.errors.lock().unwrap().remove(&k);
        self.shared.version.fetch_add(1, Ordering::Relaxed);
    }

    fn start(&self, ffmpeg: &Path, bank: &Arc<Bank>, k: Key, v: &Video) -> Player {
        self.shared.errors.lock().unwrap().remove(&k);
        let p = Player {
            video: v.clone(),
            changed: None,
            gone: None,
            stop: Arc::new(AtomicBool::new(false)),
            paused: Arc::new(AtomicBool::new(false)),
            voice: Arc::new(Mutex::new(None)),
        };
        let (shared, bank, ffmpeg, v) = (self.shared.clone(), bank.clone(), ffmpeg.to_path_buf(), v.clone());
        let (stop, paused, voice) = (p.stop.clone(), p.paused.clone(), p.voice.clone());
        std::thread::spawn(move || {
            let show = |img: Option<Img>| {
                // Not over the pictures of a newer player.
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                let mut f = shared.frames.lock().unwrap();
                match img {
                    Some(i) => {
                        shared.shapes.lock().unwrap().insert(k, i.w as f32 / i.h.max(1) as f32);
                        f.insert(k, Arc::new(i));
                    }
                    None => {
                        f.remove(&k);
                    }
                }
                shared.version.fetch_add(1, Ordering::Relaxed);
            };
            if let Err(e) = play_video(&ffmpeg, &bank, &v, &stop, &paused, &voice, &show) {
                show(None);
                if !stop.load(Ordering::Relaxed) {
                    shared.errors.lock().unwrap().insert(k, e);
                }
            }
        });
        p
    }
}

/// What's in a file.
struct Info {
    video: bool,
    audio: bool,
    /// The decoder that keeps a WebM's transparency (the usual ones drop it).
    decoder: Option<&'static str>,
}

fn probe(ffmpeg: &Path, path: &str) -> Info {
    let text = command(ffmpeg)
        .args(["-hide_banner", "-i", path])
        .stdin(Stdio::null())
        .output()
        .map(|o| String::from_utf8_lossy(&o.stderr).into_owned())
        .unwrap_or_default();
    parse_info(&text)
}

fn parse_info(text: &str) -> Info {
    let stream = |kind: &str| text.lines().find(|l| l.contains("Stream #") && l.contains(kind) && !l.contains("attached pic"));
    let video = stream("Video:");
    let alpha = text.lines().any(|l| l.trim().to_ascii_lowercase().starts_with("alpha_mode") && l.trim().ends_with('1'));
    let decoder = video.filter(|_| alpha).and_then(|l| if l.contains("vp9") { Some("libvpx-vp9") } else if l.contains("vp8") { Some("libvpx") } else { None });
    Info { video: video.is_some(), audio: stream("Audio:").is_some(), decoder }
}

/// A video being decoded from its start, with its sound.
struct Pass {
    child: Child,
    out: BufReader<ChildStdout>,
    errs: Option<JoinHandle<String>>,
    sound: Option<Arc<Voice>>,
}

impl Pass {
    fn open(ffmpeg: &Path, bank: &Bank, v: &Video, info: &Info, volume: f32) -> Result<Pass, String> {
        let mut c = command(ffmpeg);
        c.args(["-hide_banner", "-loglevel", "error"]);
        if v.end == VideoEnd::Loop && !info.audio {
            c.args(["-stream_loop", "-1"]);
        }
        if let Some(d) = info.decoder {
            c.args(["-c:v", d]);
        }
        c.args(["-i", &v.path, "-map", "0:V:0", "-vf", &format!("fps={VIDEO_FPS},scale=-2:{}:flags=bicubic", v.h.clamp(16, 1080) & !1)]);
        c.args(["-pix_fmt", "rgba", "-c:v", "pam", "-f", "image2pipe", "pipe:1"]);
        let mut child = c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| format!("Couldn't start ffmpeg: {e}"))?;
        let out = BufReader::with_capacity(1 << 20, child.stdout.take().unwrap());
        let err = child.stderr.take().unwrap();
        let errs = std::thread::spawn(move || last_lines(err));
        let sound = info.audio.then(|| bank.play(ffmpeg, &v.path, volume, false, false, true));
        Ok(Pass { child, out, errs: Some(errs), sound })
    }

    /// Stops it; what ffmpeg had to say.
    fn close(&mut self) -> String {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(s) = &self.sound {
            s.end(Duration::from_millis(20));
            s.paused.store(false, Ordering::Relaxed);
        }
        self.errs.take().and_then(|e| e.join().ok()).unwrap_or_default()
    }
}

impl Drop for Pass {
    fn drop(&mut self) {
        self.close();
    }
}

/// Plays one video from start to end (or forever), handing its pictures to
/// `show` on time.
fn play_video(
    ffmpeg: &Path,
    bank: &Bank,
    v: &Video,
    stop: &AtomicBool,
    paused: &AtomicBool,
    voice: &Mutex<Option<Arc<Voice>>>,
    show: &dyn Fn(Option<Img>),
) -> Result<(), String> {
    if !Path::new(&v.path).exists() {
        return Err("This video is no longer there.".into());
    }
    let info = probe(ffmpeg, &v.path);
    if !info.video {
        return Err("There's no picture in this file.".into());
    }
    // Picture and sound tracks are rarely exactly as long. So with sound,
    // every loop is a new pass, already decoding while the last one plays:
    // both start over together, and never drift apart.
    let passes = v.end == VideoEnd::Loop && info.audio;
    let volume = if v.on_air { v.volume } else { 0.0 };
    let mut cur = Pass::open(ffmpeg, bank, v, &info, volume)?;
    *voice.lock().unwrap() = cur.sound.clone();
    let mut next = if passes { Some(Pass::open(ffmpeg, bank, v, &info, volume)?) } else { None };
    let step = Duration::from_secs_f64(1.0 / VIDEO_FPS as f64);
    let mut due: Option<Instant> = None;
    // Pictures of this pass so far.
    let mut shown: u32 = 0;
    while !stop.load(Ordering::Relaxed) {
        let Some(img) = read_pam(&mut cur.out) else {
            let why = cur.close();
            if shown == 0 && !stop.load(Ordering::Relaxed) {
                return Err(format!("Couldn't play it: {}", why.lines().last().unwrap_or("unknown format")));
            }
            let Some(n) = next.take() else { break };
            if let (Some(new), Some(old)) = (&n.sound, &cur.sound) {
                new.volume.store(old.volume.load(Ordering::Relaxed), Ordering::Relaxed);
            }
            *voice.lock().unwrap() = n.sound.clone();
            cur = n;
            next = Some(Pass::open(ffmpeg, bank, v, &info, volume)?);
            shown = 0;
            continue;
        };
        // Both start once both are ready.
        if shown == 0 {
            let t = Instant::now();
            while cur.sound.as_ref().is_some_and(|s| !s.primed()) && t.elapsed() < Duration::from_secs(3) && !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        let mut at = due.map_or_else(Instant::now, |d| if shown == 0 { d.max(Instant::now()) } else { d });
        if paused.load(Ordering::Relaxed) {
            let t = Instant::now();
            while paused.load(Ordering::Relaxed) && !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(10));
            }
            if let Some(s) = &cur.sound {
                s.paused.store(false, Ordering::Relaxed);
            }
            at += t.elapsed();
        }
        let now = Instant::now();
        if at > now {
            std::thread::sleep(at - now);
        }
        if shown == 0 {
            if let Some(s) = &cur.sound {
                s.paused.store(false, Ordering::Relaxed);
            }
        }
        // Late (a busy computer): skip ahead rather than fall behind the sound.
        if now < at + step {
            show(Some(img));
        }
        due = Some(at + step);
        shown += 1;
        if let Some(s) = cur.sound.as_ref().filter(|_| shown.is_multiple_of(VIDEO_FPS)) {
            s.follow(step * shown);
        }
    }
    if !stop.load(Ordering::Relaxed) && v.end == VideoEnd::Hide {
        show(None);
    }
    Ok(())
}

/// The next picture from ffmpeg's `pam` encoder.
fn read_pam(r: &mut impl BufRead) -> Option<Img> {
    let (mut w, mut h) = (0u32, 0u32);
    let mut line = String::new();
    loop {
        line.clear();
        if r.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let l = line.trim_end();
        if let Some(v) = l.strip_prefix("WIDTH ") {
            w = v.parse().ok()?;
        } else if let Some(v) = l.strip_prefix("HEIGHT ") {
            h = v.parse().ok()?;
        } else if l == "ENDHDR" {
            break;
        }
    }
    if w == 0 || h == 0 || w > 8192 || h > 8192 {
        return None;
    }
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    r.read_exact(&mut rgba).ok()?;
    Some(Img { w, h, rgba })
}

/// Files the pickers offer.
pub const VIDEO_FILES: [&str; 8] = ["mp4", "mov", "webm", "mkv", "avi", "m4v", "gif", "apng"];

pub const SOUND_FILES: [&str; 8] = ["mp3", "wav", "ogg", "opus", "flac", "m4a", "aac", "wma"];

/// A file's name, for lists.
pub fn file_name(path: &str) -> String {
    PathBuf::from(path).file_name().and_then(|n| n.to_str()).unwrap_or("").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ffmpeg() -> PathBuf {
        crate::streamer::find_ffmpeg("").expect("ffmpeg on the PATH")
    }

    fn make(name: &str, args: &[&str]) -> String {
        let p = std::env::temp_dir().join(format!("consolecast-test-{}-{name}", std::process::id()));
        let ok = command(&ffmpeg()).args(["-hide_banner", "-loglevel", "error", "-y"]).args(args).arg(&p).status().unwrap().success();
        assert!(ok);
        p.to_string_lossy().into_owned()
    }

    #[test]
    fn reads_what_a_file_holds() {
        let i = parse_info("  Stream #0:0(eng): Video: vp9 (Profile 0), yuv420p(tv), 640x360\n    Metadata:\n      alpha_mode      : 1\n  Stream #0:1: Audio: opus, 48000 Hz");
        assert!(i.video && i.audio && i.decoder == Some("libvpx-vp9"));
        let i = parse_info("  Stream #0:0: Audio: mp3, 44100 Hz\n  Stream #0:1: Video: mjpeg, 500x500 (attached pic)");
        assert!(!i.video && i.audio && i.decoder.is_none());
    }

    /// A looping clip that flashes and beeps every second stays in step.
    #[test]
    #[ignore]
    fn sound_stays_with_the_picture() {
        let path = make("sync.mp4", &[
            "-f", "lavfi", "-i", "color=black:s=320x180:r=30:d=3,drawbox=w=iw:h=ih:color=white:t=fill:enable='lt(mod(t,1),0.2)'",
            "-f", "lavfi", "-i", "sine=1000:d=3,asetnsamples=240,volume='if(lt(mod(t,1),0.2),4,0)':eval=frame", "-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac",
        ]);
        let bank = Bank::new(Default::default());
        let mut vs = Videos::default();
        let v = Video { path: path.clone(), h: 180, end: VideoEnd::Loop, restart: true, volume: 1.0, on_air: true, shown: true };
        let ff = ffmpeg();
        vs.sync(Some(&ff), &bank, &[((1, 1), v)], Duration::ZERO);
        let f = vs.frames();
        let (t0, mut n) = (Instant::now(), 0u64);
        let (mut flashes, mut beeps) = (Vec::new(), Vec::new());
        let (mut lit, mut quiet) = (false, 100);
        while t0.elapsed() < Duration::from_secs(16) {
            n += 1;
            let t = n as f64 / 100.0;
            let loud = bank.pull(960, 1.0).is_some_and(|s| s.iter().any(|x| x.abs() > 2000.0));
            if loud && quiet > 40 {
                beeps.push(t);
            }
            quiet = if loud { 0 } else { quiet + 1 };
            let now = f.get((1, 1)).is_some_and(|i| i.rgba[0] > 128);
            if now && !lit {
                flashes.push(t);
            }
            lit = now;
            std::thread::sleep((t0 + Duration::from_millis(10 * n)).saturating_duration_since(Instant::now()));
        }
        let apart: Vec<i32> = flashes.iter().map(|f| beeps.iter().map(|b| ((f - b) * 1000.0).round() as i32).min_by_key(|d| d.abs()).unwrap()).collect();
        eprintln!("flashes {flashes:.2?}\nbeeps {beeps:.2?}\napart (ms) {apart:?}");
        assert!(flashes.len() >= 14 && apart.iter().all(|a| a.abs() <= 70), "{apart:?}");
        let _ = std::fs::remove_file(path);
    }

    /// Songs follow one another, round and round; a broken one is skipped;
    /// a clip plays over them.
    #[test]
    #[ignore]
    fn music_goes_on_and_clips_play_over_it() {
        let song = |n: &str, hz: u32| make(n, &["-f", "lavfi", "-i", &format!("sine={hz}:d=1"), "-c:a", "libmp3lame"]);
        let (a, b, clip) = (song("one.mp3", 300), song("two.mp3", 500), song("clip.mp3", 900));
        let ff = ffmpeg();
        let bank = Bank::new(Default::default());
        let m = Music { files: vec![a.clone(), "C:/nope/missing.mp3".into(), b.clone()], volume: 1.0, ..Default::default() };
        let mut j = Jukebox::default();
        j.toggle(&ff, &bank, &m);
        let mut board = Board::default();
        let (mut heard, mut loudest) = (Vec::new(), 0f32);
        let (t0, mut n) = (Instant::now(), 0u32);
        while t0.elapsed() < Duration::from_millis(4500) {
            j.sync(&ff, &bank, &m);
            board.tidy();
            if let Some(s) = j.song().map(file_name) {
                if heard.last() != Some(&s) {
                    heard.push(s);
                }
            }
            if n == 50 {
                board.play(&ff, &bank, 1, &clip, 1.0);
            }
            if let Some(s) = bank.pull(960, 1.0) {
                loudest = s.iter().fold(loudest, |m, x| m.max(x.abs()));
            }
            n += 1;
            std::thread::sleep((t0 + Duration::from_millis(10) * n).saturating_duration_since(Instant::now()));
        }
        eprintln!("{heard:?}, loudest {loudest}");
        assert!(heard.len() >= 5 && heard[0] == file_name(&a) && heard[2] == file_name(&b) && heard[3] == file_name(&a), "{heard:?}");
        // One tone peaks at about 2900: both together are louder.
        assert!(loudest > 4500.0 && !board.any());
        j.toggle(&ff, &bank, &m);
        assert!(!j.playing() && j.song().is_some());
        for p in [a, b, clip] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn shuffles_every_song_once() {
        let m = Music { files: (0..20).map(|i| i.to_string()).collect(), shuffle: true, ..Default::default() };
        let mut j = Jukebox::default();
        j.arrange(&m);
        assert_ne!(j.order, m.files);
        let mut o = j.order.clone();
        o.sort_by_key(|s| s.parse::<u32>().unwrap());
        assert_eq!(o, m.files);
    }

    /// A see-through WebM with sound plays: pictures at 30 a second, the
    /// clear part clear, its sound in the mix; it stops with its scene.
    #[test]
    #[ignore]
    fn video_plays_see_through_with_sound() {
        let path = make("a.webm", &[
            "-f", "lavfi", "-i", "color=red:s=320x180:r=30:d=2,format=yuva420p,geq=lum='lum(X,Y)':cb='cb(X,Y)':cr='cr(X,Y)':a='if(lt(X,160),255,0)'",
            "-f", "lavfi", "-i", "sine=1000:d=2", "-c:v", "libvpx-vp9", "-b:v", "1M", "-c:a", "libopus",
        ]);
        let bank = Bank::new(Default::default());
        let mut vs = Videos::default();
        let k = (1, 1);
        let mut v = Video { path: path.clone(), h: 360, end: VideoEnd::Loop, restart: true, volume: 1.0, on_air: true, shown: true };
        let ff = ffmpeg();
        vs.sync(Some(&ff), &bank, &[(k, v.clone())], Duration::ZERO);
        let f = vs.frames();
        let t0 = Instant::now();
        while f.get(k).is_none() {
            assert!(t0.elapsed() < Duration::from_secs(8), "{:?}", vs.error(k));
            std::thread::sleep(Duration::from_millis(5));
        }
        eprintln!("first picture after {:?}", t0.elapsed());
        let img = f.get(k).unwrap();
        assert_eq!((img.w, img.h), (640, 360));
        assert!((f.shape(k) - 16.0 / 9.0).abs() < 0.01);
        let px = |x: usize| &img.rgba[(180 * 640 + x) * 4..][..4];
        assert!(px(100)[0] > 200 && px(100)[3] > 250, "{:?}", px(100));
        assert!(px(500)[3] < 5, "see-through: {:?}", px(500));
        // Past its 2 s end, so it looped; and its sound comes along.
        let (n, t) = (f.version(), Instant::now());
        let (mut loud, mut chunks) = (0, 0);
        while t.elapsed() < Duration::from_secs(3) {
            let s = bank.pull(960, 1.0).unwrap_or_default();
            chunks += 1;
            loud += s.iter().any(|x| x.abs() > 1000.0) as i32;
            std::thread::sleep((t + Duration::from_millis(10 * chunks as u64)).saturating_duration_since(Instant::now()));
        }
        let fps = (f.version() - n) as f64 / t.elapsed().as_secs_f64();
        eprintln!("{fps:.1} pictures a second, sound in {loud} of {chunks} chunks");
        assert!((27.0..32.0).contains(&fps));
        assert!(loud > chunks * 9 / 10);
        // The scene goes: it stops, sound too.
        v.shown = false;
        v.on_air = false;
        for _ in 0..40 {
            vs.sync(Some(&ff), &bank, &[(k, v.clone())], Duration::ZERO);
            bank.pull(960, 1.0);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(f.get(k).is_none() && bank.idle());
        let _ = std::fs::remove_file(path);
    }
}
