//! Global hotkeys: key combinations that work while another app (or the TV)
//! has the focus. Windows: real Windows hotkeys, registered on a thread of
//! their own; a combination another app already owns is watched with
//! GetAsyncKeyState instead. macOS: Carbon's global hotkeys, which need no
//! permission and are handled on the main thread.
//!
//! Muting the mic happens right where the key is seen (it must work even
//! when the window isn't drawing); every other action is queued for the UI.

use crate::capture::MicBus;
use crate::config::{Hotkey, HotkeyAction};
use eframe::egui;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// A parsed key combination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Combo {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    /// Windows key / Command key.
    pub cmd: bool,
    /// Index into `KEYS`.
    pub key: usize,
}

/// Key names, with their Windows virtual-key code and macOS key code.
const KEYS: &[(&str, u32, u32)] = &[
    ("A", 0x41, 0x00), ("B", 0x42, 0x0B), ("C", 0x43, 0x08), ("D", 0x44, 0x02), ("E", 0x45, 0x0E),
    ("F", 0x46, 0x03), ("G", 0x47, 0x05), ("H", 0x48, 0x04), ("I", 0x49, 0x22), ("J", 0x4A, 0x26),
    ("K", 0x4B, 0x28), ("L", 0x4C, 0x25), ("M", 0x4D, 0x2E), ("N", 0x4E, 0x2D), ("O", 0x4F, 0x1F),
    ("P", 0x50, 0x23), ("Q", 0x51, 0x0C), ("R", 0x52, 0x0F), ("S", 0x53, 0x01), ("T", 0x54, 0x11),
    ("U", 0x55, 0x20), ("V", 0x56, 0x09), ("W", 0x57, 0x0D), ("X", 0x58, 0x07), ("Y", 0x59, 0x10),
    ("Z", 0x5A, 0x06), ("0", 0x30, 0x1D), ("1", 0x31, 0x12), ("2", 0x32, 0x13), ("3", 0x33, 0x14),
    ("4", 0x34, 0x15), ("5", 0x35, 0x17), ("6", 0x36, 0x16), ("7", 0x37, 0x1A), ("8", 0x38, 0x1C),
    ("9", 0x39, 0x19), ("F1", 0x70, 0x7A), ("F2", 0x71, 0x78), ("F3", 0x72, 0x63), ("F4", 0x73, 0x76),
    ("F5", 0x74, 0x60), ("F6", 0x75, 0x61), ("F7", 0x76, 0x62), ("F8", 0x77, 0x64), ("F9", 0x78, 0x65),
    ("F10", 0x79, 0x6D), ("F11", 0x7A, 0x67), ("F12", 0x7B, 0x6F),
];

impl Combo {
    /// "Ctrl+Alt+M" → Combo. Needs a key and, unless it's an F-key, at
    /// least one of Ctrl / Alt / Cmd (a bare letter would fire while typing).
    pub fn parse(s: &str) -> Option<Combo> {
        let mut c = Combo { ctrl: false, alt: false, shift: false, cmd: false, key: usize::MAX };
        for part in s.split('+').map(str::trim).filter(|p| !p.is_empty()) {
            match part.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => c.ctrl = true,
                "alt" | "option" => c.alt = true,
                "shift" => c.shift = true,
                "cmd" | "command" | "win" => c.cmd = true,
                _ => c.key = KEYS.iter().position(|(n, _, _)| n.eq_ignore_ascii_case(part))?,
            }
        }
        let f_key = KEYS.get(c.key)?.0.starts_with('F') && KEYS[c.key].0.len() > 1;
        (f_key || c.ctrl || c.alt || c.cmd).then_some(c)
    }

    /// The stored form: "Ctrl+Alt+M".
    pub fn to_keys(self) -> String {
        let mut p = Vec::new();
        if self.ctrl {
            p.push("Ctrl");
        }
        if self.alt {
            p.push("Alt");
        }
        if self.shift {
            p.push("Shift");
        }
        if self.cmd {
            p.push("Cmd");
        }
        p.push(KEYS[self.key].0);
        p.join("+")
    }

    /// From a key press in the window (for "press the keys" in settings).
    pub fn from_press(key: egui::Key, m: egui::Modifiers) -> Option<Combo> {
        let key = KEYS.iter().position(|(n, _, _)| *n == key.name())?;
        let cmd = if cfg!(target_os = "macos") { m.mac_cmd } else { false };
        let c = Combo { ctrl: m.ctrl, alt: m.alt, shift: m.shift, cmd, key };
        Combo::parse(&c.to_keys())
    }
}

/// How a stored combination reads on this OS ("Control+Option+M" on a Mac).
pub fn display(keys: &str) -> String {
    if keys.trim().is_empty() {
        return "None".into();
    }
    if !cfg!(target_os = "macos") {
        return keys.replace("Cmd", "Win").replace('+', " + ");
    }
    keys.split('+')
        .map(|p| match p {
            "Ctrl" => "Control",
            "Alt" => "Option",
            "Cmd" => "Command",
            other => other,
        })
        .collect::<Vec<_>>()
        .join(" + ")
}

struct Inner {
    ctx: egui::Context,
    bus: Arc<MicBus>,
    /// What's wanted now; `version` goes up with every change.
    bindings: Mutex<Vec<(HotkeyAction, Combo)>>,
    version: AtomicU64,
    fired: Mutex<Vec<HotkeyAction>>,
    /// Combinations another app had first (they're watched instead, so both apps react).
    taken: Mutex<Vec<HotkeyAction>>,
}

impl Inner {
    fn fire(&self, a: HotkeyAction) {
        if a == HotkeyAction::MuteMic {
            let m = !self.bus.muted.load(Ordering::Relaxed);
            self.bus.muted.store(m, Ordering::Relaxed);
        } else {
            self.fired.lock().unwrap().push(a);
        }
        self.ctx.request_repaint();
    }
}

pub struct Hotkeys {
    inner: Arc<Inner>,
    applied: Vec<Hotkey>,
}

impl Hotkeys {
    pub fn start(ctx: egui::Context, bus: Arc<MicBus>) -> Hotkeys {
        let inner = Arc::new(Inner {
            ctx,
            bus,
            bindings: Mutex::new(Vec::new()),
            version: AtomicU64::new(0),
            fired: Mutex::new(Vec::new()),
            taken: Mutex::new(Vec::new()),
        });
        #[cfg(windows)]
        windows::start(inner.clone());
        #[cfg(target_os = "macos")]
        mac::install(inner.clone());
        Hotkeys { inner, applied: Vec::new() }
    }

    /// Uses these combinations from now on (cheap when nothing changed).
    pub fn set(&mut self, keys: &[Hotkey]) {
        if self.applied == keys {
            return;
        }
        self.applied = keys.to_vec();
        let list: Vec<(HotkeyAction, Combo)> =
            keys.iter().filter_map(|h| Combo::parse(&h.keys).map(|c| (h.action, c))).collect();
        *self.inner.bindings.lock().unwrap() = list;
        self.inner.version.fetch_add(1, Ordering::Relaxed);
        #[cfg(target_os = "macos")]
        mac::register(&self.inner);
    }

    /// Actions pressed since last asked (the mic's mute is already done).
    pub fn take_fired(&self) -> Vec<HotkeyAction> {
        std::mem::take(&mut *self.inner.fired.lock().unwrap())
    }

    pub fn taken(&self, a: HotkeyAction) -> bool {
        self.inner.taken.lock().unwrap().contains(&a)
    }
}

#[cfg(windows)]
mod windows {
    use super::{Combo, Inner, KEYS};
    use crate::config::HotkeyAction;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;
    use std::time::Duration;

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
        fn UnregisterHotKey(hwnd: isize, id: i32) -> i32;
        fn PeekMessageW(msg: *mut Msg, hwnd: isize, min: u32, max: u32, remove: u32) -> i32;
        fn GetAsyncKeyState(vkey: i32) -> i16;
    }
    const MOD_ALT: u32 = 0x1;
    const MOD_CONTROL: u32 = 0x2;
    const MOD_SHIFT: u32 = 0x4;
    const MOD_WIN: u32 = 0x8;
    const MOD_NOREPEAT: u32 = 0x4000;
    const WM_HOTKEY: u32 = 0x0312;
    const PM_REMOVE: u32 = 1;

    fn down(k: i32) -> bool {
        // SAFETY: plain Win32 call.
        unsafe { GetAsyncKeyState(k) < 0 }
    }

    /// All of the combination's keys are held (for watched combinations).
    fn held(c: &Combo) -> bool {
        down(KEYS[c.key].1 as i32)
            && down(0x11) == c.ctrl
            && down(0x12) == c.alt
            && down(0x10) == c.shift
            && (down(0x5B) || down(0x5C)) == c.cmd
    }

    pub(super) fn start(inner: Arc<Inner>) {
        std::thread::spawn(move || {
            let mut seen = u64::MAX;
            let mut ids: Vec<HotkeyAction> = Vec::new();
            let mut watched: Vec<(HotkeyAction, Combo, bool)> = Vec::new();
            loop {
                let g = inner.version.load(Ordering::Relaxed);
                if g != seen {
                    seen = g;
                    for i in 0..ids.len() {
                        // SAFETY: plain Win32 call; ids were registered on this thread.
                        unsafe { UnregisterHotKey(0, i as i32 + 1) };
                    }
                    ids.clear();
                    watched.clear();
                    let mut taken = Vec::new();
                    for (a, c) in inner.bindings.lock().unwrap().iter() {
                        let mods = MOD_NOREPEAT
                            | if c.ctrl { MOD_CONTROL } else { 0 }
                            | if c.alt { MOD_ALT } else { 0 }
                            | if c.shift { MOD_SHIFT } else { 0 }
                            | if c.cmd { MOD_WIN } else { 0 };
                        ids.push(*a);
                        // SAFETY: plain Win32 call; the hotkey belongs to this thread.
                        if unsafe { RegisterHotKey(0, ids.len() as i32, mods, KEYS[c.key].1) } == 0 {
                            watched.push((*a, *c, true));
                            taken.push(*a);
                        }
                    }
                    *inner.taken.lock().unwrap() = taken;
                }
                // SAFETY: the message goes into a buffer larger than MSG.
                let mut msg: Msg = unsafe { std::mem::zeroed() };
                while unsafe { PeekMessageW(&mut msg, 0, 0, 0, PM_REMOVE) } != 0 {
                    if msg.message == WM_HOTKEY {
                        if let Some(a) = ids.get((msg.wparam as usize).wrapping_sub(1)) {
                            inner.fire(*a);
                        }
                    }
                }
                for (a, c, was) in watched.iter_mut() {
                    let now = held(c);
                    if now && !*was {
                        inner.fire(*a);
                    }
                    *was = now;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
        });
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use super::{Inner, KEYS};
    use std::ffi::c_void;
    use std::sync::{Arc, Mutex};

    #[repr(C)]
    struct EventTypeSpec {
        class: u32,
        kind: u32,
    }
    #[repr(C)]
    #[derive(Default)]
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
        fn UnregisterEventHotKey(hotkey: *mut c_void) -> i32;
        fn GetEventParameter(
            event: *mut c_void,
            name: u32,
            desired_type: u32,
            actual_type: *mut u32,
            size: usize,
            actual_size: *mut usize,
            data: *mut c_void,
        ) -> i32;
    }
    const K_EVENT_CLASS_KEYBOARD: u32 = u32::from_be_bytes(*b"keyb");
    const K_EVENT_HOT_KEY_PRESSED: u32 = 5;
    const K_EVENT_PARAM_DIRECT_OBJECT: u32 = u32::from_be_bytes(*b"----");
    const TYPE_EVENT_HOT_KEY_ID: u32 = u32::from_be_bytes(*b"hkid");
    const SIGNATURE: u32 = u32::from_be_bytes(*b"CCmt");
    const CMD_KEY: u32 = 0x0100;
    const SHIFT_KEY: u32 = 0x0200;
    const OPTION_KEY: u32 = 0x0800;
    const CONTROL_KEY: u32 = 0x1000;

    /// Hotkey refs registered now (as addresses: raw pointers aren't Send).
    static REFS: Mutex<Vec<usize>> = Mutex::new(Vec::new());
    /// The actions, by hotkey id - 1.
    static ACTIONS: Mutex<Vec<crate::config::HotkeyAction>> = Mutex::new(Vec::new());

    extern "C" fn on_hotkey(_: *mut c_void, event: *mut c_void, user: *mut c_void) -> i32 {
        // SAFETY: `user` is the leaked Arc<Inner> from `install`; `event` is
        // the hotkey event Carbon passes in.
        let inner = unsafe { &*(user as *const Inner) };
        let mut id = EventHotKeyId::default();
        let ok = unsafe {
            GetEventParameter(
                event,
                K_EVENT_PARAM_DIRECT_OBJECT,
                TYPE_EVENT_HOT_KEY_ID,
                std::ptr::null_mut(),
                std::mem::size_of::<EventHotKeyId>(),
                std::ptr::null_mut(),
                &mut id as *mut EventHotKeyId as *mut c_void,
            )
        } == 0;
        if ok && id.signature == SIGNATURE {
            let a = ACTIONS.lock().unwrap().get((id.id as usize).wrapping_sub(1)).copied();
            if let Some(a) = a {
                inner.fire(a);
            }
        }
        0
    }

    /// Once, at startup, from the main thread.
    pub(super) fn install(inner: Arc<Inner>) {
        let user = Arc::into_raw(inner) as *mut c_void; // lives for the whole run
        let spec = EventTypeSpec { class: K_EVENT_CLASS_KEYBOARD, kind: K_EVENT_HOT_KEY_PRESSED };
        let mut handler_ref = std::ptr::null_mut();
        // SAFETY: plain Carbon call with valid pointers; `user` is never freed.
        let r = unsafe { InstallEventHandler(GetApplicationEventTarget(), on_hotkey, 1, &spec, user, &mut handler_ref) };
        if r != 0 {
            eprintln!("couldn't install the hotkey handler ({r})");
        }
    }

    /// Replaces the registered hotkeys with the wanted ones (main thread).
    pub(super) fn register(inner: &Inner) {
        let mut refs = REFS.lock().unwrap();
        for r in refs.drain(..) {
            // SAFETY: each ref came from RegisterEventHotKey and is released once.
            unsafe { UnregisterEventHotKey(r as *mut c_void) };
        }
        let mut actions = ACTIONS.lock().unwrap();
        actions.clear();
        let mut taken = Vec::new();
        for (a, c) in inner.bindings.lock().unwrap().iter() {
            actions.push(*a);
            let mods = if c.ctrl { CONTROL_KEY } else { 0 }
                | if c.alt { OPTION_KEY } else { 0 }
                | if c.shift { SHIFT_KEY } else { 0 }
                | if c.cmd { CMD_KEY } else { 0 };
            let id = EventHotKeyId { signature: SIGNATURE, id: actions.len() as u32 };
            let mut out = std::ptr::null_mut();
            // SAFETY: plain Carbon call with valid pointers.
            let r = unsafe { RegisterEventHotKey(KEYS[c.key].2, mods, id, GetApplicationEventTarget(), 0, &mut out) };
            if r == 0 {
                refs.push(out as usize);
            } else {
                taken.push(*a);
            }
        }
        *inner.taken.lock().unwrap() = taken;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combinations_parse_and_print() {
        let c = Combo::parse("ctrl+alt+m").unwrap();
        assert_eq!(c.to_keys(), "Ctrl+Alt+M");
        assert_eq!(Combo::parse("Shift+F9").unwrap().to_keys(), "Shift+F9");
        assert!(Combo::parse("M").is_none(), "a bare letter would fire while typing");
        assert!(Combo::parse("Ctrl+Alt").is_none(), "needs a key");
        assert!(Combo::parse("Ctrl+Alt+Esc").is_none(), "unknown key");
        assert_eq!(Combo::parse("F7").unwrap().to_keys(), "F7");
        let m = egui::Modifiers { ctrl: true, shift: true, ..Default::default() };
        assert_eq!(Combo::from_press(egui::Key::R, m).unwrap().to_keys(), "Ctrl+Shift+R");
        assert_eq!(Combo::from_press(egui::Key::Num5, egui::Modifiers { alt: true, ..Default::default() }).unwrap().to_keys(), "Alt+5");
    }
}
