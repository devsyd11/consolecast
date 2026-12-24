//! Recordings and the replay buffer.
//!
//! The replay buffer is a Live pipeline writing 2-second MPEG-TS pieces into
//! a temporary folder, reusing the same file names in turn, so it always
//! holds the last minute or two. Saving a replay joins the newest pieces
//! into one MP4 without re-encoding (they start on keyframes: the encoder
//! puts one every 2 s).

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::SystemTime;

/// Length of one replay piece, in seconds.
pub const PIECE_SECS: u32 = 2;

/// How many pieces to keep for a replay of `secs` (plus some spare).
pub fn pieces(secs: u32) -> u32 {
    secs.div_ceil(PIECE_SECS) + 3
}

/// A fresh, empty folder for the replay pieces (a new one each time, so an
/// ffmpeg still shutting down never mixes old pieces into a new buffer).
pub fn buffer_dir() -> Result<PathBuf> {
    static N: AtomicU32 = AtomicU32::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("consolecast-replay-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).context("making the replay folder")?;
    Ok(dir)
}

/// Removes a replay buffer's pieces once its ffmpeg has let go of them.
pub fn remove_later(dir: PathBuf) {
    std::thread::spawn(move || {
        for _ in 0..20 {
            std::thread::sleep(std::time::Duration::from_millis(500));
            if std::fs::remove_dir_all(&dir).is_ok() || !dir.exists() {
                return;
            }
        }
    });
}

/// The pattern ffmpeg's segment muxer writes to.
pub fn pattern(dir: &Path) -> String {
    dir.join("piece%03d.ts").to_string_lossy().into_owned()
}

/// "ConsoleCast 2026-12-13 21-04-55" style name, unique in `dir`.
pub fn new_file(dir: &Path, prefix: &str, ext: &str) -> PathBuf {
    let stamp = timestamp();
    let mut p = dir.join(format!("{prefix} {stamp}.{ext}"));
    let mut n = 2;
    while p.exists() {
        p = dir.join(format!("{prefix} {stamp} ({n}).{ext}"));
        n += 1;
    }
    p
}

/// Joins the newest pieces covering the last `secs` into `out` (MP4).
/// `tracks`: they hold separate sound tracks.
pub fn save(ffmpeg: &Path, dir: &Path, secs: u32, out: &Path, tracks: bool) -> Result<()> {
    let mut list: Vec<(SystemTime, PathBuf)> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "ts"))
        .filter_map(|p| std::fs::metadata(&p).ok().filter(|m| m.len() > 0).and_then(|m| m.modified().ok()).map(|t| (t, p)))
        .collect();
    if list.is_empty() {
        bail!("the replay buffer is still empty; give it a few seconds");
    }
    list.sort();
    // The newest piece is still being written; it's included up to where it is.
    let want = (secs.div_ceil(PIECE_SECS) + 1) as usize;
    let take = &list[list.len().saturating_sub(want)..];
    let txt = dir.join("join.txt");
    let body: String = take.iter().map(|(_, p)| format!("file '{}'\n", p.to_string_lossy().replace('\\', "/").replace('\'', "'\\''"))).collect();
    std::fs::write(&txt, body)?;
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("making {}", parent.display()))?;
    }
    let mut c = Command::new(ffmpeg);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000);
    }
    let r = c
        .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "concat", "-safe", "0", "-i"])
        .arg(&txt)
        .args(["-map", "0", "-c", "copy", "-movflags", "+faststart"])
        .args(if tracks { crate::streamer::track_names() } else { Vec::new() })
        .arg(out)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .context("running ffmpeg")?;
    if !r.status.success() {
        let err = String::from_utf8_lossy(&r.stderr);
        bail!("ffmpeg couldn't join the replay: {}", err.lines().last().unwrap_or("unknown error"));
    }
    Ok(())
}

/// Local date and time for file names: 2026-12-13 21-04-55.
fn timestamp() -> String {
    let secs = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let (y, mo, d, h, mi, s) = local_parts(secs);
    format!("{y:04}-{mo:02}-{d:02} {h:02}-{mi:02}-{s:02}")
}

fn local_parts(secs: i64) -> (i32, u32, u32, u32, u32, u32) {
    #[cfg(windows)]
    {
        let _ = secs;
        #[repr(C)]
        #[derive(Default)]
        struct St {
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
            fn GetLocalTime(t: *mut St);
        }
        let mut t = St::default();
        // SAFETY: fills the struct it's given.
        unsafe { GetLocalTime(&mut t) };
        (t.year as i32, t.month as u32, t.day as u32, t.hour as u32, t.minute as u32, t.second as u32)
    }
    #[cfg(unix)]
    {
        // SAFETY: localtime_r writes into the tm it's given.
        unsafe {
            let now = secs as libc::time_t;
            let mut tm: libc::tm = std::mem::zeroed();
            libc::localtime_r(&now, &mut tm);
            (tm.tm_year + 1900, tm.tm_mon as u32 + 1, tm.tm_mday as u32, tm.tm_hour as u32, tm.tm_min as u32, tm.tm_sec as u32)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names_are_dated_and_unique() {
        let dir = std::env::temp_dir().join(format!("cc-names-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = new_file(&dir, "Replay", "mp4");
        let name = a.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("Replay 20") && name.ends_with(".mp4"), "{name}");
        std::fs::write(&a, b"x").unwrap();
        let b = new_file(&dir, "Replay", "mp4");
        assert_ne!(a, b);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(pieces(30), 18);
    }
}
