//! Helper processes (ffmpeg, the headless browser) end with ConsoleCast.
//!
//! On macOS a child keeps running when its parent is force-quit or crashes:
//! the webcam reader then kept the camera (and its green light) on with no
//! app around it. So ConsoleCast starts a small copy of itself as a
//! watchdog. Every helper joins the watchdog's process group, and when
//! ConsoleCast goes away for any reason the watchdog stops the whole group
//! (force-killing whatever doesn't stop on its own).
//!
//! On Windows, helpers are started without a console window; the browser
//! is tied to the app with a job object (see `browser.rs`).

use std::ffi::OsStr;
use std::process::Command;

/// Every helper process is started through this.
pub fn command(exe: impl AsRef<OsStr>) -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(exe);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    #[cfg(unix)]
    unix::adopt(&mut c);
    c
}

#[cfg(unix)]
pub use unix::run_if_watchdog;

#[cfg(unix)]
mod unix {
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, Stdio};
    use std::sync::Mutex;
    use std::time::Duration;

    const WATCHDOG_ARG: &str = "--consolecast-watchdog";

    static WATCHDOG: Mutex<Option<Child>> = Mutex::new(None);

    /// Close-on-exec for every inherited descriptor past stdin/stdout/stderr:
    /// libchiaki opens its PS5 sockets without it, and a helper holding them
    /// keeps the console's connection alive after ConsoleCast drops it.
    /// Only fcntl: async-signal-safe, fine between fork and exec.
    fn close_inherited_fds() {
        // SAFETY: plain syscalls on descriptor numbers.
        unsafe {
            let max = match libc::sysconf(libc::_SC_OPEN_MAX) {
                n if n > 0 => n.min(65_536) as libc::c_int,
                _ => 4096,
            };
            for fd in 3..max {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
        }
    }

    /// The watchdog's process group, starting the watchdog if it isn't running.
    fn group() -> Option<libc::pid_t> {
        if cfg!(test) {
            return None; // the test binary can't act as a watchdog
        }
        let mut w = WATCHDOG.lock().unwrap();
        if let Some(c) = w.as_mut() {
            if matches!(c.try_wait(), Ok(None)) {
                return Some(c.id() as libc::pid_t);
            }
        }
        let exe = std::env::current_exe().ok()?;
        let mut c = Command::new(exe);
        c.arg(WATCHDOG_ARG)
            .arg(std::process::id().to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            c.pre_exec(|| {
                close_inherited_fds();
                libc::setpgid(0, 0); // leader of its own group
                Ok(())
            });
        }
        let child = c.spawn().ok()?;
        let pid = child.id() as libc::pid_t;
        *w = Some(child);
        Some(pid)
    }

    pub(super) fn adopt(c: &mut Command) {
        let group = group();
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            c.pre_exec(move || {
                close_inherited_fds();
                if let Some(g) = group {
                    // If the watchdog is gone the helper just stays in our
                    // group; starting it must not fail over this.
                    libc::setpgid(0, g);
                }
                Ok(())
            });
        }
    }

    /// Called first thing in `main`: in the watchdog copy, waits for
    /// ConsoleCast to go away, stops every helper and never returns.
    pub fn run_if_watchdog() {
        let mut args = std::env::args().skip(1);
        if args.next().as_deref() != Some(WATCHDOG_ARG) {
            return;
        }
        let parent: libc::pid_t = args.next().and_then(|p| p.parse().ok()).unwrap_or(0);
        // SAFETY: plain signal and process-group syscalls.
        unsafe {
            // Ignore the stop signal we're about to send our own group.
            libc::signal(libc::SIGTERM, libc::SIG_IGN);
            libc::signal(libc::SIGINT, libc::SIG_IGN);
            libc::signal(libc::SIGHUP, libc::SIG_IGN);
            // A parent that died between spawning us and now: reparented already.
            while libc::getppid() == parent {
                std::thread::sleep(Duration::from_millis(200));
            }
            libc::killpg(0, libc::SIGTERM);
            std::thread::sleep(Duration::from_millis(1500));
            libc::killpg(0, libc::SIGKILL); // ends this process too
        }
        std::process::exit(0);
    }
}
