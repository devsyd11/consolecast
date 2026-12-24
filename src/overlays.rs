//! Overlays: pictures, text and clocks over the game. They are all drawn
//! here onto one see-through 1920×1080 layer, which the preview shows and
//! every live stream and recording lays over the game (so viewers see
//! exactly what the preview shows). The layer is redrawn when an overlay
//! changes and once a second for clocks; streams take it twice a
//! second, or more often when something in it moves.

use crate::config::{Cover, OverlayItem, OverlayKind, Scene};
use crate::browser::{Frames, Key};
use crate::chat::{ChatEvent, EventKind, Feed};
use crate::streamer::{Layer, Sprite, SpriteSlot};
use crate::media::VideoFrames;
use crate::transition::{Transition, TransitionKind, blend};
use eframe::egui;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// The layer's size: overlays are placed on a 1080p picture and scaled with
/// the stream.
pub const CANVAS: (u32, u32) = (1920, 1080);
/// How often streams take the layer (it changes rarely; a clock once a second).
pub const LAYER_FPS: u32 = 2;
/// …and while scenes change smoothly or a video plays.
pub const SMOOTH_FPS: u32 = 30;

/// Where a visible overlay was drawn: id and (x, y, w, h) on the canvas.
pub type Boxes = Arc<Mutex<Vec<(u64, [f32; 4])>>>;

/// What fills the picture under the overlays, hiding the game.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Backdrop {
    /// The game shows.
    #[default]
    None,
    Color([u8; 3]),
    /// A picture filling the frame (the colour where it can't be read).
    Image(String, [u8; 3]),
}

impl Backdrop {
    pub fn of(scene: &Scene) -> Backdrop {
        match scene.cover {
            Cover::None => Backdrop::None,
            Cover::Color => Backdrop::Color(scene.cover_color),
            Cover::Image if scene.cover_image.is_empty() => Backdrop::Color(scene.cover_color),
            Cover::Image => Backdrop::Image(scene.cover_image.clone(), scene.cover_color),
        }
    }
}

struct Wanted {
    /// The scene the items belong to (web pages are kept per scene).
    scene: u64,
    items: Vec<OverlayItem>,
    hidden: bool,
    back: Backdrop,
    ffmpeg: Option<PathBuf>,
    /// How this scene came in.
    trans: Transition,
    /// The number of the stinger it comes in with.
    sting: u64,
}

pub struct Overlays {
    pub sprite: SpriteSlot,
    pub boxes: Boxes,
    /// Alerts that just came on screen (for their sounds).
    pub popped: Arc<Mutex<Vec<EventKind>>>,
    wanted: Arc<Mutex<Wanted>>,
    version: Arc<AtomicU64>,
    last: Option<(Vec<OverlayItem>, bool, Backdrop)>,
    scene: u64,
    trans: Transition,
    /// Stingers so far, and how the last one is doing: its number × 4, plus 1
    /// before the scene changes underneath, 2 after (0 = none on).
    stings: u64,
    stinger: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

/// A scene change going on.
struct Change {
    from: Arc<Vec<u8>>,
    since: Instant,
    how: Transition,
    /// A stinger: its number, when its first picture came, and what was
    /// shown last (its picture, and whether the scene had changed).
    sting: u64,
    began: Option<Instant>,
    last: Option<(usize, bool)>,
}

/// Where a stinger's pictures are kept (no scene has this id).
fn sting_key(n: u64) -> Key {
    (u64::MAX, n)
}

impl Overlays {
    pub fn start(ctx: egui::Context, pages: Frames, videos: VideoFrames, chat: Arc<Feed>) -> Overlays {
        let sprite: SpriteSlot = Arc::new(Mutex::new(Sprite::default()));
        let boxes: Boxes = Arc::new(Mutex::new(Vec::new()));
        let wanted = Arc::new(Mutex::new(Wanted { scene: 0, items: Vec::new(), hidden: false, back: Backdrop::None, ffmpeg: None, trans: Transition::default(), sting: 0 }));
        let stinger = Arc::new(AtomicU64::new(0));
        let version = Arc::new(AtomicU64::new(0));
        let popped = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (popped, stinger) = (popped.clone(), stinger.clone());
            let (sprite, boxes, wanted, version, stop) = (sprite.clone(), boxes.clone(), wanted.clone(), version.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut cache = Cache::default();
                let mut drawn_gen = u64::MAX;
                let mut drawn_clock = String::new();
                let mut drawn_pages = u64::MAX;
                // The scene as drawn, and the change to it still going on:
                // the picture it started from, since when, and how.
                let mut drawn_scene = 0;
                let mut cur = Arc::new(Vec::new());
                let mut change: Option<Change> = None;
                // What was shown last, without a stinger over it.
                let mut base = Arc::new(Vec::new());
                while !stop.load(Ordering::Relaxed) {
                    let began = Instant::now();
                    let g = version.load(Ordering::Relaxed);
                    let (scene, items, hidden, back, ffmpeg, trans, sting) = {
                        let w = wanted.lock().unwrap();
                        (w.scene, w.items.clone(), w.hidden, w.back.clone(), w.ffmpeg.clone(), w.trans.clone(), w.sting)
                    };
                    let clock = if items.iter().any(|i| i.visible && i.kind == OverlayKind::Clock) { clock_key() } else { String::new() };
                    let shows = |k: OverlayKind| !hidden && items.iter().any(|i| i.visible && i.kind == k);
                    let mut page_v = if shows(OverlayKind::Browser) { pages.version() } else { 0 };
                    if shows(OverlayKind::Video) {
                        page_v = page_v.wrapping_add(videos.version() << 12);
                    }
                    if shows(OverlayKind::Alert) {
                        // New events, and smooth moves while one shows.
                        page_v = page_v.wrapping_add(chat.version() << 24);
                        if cache.alert.busy() {
                            let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
                            page_v = page_v.wrapping_add((ms / 40) << 34);
                        }
                    }
                    if shows(OverlayKind::Chat) {
                        // New messages, and (when they fade) once a second.
                        page_v = page_v.wrapping_add(chat.version() << 20);
                        if items.iter().any(|i| i.kind == OverlayKind::Chat && i.fade_secs > 0) {
                            page_v = page_v.wrapping_add(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()) << 40);
                        }
                    }
                    let redraw = g != drawn_gen || clock != drawn_clock || page_v != drawn_pages;
                    if redraw {
                        drawn_gen = g;
                        drawn_clock = clock;
                        drawn_pages = page_v;
                        let page = |id: u64| pages.get((scene, id)).or_else(|| videos.get((scene, id)));
                        let shape = |id: u64| videos.shape((scene, id));
                        let (rgba, b) = render(&items, hidden, &back, ffmpeg.as_deref(), &mut cache, &page, &shape, &chat);
                        *boxes.lock().unwrap() = b;
                        if let Some(k) = cache.alert.fresh.take() {
                            popped.lock().unwrap().push(k);
                        }
                        cur = Arc::new(rgba);
                        if scene != drawn_scene {
                            // Starts from what viewers see now, even half way
                            // through another change.
                            let moves = trans.stings() || !matches!(trans.kind, TransitionKind::Cut | TransitionKind::Stinger);
                            change = (drawn_scene != 0 && moves && base.len() == cur.len())
                                .then(|| Change { from: base.clone(), since: Instant::now(), how: trans, sting, began: None, last: None });
                            if change.is_none() {
                                let _ = stinger.compare_exchange(sting * 4 + 1, 0, Ordering::Relaxed, Ordering::Relaxed);
                            }
                            drawn_scene = scene;
                        }
                    }
                    let stinging = change.as_ref().is_some_and(|c| c.how.stings());
                    let mut fresh = redraw || change.is_some();
                    if fresh {
                        let mut pic = cur.clone();
                        let mut over = None;
                        let mut done = false;
                        if let Some(c) = change.as_mut().filter(|_| stinging) {
                            let k = sting_key(c.sting);
                            over = videos.get(k);
                            if over.is_some() {
                                c.began.get_or_insert_with(Instant::now);
                            }
                            // Until it starts (or if it can't), and to its end.
                            done = over.is_none() && (c.began.is_some() || videos.failed(k) || c.since.elapsed() > Duration::from_secs(3));
                            let cut = done || c.began.is_some_and(|t| t.elapsed() >= Duration::from_millis(c.how.cut_ms as u64));
                            if !cut {
                                pic = c.from.clone();
                            }
                            let _ = stinger.compare_exchange(c.sting * 4 + 1, c.sting * 4 + 1 + cut as u64, Ordering::Relaxed, Ordering::Relaxed);
                            let now = (over.as_ref().map_or(0, |i| Arc::as_ptr(i) as usize), cut);
                            fresh = redraw || c.last != Some(now);
                            c.last = Some(now);
                            if done {
                                let _ = stinger.compare_exchange(c.sting * 4 + 2, 0, Ordering::Relaxed, Ordering::Relaxed);
                            }
                        } else if let Some(c) = &change {
                            let t = c.since.elapsed().as_secs_f32() / c.how.time().as_secs_f32();
                            done = t >= 1.0;
                            if !done {
                                pic = Arc::new(blend(&c.from, &cur, CANVAS.0 as usize, c.how.kind, t));
                            }
                        }
                        if done {
                            change = None;
                        }
                        base = pic.clone();
                        if let Some(i) = over.filter(|_| fresh) {
                            let (x, y) = ((CANVAS.0 as i32 - i.w as i32) / 2, (CANVAS.1 as i32 - i.h as i32) / 2);
                            blit(Arc::<Vec<u8>>::make_mut(&mut pic).as_mut_slice(), &i, x, y);
                        }
                        if !fresh {
                            std::thread::sleep(Duration::from_millis(4));
                            continue;
                        }
                        let mut s = sprite.lock().unwrap();
                        *s = Sprite { seq: s.seq + 1, w: CANVAS.0, h: CANVAS.1, rgba: pic };
                        drop(s);
                        ctx.request_repaint();
                    }
                    let pause = if stinging {
                        Duration::from_millis(4)
                    } else if change.is_some() {
                        Duration::from_millis(33).saturating_sub(began.elapsed())
                    } else if shows(OverlayKind::Video) {
                        Duration::from_millis(4)
                    } else { Duration::from_millis(20) };
                    std::thread::sleep(pause);
                }
            })
        };
        Overlays { stings: 0, stinger, sprite, boxes, popped, wanted, version, last: None, scene: 0, trans: Transition::default(), stop, thread: Some(thread) }
    }

    /// Follows the settings (cheap when nothing changed).
    /// Draws a scene: its cover, then its overlays (unless `hidden`).
    /// A different scene than last time comes in with `trans`.
    /// With a stinger, returns the key its video is to be played under.
    pub fn show(&mut self, scene: &Scene, hidden: bool, ffmpeg: Option<&Path>, trans: &Transition) -> Option<Key> {
        let mut sting = None;
        if self.scene != scene.id {
            if trans.stings() && self.scene != 0 {
                self.stings += 1;
                sting = Some(sting_key(self.stings));
            }
            self.stinger.store(if sting.is_some() { self.stings * 4 + 1 } else { 0 }, Ordering::Relaxed);
            self.scene = scene.id;
            self.trans = trans.clone();
            self.last = None;
        }
        self.set(&scene.overlays, hidden, &Backdrop::of(scene), ffmpeg);
        sting
    }

    /// A stinger is playing: Some(whether the scene has changed under it).
    pub fn stinging(&self) -> Option<bool> {
        match self.stinger.load(Ordering::Relaxed) {
            0 => None,
            n => Some(n % 4 == 2),
        }
    }

    pub fn set(&mut self, items: &[OverlayItem], hidden: bool, back: &Backdrop, ffmpeg: Option<&Path>) {
        if self.last.as_ref().is_some_and(|(i, h, b)| i.as_slice() == items && *h == hidden && b == back) {
            return;
        }
        self.last = Some((items.to_vec(), hidden, back.clone()));
        *self.wanted.lock().unwrap() = Wanted { scene: self.scene, items: items.to_vec(), hidden, back: back.clone(), ffmpeg: ffmpeg.map(Path::to_path_buf), trans: self.trans.clone(), sting: self.stings };
        self.version.fetch_add(1, Ordering::Relaxed);
    }

    /// The layer for a stream or recording.
    /// `fps`: how often it's taken (see `ConsoleCastApp::gfx_layer`).
    pub fn layer(&self, fps: u32) -> Layer {
        Layer { size: CANVAS, fps, rect: None, sprite: self.sprite.clone(), shown: None }
    }
}

impl Drop for Overlays {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// A straight-alpha RGBA picture.
#[derive(Clone)]
pub struct Img {
    pub w: u32,
    pub h: u32,
    pub rgba: Vec<u8>,
}

#[derive(Default)]
struct Cache {
    images: HashMap<(String, u32), Option<Arc<Img>>>,
    texts: HashMap<(String, u32, [u8; 3]), Option<Arc<Img>>>,
    alert: AlertState,
}

/// Alerts waiting, and the one on screen.
#[derive(Default)]
struct AlertState {
    /// The last event taken (None until the first look: older ones are
    /// skipped).
    seen: Option<u64>,
    queue: VecDeque<ChatEvent>,
    now: Option<(ChatEvent, Instant)>,
    /// The one that just came on, until it's told (see `Overlays::popped`).
    fresh: Option<EventKind>,
}

impl AlertState {
    fn busy(&self) -> bool {
        self.now.is_some() || !self.queue.is_empty()
    }

    /// Takes new events and moves on: the one to draw and how far in it is.
    fn step(&mut self, feed: &Feed, secs: u32) -> Option<(ChatEvent, f32)> {
        let seen = *self.seen.get_or_insert_with(|| feed.last_event());
        let filter = feed.filter.lock().unwrap().clone();
        for e in feed.events_after(seen) {
            self.seen = Some(e.n.max(self.seen.unwrap_or(0)));
            if filter.allows(&e.kind) {
                self.queue.push_back(e);
            }
        }
        let secs = secs.clamp(2, 60) as f32;
        if self.now.as_ref().is_some_and(|(_, t)| t.elapsed().as_secs_f32() >= secs) {
            self.now = None;
        }
        if self.now.is_none() {
            // A long-waiting one (overlays were hidden, say) is let go.
            while self.queue.front().is_some_and(|e| e.at.elapsed() > Duration::from_secs(60)) {
                self.queue.pop_front();
            }
            self.now = self.queue.pop_front().map(|e| (e, Instant::now()));
            if let Some((e, _)) = &self.now {
                self.fresh = Some(e.kind.clone());
            }
        }
        self.now.as_ref().map(|(e, t)| (e.clone(), t.elapsed().as_secs_f32() / secs))
    }
}

/// Draws the visible overlays; returns the layer and where each one went.
fn render(
    items: &[OverlayItem],
    hidden: bool,
    back: &Backdrop,
    ffmpeg: Option<&Path>,
    cache: &mut Cache,
    page: &dyn Fn(u64) -> Option<Arc<Img>>,
    shape: &dyn Fn(u64) -> f32,
    chat: &Feed,
) -> (Vec<u8>, Vec<(u64, [f32; 4])>) {
    let (cw, ch) = CANVAS;
    let mut out = vec![0u8; (cw * ch * 4) as usize];
    let mut boxes = Vec::new();
    let fill = |out: &mut [u8], c: [u8; 3]| {
        for px in out.chunks_exact_mut(4) {
            px.copy_from_slice(&[c[0], c[1], c[2], 255]);
        }
    };
    match back {
        Backdrop::None => {}
        Backdrop::Color(c) => fill(&mut out, *c),
        Backdrop::Image(path, c) => {
            fill(&mut out, *c);
            let img = match ffmpeg {
                Some(ff) => cache.images.entry((path.clone(), 0)).or_insert_with(|| load_cover(ff, path).map(Arc::new)).clone(),
                None => None,
            };
            if let Some(img) = img {
                blit(&mut out, &img, 0, 0);
            }
        }
    }
    if hidden {
        return (out, boxes);
    }
    // Pictures kept a little while after they're no longer used.
    if cache.texts.len() > 400 {
        cache.texts.clear();
    }
    for it in items.iter().filter(|i| i.visible) {
        if it.kind == OverlayKind::Browser {
            // Drawn where the page goes even before its first picture, so
            // it can be found and dragged.
            let (_, _, ow, oh) = it.page();
            let x0 = (it.x * cw as f32 - ow as f32 / 2.0).round() as i32;
            let y0 = (it.y * ch as f32 - oh as f32 / 2.0).round() as i32;
            if let Some(img) = page(it.id) {
                blit(&mut out, &img, x0 + (ow as i32 - img.w as i32) / 2, y0 + (oh as i32 - img.h as i32) / 2);
            }
            boxes.push((it.id, [x0 as f32, y0 as f32, ow as f32, oh as f32]));
            continue;
        }
        if it.kind == OverlayKind::Video {
            let bh = it.size.clamp(0.02, 1.0) * ch as f32;
            let bw = bh * shape(it.id);
            let (x0, y0) = ((it.x * cw as f32 - bw / 2.0).round(), (it.y * ch as f32 - bh / 2.0).round());
            if let Some(img) = page(it.id) {
                let (w, h) = (bw.round().max(1.0) as u32, bh.round().max(1.0) as u32);
                // Decoded at another size while its size is being changed.
                if img.h.abs_diff(h) > 2 {
                    blit(&mut out, &resized(&img, w, h), x0 as i32, y0 as i32);
                } else {
                    blit(&mut out, &img, x0 as i32, y0 as i32);
                }
            }
            boxes.push((it.id, [x0, y0, bw, bh]));
            continue;
        }
        if it.kind == OverlayKind::Chat {
            boxes.push((it.id, draw_chat(&mut out, it, chat, cache)));
            continue;
        }
        if it.kind == OverlayKind::Alert {
            boxes.push((it.id, draw_alert(&mut out, it, chat, cache)));
            continue;
        }
        let px = (it.size.clamp(0.01, 1.0) * ch as f32).round().max(8.0) as u32;
        let img = match it.kind {
            OverlayKind::Image => {
                let (Some(ff), false) = (ffmpeg, it.path.is_empty()) else { continue };
                cache.images.entry((it.path.clone(), px)).or_insert_with(|| load_image(ff, &it.path, px).map(Arc::new)).clone()
            }
            OverlayKind::Browser | OverlayKind::Chat | OverlayKind::Alert | OverlayKind::Video => continue,
            OverlayKind::Text | OverlayKind::Clock => {
                let text = if it.kind == OverlayKind::Clock { clock_text(it.clock_24h, it.clock_seconds) } else { it.text.trim().to_string() };
                if text.is_empty() {
                    continue;
                }
                cache.texts.entry((text.clone(), px, it.color)).or_insert_with(|| text_image(&text, px, it.color).map(Arc::new)).clone()
            }
        };
        let Some(img) = img else { continue };
        let pad = if it.kind == OverlayKind::Image || !it.plate { 0 } else { (px as f32 * 0.45) as u32 };
        let (bw, bh) = (img.w + pad * 2, img.h + pad * 2);
        let x0 = (it.x * cw as f32 - bw as f32 / 2.0).round() as i32;
        let y0 = (it.y * ch as f32 - bh as f32 / 2.0).round() as i32;
        if pad > 0 {
            plate(&mut out, x0, y0, bw, bh, pad as f32 * 0.9);
        }
        blit(&mut out, &img, x0 + pad as i32, y0 + pad as i32);
        boxes.push((it.id, [x0 as f32, y0 as f32, bw as f32, bh as f32]));
    }
    (out, boxes)
}

/// The chat box: the latest messages, newest at the bottom, each wrapped to
/// the box's width. Returns where the box is.
fn draw_chat(out: &mut [u8], it: &OverlayItem, chat: &Feed, cache: &mut Cache) -> [f32; 4] {
    let (cw, ch) = (CANVAS.0 as f32, CANVAS.1 as f32);
    let px = (it.size.clamp(0.01, 0.2) * ch).round().max(8.0) as u32;
    let line_h = (px as f32 * 1.3).round() as i32;
    let lines = it.chat_lines.clamp(1, 40) as i32;
    let pad = if it.plate { (px as f32 * 0.6) as i32 } else { 0 };
    let bw = (it.chat_w.clamp(0.08, 1.0) * cw).round() as i32;
    let bh = lines * line_h + pad * 2;
    let x0 = (it.x * cw - bw as f32 / 2.0).round() as i32;
    let y0 = (it.y * ch - bh as f32 / 2.0).round() as i32;
    let text_w = (bw - pad * 2).max(40) as f32;
    let fresh = |m: &crate::chat::ChatMsg| it.fade_secs == 0 || m.at.elapsed().as_secs() < it.fade_secs as u64;
    // Lines of the latest messages: (name part, its colour, the rest).
    let mut rows: Vec<(String, [u8; 3], String)> = Vec::new();
    for m in chat.latest(lines as usize).iter().filter(|m| fresh(m)) {
        let name = format!("{}: ", m.name);
        let mut avail = text_w - text_width(&name, px);
        let mut first = true;
        let mut cur = String::new();
        for word in m.text.split_whitespace() {
            let cand = if cur.is_empty() { word.to_string() } else { format!("{cur} {word}") };
            if cur.is_empty() || text_width(&cand, px) <= avail {
                cur = cand;
            } else {
                rows.push((if first { name.clone() } else { String::new() }, m.color, std::mem::take(&mut cur)));
                first = false;
                avail = text_w;
                cur = word.to_string();
            }
        }
        rows.push((if first { name } else { String::new() }, m.color, cur));
    }
    // Whole messages only: none that starts above the box.
    let mut skip = rows.len().saturating_sub(lines as usize);
    while skip < rows.len() && rows[skip].0.is_empty() {
        skip += 1;
    }
    let rows = &rows[skip..];
    if !rows.is_empty() && it.plate {
        let used = rows.len() as i32 * line_h + pad * 2;
        plate(out, x0, y0 + bh - used, bw as u32, used as u32, pad as f32 * 0.9);
    }
    let mut y = y0 + bh - pad - rows.len() as i32 * line_h;
    for (name, color, text) in rows {
        let mut x = x0 + pad;
        if !name.is_empty() {
            if let Some(img) = cached_text(cache, name, px, *color) {
                blit(out, &img, x, y);
                x += img.w as i32 - 2;
            }
        }
        if let Some(img) = cached_text(cache, text, px, it.color) {
            blit(out, &img, x, y);
        }
        y += line_h;
    }
    [x0 as f32, y0 as f32, bw as f32, bh as f32]
}

/// The alert card: a coloured bar, the headline, and what they said. It
/// rises and fades in, then fades out. Returns where it goes (also when
/// nothing shows, so it can be placed).
fn draw_alert(out: &mut [u8], it: &OverlayItem, feed: &Feed, cache: &mut Cache) -> [f32; 4] {
    let (cw, ch) = (CANVAS.0 as f32, CANVAS.1 as f32);
    let px = (it.size.clamp(0.015, 0.15) * ch).round().max(10.0) as u32;
    let small = ((px as f32) * 0.55).round().max(8.0) as u32;
    let pad = (px as f32 * 0.7) as i32;
    let bar = (px as f32 * 0.16).max(3.0) as i32;
    let rest_w = (cw * 0.26).max(px as f32 * 8.0);
    let rest_h = (px as f32 * 1.3 + small as f32 * 1.4 + pad as f32 * 2.0) as i32 + bar;
    let rest = [it.x * cw - rest_w / 2.0, it.y * ch - rest_h as f32 / 2.0, rest_w, rest_h as f32];
    let Some((e, f)) = cache.alert.step(feed, it.alert_secs) else { return rest };
    let secs = it.alert_secs.clamp(2, 60) as f32;
    let t = f * secs;
    let ease = |x: f32| 1.0 - (1.0 - x.clamp(0.0, 1.0)).powi(3);
    let a = ease(t / 0.45).min(ease((secs - t) / 0.5));
    if a <= 0.01 {
        return rest;
    }
    let accent = match e.kind {
        EventKind::Sub | EventKind::Resub(_) => [0x91, 0x46, 0xFF],
        EventKind::Gift(_) => [0xF4, 0x72, 0xB6],
        EventKind::Raid(_) => [0xFF, 0x9F, 0x1C],
        EventKind::Bits(_) => [0x2D, 0xD4, 0xBF],
    };
    let head = cached_text(cache, &e.headline(), px, it.color);
    let said: String = e.text.chars().take(90).collect();
    let msg = cached_text(cache, &said, small, [0xD4, 0xD4, 0xD8]);
    let inner = head.as_ref().map_or(0, |i| i.w).max(msg.as_ref().map_or(0, |i| i.w)) as f32;
    let w = (inner + pad as f32 * 2.0).max(rest_w).min(cw * 0.95) as i32;
    let h = pad * 2 + bar + head.as_ref().map_or(0, |i| i.h as i32) + msg.as_ref().map_or(0, |i| i.h as i32 + pad / 3);
    let rise = ((1.0 - ease(t / 0.45)) * px as f32 * 1.2) as i32;
    let x0 = (it.x * cw).round() as i32 - w / 2;
    let y0 = (it.y * ch).round() as i32 - h / 2 + rise;
    rounded(out, x0, y0, w as u32, h as u32, pad as f32 * 0.7, [0x0E, 0x0E, 0x12], 0.86 * a);
    rounded(out, x0, y0, w as u32, bar as u32, bar as f32 * 0.5, accent, a);
    let mut y = y0 + bar + pad;
    if let Some(img) = &head {
        blit_a(out, img, x0 + (w - img.w as i32) / 2, y, a);
        y += img.h as i32 + pad / 3;
    }
    if let Some(img) = &msg {
        blit_a(out, img, x0 + (w - img.w as i32) / 2, y, a);
    }
    [x0 as f32, y0 as f32, w as f32, h as f32]
}

fn cached_text(cache: &mut Cache, text: &str, px: u32, color: [u8; 3]) -> Option<Arc<Img>> {
    if text.trim().is_empty() {
        return None;
    }
    cache.texts.entry((text.to_string(), px, color)).or_insert_with(|| text_image(text, px, color).map(Arc::new)).clone()
}

/// How wide `text` is drawn `px` tall.
fn text_width(text: &str, px: u32) -> f32 {
    use ab_glyph::{Font, FontRef, PxScale, ScaleFont};
    let Some((data, index)) = font() else { return text.chars().count() as f32 * px as f32 * 0.55 };
    let Ok(font) = FontRef::try_from_slice_and_index(data, *index) else { return 0.0 };
    let sf = font.as_scaled(PxScale::from(px as f32));
    let mut w = 0.0;
    let mut prev = None;
    for c in text.chars().filter(|c| !c.is_control()) {
        let id = sf.glyph_id(c);
        if let Some(p) = prev {
            w += sf.kern(p, id);
        }
        w += sf.h_advance(id);
        prev = Some(id);
    }
    w
}

/// A quick `w`×`h` copy (nearest pixels).
fn resized(src: &Img, w: u32, h: u32) -> Img {
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        let row = (y * src.h / h * src.w) as usize * 4;
        for x in 0..w {
            let i = row + (x * src.w / w) as usize * 4;
            rgba.extend_from_slice(&src.rgba[i..i + 4]);
        }
    }
    Img { w, h, rgba }
}

/// "Over" for straight alpha: `src` at (x, y) onto the canvas.
fn blit(out: &mut [u8], src: &Img, x: i32, y: i32) {
    blit_a(out, src, x, y, 1.0)
}

/// `blit`, `a` see-through (1 = solid).
fn blit_a(out: &mut [u8], src: &Img, x: i32, y: i32, a: f32) {
    let (cw, ch) = (CANVAS.0 as i32, CANVAS.1 as i32);
    for sy in 0..src.h as i32 {
        let dy = y + sy;
        if dy < 0 || dy >= ch {
            continue;
        }
        for sx in 0..src.w as i32 {
            let dx = x + sx;
            if dx < 0 || dx >= cw {
                continue;
            }
            let s = ((sy as u32 * src.w + sx as u32) * 4) as usize;
            let sa = src.rgba[s + 3] as f32 / 255.0 * a;
            if sa <= 0.0 {
                continue;
            }
            let d = ((dy * cw + dx) * 4) as usize;
            if sa >= 1.0 {
                out[d..d + 4].copy_from_slice(&src.rgba[s..s + 4]);
                continue;
            }
            put(out, d, [src.rgba[s], src.rgba[s + 1], src.rgba[s + 2]], sa);
        }
    }
}

fn put(out: &mut [u8], d: usize, c: [u8; 3], sa: f32) {
    let da = out[d + 3] as f32 / 255.0;
    let oa = sa + da * (1.0 - sa);
    if oa <= 0.0 {
        return;
    }
    for k in 0..3 {
        let v = (c[k] as f32 * sa + out[d + k] as f32 * da * (1.0 - sa)) / oa;
        out[d + k] = v.round().clamp(0.0, 255.0) as u8;
    }
    out[d + 3] = (oa * 255.0).round() as u8;
}

/// A dark rounded plate behind text, so it reads on any game.
fn plate(out: &mut [u8], x: i32, y: i32, w: u32, h: u32, r: f32) {
    rounded(out, x, y, w, h, r, [0x0A, 0x0A, 0x0B], 0.62)
}

/// A rounded box of `color`, `alpha` solid.
fn rounded(out: &mut [u8], x: i32, y: i32, w: u32, h: u32, r: f32, color: [u8; 3], alpha: f32) {
    let (cw, ch) = (CANVAS.0 as i32, CANVAS.1 as i32);
    let r = r.min(h as f32 / 2.0);
    for py in 0..h as i32 {
        let dy = y + py;
        if dy < 0 || dy >= ch {
            continue;
        }
        for px in 0..w as i32 {
            let dx = x + px;
            if dx < 0 || dx >= cw {
                continue;
            }
            // Distance outside the rounded corner, for a soft edge.
            let qx = (px as f32 + 0.5 - w as f32 / 2.0).abs() - (w as f32 / 2.0 - r);
            let qy = (py as f32 + 0.5 - h as f32 / 2.0).abs() - (h as f32 / 2.0 - r);
            let d = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() - r;
            let a = (0.5 - d).clamp(0.0, 1.0) * alpha;
            if a > 0.0 {
                put(out, ((dy * cw + dx) * 4) as usize, color, a);
            }
        }
    }
}

fn font() -> Option<&'static (Vec<u8>, u32)> {
    static FONT: OnceLock<Option<(Vec<u8>, u32)>> = OnceLock::new();
    FONT.get_or_init(|| crate::frames::BOLD_FONTS.iter().find_map(|(p, i)| std::fs::read(p).ok().map(|d| (d, *i))))
        .as_ref()
}

/// One line of text, `px` tall (cap height to descender), in `color`.
fn text_image(text: &str, px: u32, color: [u8; 3]) -> Option<Img> {
    use ab_glyph::{Font, FontRef, PxScale, ScaleFont};
    let (data, index) = font()?;
    let font = FontRef::try_from_slice_and_index(data, *index).ok()?;
    let scale = PxScale::from(px as f32);
    let sf = font.as_scaled(scale);
    let text: String = text.chars().filter(|c| !c.is_control()).take(120).collect();
    let mut width = 0.0f32;
    let mut prev = None;
    for c in text.chars() {
        let id = sf.glyph_id(c);
        if let Some(p) = prev {
            width += sf.kern(p, id);
        }
        width += sf.h_advance(id);
        prev = Some(id);
    }
    let w = (width.ceil() as u32 + 2).min(CANVAS.0 * 2);
    let h = ((sf.ascent() - sf.descent()).ceil() as u32 + 2).max(1);
    if w <= 2 {
        return None;
    }
    let mut cov = vec![0f32; (w * h) as usize];
    let mut x = 1.0;
    let mut prev = None;
    for c in text.chars() {
        let id = sf.glyph_id(c);
        if let Some(p) = prev {
            x += sf.kern(p, id);
        }
        prev = Some(id);
        let g = id.with_scale_and_position(scale, ab_glyph::point(x, 1.0 + sf.ascent()));
        x += sf.h_advance(id);
        let Some(o) = font.outline_glyph(g) else { continue };
        let b = o.px_bounds();
        o.draw(|gx, gy, v| {
            let (px_, py_) = (b.min.x as i64 + gx as i64, b.min.y as i64 + gy as i64);
            if px_ >= 0 && py_ >= 0 && (px_ as u32) < w && (py_ as u32) < h {
                let i = (py_ as u32 * w + px_ as u32) as usize;
                cov[i] = cov[i].max(v.clamp(0.0, 1.0));
            }
        });
    }
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for a in cov {
        rgba.extend_from_slice(&[color[0], color[1], color[2], (a * 255.0).round() as u8]);
    }
    Some(Img { w, h, rgba })
}

/// Reads a picture through ffmpeg, `h` pixels tall (width keeps its shape).
fn load_image(ffmpeg: &Path, path: &str, h: u32) -> Option<Img> {
    let mut c = Command::new(ffmpeg);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000);
    }
    let out = c
        .args(["-hide_banner", "-loglevel", "error", "-i", path])
        .args(["-frames:v", "1", "-vf", &format!("scale=-1:{h}:flags=lanczos"), "-pix_fmt", "rgba", "-c:v", "pam", "-f", "image2pipe", "pipe:1"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    parse_pam(&out.stdout)
}

/// A picture scaled and cropped to fill the whole canvas.
fn load_cover(ffmpeg: &Path, path: &str) -> Option<Img> {
    let mut c = Command::new(ffmpeg);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000);
    }
    let (w, h) = CANVAS;
    let vf = format!("scale={w}:{h}:force_original_aspect_ratio=increase:flags=lanczos,crop={w}:{h}");
    let out = c
        .args(["-hide_banner", "-loglevel", "error", "-i", path])
        .args(["-frames:v", "1", "-vf", &vf, "-pix_fmt", "rgba", "-c:v", "pam", "-f", "image2pipe", "pipe:1"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    parse_pam(&out.stdout)
}

/// An RGBA PAM file (what ffmpeg's `pam` encoder writes).
fn parse_pam(data: &[u8]) -> Option<Img> {
    let end = data.windows(7).position(|w| w == b"ENDHDR\n")? + 7;
    let head = std::str::from_utf8(&data[..end]).ok()?;
    let field = |k: &str| head.lines().find_map(|l| l.strip_prefix(k)).and_then(|v| v.trim().parse::<u32>().ok());
    let (w, h, depth) = (field("WIDTH ")?, field("HEIGHT ")?, field("DEPTH ")?);
    if depth != 4 || data.len() < end + (w * h * 4) as usize {
        return None;
    }
    Some(Img { w, h, rgba: data[end..end + (w * h * 4) as usize].to_vec() })
}

/// The local time of day.
fn local_time() -> (u32, u32, u32) {
    #[cfg(windows)]
    {
        #[repr(C)]
        #[derive(Default)]
        struct SystemTime {
            year: u16,
            month: u16,
            dow: u16,
            day: u16,
            hour: u16,
            minute: u16,
            second: u16,
            ms: u16,
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetLocalTime(t: *mut SystemTime);
        }
        let mut t = SystemTime::default();
        // SAFETY: fills the struct it's given.
        unsafe { GetLocalTime(&mut t) };
        (t.hour as u32, t.minute as u32, t.second as u32)
    }
    #[cfg(unix)]
    {
        // SAFETY: localtime_r writes into the tm it's given.
        unsafe {
            let now = libc::time(std::ptr::null_mut());
            let mut tm: libc::tm = std::mem::zeroed();
            libc::localtime_r(&now, &mut tm);
            (tm.tm_hour as u32, tm.tm_min as u32, tm.tm_sec as u32)
        }
    }
}

fn clock_text(h24: bool, seconds: bool) -> String {
    let (h, m, s) = local_time();
    let sec = if seconds { format!(":{s:02}") } else { String::new() };
    if h24 {
        format!("{h:02}:{m:02}{sec}")
    } else {
        let (h12, ampm) = match h {
            0 => (12, "AM"),
            1..=11 => (h, "AM"),
            12 => (12, "PM"),
            _ => (h - 12, "PM"),
        };
        format!("{h12}:{m:02}{sec} {ampm}")
    }
}

/// Changes whenever any clock's text could change.
fn clock_key() -> String {
    let (h, m, s) = local_time();
    format!("{h}:{m}:{s}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fade between two covers passes through in-between pictures, about
    /// 30 a second, and ends exactly on the new scene.
    #[test]
    fn scene_changes_fade() {
        use crate::transition::{Transition, TransitionKind};
        let mut o = Overlays::start(egui::Context::default(), crate::browser::Pool::default().frames(), VideoFrames::default(), Arc::new(Feed::default()));
        let sc = |id, c| Scene { id, cover: Cover::Color, cover_color: c, ..Default::default() };
        let fade = Transition { kind: TransitionKind::Fade, ms: 500, ..Default::default() };
        let red = |o: &Overlays| o.sprite.lock().unwrap().rgba.first().copied();
        o.show(&sc(1, [200, 0, 0]), false, None, &fade);
        let t0 = Instant::now();
        while red(&o) != Some(200) {
            assert!(t0.elapsed() < Duration::from_secs(3));
            std::thread::sleep(Duration::from_millis(5));
        }
        let seq = o.sprite.lock().unwrap().seq;
        assert_eq!(seq, 1, "the first scene just appears");
        o.show(&sc(2, [0, 0, 200]), false, None, &fade);
        let (t0, mut seen) = (Instant::now(), Vec::new());
        while red(&o) != Some(0) {
            assert!(t0.elapsed() < Duration::from_secs(3));
            seen.push(red(&o).unwrap());
            std::thread::sleep(Duration::from_millis(5));
        }
        seen.dedup();
        eprintln!("{} pictures in {:?}: {seen:?}", o.sprite.lock().unwrap().seq - seq, t0.elapsed());
        assert!(seen.windows(2).all(|w| w[0] > w[1]) && seen.len() >= 5, "{seen:?}");
        assert!(t0.elapsed() > Duration::from_millis(450));
        assert_eq!(&o.sprite.lock().unwrap().rgba[..4], [0, 0, 200, 255]);
    }

    /// A stinger covers the change: the old scene under it until its cut
    /// point, then the new one; a missing file is a plain cut.
    #[test]
    #[ignore]
    fn stinger_covers_the_change() {
        use crate::media::{Bank, Videos};
        let ff = crate::streamer::find_ffmpeg("").expect("ffmpeg");
        let path = std::env::temp_dir().join(format!("consolecast-sting-{}.webm", std::process::id()));
        // Green, only on the right half; 1 s long.
        let ok = crate::capture::command(&ff)
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "color=0x00ff00:s=640x360:r=30:d=1,format=yuva420p,geq=lum='lum(X,Y)':cb='cb(X,Y)':cr='cr(X,Y)':a='if(lt(X,320),0,255)'"])
            .args(["-f", "lavfi", "-i", "sine=800:d=1", "-c:v", "libvpx-vp9", "-b:v", "1M", "-c:a", "libopus"])
            .arg(&path)
            .status()
            .unwrap();
        assert!(ok.success());
        let (mut vs, bank) = (Videos::default(), Bank::new(Default::default()));
        let mut o = Overlays::start(egui::Context::default(), crate::browser::Pool::default().frames(), vs.frames(), Arc::new(Feed::default()));
        let sc = |id, c| Scene { id, cover: Cover::Color, cover_color: c, ..Default::default() };
        let mut t = Transition { kind: TransitionKind::Stinger, path: path.to_string_lossy().into_owned(), cut_ms: 400, ..Default::default() };
        assert!(o.show(&sc(1, [200, 0, 0]), false, None, &t).is_none(), "the first scene just appears");
        std::thread::sleep(Duration::from_millis(300));
        let look = |o: &Overlays| {
            let s = o.sprite.lock().unwrap();
            let px = |x: usize| [s.rgba[(540 * 1920 + x) * 4], s.rgba[(540 * 1920 + x) * 4 + 1], s.rgba[(540 * 1920 + x) * 4 + 2]];
            let name = |p: [u8; 3]| if p[1] > 150 && p[0] < 100 { 'G' } else if p[0] > 150 { 'R' } else if p[2] > 150 { 'B' } else { '?' };
            format!("{}{}", name(px(100)), name(px(1800)))
        };
        let mut run = |o: &mut Overlays, scene: &Scene, t: &Transition| {
            let k = o.show(scene, false, None, t).unwrap();
            vs.sting(&ff, &bank, k, t);
            assert_eq!(o.stinging(), Some(false));
            let (t0, mut seen) = (Instant::now(), Vec::<(String, u128)>::new());
            while o.stinging().is_some() {
                assert!(t0.elapsed() < Duration::from_secs(4), "{seen:?}");
                let l = look(o);
                if seen.last().is_none_or(|(s, _)| *s != l) {
                    seen.push((l, t0.elapsed().as_millis()));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::sleep(Duration::from_millis(30));
            seen.push((look(o), t0.elapsed().as_millis()));
            eprintln!("{seen:?}");
            seen
        };
        let s = run(&mut o, &sc(2, [0, 0, 200]), &t);
        let mut names: Vec<&str> = s.iter().map(|x| x.0.as_str()).collect();
        names.dedup();
        assert_eq!(names, ["RR", "RG", "BG", "BB"]);
        assert!((330..=480).contains(&(s[2].1 - s[1].1)), "changes at its cut point");
        t.path = "C:/nope.webm".into();
        let s = run(&mut o, &sc(3, [200, 0, 0]), &t);
        assert!(s.last().unwrap().0 == "RR" && s.last().unwrap().1 < 500);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn alerts_show_one_after_another() {
        let feed = Feed::default();
        feed.event(EventKind::Sub, "Before", "");
        let mut st = AlertState::default();
        assert!(st.step(&feed, 2).is_none(), "events from before are skipped");
        *feed.filter.lock().unwrap() = crate::chat::AlertFilter { min_bits: 100, ..Default::default() };
        feed.event(EventKind::Bits(10), "Small", "");
        feed.event(EventKind::Raid(5), "First", "");
        feed.event(EventKind::Gift(3), "Second", "");
        let (e, f) = st.step(&feed, 2).unwrap();
        assert_eq!((e.name.as_str(), f < 0.1), ("First", true), "the small cheer is left out");
        assert_eq!(st.queue.len(), 1);
        // Its time is up: the next one comes.
        st.now.as_mut().unwrap().1 -= Duration::from_secs(3);
        assert_eq!(st.step(&feed, 2).unwrap().0.name, "Second");
        st.now.as_mut().unwrap().1 -= Duration::from_secs(3);
        assert!(st.step(&feed, 2).is_none() && !st.busy());

        // Drawn: a card mid-way through shows; the box is there either way.
        let it = OverlayItem { id: 1, kind: OverlayKind::Alert, x: 0.5, y: 0.2, size: 0.045, ..Default::default() };
        let mut cache = Cache::default();
        let (rgba, boxes) = render(&[it.clone()], false, &Backdrop::None, None, &mut cache, &|_| None, &|_| 16.0 / 9.0, &feed);
        assert!(rgba.chunks(4).all(|p| p[3] == 0) && boxes[0].1[2] > 100.0);
        feed.event(EventKind::Resub(3), "Ann", "hi");
        render(&[it.clone()], false, &Backdrop::None, None, &mut cache, &|_| None, &|_| 16.0 / 9.0, &feed);
        cache.alert.now.as_mut().unwrap().1 -= Duration::from_secs(2);
        let (rgba, boxes) = render(&[it], false, &Backdrop::None, None, &mut cache, &|_| None, &|_| 16.0 / 9.0, &feed);
        let b = boxes[0].1;
        let at = |x: f32, y: f32| rgba[((y as usize) * CANVAS.0 as usize + x as usize) * 4 + 3];
        assert!(at(b[0] + b[2] / 2.0, b[1] + b[3] / 2.0) > 150, "the card is drawn, {b:?}");
        // The purple bar of a sub on top.
        let top = ((b[1] as usize + 1) * CANVAS.0 as usize + (b[0] + b[2] / 2.0) as usize) * 4;
        assert!(rgba[top + 2] > 200 && rgba[top + 1] < 120, "{:?}", &rgba[top..top + 4]);
    }

    #[test]
    fn chat_box_shows_whole_latest_messages() {
        let feed = Feed::default();
        let long = "word ".repeat(40);
        for (i, t) in ["first", long.as_str(), "last one"].iter().enumerate() {
            feed.push(crate::chat::ChatMsg { id: i.to_string(), user: "u".into(), name: format!("N{i}"), color: [255, 0, 0], text: t.to_string(), at: std::time::Instant::now() });
        }
        let it = OverlayItem { id: 1, kind: OverlayKind::Chat, x: 0.2, y: 0.6, size: 0.03, chat_w: 0.3, chat_lines: 4, ..Default::default() };
        let mut cache = Cache::default();
        let (rgba, boxes) = render(&[it.clone()], false, &Backdrop::None, None, &mut cache, &|_| None, &|_| 16.0 / 9.0, &feed);
        let b = boxes[0].1;
        assert!((b[2] - 0.3 * CANVAS.0 as f32).abs() < 2.0, "{b:?}");
        // Something is drawn inside the box, nothing outside it.
        let lit = |x0: f32, x1: f32| {
            let mut n = 0;
            for y in 0..CANVAS.1 as usize {
                for x in (x0.max(0.0) as usize)..(x1.min(CANVAS.0 as f32) as usize) {
                    n += (rgba[(y * CANVAS.0 as usize + x) * 4 + 3] > 0) as usize;
                }
            }
            n
        };
        assert!(lit(b[0], b[0] + b[2]) > 1000);
        assert_eq!(lit(b[0] + b[2] + 4.0, CANVAS.0 as f32), 0);
        // The long message needs more than 4 lines with "last one", so
        // it's left out whole: the box only holds "last one" then, and
        // there's no red name text above it except N2's line.
        let red_rows: Vec<usize> = (0..CANVAS.1 as usize)
            .filter(|y| (b[0] as usize..(b[0] + b[2]) as usize).any(|x| {
                let p = &rgba[(y * CANVAS.0 as usize + x) * 4..][..4];
                p[3] > 200 && p[0] > 200 && p[1] < 60
            }))
            .collect();
        let span = red_rows.last().unwrap() - red_rows.first().unwrap();
        assert!(span < (0.03 * CANVAS.1 as f32 * 1.3) as usize, "one name line only, got a span of {span}");
    }

    #[test]
    fn text_and_clock_overlays_are_drawn_where_asked() {
        let mut cache = Cache::default();
        let items = vec![
            OverlayItem { id: 1, text: "Follow @ProGamer".into(), x: 0.5, y: 0.1, size: 0.05, ..Default::default() },
            OverlayItem { id: 2, kind: OverlayKind::Clock, x: 0.9, y: 0.9, size: 0.04, plate: false, ..Default::default() },
            OverlayItem { id: 3, text: "hidden".into(), visible: false, ..Default::default() },
        ];
        let (rgba, boxes) = render(&items, false, &Backdrop::None, None, &mut cache, &|_| None, &|_| 16.0 / 9.0, &Feed::default());
        assert_eq!(rgba.len(), (CANVAS.0 * CANVAS.1 * 4) as usize);
        if font().is_none() {
            return; // no system font on this machine
        }
        assert_eq!(boxes.len(), 2, "hidden items aren't drawn");
        let [x, y, w, h] = boxes[0].1;
        assert!((x + w / 2.0 - 960.0).abs() < 2.0 && (y + h / 2.0 - 108.0).abs() < 2.0, "{x},{y},{w},{h}");
        // The plate makes the middle of the text box dark and mostly opaque.
        let at = |x: f32, y: f32| ((y as u32 * CANVAS.0 + x as u32) * 4) as usize;
        let i = at(x + 4.0, y + h / 2.0);
        assert!(rgba[i + 3] > 120 && rgba[i] < 40, "{:?}", &rgba[i..i + 4]);
        // Away from the overlays, the layer is see-through.
        assert_eq!(rgba[at(100.0, 540.0) + 3], 0);
        // Everything hidden: nothing drawn.
        let (rgba, boxes) = render(&items, true, &Backdrop::None, None, &mut cache, &|_| None, &|_| 16.0 / 9.0, &Feed::default());
        assert!(boxes.is_empty() && rgba.iter().all(|v| *v == 0));
        // A cover hides the whole game, under the overlays.
        let (rgba, boxes) = render(&items, false, &Backdrop::Color([10, 20, 30]), None, &mut cache, &|_| None, &|_| 16.0 / 9.0, &Feed::default());
        assert_eq!(boxes.len(), 2);
        assert_eq!(&rgba[at(100.0, 540.0)..at(100.0, 540.0) + 4], &[10, 20, 30, 255]);
    }

    #[test]
    fn clock_reads_like_a_clock() {
        let t = clock_text(false, false);
        assert!(t.ends_with("AM") || t.ends_with("PM"), "{t}");
        assert_eq!(clock_text(true, true).len(), 8);
    }

    #[test]
    fn pam_pictures_are_read() {
        let mut d = b"P7\nWIDTH 2\nHEIGHT 1\nDEPTH 4\nMAXVAL 255\nTUPLTYPE RGB_ALPHA\nENDHDR\n".to_vec();
        d.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        let img = parse_pam(&d).unwrap();
        assert_eq!((img.w, img.h, img.rgba.len()), (2, 1, 8));
    }
}
