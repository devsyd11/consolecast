//! Raw bindings to `csrc/lb_shim.h`. Keep in sync with that header.
#![allow(non_camel_case_types)]

use std::ffi::{c_char, c_int, c_void};

pub type lb_log_cb = unsafe extern "C" fn(level: c_int, msg: *const c_char, user: *mut c_void);
pub type lb_video_cb = unsafe extern "C" fn(
    buf: *const u8,
    size: usize,
    frames_lost: i32,
    recovered: bool,
    user: *mut c_void,
) -> bool;
pub type lb_audio_settings_cb = unsafe extern "C" fn(channels: u32, rate: u32, user: *mut c_void);
pub type lb_audio_cb = unsafe extern "C" fn(pcm: *const i16, sample_count: usize, user: *mut c_void);
pub type lb_event_cb =
    unsafe extern "C" fn(kind: c_int, quit_reason: c_int, text: *const c_char, user: *mut c_void);

pub const LB_EVENT_CONNECTED: c_int = 1;
pub const LB_EVENT_QUIT: c_int = 2;
pub const LB_EVENT_LOGIN_PIN_REQUEST: c_int = 3;
pub const LB_EVENT_NICKNAME: c_int = 4;

#[repr(C)]
pub struct lb_callbacks {
    pub log: Option<lb_log_cb>,
    pub video: Option<lb_video_cb>,
    pub audio_settings: Option<lb_audio_settings_cb>,
    pub audio: Option<lb_audio_cb>,
    pub event: Option<lb_event_cb>,
    pub user: *mut c_void,
}

#[repr(C)]
#[derive(Default)]
pub struct lb_registered {
    pub regist_key: [u8; 16],
    pub rp_key: [u8; 16],
    pub nickname: [u8; 32],
    pub mac: [u8; 6],
}

#[repr(C)]
pub struct lb_connect {
    pub host: *const c_char,
    pub regist_key: [u8; 16],
    pub rp_key: [u8; 16],
    pub account_id: [u8; 8],
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub ps5: u32,
}

#[repr(C)]
pub struct lb_session {
    _private: [u8; 0],
}

unsafe extern "C" {
    pub fn lb_init() -> c_int;
    pub fn lb_error_string(code: c_int) -> *const c_char;
    pub fn lb_quit_reason_string(reason: c_int) -> *const c_char;
    pub fn lb_regist(
        host: *const c_char,
        account_id: *const u8,
        pin: u32,
        ps5: c_int,
        log_cb: Option<lb_log_cb>,
        log_user: *mut c_void,
        out: *mut lb_registered,
    ) -> c_int;
    pub fn lb_session_start(
        c: *const lb_connect,
        cb: *const lb_callbacks,
        err_out: *mut c_int,
    ) -> *mut lb_session;
    pub fn lb_session_request_idr(s: *mut lb_session);
    pub fn lb_session_stop(s: *mut lb_session);
}
