//! Safe wrapper around the PS5 Remote Play session (libchiaki via the C shim).

use crate::ffi;
use anyhow::{anyhow, bail, Result};
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::sync::{Arc, Once};

static INIT: Once = Once::new();

pub fn init() {
    INIT.call_once(|| unsafe {
        ffi::lb_init();
    });
}

/// What pairing with the PS5 gives us; stored in the config and reused forever.
#[derive(Clone, Debug)]
pub struct Pairing {
    pub regist_key: [u8; 16],
    pub rp_key: [u8; 16],
    pub nickname: String,
    /// PS5 (true) or PS4 (false).
    pub ps5: bool,
}

/// Everything the session reports back. Called from libchiaki's threads, so
/// implementations must be quick and never block.
pub trait SessionSink: Send + Sync {
    fn log(&self, level: LogLevel, msg: &str);
    /// Returns true to ask the PS5 for a keyframe right away.
    fn video(&self, annexb: &[u8], frames_lost: i32) -> bool;
    fn audio_format(&self, channels: u32, rate: u32);
    fn audio(&self, pcm: &[i16]);
    fn event(&self, event: SessionEvent);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogLevel {
    Error,
    Warning,
    Info,
}

#[derive(Clone, Debug)]
pub enum SessionEvent {
    Connected,
    Nickname(String),
    /// The PS5 asks for its parental/console login PIN — not supported here.
    LoginPinRequested,
    Quit { error: bool, reason: String },
}

fn level_from(level: c_int) -> LogLevel {
    match level {
        1 => LogLevel::Error,
        2 => LogLevel::Warning,
        _ => LogLevel::Info,
    }
}

unsafe fn cstr(p: *const c_char) -> String {
    if p.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }
}

type SinkBox = Arc<dyn SessionSink>;

unsafe fn sink<'a>(user: *mut c_void) -> &'a SinkBox {
    unsafe { &*(user as *const SinkBox) }
}

unsafe extern "C" fn log_cb(level: c_int, msg: *const c_char, user: *mut c_void) {
    let s = unsafe { sink(user) };
    s.log(level_from(level), &unsafe { cstr(msg) });
}

unsafe extern "C" fn video_cb(buf: *const u8, size: usize, lost: i32, _rec: bool, user: *mut c_void) -> bool {
    let data = unsafe { std::slice::from_raw_parts(buf, size) };
    unsafe { sink(user) }.video(data, lost)
}

unsafe extern "C" fn audio_settings_cb(channels: u32, rate: u32, user: *mut c_void) {
    unsafe { sink(user) }.audio_format(channels, rate);
}

unsafe extern "C" fn audio_cb(pcm: *const i16, count: usize, user: *mut c_void) {
    let data = unsafe { std::slice::from_raw_parts(pcm, count) };
    unsafe { sink(user) }.audio(data);
}

unsafe extern "C" fn event_cb(kind: c_int, reason: c_int, text: *const c_char, user: *mut c_void) {
    let s = unsafe { sink(user) };
    let ev = match kind {
        ffi::LB_EVENT_CONNECTED => SessionEvent::Connected,
        ffi::LB_EVENT_NICKNAME => SessionEvent::Nickname(unsafe { cstr(text) }),
        ffi::LB_EVENT_LOGIN_PIN_REQUEST => SessionEvent::LoginPinRequested,
        ffi::LB_EVENT_QUIT => {
            // CHIAKI_QUIT_REASON_STOPPED = 1, REMOTE_SHUTDOWN = 12 are not errors.
            let error = reason != 1 && reason != 12;
            let mut msg = unsafe { cstr(ffi::lb_quit_reason_string(reason)) };
            let extra = unsafe { cstr(text) };
            if !extra.is_empty() {
                msg = format!("{msg} ({extra})");
            }
            SessionEvent::Quit { error, reason: msg }
        }
        _ => return,
    };
    s.event(ev);
}

/// Pairs with a PS5 (Settings → System → Remote Play → Link Device) or a
/// PS4 (Settings → Remote Play Connection Settings → Add Device) using the
/// 8-digit code it shows. Blocks for a few seconds.
pub fn register(host: &str, account_id: [u8; 8], pin: u32, ps5: bool, sink: Arc<dyn SessionSink>) -> Result<Pairing> {
    init();
    let host_c = CString::new(host.trim())?;
    let boxed: Box<SinkBox> = Box::new(sink);
    let user = &*boxed as *const SinkBox as *mut c_void;
    let mut out = ffi::lb_registered::default();
    let r = unsafe {
        ffi::lb_regist(host_c.as_ptr(), account_id.as_ptr(), pin, ps5 as c_int, Some(log_cb), user, &mut out)
    };
    drop(boxed);
    match r {
        0 => {
            let end = out.nickname.iter().position(|&b| b == 0).unwrap_or(out.nickname.len());
            Ok(Pairing {
                regist_key: out.regist_key,
                rp_key: out.rp_key,
                nickname: String::from_utf8_lossy(&out.nickname[..end]).into_owned(),
                ps5,
            })
        }
        1 => bail!(
            "The console refused the pairing. Check the IP, that the code hasn't expired, \
             and that the PSN account is a user on this console."
        ),
        2 => bail!("Pairing was canceled."),
        e => {
            let code = -e - 1;
            bail!("Could not start pairing: {}", unsafe { cstr(ffi::lb_error_string(code)) })
        }
    }
}

pub struct VideoProfile {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
}

/// A running Remote Play session. Dropping it disconnects.
pub struct Session {
    raw: *mut ffi::lb_session,
    user: *mut SinkBox,
}

// The C session is internally synchronised; we only call request_idr / stop.
unsafe impl Send for Session {}
unsafe impl Sync for Session {}

impl Session {
    pub fn start(
        host: &str,
        pairing: &Pairing,
        account_id: [u8; 8],
        profile: &VideoProfile,
        sink: Arc<dyn SessionSink>,
    ) -> Result<Session> {
        init();
        let host_c = CString::new(host.trim())?;
        let connect = ffi::lb_connect {
            host: host_c.as_ptr(),
            regist_key: pairing.regist_key,
            rp_key: pairing.rp_key,
            account_id,
            width: profile.width,
            height: profile.height,
            fps: profile.fps,
            bitrate_kbps: profile.bitrate_kbps,
            ps5: pairing.ps5 as u32,
        };
        let user = Box::into_raw(Box::new(sink));
        let cbs = ffi::lb_callbacks {
            log: Some(log_cb),
            video: Some(video_cb),
            audio_settings: Some(audio_settings_cb),
            audio: Some(audio_cb),
            event: Some(event_cb),
            user: user as *mut c_void,
        };
        let mut err: c_int = 0;
        // libchiaki copies the host string during init, so host_c may drop after this.
        let raw = unsafe { ffi::lb_session_start(&connect, &cbs, &mut err) };
        if raw.is_null() {
            drop(unsafe { Box::from_raw(user) });
            return Err(anyhow!("Could not connect: {}", unsafe { cstr(ffi::lb_error_string(err)) }));
        }
        Ok(Session { raw, user })
    }

    /// Asks the PS5 for a fresh keyframe (needed whenever the encoder restarts).
    pub fn request_keyframe(&self) {
        unsafe { ffi::lb_session_request_idr(self.raw) };
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        unsafe {
            ffi::lb_session_stop(self.raw);
            drop(Box::from_raw(self.user));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    #[derive(Default)]
    struct Recorder {
        events: Mutex<Vec<String>>,
    }

    impl SessionSink for Recorder {
        fn log(&self, _level: LogLevel, _msg: &str) {}
        fn video(&self, _annexb: &[u8], _frames_lost: i32) -> bool {
            false
        }
        fn audio_format(&self, _channels: u32, _rate: u32) {}
        fn audio(&self, _pcm: &[i16]) {}
        fn event(&self, event: SessionEvent) {
            self.events.lock().unwrap().push(format!("{event:?}"));
        }
    }

    /// Regression: asking for a keyframe while the session is still connecting
    /// used to touch libchiaki's not-yet-created stream lock and crash the app
    /// (access violation in ntdll) right after pairing / pressing Connect.
    /// 192.0.2.1 is a reserved address that never answers.
    #[test]
    fn keyframe_requests_while_connecting_do_not_crash() {
        let pairing = Pairing { regist_key: [1; 16], rp_key: [2; 16], nickname: String::new(), ps5: true };
        let profile = VideoProfile { width: 1920, height: 1080, fps: 60, bitrate_kbps: 15_000 };
        let sink = Arc::new(Recorder::default());
        let session = Session::start("192.0.2.1", &pairing, [3; 8], &profile, sink.clone()).expect("session starts");
        let until = Instant::now() + Duration::from_secs(2);
        while Instant::now() < until {
            session.request_keyframe();
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(session);
        // After stopping, the session reports a quit; requests after that are gone with it.
        assert!(sink.events.lock().unwrap().iter().any(|e| e.starts_with("Quit")));
    }
}
