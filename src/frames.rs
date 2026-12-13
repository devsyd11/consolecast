//! Camera frames: the built-in gamer frames, the user's own PNG frames, and
//! putting the webcam picture into them.
//!
//! A frame is drawn once (`build`) into two layers around the camera window
//! (`under` for glows and offsets, `over` for borders and the gamertag
//! plate) plus the window's shape (`mask`). Each webcam picture is then
//! composited (`compose`) into a transparent RGBA "sprite" that the live
//! ffmpeg lays over the game and the preview draws over its picture.
//!
//! Sizes are in 1080p pixels; a 720p stream scales the sprite down. The
//! sprite's size depends only on the camera size (S/M/L), so changing the
//! frame while live doesn't need the stream restarted.

use crate::capture::CamFrame;
use crate::config::{CamSize, CameraSettings, FrameStyle};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

pub const PAD: u32 = 32;

pub fn cam_width(size: CamSize) -> u32 {
    match size {
        CamSize::Small => 384,
        CamSize::Medium => 496,
        CamSize::Large => 640,
    }
}

fn scale_k(size: CamSize) -> f32 {
    cam_width(size) as f32 / 496.0
}

fn circle_d(w: u32) -> u32 {
    ((w as f32 * 0.62).round() as u32) & !1
}

fn plate_area(size: CamSize) -> u32 {
    (82.0 * scale_k(size)).round() as u32
}

/// The sprite's size for a camera size.
pub fn canvas_size(size: CamSize) -> (u32, u32) {
    let w = cam_width(size);
    (w + 2 * PAD, circle_d(w) + plate_area(size) + 2 * PAD)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct RectU {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl RectU {
    fn contains(&self, x: u32, y: u32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }
}

/// A frame, ready to have webcam pictures put in it.
pub struct Art {
    pub w: u32,
    pub h: u32,
    /// Where the webcam picture goes (its size is what the webcam is read at).
    pub cam: RectU,
    under: Vec<u8>,
    over: Vec<u8>,
    mask: Vec<u8>,
    /// The under layer is a glow that follows your voice.
    glows: bool,
    /// Couldn't draw everything (no font, PNG unreadable…).
    pub note: Option<String>,
}

/// Premultiplied float RGBA for drawing.
struct Layer {
    w: u32,
    h: u32,
    px: Vec<[f32; 4]>,
}

impl Layer {
    fn new(w: u32, h: u32) -> Layer {
        Layer {
            w,
            h,
            px: vec![[0.0; 4]; (w * h) as usize],
        }
    }

    fn put(&mut self, x: u32, y: u32, c: [u8; 3], a: f32) {
        if a <= 0.0 || x >= self.w || y >= self.h {
            return;
        }
        let a = a.min(1.0);
        let p = &mut self.px[(y * self.w + x) as usize];
        for k in 0..3 {
            p[k] = c[k] as f32 / 255.0 * a + p[k] * (1.0 - a);
        }
        p[3] = a + p[3] * (1.0 - a);
    }

    /// Paints `alpha(x, y)` (pixel centres) over the box, in colour `c`.
    fn paint(&mut self, area: (f32, f32, f32, f32), c: [u8; 3], alpha: impl Fn(f32, f32) -> f32) {
        let x0 = area.0.floor().max(0.0) as u32;
        let y0 = area.1.floor().max(0.0) as u32;
        let x1 = (area.2.ceil().max(0.0) as u32).min(self.w);
        let y1 = (area.3.ceil().max(0.0) as u32).min(self.h);
        for y in y0..y1 {
            for x in x0..x1 {
                let a = alpha(x as f32 + 0.5, y as f32 + 0.5);
                self.put(x, y, c, a);
            }
        }
    }

    fn bytes(&self) -> Vec<u8> {
        self.px
            .iter()
            .flat_map(|p| p.map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8))
            .collect()
    }
}

#[derive(Clone, Copy)]
struct Bx {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl Bx {
    fn area(&self, grow: f32) -> (f32, f32, f32, f32) {
        (
            self.x - grow,
            self.y - grow,
            self.x + self.w + grow,
            self.y + self.h + grow,
        )
    }
    /// Signed distance to a rounded box (negative inside). `r_top`/`r_bottom`
    /// round the upper and lower corners separately.
    fn sd(&self, px: f32, py: f32, r_top: f32, r_bottom: f32) -> f32 {
        let cx = self.x + self.w / 2.0;
        let cy = self.y + self.h / 2.0;
        let r = if py < cy { r_top } else { r_bottom };
        let qx = (px - cx).abs() - self.w / 2.0 + r;
        let qy = (py - cy).abs() - self.h / 2.0 + r;
        let (ox, oy) = (qx.max(0.0), qy.max(0.0));
        (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - r
    }
}

fn fill(d: f32) -> f32 {
    (0.5 - d).clamp(0.0, 1.0)
}

/// A line of width `t` along the distance-`o` contour.
fn band(d: f32, o: f32, t: f32) -> f32 {
    (0.5 - ((d - o).abs() - t / 2.0)).clamp(0.0, 1.0)
}

fn glow(d: f32, sigma: f32, strength: f32) -> f32 {
    if d <= 0.0 {
        0.0
    } else {
        strength * (-d / sigma).exp()
    }
}

const DARK: [u8; 3] = [0x0A, 0x0A, 0x0B];
const WHITE: [u8; 3] = [0xF4, 0xF4, 0xF5];
const CYAN: [u8; 3] = [0x22, 0xD3, 0xEE];
const RED: [u8; 3] = [0xF4, 0x3F, 0x5E];

/// A line of text as coverage (0..255), cropped to its ink.
struct Text {
    w: u32,
    h: u32,
    a: Vec<u8>,
}

fn font_file() -> Option<String> {
    let dir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into());
    ["segoeuib.ttf", "arialbd.ttf", "seguisb.ttf", "arial.ttf"]
        .iter()
        .map(|f| Path::new(&dir).join("Fonts").join(f))
        .find(|p| p.is_file())
        .map(|p| p.to_string_lossy().into_owned())
}

/// Path for ffmpeg's filter syntax: forward slashes, `:` escaped.
fn filter_path(p: &str) -> String {
    p.replace('\\', "/").replace(':', "\\:").replace('\'', "")
}

fn command(ffmpeg: &Path) -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(ffmpeg);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000);
    }
    c
}

/// Draws `text` with ffmpeg's drawtext (white on black, read back as coverage).
fn render_text(ffmpeg: &Path, text: &str, px: u32) -> Option<Text> {
    let text: String = text.chars().filter(|c| !c.is_control()).take(40).collect();
    if text.trim().is_empty() {
        return None;
    }
    let w = ((text.chars().count() as f32 * px as f32 * 0.8) as u32 + px * 2).min(4000) & !1;
    let h = (px * 2) & !1;
    // ffmpeg's drawtext where it has it (Windows builds); Homebrew's ffmpeg
    // doesn't, so there the text is drawn here.
    let g = drawtext_canvas(ffmpeg, &text, px, w, h).or_else(|| glyph_canvas(&text, px, w, h))?;
    crop_to_ink(g, w, h)
}

/// Bold system fonts: (file, face index in a collection).
pub(crate) const BOLD_FONTS: &[(&str, u32)] = &[
    ("/System/Library/Fonts/HelveticaNeue.ttc", 1),
    ("/System/Library/Fonts/Helvetica.ttc", 1),
    ("C:/Windows/Fonts/segoeuib.ttf", 0),
    ("C:/Windows/Fonts/arialbd.ttf", 0),
    ("/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf", 0),
];

/// White-on-black coverage of `text`, like the drawtext version: starts at
/// x = px/2, centred vertically.
fn glyph_canvas(text: &str, px: u32, w: u32, h: u32) -> Option<Vec<u8>> {
    use ab_glyph::{Font, FontRef, PxScale, ScaleFont};
    let (data, index) = BOLD_FONTS.iter().find_map(|(p, i)| std::fs::read(p).ok().map(|d| (d, *i)))?;
    let font = FontRef::try_from_slice_and_index(&data, index).ok()?;
    let scale = PxScale::from(px as f32);
    let sf = font.as_scaled(scale);
    let mut g = vec![0u8; (w * h) as usize];
    let baseline = (h as f32 - (sf.ascent() - sf.descent())) / 2.0 + sf.ascent();
    let mut x = px as f32 / 2.0;
    let mut prev = None;
    for ch in text.chars() {
        let id = sf.glyph_id(ch);
        if let Some(p) = prev {
            x += sf.kern(p, id);
        }
        prev = Some(id);
        let glyph = id.with_scale_and_position(scale, ab_glyph::point(x, baseline));
        x += sf.h_advance(id);
        let Some(o) = font.outline_glyph(glyph) else { continue };
        let b = o.px_bounds();
        o.draw(|gx, gy, c| {
            let (px_, py_) = (b.min.x as i64 + gx as i64, b.min.y as i64 + gy as i64);
            if px_ >= 0 && py_ >= 0 && (px_ as u32) < w && (py_ as u32) < h {
                let i = (py_ as u32 * w + px_ as u32) as usize;
                g[i] = g[i].max((c.clamp(0.0, 1.0) * 255.0).round() as u8);
            }
        });
    }
    Some(g)
}

fn drawtext_canvas(ffmpeg: &Path, text: &str, px: u32, w: u32, h: u32) -> Option<Vec<u8>> {
    static N: AtomicU32 = AtomicU32::new(0);
    if !cfg!(windows) {
        return None;
    }
    let font = font_file()?;
    let file = std::env::temp_dir().join(format!(
        "consolecast-text-{}-{}.txt",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&file, text.as_bytes()).ok()?;
    let vf = format!(
        "drawtext=fontfile='{}':textfile='{}':expansion=none:fontsize={px}:fontcolor=white:x={}:y=(h-text_h)/2",
        filter_path(&font),
        filter_path(&file.to_string_lossy()),
        px / 2
    );
    let out = command(ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            &format!("color=c=black:s={w}x{h}:d=1"),
            "-vf",
            &vf,
        ])
        .args([
            "-frames:v",
            "1",
            "-pix_fmt",
            "gray",
            "-f",
            "rawvideo",
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let _ = std::fs::remove_file(&file);
    let out = out.ok()?;
    if !out.status.success() || out.stdout.len() != (w * h) as usize {
        return None;
    }
    Some(out.stdout)
}

/// Crops a coverage canvas to its ink.
fn crop_to_ink(g: Vec<u8>, w: u32, h: u32) -> Option<Text> {
    let (mut x0, mut y0, mut x1, mut y1) = (w, h, 0, 0);
    for y in 0..h {
        for x in 0..w {
            if g[(y * w + x) as usize] > 8 {
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x + 1);
                y1 = y1.max(y + 1);
            }
        }
    }
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let (tw, th) = (x1 - x0, y1 - y0);
    let mut a = Vec::with_capacity((tw * th) as usize);
    for y in y0..y1 {
        a.extend_from_slice(&g[(y * w + x0) as usize..(y * w + x1) as usize]);
    }
    Some(Text { w: tw, h: th, a })
}

fn draw_text(l: &mut Layer, t: &Text, x: u32, y: u32, max_w: u32, c: [u8; 3], alpha: f32) {
    for ty in 0..t.h {
        for tx in 0..t.w.min(max_w) {
            let a = t.a[(ty * t.w + tx) as usize];
            if a > 0 {
                l.put(x + tx, y + ty, c, a as f32 / 255.0 * alpha);
            }
        }
    }
}

/// A transparent sprite of this size.
pub fn blank(size: (u32, u32)) -> Vec<u8> {
    vec![0u8; (size.0 * size.1 * 4) as usize]
}

/// Draws the frame `s` describes. `ffmpeg` renders the gamertag and reads
/// custom PNGs; without it those parts are left out.
pub fn build(ffmpeg: Option<&Path>, s: &CameraSettings) -> Art {
    let (cw, ch) = canvas_size(s.size);
    let inner = RectU {
        x: PAD,
        y: PAD,
        w: cw - 2 * PAD,
        h: ch - 2 * PAD,
    };
    let mut note = None;
    if s.frame == FrameStyle::Custom {
        match ffmpeg.and_then(|f| custom(f, s, inner, cw, ch)) {
            Some(a) => return a,
            // No PNG added yet: the frame list says how to add one.
            None if s.custom_frame.is_empty() => {}
            None => note = Some("Couldn't read your frame PNG, so no frame is shown.".to_string()),
        }
    }
    let style = if s.frame == FrameStyle::Custom {
        FrameStyle::None
    } else {
        s.frame
    };
    let k = scale_k(s.size);
    let w = cam_width(s.size);
    let (bw, bh) = if style == FrameStyle::Circle {
        (circle_d(w), circle_d(w))
    } else {
        (w, (w * 9 / 16) & !1)
    };

    // Gamertag plate
    let want_tag = style.has_tag() && s.show_tag && !s.gamertag.trim().is_empty();
    let tag = if want_tag {
        ffmpeg.and_then(|f| render_text(f, s.gamertag.trim(), (26.0 * k) as u32))
    } else {
        None
    };
    if want_tag && tag.is_none() {
        note = Some("Couldn't draw the gamertag (no font or ffmpeg).".into());
    }
    let line2 = match &tag {
        Some(_) if !s.second_line.trim().is_empty() => {
            ffmpeg.and_then(|f| render_text(f, s.second_line.trim(), (17.0 * k) as u32))
        }
        _ => None,
    };
    let esports = style == FrameStyle::Esports;
    let (padx, pady, gap2) = ((12.0 * k) as u32, (8.0 * k) as u32, (5.0 * k) as u32);
    let plate = tag.as_ref().map(|t| {
        let text_w = t.w.max(line2.as_ref().map_or(0, |l| l.w));
        let text_h = t.h + line2.as_ref().map_or(0, |l| gap2 + l.h);
        let pw = if esports {
            bw
        } else {
            (text_w + 2 * padx).min(inner.w)
        };
        let ph = (text_h + 2 * pady).max(if esports { (40.0 * k) as u32 } else { 0 });
        (pw, ph)
    });
    // Clear of whatever the frame draws outside the window.
    let gap = match style {
        FrameStyle::Esports => 0,
        FrameStyle::Arcade => (22.0 * k) as u32,
        FrameStyle::Hud => (16.0 * k) as u32,
        _ => (10.0 * k) as u32,
    };
    let block_h = (bh + plate.map_or(0, |(_, ph)| gap + ph)).min(inner.h);
    let top = if s.corner.top() {
        inner.y
    } else {
        inner.y + inner.h - block_h
    };
    let bx = if s.corner.left() {
        inner.x
    } else {
        inner.x + inner.w - bw
    };
    let cam = RectU {
        x: bx,
        y: top,
        w: bw,
        h: bh,
    };
    let b = Bx {
        x: bx as f32,
        y: top as f32,
        w: bw as f32,
        h: bh as f32,
    };

    let mut under = Layer::new(cw, ch);
    let mut over = Layer::new(cw, ch);
    let a = s.accent;
    let pad = PAD as f32;
    let mut glows = false;
    let (rt, rb) = match style {
        FrameStyle::None => (14.0 * k, 14.0 * k),
        FrameStyle::Neon => (18.0 * k, 18.0 * k),
        FrameStyle::Hud | FrameStyle::Glitch => (3.0, 3.0),
        FrameStyle::Circle => (b.w / 2.0, b.w / 2.0),
        FrameStyle::Arcade => (0.0, 0.0),
        FrameStyle::Esports => (14.0 * k, 0.0),
        FrameStyle::Custom => unreachable!(),
    };
    let sd = |x: f32, y: f32| b.sd(x, y, rt, rb);
    match style {
        FrameStyle::None | FrameStyle::Custom => {}
        FrameStyle::Neon | FrameStyle::Circle => {
            glows = true;
            let t = if style == FrameStyle::Circle {
                6.0 * k
            } else {
                4.0 * k
            };
            under.paint(b.area(pad), a, |x, y| glow(sd(x, y), 9.0 * k, 0.75));
            over.paint(b.area(2.0), a, |x, y| band(sd(x, y), -t / 2.0, t));
        }
        FrameStyle::Hud => {
            over.paint(b.area(2.0), a, |x, y| band(sd(x, y), -1.0, 2.0) * 0.45);
            let (o, len, t) = (8.0 * k, 34.0 * k, 5.0 * k);
            let (l, r, tp, bt) = (b.x - o, b.x + b.w + o, b.y - o, b.y + b.h + o);
            for (x, y, w, h) in [
                (l, tp, len, t),
                (l, tp, t, len),
                (r - len, tp, len, t),
                (r - t, tp, t, len),
                (l, bt - t, len, t),
                (l, bt - len, t, len),
                (r - len, bt - t, len, t),
                (r - t, bt - len, t, len),
            ] {
                let bar = Bx { x, y, w, h };
                over.paint(bar.area(1.0), a, |px, py| fill(bar.sd(px, py, 0.0, 0.0)));
            }
        }
        FrameStyle::Glitch => {
            let off = 8.0 * k;
            for (dx, c) in [(-off, CYAN), (off, RED)] {
                let g = Bx { x: b.x + dx, ..b };
                under.paint(g.area(1.0), c, |x, y| fill(g.sd(x, y, 3.0, 3.0)));
            }
            over.paint(b.area(2.0), WHITE, |x, y| band(sd(x, y), -1.5 * k, 3.0 * k));
        }
        FrameStyle::Arcade => {
            over.paint(b.area(16.0 * k), a, |x, y| {
                let d = sd(x, y);
                band(d, 3.0 * k, 6.0 * k).max(band(d, 12.0 * k, 3.0 * k))
            });
        }
        FrameStyle::Esports => {
            over.paint(b.area(2.0), a, |x, y| band(sd(x, y), -1.5 * k, 3.0 * k));
        }
    }

    // Plate and its text.
    if let (Some(t), Some((pw, ph))) = (&tag, plate) {
        let py = top + bh + gap;
        let px = if style == FrameStyle::Circle {
            (bx + bw / 2)
                .saturating_sub(pw / 2)
                .clamp(inner.x, inner.x + inner.w - pw)
        } else if s.corner.left() || esports {
            bx
        } else {
            inner.x + inner.w - pw
        };
        let pb = Bx {
            x: px as f32,
            y: py as f32,
            w: pw as f32,
            h: ph as f32,
        };
        let (fill_c, r_top, r_bot) = match style {
            FrameStyle::Glitch => (WHITE, 3.0, 3.0),
            FrameStyle::Hud | FrameStyle::Arcade => (a, 2.0, 2.0),
            FrameStyle::Esports => (a, 0.0, 14.0 * k),
            _ => (a, 8.0 * k, 8.0 * k),
        };
        over.paint(pb.area(1.0), fill_c, |x, y| fill(pb.sd(x, y, r_top, r_bot)));
        let text_h = t.h + line2.as_ref().map_or(0, |l| gap2 + l.h);
        let ty = py + (ph - text_h) / 2;
        let max_w = pw.saturating_sub(2 * padx);
        draw_text(&mut over, t, px + padx, ty, max_w, DARK, 1.0);
        if let Some(l) = &line2 {
            draw_text(&mut over, l, px + padx, ty + t.h + gap2, max_w, DARK, 0.75);
        }
    }

    // Camera window shape.
    let mut mask = vec![0u8; (bw * bh) as usize];
    for y in 0..bh {
        for x in 0..bw {
            let v = fill(sd((bx + x) as f32 + 0.5, (top + y) as f32 + 0.5));
            mask[(y * bw + x) as usize] = (v * 255.0).round() as u8;
        }
    }
    Art {
        w: cw,
        h: ch,
        cam,
        under: under.bytes(),
        over: over.bytes(),
        mask,
        glows,
        note,
    }
}

/// Reads a PNG frame scaled to fit `inner`, pushed into the chosen corner.
fn load_png(ffmpeg: &Path, path: &str, w: u32, h: u32, top: bool, left: bool) -> Option<Vec<u8>> {
    let x = if left { "0" } else { "(ow-iw)" };
    let y = if top { "0" } else { "(oh-ih)" };
    let vf = format!(
        "scale={w}:{h}:force_original_aspect_ratio=decrease:flags=lanczos,format=rgba,pad={w}:{h}:{x}:{y}:color=black@0"
    );
    let out = command(ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(path)
        .args([
            "-vf",
            &vf,
            "-frames:v",
            "1",
            "-pix_fmt",
            "rgba",
            "-f",
            "rawvideo",
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    (out.status.success() && out.stdout.len() == (w * h * 4) as usize).then_some(out.stdout)
}

/// A frame from the user's PNG. Its see-through middle (found by filling
/// outwards from the centre of the picture) becomes the camera window.
fn custom(ffmpeg: &Path, s: &CameraSettings, inner: RectU, cw: u32, ch: u32) -> Option<Art> {
    if s.custom_frame.is_empty() {
        return None;
    }
    let img = load_png(
        ffmpeg,
        &s.custom_frame,
        inner.w,
        inner.h,
        s.corner.top(),
        s.corner.left(),
    )?;
    let (iw, ih) = (inner.w, inner.h);
    let alpha = |x: u32, y: u32| img[((y * iw + x) * 4 + 3) as usize];
    // The picture's own extent (the padding around it is transparent).
    let (mut x0, mut y0, mut x1, mut y1) = (iw, ih, 0, 0);
    for y in 0..ih {
        for x in 0..iw {
            if alpha(x, y) > 16 {
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x + 1);
                y1 = y1.max(y + 1);
            }
        }
    }
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let (cx, cy) = ((x0 + x1) / 2, (y0 + y1) / 2);
    let mut hole = vec![false; (iw * ih) as usize];
    let mut win = RectU {
        x: x0,
        y: y0,
        w: x1 - x0,
        h: y1 - y0,
    };
    if alpha(cx, cy) < 128 {
        let mut stack = vec![(cx, cy)];
        let (mut hx0, mut hy0, mut hx1, mut hy1) = (cx, cy, cx + 1, cy + 1);
        while let Some((x, y)) = stack.pop() {
            let i = (y * iw + x) as usize;
            if hole[i] || alpha(x, y) >= 128 {
                continue;
            }
            hole[i] = true;
            hx0 = hx0.min(x);
            hy0 = hy0.min(y);
            hx1 = hx1.max(x + 1);
            hy1 = hy1.max(y + 1);
            if x > x0 {
                stack.push((x - 1, y));
            }
            if x + 1 < x1 {
                stack.push((x + 1, y));
            }
            if y > y0 {
                stack.push((x, y - 1));
            }
            if y + 1 < y1 {
                stack.push((x, y + 1));
            }
        }
        // A little past the hole's edge, so its soft edge has camera under it.
        let gx0 = hx0.saturating_sub(2).max(x0);
        let gy0 = hy0.saturating_sub(2).max(y0);
        win = RectU {
            x: gx0,
            y: gy0,
            w: (hx1 + 2).min(x1) - gx0,
            h: (hy1 + 2).min(y1) - gy0,
        };
    }
    win.w &= !1;
    win.h &= !1;
    if win.w < 16 || win.h < 16 {
        return None;
    }
    let cam = RectU {
        x: inner.x + win.x,
        y: inner.y + win.y,
        ..win
    };
    let mut mask = vec![0u8; (win.w * win.h) as usize];
    let any_hole = hole.iter().any(|h| *h);
    for y in 0..win.h {
        for x in 0..win.w {
            let (ix, iy) = (win.x + x, win.y + y);
            mask[(y * win.w + x) as usize] = if !any_hole || hole[(iy * iw + ix) as usize] {
                255
            } else {
                alpha(ix, iy)
            };
        }
    }
    let mut over = vec![0u8; (cw * ch * 4) as usize];
    for y in 0..ih {
        for x in 0..iw {
            let s = ((y * iw + x) * 4) as usize;
            let d = (((inner.y + y) * cw + inner.x + x) * 4) as usize;
            let a = img[s + 3] as u32;
            for k in 0..3 {
                over[d + k] = (img[s + k] as u32 * a / 255) as u8;
            }
            over[d + 3] = a as u8;
        }
    }
    Some(Art {
        w: cw,
        h: ch,
        cam,
        under: vec![0u8; (cw * ch * 4) as usize],
        over,
        mask,
        glows: false,
        note: None,
    })
}

/// The colour shown in the camera window before the webcam's first picture.
const NO_PICTURE: [u32; 3] = [0x2B, 0x2B, 0x33];

/// Puts one webcam picture into the frame. `voice` (0..1) brightens a glow.
/// `out` becomes straight-alpha RGBA of `art.w`×`art.h`.
pub fn compose(art: &Art, cam: Option<&CamFrame>, voice: f32, out: &mut Vec<u8>) {
    let (w, h) = (art.w, art.h);
    out.resize((w * h * 4) as usize, 0);
    let c = art.cam;
    let cam = cam.filter(|f| f.w == c.w && f.h == c.h && f.rgba.len() == (c.w * c.h * 4) as usize);
    let g = if art.glows {
        ((0.55 + 0.45 * (voice * 3.0).min(1.0)) * 256.0) as u32
    } else {
        256
    };
    for y in 0..h {
        for x in 0..w {
            let i = ((y * w + x) * 4) as usize;
            let mut p = [0u32; 4];
            for k in 0..4 {
                p[k] = art.under[i + k] as u32 * g >> 8;
            }
            if c.contains(x, y) {
                let mi = ((y - c.y) * c.w + (x - c.x)) as usize;
                // The webcam's own alpha: see-through where a green screen
                // was, and the frame's backing there goes too, so the game
                // shows behind you.
                let ca = cam.map_or(255, |f| f.rgba[mi * 4 + 3] as u32);
                let mask = art.mask[mi] as u32;
                if ca < 255 {
                    let keep = 255 * 255 - mask * (255 - ca);
                    for v in &mut p {
                        *v = *v * keep / (255 * 255);
                    }
                }
                let m = mask * ca / 255;
                if m > 0 {
                    let src = match cam {
                        Some(f) => [
                            f.rgba[mi * 4] as u32,
                            f.rgba[mi * 4 + 1] as u32,
                            f.rgba[mi * 4 + 2] as u32,
                        ],
                        None => NO_PICTURE,
                    };
                    for k in 0..3 {
                        p[k] = (src[k] * m + p[k] * (255 - m)) / 255;
                    }
                    p[3] = (255 * m + p[3] * (255 - m)) / 255;
                }
            }
            let oa = art.over[i + 3] as u32;
            if oa > 0 {
                for k in 0..4 {
                    p[k] = art.over[i + k] as u32 + p[k] * (255 - oa) / 255;
                }
            }
            let a = p[3].min(255);
            out[i + 3] = a as u8;
            for k in 0..3 {
                out[i + k] = if a == 0 {
                    0
                } else {
                    (p[k] * 255 / a).min(255) as u8
                };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Corner;

    fn px(buf: &[u8], w: u32, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * w + x) * 4) as usize;
        [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
    }

    #[test]
    fn every_frame_keeps_the_sprite_size_and_shows_the_camera() {
        for size in CamSize::ALL {
            for corner in Corner::ALL {
                for frame in FrameStyle::ALL {
                    let s = CameraSettings {
                        frame,
                        corner,
                        size,
                        ..Default::default()
                    };
                    let art = build(None, &s);
                    assert_eq!((art.w, art.h), canvas_size(size), "{frame:?} {size:?}");
                    let c = art.cam;
                    assert!(
                        c.x + c.w <= art.w && c.y + c.h <= art.h,
                        "{frame:?} window inside the sprite"
                    );
                    assert!(c.w % 2 == 0 && c.h % 2 == 0);
                    let cam = CamFrame {
                        seq: 1,
                        w: c.w,
                        h: c.h,
                        rgba: [200u8, 10, 20, 255].repeat((c.w * c.h) as usize),
                    };
                    let mut out = Vec::new();
                    compose(&art, Some(&cam), 0.0, &mut out);
                    assert_eq!(out.len(), (art.w * art.h * 4) as usize);
                    // Middle of the window is the webcam; the sprite's far corner is see-through.
                    assert_eq!(
                        px(&out, art.w, c.x + c.w / 2, c.y + c.h / 2),
                        [200, 10, 20, 255],
                        "{frame:?}"
                    );
                    let (fx, fy) = (
                        if corner.left() { art.w - 1 } else { 0 },
                        if corner.top() { art.h - 1 } else { 0 },
                    );
                    assert_eq!(
                        px(&out, art.w, fx, fy)[3],
                        0,
                        "{frame:?} {corner:?} far corner"
                    );
                    // The window hugs the chosen corner.
                    if corner.top() {
                        assert_eq!(c.y, PAD);
                    }
                    if corner.left() {
                        assert_eq!(c.x, PAD);
                    }
                }
            }
        }
    }

    #[test]
    fn neon_border_is_the_accent_colour() {
        let s = CameraSettings {
            frame: FrameStyle::Neon,
            accent: [0x22, 0xD3, 0xEE],
            ..Default::default()
        };
        let art = build(None, &s);
        let mut out = Vec::new();
        compose(&art, None, 1.0, &mut out);
        let c = art.cam;
        let edge = px(&out, art.w, c.x + c.w / 2, c.y + 1);
        assert_eq!(&edge[..3], &[0x22, 0xD3, 0xEE]);
        // Glow just outside the window.
        assert!(px(&out, art.w, c.x + c.w / 2, c.y.saturating_sub(4))[3] > 40);
    }

    /// Needs ffmpeg on PATH: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn gamertag_and_custom_png_frames() {
        let ffmpeg = crate::streamer::find_ffmpeg("").expect("ffmpeg on PATH");
        let s = CameraSettings {
            frame: FrameStyle::Hud,
            gamertag: "Player One".into(),
            second_line: "Team Lime".into(),
            ..Default::default()
        };
        let with = build(Some(&ffmpeg), &s);
        assert!(with.note.is_none(), "{:?}", with.note);
        let without = build(
            None,
            &CameraSettings {
                gamertag: String::new(),
                ..s.clone()
            },
        );
        let ink = |a: &Art| a.over.chunks(4).filter(|p| p[3] > 0).count();
        assert!(ink(&with) > ink(&without) + 1000, "the plate is drawn");

        // A 16:9 PNG with a purple border and a see-through middle.
        let dir = std::env::temp_dir().join("consolecast-test");
        std::fs::create_dir_all(&dir).unwrap();
        let png = dir.join("frame.png");
        let ok = command(&ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "color=c=0x7C3AED:s=1280x720:d=1,format=rgba"])
            .args(["-vf", "geq=r='r(X,Y)':g='g(X,Y)':b='b(X,Y)':a='if(between(X,80,1199)*between(Y,80,639),0,255)'", "-frames:v", "1"])
            .arg(&png)
            .status()
            .unwrap()
            .success();
        assert!(ok);
        let s = CameraSettings {
            frame: FrameStyle::Custom,
            custom_frame: png.to_string_lossy().into(),
            corner: Corner::BottomRight,
            ..Default::default()
        };
        let art = build(Some(&ffmpeg), &s);
        assert!(art.note.is_none(), "{:?}", art.note);
        let (cw, _) = canvas_size(s.size);
        let inner_w = cw - 2 * PAD;
        // The window is the hole: ~ (1120/1280) of the frame's width.
        let expect = inner_w as f32 * 1120.0 / 1280.0;
        assert!(
            (art.cam.w as f32 - expect).abs() < 8.0,
            "window {} vs {expect}",
            art.cam.w
        );
        let mut out = Vec::new();
        compose(&art, None, 0.0, &mut out);
        let c = art.cam;
        assert_eq!(
            px(&out, art.w, c.x + c.w / 2, c.y + c.h / 2)[..3],
            [0x2B, 0x2B, 0x33],
            "no-picture colour in the hole"
        );
        let border = px(&out, art.w, art.w - PAD - 4, c.y + c.h / 2);
        assert_eq!(border, [0x7C, 0x3A, 0xED, 255], "PNG border on top");
    }
}
