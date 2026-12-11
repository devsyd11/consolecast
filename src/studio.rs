//! Camera & mic: keeps the webcam, the microphone and the frame in step
//! with the settings, and produces the framed-webcam sprite 30 times a
//! second for the preview and the live streams.

use crate::capture::{self, Camera, Devices, Mic, MicBus, MixSettings};
use crate::config::{CameraSettings, MicSettings};
use crate::frames::{self, Art};
use crate::streamer::{CamOverlay, Sprite, SpriteSlot};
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
    compositor: Option<(Arc<AtomicBool>, JoinHandle<()>)>,
    /// The sprite is see-through at this size (camera off).
    blank_size: Option<(u32, u32)>,
    applied_cam: Option<CameraSettings>,
    applied_mic: Option<MicSettings>,
    /// The webcam / mic set-up that failed, so it isn't retried every frame.
    cam_failed: Option<(String, (u32, u32))>,
    mic_failed: Option<(String, bool)>,
    pub cam_error: Option<String>,
    pub mic_error: Option<String>,
    pub devices: Option<Devices>,
    devices_task: Option<Shared<Option<Devices>>>,
}

impl Studio {
    pub fn new(ctx: egui::Context, mic_bus: Arc<MicBus>) -> Studio {
        start_hotkey(ctx.clone(), mic_bus.clone());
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
            compositor: None,
            blank_size: None,
            applied_cam: None,
            applied_mic: None,
            cam_failed: None,
            mic_failed: None,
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
            corner: cam.corner,
            sprite: self.sprite.clone(),
        })
    }

    /// Brings everything in line with the settings. Called every UI frame.
    pub fn sync(&mut self, ffmpeg: Option<&PathBuf>, cam: &CameraSettings, mic: &MicSettings) {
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
            self.applied_cam = Some(cam.clone());
            self.cam_error = None;
            return;
        }
        self.voice_glow.store(cam.glow_on_talk, Ordering::Relaxed);
        if self.applied_cam.as_ref() != Some(cam)
            || self.art.lock().unwrap().is_none() && !self.building()
        {
            self.build_art(ffmpeg.cloned(), cam.clone());
            self.applied_cam = Some(cam.clone());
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
                self.mic_failed = Some((m.device.clone(), m.noise_suppression));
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
        let right = self.mic.as_ref().is_some_and(|m| {
            m.device == mic.device && m.noise_suppression == mic.noise_suppression
        });
        if !right && self.mic_failed.as_ref() != Some(&(mic.device.clone(), mic.noise_suppression))
        {
            if let Some(ffmpeg) = ffmpeg {
                self.mic = None;
                match Mic::start(
                    ffmpeg,
                    &mic.device,
                    mic.noise_suppression,
                    self.mic_bus.clone(),
                ) {
                    Ok(m) => {
                        self.mic = Some(m);
                        self.mic_error = None;
                        self.mic_failed = None;
                    }
                    Err(e) => {
                        self.mic_error = Some(format!("Couldn't start the microphone: {e:#}"));
                        self.mic_failed = Some((mic.device.clone(), mic.noise_suppression));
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

    fn start_compositor(&mut self) {
        let stop = Arc::new(AtomicBool::new(false));
        let (art, src, sprite, bus, glow, stop2) = (
            self.art.clone(),
            self.cam_src.clone(),
            self.sprite.clone(),
            self.mic_bus.clone(),
            self.voice_glow.clone(),
            stop.clone(),
        );
        let handle = std::thread::spawn(move || {
            let step = Duration::from_secs_f64(1.0 / 30.0);
            let mut next = Instant::now();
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
                match &frame {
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
    }
}

/// Ctrl+Alt+M (Control+Option+M on a Mac) mutes / unmutes the mic, even
/// while ConsoleCast is in the background (you're usually looking at the
/// TV). On Windows a real Windows hotkey, so
/// a quick press is never missed; if another app already owns Ctrl+Alt+M,
/// the keys are watched instead.
fn start_hotkey(ctx: egui::Context, bus: Arc<MicBus>) {
    #[cfg(windows)]
    std::thread::spawn(move || {
        #[repr(C)]
        struct Msg {
            hwnd: isize,
            message: u32,
            wparam: usize,
            lparam: isize,
            time: u32,
            pt: [i32; 2],
            private: u32,
            _spare: [u8; 16],
        }
        #[link(name = "user32")]
        unsafe extern "system" {
            fn RegisterHotKey(hwnd: isize, id: i32, modifiers: u32, vk: u32) -> i32;
            fn GetMessageW(msg: *mut Msg, hwnd: isize, min: u32, max: u32) -> i32;
            fn GetAsyncKeyState(vkey: i32) -> i16;
        }
        const MOD_ALT: u32 = 0x1;
        const MOD_CONTROL: u32 = 0x2;
        const MOD_NOREPEAT: u32 = 0x4000;
        const WM_HOTKEY: u32 = 0x0312;
        const VK_M: u32 = 0x4D;
        let toggle = || {
            let m = !bus.muted.load(Ordering::Relaxed);
            bus.muted.store(m, Ordering::Relaxed);
            ctx.request_repaint();
        };
        // SAFETY: plain Win32 calls; the message goes into a buffer larger than MSG.
        if unsafe { RegisterHotKey(0, 1, MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, VK_M) } != 0 {
            let mut msg: Msg = unsafe { std::mem::zeroed() };
            while unsafe { GetMessageW(&mut msg, 0, 0, 0) } > 0 {
                if msg.message == WM_HOTKEY {
                    toggle();
                }
            }
            return;
        }
        let down = |k: i32| unsafe { GetAsyncKeyState(k) } < 0;
        let mut was = false;
        loop {
            std::thread::sleep(Duration::from_millis(15));
            let now = down(0x11) && down(0x12) && down(VK_M as i32);
            if now && !was {
                toggle();
            }
            was = now;
        }
    });
    // macOS: Control+Option+M through Carbon's global hotkeys, which reach
    // the app while it's in the background and need no permission. The
    // handler runs on the main thread's event loop. Called once at startup,
    // from the main thread.
    #[cfg(target_os = "macos")]
    {
        use std::ffi::c_void;
        #[repr(C)]
        struct EventTypeSpec {
            class: u32,
            kind: u32,
        }
        #[repr(C)]
        struct EventHotKeyId {
            signature: u32,
            id: u32,
        }
        type Handler = extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> i32;
        #[link(name = "Carbon", kind = "framework")]
        unsafe extern "C" {
            fn GetApplicationEventTarget() -> *mut c_void;
            fn InstallEventHandler(
                target: *mut c_void,
                handler: Handler,
                count: u32,
                types: *const EventTypeSpec,
                user: *mut c_void,
                out: *mut *mut c_void,
            ) -> i32;
            fn RegisterEventHotKey(
                key: u32,
                modifiers: u32,
                id: EventHotKeyId,
                target: *mut c_void,
                options: u32,
                out: *mut *mut c_void,
            ) -> i32;
        }
        const K_EVENT_CLASS_KEYBOARD: u32 = u32::from_be_bytes(*b"keyb");
        const K_EVENT_HOT_KEY_PRESSED: u32 = 5;
        const OPTION_KEY: u32 = 0x0800;
        const CONTROL_KEY: u32 = 0x1000;
        const KVK_ANSI_M: u32 = 0x2E;
        extern "C" fn on_hotkey(_: *mut c_void, _: *mut c_void, user: *mut c_void) -> i32 {
            // SAFETY: `user` is the leaked (Context, MicBus) pair below.
            let (ctx, bus) = unsafe { &*(user as *const (egui::Context, Arc<MicBus>)) };
            let m = !bus.muted.load(Ordering::Relaxed);
            bus.muted.store(m, Ordering::Relaxed);
            ctx.request_repaint();
            0
        }
        // Lives for the whole run, like the hotkey.
        let user = Box::into_raw(Box::new((ctx, bus))) as *mut c_void;
        let spec = EventTypeSpec { class: K_EVENT_CLASS_KEYBOARD, kind: K_EVENT_HOT_KEY_PRESSED };
        let id = EventHotKeyId { signature: u32::from_be_bytes(*b"CCmt"), id: 1 };
        // SAFETY: plain Carbon calls with valid pointers; `user` is never freed.
        unsafe {
            let target = GetApplicationEventTarget();
            let mut handler_ref = std::ptr::null_mut();
            let mut hotkey_ref = std::ptr::null_mut();
            if InstallEventHandler(target, on_hotkey, 1, &spec, user, &mut handler_ref) == 0 {
                let r = RegisterEventHotKey(KVK_ANSI_M, CONTROL_KEY | OPTION_KEY, id, target, 0, &mut hotkey_ref);
                if r != 0 {
                    eprintln!("Control+Option+M is taken by another app ({r})");
                }
            }
        }
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    let _ = (ctx, bus);
}
