//! Going from one scene to the next: how two pictures of the overlay layer
//! are blended, and values that glide (the camera's visibility, the game's
//! volume) while they do.

use serde::{Deserialize, Serialize};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum TransitionKind {
    #[default]
    Cut,
    Fade,
    /// The new scene pushes the old one out to the left.
    Slide,
    /// The new scene is uncovered from left to right.
    Wipe,
    /// A video plays over the change (see `Overlays::show`).
    Stinger,
}

impl TransitionKind {
    pub const ALL: [TransitionKind; 5] = [TransitionKind::Cut, TransitionKind::Fade, TransitionKind::Slide, TransitionKind::Wipe, TransitionKind::Stinger];
    pub fn label(self) -> &'static str {
        match self {
            TransitionKind::Cut => "Cut",
            TransitionKind::Fade => "Fade",
            TransitionKind::Slide => "Slide",
            TransitionKind::Wipe => "Wipe",
            TransitionKind::Stinger => "Stinger",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Transition {
    pub kind: TransitionKind,
    pub ms: u32,
    /// Stinger: its video, when in it the scene changes underneath, and how
    /// loud it is.
    pub path: String,
    pub cut_ms: u32,
    pub volume: f32,
}

impl Default for Transition {
    fn default() -> Self {
        Transition { kind: TransitionKind::Cut, ms: 300, path: String::new(), cut_ms: 500, volume: 1.0 }
    }
}

impl Transition {
    /// Plays a video (a stinger without one is a cut).
    pub fn stings(&self) -> bool {
        self.kind == TransitionKind::Stinger && !self.path.is_empty()
    }

    /// How long it takes (nothing for a cut; for a stinger, how fast the
    /// camera and sounds follow).
    pub fn time(&self) -> Duration {
        match self.kind {
            TransitionKind::Cut => Duration::ZERO,
            TransitionKind::Stinger => Duration::from_millis(200),
            _ => Duration::from_millis(self.ms.clamp(50, 5000) as u64),
        }
    }
}

/// The picture `t` (0..1) of the way from `a` to `b`, both straight-alpha
/// RGBA of `w` pixels a row.
pub fn blend(a: &[u8], b: &[u8], w: usize, kind: TransitionKind, t: f32) -> Vec<u8> {
    let t = t.clamp(0.0, 1.0);
    if kind == TransitionKind::Cut || a.len() != b.len() || t >= 1.0 {
        return b.to_vec();
    }
    // Starts and ends gently.
    let e = t * t * (3.0 - 2.0 * t);
    let row = w * 4;
    match kind {
        TransitionKind::Fade => {
            let mut out = vec![0u8; a.len()];
            let n = std::thread::available_parallelism().map_or(2, |n| n.get()).clamp(1, 4);
            let part = (a.len() / row).div_ceil(n).max(1) * row;
            let k = (t * 256.0) as u32;
            std::thread::scope(|s| {
                for ((o, a), b) in out.chunks_mut(part).zip(a.chunks(part)).zip(b.chunks(part)) {
                    s.spawn(move || mix(o, a, b, k));
                }
            });
            out
        }
        TransitionKind::Slide => {
            let x = ((e * w as f32).round() as usize).min(w) * 4;
            let mut out = Vec::with_capacity(a.len());
            for (ra, rb) in a.chunks_exact(row).zip(b.chunks_exact(row)) {
                out.extend_from_slice(&ra[x..]);
                out.extend_from_slice(&rb[..x]);
            }
            out
        }
        _ => {
            let x = ((e * w as f32).round() as usize).min(w) * 4;
            let mut out = Vec::with_capacity(a.len());
            for (ra, rb) in a.chunks_exact(row).zip(b.chunks_exact(row)) {
                out.extend_from_slice(&rb[..x]);
                out.extend_from_slice(&ra[x..]);
            }
            out
        }
    }
}

/// `k`/256 of the way from `a` to `b`. Colours are weighted by how solid
/// each side is, so laid over the game it's a true crossfade.
fn mix(out: &mut [u8], a: &[u8], b: &[u8], k: u32) {
    for ((o, a), b) in out.chunks_exact_mut(4).zip(a.chunks_exact(4)).zip(b.chunks_exact(4)) {
        if a == b {
            o.copy_from_slice(a);
            continue;
        }
        let (wa, wb) = (a[3] as u32 * (256 - k), b[3] as u32 * k);
        let sum = wa + wb;
        if sum == 0 {
            continue;
        }
        for c in 0..3 {
            o[c] = ((a[c] as u32 * wa + b[c] as u32 * wb + sum / 2) / sum) as u8;
        }
        o[3] = ((sum + 128) >> 8) as u8;
    }
}

/// A value that glides to a new one over a time.
pub struct Glide(Mutex<(f32, f32, Instant, Duration)>);

impl Glide {
    pub fn new(v: f32) -> Glide {
        Glide(Mutex::new((v, v, Instant::now(), Duration::ZERO)))
    }

    /// Heads for `to`, from wherever it is now (nothing if it already does).
    pub fn to(&self, to: f32, over: Duration) {
        let mut g = self.0.lock().unwrap();
        if g.1 != to {
            *g = (at(&g), to, Instant::now(), over);
        }
    }

    pub fn now(&self) -> f32 {
        at(&self.0.lock().unwrap())
    }
}

fn at((from, to, since, over): &(f32, f32, Instant, Duration)) -> f32 {
    if over.is_zero() {
        return *to;
    }
    let t = (since.elapsed().as_secs_f32() / over.as_secs_f32()).min(1.0);
    from + (to - from) * t
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scenes_blend_into_each_other() {
        let w = 100;
        let px = |c: [u8; 4]| c.repeat(w * 2);
        let (red, blue, clear) = (px([255, 0, 0, 255]), px([0, 0, 255, 255]), px([0, 0, 0, 0]));
        assert_eq!(blend(&red, &blue, w, TransitionKind::Cut, 0.0), blue);
        let f = blend(&red, &blue, w, TransitionKind::Fade, 0.5);
        assert_eq!(&f[..4], [128, 0, 128, 255]);
        // Fading out to the game keeps its colour, only thinner.
        let f = blend(&red, &clear, w, TransitionKind::Fade, 0.5);
        assert_eq!(&f[..4], [255, 0, 0, 128]);
        // Half way through a wipe the new scene is on the left, in a slide
        // on the right.
        let f = blend(&red, &blue, w, TransitionKind::Wipe, 0.5);
        assert_eq!((&f[..4], &f[(w - 1) * 4..w * 4]), (&blue[..4], &red[..4]));
        let f = blend(&red, &blue, w, TransitionKind::Slide, 0.5);
        assert_eq!((&f[..4], &f[(w - 1) * 4..w * 4]), (&red[..4], &blue[..4]));
        for k in TransitionKind::ALL {
            assert_eq!(blend(&red, &blue, w, k, 1.0), blue, "{k:?} ends on the new scene");
        }
    }

    #[test]
    fn values_glide() {
        let g = Glide::new(1.0);
        g.to(0.0, Duration::from_millis(200));
        assert!(g.now() > 0.8);
        std::thread::sleep(Duration::from_millis(100));
        assert!(g.now() < 0.6 && g.now() >= 0.0, "{}", g.now());
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(g.now(), 0.0);
        g.to(1.0, Duration::ZERO);
        assert_eq!(g.now(), 1.0);
    }
}
