//! Camera & mic: keeps the webcam, the microphone and the frame in step
//! with the settings, and produces the framed-webcam sprite 30 times a
//! second for the preview and the live streams.

use crate::camfx::{Fx, Lut};
use crate::capture::{self, Camera, CamFrame, Devices, Mic, MicBus, MixSettings};
use crate::config::{AudioSource, CameraSettings, MicSettings};
use crate::frames::{self, Art};
use crate::streamer::{CamOverlay, Sprite, SpriteSlot};
use crate::transition::Glide;
use eframe::egui;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

type Shared<T> = Arc<Mutex<T>>;

pub struct Studio {
    ctx: egui::Context,
    pub mic_bus: Arc<MicBus>,
    pub sprite: SpriteSlot,
    camera: Option<Camera>,
    mic: Option<Mic>,
    art: Shared<Option<Arc<Art>>>,
    art_gen: Arc<AtomicU64>,
    building: Arc<AtomicBool>,
    /// The webcam the compositor reads from.
    cam_src: Shared<Option<Shared<capture::CamFrame>>>,
    voice_glow: Arc<AtomicBool>,
    /// 1 while the scene on the stream has the camera, 0 while it doesn't.
    pub cam_shown: Arc<Glide>,
    /// Green screen and colour effects, applied by the compositor.
    fx: Shared<Fx>,
    /// Why the LUT couldn't be used.
    pub fx_error: Option<String>,
    compositor: Option<(Arc<AtomicBool>, JoinHandle<()>)>,
    /// The sprite is see-through at this size (camera off).
    blank_size: Option<(u32, u32)>,
    applied_cam: Option<CameraSettings>,
    applied_mic: Option<MicSettings>,
    /// The webcam / mic set-up that failed, so it isn't retried every frame.
    cam_failed: Option<(String, (u32, u32))>,
    mic_failed: Option<(String, String)>,
    /// Mic filters as last seen, and since when (a change restarts the
    /// mic's ffmpeg once the settings have stayed put for a moment).
    filters_seen: (String, Instant),
    /// Other sounds: the ffmpeg reading each, its bus, and why it failed.
    aux: Vec<AuxSource>,
    pub cam_error: Option<String>,
    pub mic_error: Option<String>,
    pub devices: Option<Devices>,
    devices_task: Option<Shared<Option<Devices>>>,
}

impl Studio {
    pub fn new(ctx: egui::Context, mic_bus: Arc<MicBus>) -> Studio {
        Studio {
            ctx,
            mic_bus,
            sprite: Arc::new(Mutex::new(Sprite::default())),
            camera: None,
            mic: None,
            art: Arc::new(Mutex::new(None)),
            art_gen: Arc::new(AtomicU64::new(0)),
            building: Arc::new(AtomicBool::new(false)),
            cam_src: Arc::new(Mutex::new(None)),
            voice_glow: Arc::new(AtomicBool::new(true)),
            cam_shown: Arc::new(Glide::new(1.0)),
            fx: Arc::new(Mutex::new(Fx::default())),
            fx_error: None,
            compositor: None,
            blank_size: None,
            applied_cam: None,
            applied_mic: None,
            cam_failed: None,
            mic_failed: None,
            filters_seen: (String::new(), Instant::now()),
            aux: Vec::new(),
            cam_error: None,
            mic_error: None,
            devices: None,
            devices_task: None,
        }
    }

    /// Lists webcams and microphones again (in the background).
    pub fn refresh_devices(&mut self, ffmpeg: Option<&Path>) {
        let Some(ffmpeg) = ffmpeg.map(Path::to_path_buf) else {
            return;
        };
        if self.devices_task.is_some() {
            return;
        }
        let slot: Shared<Option<Devices>> = Arc::new(Mutex::new(None));
        let (s2, ctx) = (slot.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            *s2.lock().unwrap() = Some(capture::list_devices(&ffmpeg));
            ctx.request_repaint();
        });
        self.devices_task = Some(slot);
    }

    pub fn listing(&self) -> bool {
        self.devices_task.is_some()
    }

    /// Tries a failed webcam / mic again.
    pub fn retry(&mut self) {
        self.cam_failed = None;
        self.mic_failed = None;
        for a in &mut self.aux {
            a.failed = None;
        }
        self.cam_error = None;
        self.mic_error = None;
    }

    pub fn building(&self) -> bool {
        self.building.load(Ordering::Relaxed)
    }

    /// Something to say about the frame itself (e.g. an unreadable PNG).
    pub fn art_note(&self) -> Option<String> {
        self.art
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|a| a.note.clone())
    }

    /// The webcam is running and has sent pictures.
    pub fn camera_live(&self) -> bool {
        self.camera
            .as_ref()
            .is_some_and(|c| c.failed().is_none() && c.frame.lock().unwrap().seq > 0)
    }

    pub fn mic_live(&self) -> bool {
        self.mic.as_ref().is_some_and(|m| m.failed().is_none())
    }

    /// The webcam layer for a stream started now, if the camera is on.
    pub fn overlay(&self, cam: &CameraSettings) -> Option<CamOverlay> {
        cam.enabled.then(|| CamOverlay {
            size: frames::canvas_size(cam.size),
            rect: cam.rect(frames::canvas_size(cam.size)),
            sprite: self.sprite.clone(),
            shown: Some(self.cam_shown.clone()),
        })
    }

    /// Why each other sound (by position in the settings) isn't playing.
    pub fn aux_error(&self, i: usize) -> Option<String> {
        self.aux.get(i).and_then(|a| a.error.clone())
    }

    /// Peak level of each other sound since last asked (0..1).
    pub fn aux_peaks(&self) -> Vec<f32> {
        self.aux.iter().map(|a| if a.mic.is_some() { a.bus.take_peak().sqrt() } else { 0.0 }).collect()
    }

    /// Brings everything in line with the settings. Called every UI frame.
    pub fn sync(&mut self, ffmpeg: Option<&PathBuf>, cam: &CameraSettings, mic: &MicSettings, sources: &[AudioSource]) {
        let done = self
            .devices_task
            .as_ref()
            .and_then(|t| t.lock().unwrap().take());
        if let Some(d) = done {
            self.devices = Some(d);
            self.devices_task = None;
        }
        if self.devices.is_none() && self.devices_task.is_none() {
            self.refresh_devices(ffmpeg.map(PathBuf::as_path));
        }
        self.sync_camera(ffmpeg, cam);
        self.sync_mic(ffmpeg, mic);
        self.sync_aux(ffmpeg, mic, sources);
    }

    fn sync_aux(&mut self, ffmpeg: Option<&PathBuf>, mic: &MicSettings, sources: &[AudioSource]) {
        if self.aux.len() != sources.len() {
            self.aux.resize_with(sources.len(), AuxSource::default);
            *self.mic_bus.aux.lock().unwrap() = self.aux.iter().map(|a| a.bus.clone()).collect();
        }
        for (a, src) in self.aux.iter_mut().zip(sources) {
            a.bus.set(MixSettings { volume: src.volume, game_volume: 1.0, duck: false, delay_ms: mic.delay_ms });
            a.bus.muted.store(src.muted, Ordering::Relaxed);
            if let Some(m) = &a.mic {
                if let Some(err) = m.failed() {
                    a.error = Some(capture::friendly_device_error("audio device", &err));
                    a.failed = Some(m.device.clone());
                    a.mic = None;
                }
            }
            if !src.enabled || src.device.is_empty() {
                a.mic = None;
                a.error = None;
            } else if a.mic.as_ref().is_none_or(|m| m.device != src.device) && a.failed.as_deref() != Some(&src.device) {
                if let Some(ffmpeg) = ffmpeg {
                    a.mic = None;
                    match Mic::start(ffmpeg, &src.device, "", a.bus.clone()) {
                        Ok(m) => {
                            a.mic = Some(m);
                            a.error = None;
                            a.failed = None;
                        }
                        Err(e) => {
                            a.error = Some(format!("Couldn't start it: {e:#}"));
                            a.failed = Some(src.device.clone());
                        }
                    }
                }
            }
            a.bus.active.store(a.mic.is_some(), Ordering::Relaxed);
        }
    }

    fn sync_camera(&mut self, ffmpeg: Option<&PathBuf>, cam: &CameraSettings) {
        if !cam.enabled {
            if self.camera.is_some() || self.compositor.is_some() {
                self.camera = None;
                *self.cam_src.lock().unwrap() = None;
                self.stop_compositor();
            }
            // Live streams keep getting pictures: see-through ones.
            let size = frames::canvas_size(cam.size);
            if self.blank_size != Some(size) {
                let mut s = self.sprite.lock().unwrap();
                *s = Sprite {
                    seq: s.seq + 1,
                    w: size.0,
                    h: size.1,
                    rgba: Arc::new(frames::blank(size)),
                };
                self.blank_size = Some(size);
            }
            self.applied_cam = Some(cam.art_key());
            self.cam_error = None;
            return;
        }
        self.voice_glow.store(cam.glow_on_talk, Ordering::Relaxed);
        self.sync_fx(&cam.fx);
        let key = cam.art_key();
        if self.applied_cam.as_ref() != Some(&key)
            || self.art.lock().unwrap().is_none() && !self.building()
        {
            self.build_art(ffmpeg.cloned(), key.clone());
            self.applied_cam = Some(key);
        }
        if self.compositor.is_none() {
            self.blank_size = None;
            self.start_compositor();
        }
        let Some(art) = self.art.lock().unwrap().clone() else {
            return;
        };
        let want = (art.cam.w, art.cam.h);
        if let Some(c) = &self.camera {
            if let Some(err) = c.failed() {
                self.cam_error = Some(capture::friendly_device_error("camera", &err));
                self.cam_failed = Some((c.device.clone(), c.size));
                self.camera = None;
                *self.cam_src.lock().unwrap() = None;
            }
        }
        if cam.device.is_empty() {
            self.camera = None;
            *self.cam_src.lock().unwrap() = None;
            return;
        }
        let right = self
            .camera
            .as_ref()
            .is_some_and(|c| c.device == cam.device && c.size == want);
        if right {
            return;
        }
        if self
            .cam_failed
            .as_ref()
            .is_some_and(|(d, s)| *d == cam.device && *s == want)
        {
            return;
        }
        let Some(ffmpeg) = ffmpeg else { return };
        self.camera = None; // the old one lets go of the webcam first
        match Camera::start(ffmpeg, &cam.device, want.0, want.1) {
            Ok(c) => {
                *self.cam_src.lock().unwrap() = Some(c.frame.clone());
                self.camera = Some(c);
                self.cam_error = None;
                self.cam_failed = None;
            }
            Err(e) => {
                self.cam_error = Some(format!("Couldn't start the camera: {e:#}"));
                self.cam_failed = Some((cam.device.clone(), want));
            }
        }
    }

    fn sync_mic(&mut self, ffmpeg: Option<&PathBuf>, mic: &MicSettings) {
        self.mic_bus.set(MixSettings {
            volume: mic.volume,
            game_volume: mic.game_volume,
            duck: mic.duck,
            delay_ms: mic.delay_ms,
        });
        if self.applied_mic.as_ref() != Some(mic) {
            self.applied_mic = Some(mic.clone());
        }
        if let Some(m) = &self.mic {
            if let Some(err) = m.failed() {
                self.mic_error = Some(capture::friendly_device_error("microphone", &err));
                self.mic_failed = Some((m.device.clone(), m.filters.clone()));
                self.mic = None;
            }
        }
        if !mic.enabled || mic.device.is_empty() {
            self.mic = None;
            self.mic_bus.active.store(false, Ordering::Relaxed);
            if !mic.enabled {
                self.mic_error = None;
            }
            return;
        }
        // New filters wait until the settings have stayed put for 0.4 s,
        // so dragging a bass slider doesn't restart the mic on every step.
        let filters = mic.filters();
        if filters != self.filters_seen.0 {
            self.filters_seen = (filters.clone(), Instant::now());
        }
        let settled = self.filters_seen.1.elapsed() > Duration::from_millis(400);
        let right = self.mic.as_ref().is_some_and(|m| m.device == mic.device && (m.filters == filters || !settled));
        if !right && self.mic_failed.as_ref() != Some(&(mic.device.clone(), filters.clone()))
        {
            if let Some(ffmpeg) = ffmpeg {
                self.mic = None;
                match Mic::start(
                    ffmpeg,
                    &mic.device,
                    &filters,
                    self.mic_bus.clone(),
                ) {
                    Ok(m) => {
                        self.mic = Some(m);
                        self.mic_error = None;
                        self.mic_failed = None;
                    }
                    Err(e) => {
                        self.mic_error = Some(format!("Couldn't start the microphone: {e:#}"));
                        self.mic_failed = Some((mic.device.clone(), filters.clone()));
                    }
                }
            }
        }
        self.mic_bus
            .active
            .store(self.mic.is_some(), Ordering::Relaxed);
    }

    fn build_art(&self, ffmpeg: Option<PathBuf>, s: CameraSettings) {
        let want = self.art_gen.fetch_add(1, Ordering::Relaxed) + 1;
        let (slot, gens, building, ctx) = (
            self.art.clone(),
            self.art_gen.clone(),
            self.building.clone(),
            self.ctx.clone(),
        );
        building.store(true, Ordering::Relaxed);
        std::thread::spawn(move || {
            let art = frames::build(ffmpeg.as_deref(), &s);
            if gens.load(Ordering::Relaxed) == want {
                *slot.lock().unwrap() = Some(Arc::new(art));
                building.store(false, Ordering::Relaxed);
            }
            ctx.request_repaint();
        });
    }

    /// Hands new effect settings to the compositor (reading a new LUT file).
    fn sync_fx(&mut self, want: &crate::config::CamEffects) {
        let mut fx = self.fx.lock().unwrap();
        if fx.settings == *want {
            return;
        }
        if fx.settings.lut != want.lut {
            fx.lut = None;
            self.fx_error = None;
            if !want.lut.is_empty() {
                match Lut::load(Path::new(&want.lut)) {
                    Ok(l) => fx.lut = Some(Arc::new(l)),
                    Err(e) => self.fx_error = Some(e),
                }
            }
        }
        fx.settings = want.clone();
    }

    fn start_compositor(&mut self) {
        let stop = Arc::new(AtomicBool::new(false));
        let (art, src, sprite, bus, glow, fx, stop2) = (
            self.art.clone(),
            self.cam_src.clone(),
            self.sprite.clone(),
            self.mic_bus.clone(),
            self.voice_glow.clone(),
            self.fx.clone(),
            stop.clone(),
        );
        let handle = std::thread::spawn(move || {
            let step = Duration::from_secs_f64(1.0 / 30.0);
            let mut next = Instant::now();
            // The webcam picture with the effects on it.
            let mut fixed = CamFrame::default();
            while !stop2.load(Ordering::Relaxed) {
                let now = Instant::now();
                if next > now {
                    std::thread::sleep(next - now);
                }
                next = next.max(now.checked_sub(step).unwrap_or(now)) + step;
                let Some(art) = art.lock().unwrap().clone() else {
                    continue;
                };
                let voice = if glow.load(Ordering::Relaxed) && bus.active.load(Ordering::Relaxed) {
                    bus.level()
                } else {
                    1.0
                };
                let frame = src.lock().unwrap().clone();
                let mut out = Vec::with_capacity((art.w * art.h * 4) as usize);
                let fx = fx.lock().unwrap().clone();
                match &frame {
                    Some(f) if !fx.is_plain() => {
                        {
                            let f = f.lock().unwrap();
                            fixed.seq = f.seq;
                            (fixed.w, fixed.h) = (f.w, f.h);
                            fixed.rgba.clear();
                            fixed.rgba.extend_from_slice(&f.rgba);
                        }
                        fx.apply(&mut fixed.rgba);
                        frames::compose(&art, (fixed.seq > 0).then_some(&fixed), voice, &mut out);
                    }
                    Some(f) => {
                        let f = f.lock().unwrap();
                        frames::compose(&art, (f.seq > 0).then_some(&*f), voice, &mut out);
                    }
                    None => frames::compose(&art, None, voice, &mut out),
                }
                let mut s = sprite.lock().unwrap();
                *s = Sprite {
                    seq: s.seq + 1,
                    w: art.w,
                    h: art.h,
                    rgba: Arc::new(out),
                };
            }
        });
        self.compositor = Some((stop, handle));
    }

    fn stop_compositor(&mut self) {
        if let Some((stop, h)) = self.compositor.take() {
            stop.store(true, Ordering::Relaxed);
            let _ = h.join();
        }
    }

    pub fn shutdown(&mut self) {
        self.stop_compositor();
        self.camera = None;
        self.mic = None;
        self.aux.clear();
    }
}

/// One other sound being read.
struct AuxSource {
    bus: Arc<MicBus>,
    mic: Option<Mic>,
    error: Option<String>,
    /// The device that failed, so it isn't retried every frame.
    failed: Option<String>,
}

impl Default for AuxSource {
    fn default() -> Self {
        AuxSource { bus: Arc::new(MicBus::default()), mic: None, error: None, failed: None }
    }
}
