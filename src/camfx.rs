//! Webcam picture effects, applied to every picture before it goes into the
//! frame: colour correction (brightness, contrast, saturation), a colour
//! look from a .cube LUT file, and a green / blue screen (chroma key) that
//! makes the background see-through. Done here rather than in the webcam's
//! ffmpeg so every change shows at once, without reopening the webcam.

use crate::config::{CamEffects, KeyMode};
use std::path::Path;
use std::sync::Arc;

/// A 3D colour lookup table (from a .cube file).
pub struct Lut {
    n: usize,
    /// n³ RGB entries, red changing fastest, 0..1.
    table: Vec<[f32; 3]>,
}

impl Lut {
    pub fn load(path: &Path) -> Result<Lut, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("Couldn't read the LUT: {e}"))?;
        Lut::parse(&text)
    }

    fn parse(text: &str) -> Result<Lut, String> {
        let mut n = 0usize;
        let (mut lo, mut hi) = ([0f32; 3], [1f32; 3]);
        let mut table = Vec::new();
        for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
            let mut parts = line.split_whitespace();
            let first = parts.next().unwrap_or("");
            let three = |p: std::str::SplitWhitespace| -> Option<[f32; 3]> {
                let v: Vec<f32> = p.filter_map(|x| x.parse().ok()).collect();
                (v.len() == 3).then(|| [v[0], v[1], v[2]])
            };
            match first {
                "LUT_3D_SIZE" => n = parts.next().and_then(|x| x.parse().ok()).unwrap_or(0),
                "LUT_1D_SIZE" => return Err("Only 3D LUTs (.cube) are supported.".into()),
                "DOMAIN_MIN" => lo = three(parts).unwrap_or(lo),
                "DOMAIN_MAX" => hi = three(parts).unwrap_or(hi),
                "TITLE" | "LUT_3D_INPUT_RANGE" => {}
                _ => {
                    if let Ok(r) = first.parse::<f32>() {
                        let rest: Vec<f32> = parts.filter_map(|x| x.parse().ok()).collect();
                        if rest.len() == 2 {
                            let v = [r, rest[0], rest[1]];
                            let norm = |k: usize| ((v[k] - lo[k]) / (hi[k] - lo[k]).max(1e-6)).clamp(0.0, 1.0);
                            table.push([norm(0), norm(1), norm(2)]);
                        }
                    }
                }
            }
        }
        if !(2..=256).contains(&n) || table.len() != n * n * n {
            return Err("That file isn't a 3D LUT (.cube) ConsoleCast can read.".into());
        }
        Ok(Lut { n, table })
    }

    /// Looks up one colour (0..1), blending the 8 nearest entries.
    fn apply(&self, c: [f32; 3]) -> [f32; 3] {
        let m = (self.n - 1) as f32;
        let pos = c.map(|v| v.clamp(0.0, 1.0) * m);
        let i0 = pos.map(|p| (p.floor() as usize).min(self.n - 2));
        let f = [pos[0] - i0[0] as f32, pos[1] - i0[1] as f32, pos[2] - i0[2] as f32];
        let at = |r: usize, g: usize, b: usize| self.table[r + self.n * (g + self.n * b)];
        let mut out = [0f32; 3];
        for (dr, wr) in [(0, 1.0 - f[0]), (1, f[0])] {
            for (dg, wg) in [(0, 1.0 - f[1]), (1, f[1])] {
                for (db, wb) in [(0, 1.0 - f[2]), (1, f[2])] {
                    let w = wr * wg * wb;
                    if w > 0.0 {
                        let v = at(i0[0] + dr, i0[1] + dg, i0[2] + db);
                        for k in 0..3 {
                            out[k] += v[k] * w;
                        }
                    }
                }
            }
        }
        out
    }
}

/// The effects as the compositor uses them.
#[derive(Clone, Default)]
pub struct Fx {
    pub settings: CamEffects,
    pub lut: Option<Arc<Lut>>,
}

impl Fx {
    /// Nothing to do: pictures go into the frame as they are.
    pub fn is_plain(&self) -> bool {
        let s = &self.settings;
        s.key == KeyMode::Off
            && s.brightness.abs() < 0.005
            && (s.contrast - 1.0).abs() < 0.005
            && (s.saturation - 1.0).abs() < 0.005
            && (self.lut.is_none() || s.lut_mix < 0.005)
    }

    /// How "key coloured" a pixel is, against the threshold where it starts
    /// going see-through. Green and blue screens: how much that channel
    /// stands out from the other two, which copes with uneven lighting.
    /// Another colour: how close its tint is to the picked one.
    fn keyness(&self, c: [f32; 3]) -> Option<f32> {
        let s = &self.settings;
        let sim = s.similarity.clamp(0.01, 0.8);
        Some(match s.key {
            KeyMode::Off => return None,
            KeyMode::Green => c[1] - c[0].max(c[2]) - (0.3 - sim),
            KeyMode::Blue => c[2] - c[0].max(c[1]) - (0.3 - sim),
            KeyMode::Color => {
                let k = s.key_color.map(|v| v as f32 / 255.0);
                let ([cb, cr], [kb, kr]) = (chroma(c), chroma(k));
                sim - ((cb - kb).powi(2) + (cr - kr).powi(2)).sqrt()
            }
        })
    }

    /// Applies the effects to straight-alpha RGBA pixels in place.
    pub fn apply(&self, rgba: &mut [u8]) {
        if self.is_plain() {
            return;
        }
        let s = &self.settings;
        let keyed = s.key != KeyMode::Off;
        let smooth = s.smoothness.clamp(0.005, 0.5);
        let lut = self.lut.as_deref().filter(|_| s.lut_mix > 0.005);
        let mix = s.lut_mix.clamp(0.0, 1.0);
        let color = s.brightness.abs() >= 0.005 || (s.contrast - 1.0).abs() >= 0.005 || (s.saturation - 1.0).abs() >= 0.005;
        for px in rgba.chunks_exact_mut(4) {
            let mut c = [px[0] as f32 / 255.0, px[1] as f32 / 255.0, px[2] as f32 / 255.0];
            let mut a = px[3] as f32 / 255.0;
            // The key looks at the camera's own colours, before any grading.
            if keyed {
                let k = self.keyness(c).unwrap_or(-1.0);
                a *= (1.0 - k / smooth).clamp(0.0, 1.0);
                if s.spill {
                    // Take the key colour's cast off the edges (hair, shoulders).
                    match s.key {
                        KeyMode::Green => c[1] = c[1].min(c[0].max(c[2])),
                        KeyMode::Blue => c[2] = c[2].min(c[0].max(c[1])),
                        _ => {}
                    }
                }
            }
            if color {
                for v in &mut c {
                    *v = (*v - 0.5) * s.contrast + 0.5 + s.brightness;
                }
                let l = 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2];
                for v in &mut c {
                    *v = l + (*v - l) * s.saturation;
                }
            }
            if let Some(lut) = lut {
                let g = lut.apply(c);
                for k in 0..3 {
                    c[k] += (g[k] - c[k]) * mix;
                }
            }
            for k in 0..3 {
                px[k] = (c[k].clamp(0.0, 1.0) * 255.0).round() as u8;
            }
            px[3] = (a.clamp(0.0, 1.0) * 255.0).round() as u8;
        }
    }
}

/// Colour difference (Cb, Cr) of an RGB colour (0..1), BT.601.
fn chroma(c: [f32; 3]) -> [f32; 2] {
    [-0.168_736 * c[0] - 0.331_264 * c[1] + 0.5 * c[2], 0.5 * c[0] - 0.418_688 * c[1] - 0.081_312 * c[2]]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fx(settings: CamEffects) -> Fx {
        Fx { settings, lut: None }
    }

    #[test]
    fn green_screen_becomes_see_through_and_people_stay() {
        let f = fx(CamEffects { key: KeyMode::Green, ..Default::default() });
        // A green-screen green, a skin tone, a dark shirt, a greenish edge.
        let mut px = vec![40, 200, 60, 255, 224, 172, 140, 255, 30, 30, 40, 255, 120, 170, 110, 255];
        f.apply(&mut px);
        assert!(px[3] < 10, "green screen still {}", px[3]);
        assert_eq!(px[7], 255, "skin keyed out");
        assert_eq!(px[11], 255, "dark shirt keyed out");
        // The greenish edge lost its green cast.
        assert!(px[13] <= px[12].max(px[14]), "{:?}", &px[12..16]);
    }

    #[test]
    fn colour_correction_and_plain_settings() {
        assert!(fx(CamEffects::default()).is_plain());
        let mut px = vec![100, 100, 100, 255];
        fx(CamEffects { brightness: 0.2, ..Default::default() }).apply(&mut px);
        assert_eq!(px[0], 151);
        let mut px = vec![200, 100, 50, 255];
        fx(CamEffects { saturation: 0.0, ..Default::default() }).apply(&mut px);
        assert!(px[0] == px[1] && px[1] == px[2], "{px:?}");
    }

    #[test]
    fn cube_luts_are_read_and_applied() {
        // A 2×2×2 LUT that swaps red and blue.
        let cube = "TITLE \"swap\"\nLUT_3D_SIZE 2\n0 0 0\n0 0 1\n0 1 0\n0 1 1\n1 0 0\n1 0 1\n1 1 0\n1 1 1\n";
        let lut = Lut::parse(cube).unwrap();
        let f = Fx { settings: CamEffects { lut: "swap.cube".into(), ..Default::default() }, lut: Some(Arc::new(lut)) };
        let mut px = vec![255, 0, 0, 255, 0, 0, 255, 255];
        f.apply(&mut px);
        assert_eq!(&px[..4], &[0, 0, 255, 255]);
        assert_eq!(&px[4..], &[255, 0, 0, 255]);
        assert!(Lut::parse("LUT_3D_SIZE 3\n0 0 0\n").is_err());
    }
}
