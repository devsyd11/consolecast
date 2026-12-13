//! How busy the computer's processor is, for the stats window.

use std::time::{Duration, Instant};

/// Whole-computer CPU use, measured between calls.
#[derive(Default)]
pub struct Cpu {
    last: Option<(u64, u64)>,
    at: Option<Instant>,
    /// 0..100, or None until two readings were taken.
    pub percent: Option<f32>,
}

impl Cpu {
    /// Takes a new reading at most once a second.
    pub fn update(&mut self) {
        if self.at.is_some_and(|t| t.elapsed() < Duration::from_secs(1)) {
            return;
        }
        self.at = Some(Instant::now());
        let Some((busy, total)) = times() else { return };
        if let Some((b0, t0)) = self.last {
            let (db, dt) = (busy.saturating_sub(b0), total.saturating_sub(t0));
            if dt > 0 {
                self.percent = Some((db as f32 / dt as f32 * 100.0).clamp(0.0, 100.0));
            }
        }
        self.last = Some((busy, total));
    }
}

/// (busy, total) processor time since boot, in the OS's own units.
#[cfg(windows)]
fn times() -> Option<(u64, u64)> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetSystemTimes(idle: *mut u64, kernel: *mut u64, user: *mut u64) -> i32;
    }
    let (mut idle, mut kernel, mut user) = (0u64, 0u64, 0u64);
    // SAFETY: fills the three FILETIMEs (as u64) it's given.
    if unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } == 0 {
        return None;
    }
    // Kernel time includes idle time.
    let total = kernel + user;
    Some((total.saturating_sub(idle), total))
}

#[cfg(target_os = "macos")]
fn times() -> Option<(u64, u64)> {
    unsafe extern "C" {
        fn mach_host_self() -> u32;
        fn host_statistics(host: u32, flavor: i32, info: *mut i32, count: *mut u32) -> i32;
    }
    const HOST_CPU_LOAD_INFO: i32 = 3;
    // user, system, idle, nice ticks
    let mut info = [0u32; 4];
    let mut count = 4u32;
    // SAFETY: host_statistics fills `count` integers of `info`.
    let r = unsafe { host_statistics(mach_host_self(), HOST_CPU_LOAD_INFO, info.as_mut_ptr() as *mut i32, &mut count) };
    if r != 0 {
        return None;
    }
    let [user, system, idle, nice] = info.map(u64::from);
    Some((user + system + nice, user + system + idle + nice))
}

#[cfg(not(any(windows, target_os = "macos")))]
fn times() -> Option<(u64, u64)> {
    None
}
