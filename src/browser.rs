//! Browser sources: web pages over the game (alert boxes and chat widgets
//! from Streamlabs or StreamElements, a YouTube or Kick chat popout, any
//! page). A hidden headless Edge or Chrome shows each page with a
//! see-through background, and its DevTools protocol (a WebSocket) hands
//! us a PNG of it about ten times a second. The overlay layer draws the
//! latest picture of each page like any other overlay.
//!
//! Pages keep running while their scene isn't on screen, so an alert box
//! stays connected. Sound from pages isn't played.

use crate::overlays::Img;
use base64::Engine;
use std::collections::HashMap;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

/// Pictures of each page per second.
pub const PAGE_FPS: u32 = 10;

/// One page: what it shows and how big it's drawn.
#[derive(Clone, Debug, PartialEq)]
pub struct Page {
    pub url: String,
    /// The page's own size (what it lays out for).
    pub w: u32,
    pub h: u32,
    /// Size of the picture handed back (the page drawn bigger or smaller).
    pub out: (u32, u32),
}

/// (scene id, overlay id)
pub type Key = (u64, u64);

struct View {
    want: Arc<Mutex<Page>>,
    reload: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for View {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct Shared {
    frames: Mutex<HashMap<Key, Arc<Img>>>,
    errors: Mutex<HashMap<Key, String>>,
    /// Goes up with every new picture (the overlay layer redraws then).
    version: AtomicU64,
}

/// Every page of every scene, kept running.
pub struct Pool {
    shared: Arc<Shared>,
    views: HashMap<Key, View>,
    browser: Option<Browser>,
    /// Why the browser couldn't start.
    pub error: Option<String>,
    failed_at: Option<Instant>,
}

impl Default for Pool {
    fn default() -> Self {
        Pool {
            shared: Arc::new(Shared { frames: Mutex::new(HashMap::new()), errors: Mutex::new(HashMap::new()), version: AtomicU64::new(0) }),
            views: HashMap::new(),
            browser: None,
            error: None,
            failed_at: None,
        }
    }
}

/// What the overlay layer needs from the pool.
#[derive(Clone)]
pub struct Frames(Arc<Shared>);

impl Frames {
    pub fn get(&self, k: Key) -> Option<Arc<Img>> {
        self.0.frames.lock().unwrap().get(&k).cloned()
    }
    pub fn version(&self) -> u64 {
        self.0.version.load(Ordering::Relaxed)
    }
}

impl Pool {
    pub fn frames(&self) -> Frames {
        Frames(self.shared.clone())
    }

    /// Why a page shows nothing, if it doesn't.
    pub fn page_error(&self, k: Key) -> Option<String> {
        self.error.clone().or_else(|| self.shared.errors.lock().unwrap().get(&k).cloned())
    }

    /// Loads that page again.
    pub fn reload(&self, k: Key) {
        if let Some(v) = self.views.get(&k) {
            v.reload.store(true, Ordering::Relaxed);
        }
    }

    /// Follows the pages in the settings: new ones open, gone ones close.
    pub fn sync(&mut self, pages: &[(Key, Page)]) {
        self.views.retain(|k, _| pages.iter().any(|(p, _)| p == k));
        {
            let mut f = self.shared.frames.lock().unwrap();
            f.retain(|k, _| pages.iter().any(|(p, _)| p == k));
        }
        if pages.is_empty() {
            if self.browser.is_some() {
                self.views.clear();
                self.browser = None;
            }
            return;
        }
        if self.browser.is_none() {
            if self.failed_at.is_some_and(|t| t.elapsed() < Duration::from_secs(15)) {
                return;
            }
            match Browser::start() {
                Ok(b) => {
                    self.browser = Some(b);
                    self.error = None;
                }
                Err(e) => {
                    self.error = Some(e);
                    self.failed_at = Some(Instant::now());
                    return;
                }
            }
        }
        let endpoint = self.browser.as_ref().map(|b| b.endpoint.clone()).unwrap_or_default();
        for (k, page) in pages {
            match self.views.get(k) {
                Some(v) => {
                    let mut w = v.want.lock().unwrap();
                    if *w != *page {
                        *w = page.clone();
                    }
                }
                None => {
                    let want = Arc::new(Mutex::new(page.clone()));
                    let reload = Arc::new(AtomicBool::new(false));
                    let stop = Arc::new(AtomicBool::new(false));
                    let thread = {
                        let (want, reload, stop, shared, endpoint, k) = (want.clone(), reload.clone(), stop.clone(), self.shared.clone(), endpoint.clone(), *k);
                        std::thread::spawn(move || {
                            while !stop.load(Ordering::Relaxed) {
                                if let Err(e) = run_page(&endpoint, k, &want, &reload, &stop, &shared) {
                                    eprintln!("page {k:?}: {e}");
                                    shared.errors.lock().unwrap().insert(k, e);
                                    // Try again in a moment (the browser may be restarting).
                                    for _ in 0..30 {
                                        if stop.load(Ordering::Relaxed) {
                                            break;
                                        }
                                        std::thread::sleep(Duration::from_millis(100));
                                    }
                                }
                            }
                        })
                    };
                    self.views.insert(*k, View { want, reload, stop, thread: Some(thread) });
                }
            }
        }
        // The browser went away: start it again next time.
        if self.browser.as_mut().is_some_and(|b| b.exited()) {
            self.views.clear();
            self.browser = None;
            self.error = Some("The page browser stopped; starting it again…".into());
        }
    }
}

/// The headless browser process.
struct Browser {
    child: Child,
    /// ws://127.0.0.1:port/devtools/browser/…
    endpoint: String,
    profile: PathBuf,
}

impl Browser {
    fn start() -> Result<Browser, String> {
        let exe = find_browser().ok_or("Web pages need Microsoft Edge or Google Chrome installed.")?;
        let mine = format!("consolecast-pages-{}", std::process::id());
        // Profiles left by a run that was killed (a running one is in use
        // and stays).
        if let Ok(dir) = std::fs::read_dir(std::env::temp_dir()) {
            for e in dir.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                if n.starts_with("consolecast-pages-") && n != mine {
                    let _ = std::fs::remove_dir_all(e.path());
                }
            }
        }
        let profile = std::env::temp_dir().join(mine);
        let _ = std::fs::create_dir_all(&profile);
        let port_file = profile.join("DevToolsActivePort");
        let _ = std::fs::remove_file(&port_file);
        let mut c = crate::child::command(&exe);
        c.arg("--headless=new")
            .arg("--remote-debugging-port=0")
            .arg(format!("--user-data-dir={}", profile.display()))
            .args([
                "--no-first-run",
                "--no-default-browser-check",
                "--mute-audio",
                "--hide-scrollbars",
                "--autoplay-policy=no-user-gesture-required",
                "--disable-background-timer-throttling",
                "--disable-renderer-backgrounding",
                "--disable-backgrounding-occluded-windows",
                "--remote-allow-origins=*",
                "about:blank",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = c.spawn().map_err(|e| format!("Couldn't start {}: {e}", exe.display()))?;
        // Ends with this app, even if it's killed (see `job`).
        #[cfg(windows)]
        job::tie(&child);
        let t0 = Instant::now();
        let port = loop {
            if let Some(p) = std::fs::read_to_string(&port_file).ok().and_then(|s| s.lines().next().and_then(|l| l.trim().parse::<u16>().ok())) {
                break p;
            }
            if t0.elapsed() > Duration::from_secs(15) || child.try_wait().ok().flatten().is_some() {
                let _ = child.kill();
                return Err("The page browser didn't start.".into());
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let version: serde_json::Value = ureq::get(&format!("http://127.0.0.1:{port}/json/version"))
            .call()
            .map_err(|e| format!("The page browser didn't answer: {e}"))?
            .body_mut()
            .read_json()
            .map_err(|e| format!("The page browser didn't answer: {e}"))?;
        let endpoint = version["webSocketDebuggerUrl"].as_str().ok_or("The page browser didn't answer.")?.to_string();
        Ok(Browser { child, endpoint, profile })
    }

    fn exited(&mut self) -> bool {
        self.child.try_wait().ok().flatten().is_some()
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        // Ask it to close (so its helper processes go too), then make sure.
        if let Ok(mut ws) = Cdp::connect(&self.endpoint) {
            let _ = ws.send_only("Browser.close", serde_json::json!({}), None);
        }
        let t0 = Instant::now();
        while self.child.try_wait().ok().flatten().is_none() && t0.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.profile);
    }
}

/// Windows: the page browser goes in a job object that is closed (killing
/// it and every helper process it started) when this app ends, however it
/// ends. Without it, a crash or Task Manager would leave it running.
#[cfg(windows)]
mod job {
    use std::os::windows::io::AsRawHandle;
    use std::sync::OnceLock;

    type Handle = *mut std::ffi::c_void;

    #[repr(C)]
    #[derive(Default)]
    struct BasicLimits {
        per_process_time: i64,
        per_job_time: i64,
        flags: u32,
        min_ws: usize,
        max_ws: usize,
        active_processes: u32,
        affinity: usize,
        priority: u32,
        scheduling: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct IoCounters([u64; 6]);

    #[repr(C)]
    #[derive(Default)]
    struct ExtendedLimits {
        basic: BasicLimits,
        io: IoCounters,
        process_memory: usize,
        job_memory: usize,
        peak_process_memory: usize,
        peak_job_memory: usize,
    }

    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: i32 = 9;

    unsafe extern "system" {
        fn CreateJobObjectW(attrs: *mut std::ffi::c_void, name: *const u16) -> Handle;
        fn SetInformationJobObject(job: Handle, class: i32, info: *mut std::ffi::c_void, len: u32) -> i32;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
    }

    struct Job(Handle);
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    /// One job for the app's lifetime; its handle closes when the app ends.
    fn job() -> Option<Handle> {
        static JOB: OnceLock<Option<Job>> = OnceLock::new();
        JOB.get_or_init(|| unsafe {
            let h = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
            if h.is_null() {
                return None;
            }
            let mut info = ExtendedLimits::default();
            info.basic.flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(h, JOB_OBJECT_EXTENDED_LIMIT_INFORMATION, &mut info as *mut _ as *mut _, std::mem::size_of::<ExtendedLimits>() as u32);
            (ok != 0).then_some(Job(h))
        })
        .as_ref()
        .map(|j| j.0)
    }

    pub fn tie(child: &std::process::Child) {
        if let Some(j) = job() {
            unsafe {
                AssignProcessToJobObject(j, child.as_raw_handle() as Handle);
            }
        }
    }
}

/// Makes a helper end with ConsoleCast. On macOS the watchdog does that
/// (see `child.rs`).
pub fn tie(_child: &std::process::Child) {
    #[cfg(windows)]
    job::tie(_child);
}

/// Edge or Chrome, wherever it's installed.
pub fn find_browser() -> Option<PathBuf> {
    let mut list: Vec<PathBuf> = Vec::new();
    if cfg!(windows) {
        for base in [std::env::var("ProgramFiles(x86)").ok(), std::env::var("ProgramFiles").ok(), std::env::var("LOCALAPPDATA").ok()].into_iter().flatten() {
            list.push(Path::new(&base).join("Microsoft/Edge/Application/msedge.exe"));
            list.push(Path::new(&base).join("Google/Chrome/Application/chrome.exe"));
        }
    } else {
        list.push("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome".into());
        list.push("/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge".into());
    }
    list.into_iter().find(|p| p.exists())
}

/// One DevTools connection.
struct Cdp {
    ws: WebSocket<MaybeTlsStream<TcpStream>>,
    next: u64,
}

impl Cdp {
    fn connect(endpoint: &str) -> Result<Cdp, String> {
        let (ws, _) = tungstenite::connect(endpoint).map_err(|e| format!("Couldn't reach the page browser: {e}"))?;
        if let MaybeTlsStream::Plain(s) = ws.get_ref() {
            let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
            let _ = s.set_nodelay(true);
        }
        Ok(Cdp { ws, next: 1 })
    }

    fn send_only(&mut self, method: &str, params: serde_json::Value, session: Option<&str>) -> Result<u64, String> {
        let id = self.next;
        self.next += 1;
        let mut msg = serde_json::json!({ "id": id, "method": method, "params": params });
        if let Some(s) = session {
            msg["sessionId"] = s.into();
        }
        self.ws.send(Message::text(msg.to_string())).map_err(|e| format!("Page browser: {e}"))?;
        Ok(id)
    }

    /// Sends a command and waits for its answer (events in between are skipped).
    fn call(&mut self, method: &str, params: serde_json::Value, session: Option<&str>) -> Result<serde_json::Value, String> {
        let id = self.send_only(method, params, session)?;
        loop {
            let m = self.ws.read().map_err(|e| format!("Page browser: {e}"))?;
            let Message::Text(t) = m else { continue };
            let v: serde_json::Value = serde_json::from_str(t.as_str()).unwrap_or_default();
            if v["id"].as_u64() == Some(id) {
                if let Some(e) = v.get("error") {
                    return Err(format!("Page browser: {} ({method})", e["message"].as_str().unwrap_or("error")));
                }
                return Ok(v["result"].clone());
            }
        }
    }
}

/// Makes the page see-through, like OBS does for its browser sources.
const PAGE_CSS: &str = "html,body{background-color:rgba(0,0,0,0)!important;margin:0 auto;overflow:hidden}";

/// Shows one page and keeps taking pictures of it until told to stop.
fn run_page(endpoint: &str, key: Key, want: &Mutex<Page>, reload: &AtomicBool, stop: &AtomicBool, shared: &Shared) -> Result<(), String> {
    let mut cdp = Cdp::connect(endpoint)?;
    let mut page = want.lock().unwrap().clone();
    let target = cdp.call("Target.createTarget", serde_json::json!({ "url": "about:blank", "newWindow": true, "width": page.w, "height": page.h }), None)?;
    let target_id = target["targetId"].as_str().ok_or("no page")?.to_string();
    let attached = cdp.call("Target.attachToTarget", serde_json::json!({ "targetId": target_id, "flatten": true }), None)?;
    let sid = attached["sessionId"].as_str().ok_or("no page session")?.to_string();
    let s = Some(sid.as_str());
    let result = (|| -> Result<(), String> {
        cdp.call("Page.enable", serde_json::json!({}), s)?;
        let css = format!("(()=>{{const s=document.createElement('style');s.textContent='{PAGE_CSS}';(document.head||document.documentElement).appendChild(s);}})()");
        cdp.call("Page.addScriptToEvaluateOnNewDocument", serde_json::json!({ "source": format!("document.addEventListener('DOMContentLoaded',{css});") }), s)?;
        cdp.call("Emulation.setDefaultBackgroundColorOverride", serde_json::json!({ "color": { "r": 0, "g": 0, "b": 0, "a": 0 } }), s)?;
        let metrics = |cdp: &mut Cdp, p: &Page| {
            let scale = p.out.1 as f64 / p.h.max(1) as f64;
            cdp.call(
                "Emulation.setDeviceMetricsOverride",
                serde_json::json!({ "width": p.w, "height": p.h, "deviceScaleFactor": scale, "mobile": false }),
                s,
            )
        };
        metrics(&mut cdp, &page)?;
        cdp.call("Page.navigate", serde_json::json!({ "url": page.url }), s)?;
        let mut loaded = page.url.clone();
        let mut pending: Option<(String, Instant)> = None;
        let mut misses = 0;
        shared.errors.lock().unwrap().remove(&key);
        let step = Duration::from_secs_f64(1.0 / PAGE_FPS as f64);
        let mut next = Instant::now();
        while !stop.load(Ordering::Relaxed) {
            let now = Instant::now();
            if next > now {
                std::thread::sleep(next - now);
            }
            next = Instant::now().max(next) + step;
            let w = want.lock().unwrap().clone();
            if w.w != page.w || w.h != page.h || w.out != page.out {
                metrics(&mut cdp, &w)?;
            }
            // A new address loads once it has stayed put a moment (not on
            // every key typed).
            if w.url != loaded {
                if pending.as_ref().is_none_or(|(u, _)| *u != w.url) {
                    pending = Some((w.url.clone(), Instant::now()));
                } else if pending.as_ref().is_some_and(|(_, t)| t.elapsed() > Duration::from_millis(600)) {
                    cdp.call("Page.navigate", serde_json::json!({ "url": w.url }), s)?;
                    loaded = w.url.clone();
                    pending = None;
                }
            }
            if reload.swap(false, Ordering::Relaxed) {
                cdp.call("Page.reload", serde_json::json!({ "ignoreCache": true }), s)?;
            }
            page = w;
            // While a page is loading it may have nothing to picture for a
            // moment: skip that frame; only a run of failures is an error.
            let shot = match cdp.call(
                "Page.captureScreenshot",
                serde_json::json!({ "format": "png", "optimizeForSpeed": true, "fromSurface": true, "captureBeyondViewport": false }),
                s,
            ) {
                Ok(v) => {
                    misses = 0;
                    v
                }
                Err(e) => {
                    misses += 1;
                    if misses > PAGE_FPS * 10 {
                        return Err(e);
                    }
                    continue;
                }
            };
            let Some(data) = shot["data"].as_str() else { continue };
            let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data) else { continue };
            if let Some(img) = decode_png(&bytes) {
                shared.frames.lock().unwrap().insert(key, Arc::new(img));
                shared.version.fetch_add(1, Ordering::Relaxed);
            }
        }
        Ok(())
    })();
    let _ = cdp.call("Target.closeTarget", serde_json::json!({ "targetId": target_id }), None);
    result
}

/// A PNG as straight-alpha RGBA.
fn decode_png(bytes: &[u8]) -> Option<Img> {
    let mut dec = png::Decoder::new(std::io::Cursor::new(bytes));
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut r = dec.read_info().ok()?;
    let mut buf = vec![0u8; r.output_buffer_size()?];
    let info = r.next_frame(&mut buf).ok()?;
    let (w, h) = (info.width, info.height);
    let rgba = match info.color_type {
        png::ColorType::Rgba => buf[..(w * h * 4) as usize].to_vec(),
        png::ColorType::Rgb => buf[..(w * h * 3) as usize].chunks_exact(3).flat_map(|p| [p[0], p[1], p[2], 255]).collect(),
        png::ColorType::GrayscaleAlpha => buf[..(w * h * 2) as usize].chunks_exact(2).flat_map(|p| [p[0], p[0], p[0], p[1]]).collect(),
        png::ColorType::Grayscale => buf[..(w * h) as usize].iter().flat_map(|&g| [g, g, g, 255]).collect(),
        png::ColorType::Indexed => return None,
    };
    Some(Img { w, h, rgba })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real page in the headless browser: the picture is the asked size,
    /// see-through where the page has no background, and shows its content.
    /// Needs Edge or Chrome. `cargo test -- --ignored browser_page`
    #[test]
    #[ignore]
    fn browser_page_is_captured_see_through() {
        let mut pool = Pool::default();
        let html = std::env::var("PAGE_URL").unwrap_or("data:text/html,<div style='width:100px;height:50px;background:rgb(255,0,0)'></div>".into());
        let page = Page { url: html, w: 400, h: 200, out: (800, 400) };
        // Two pages at once: each must keep drawing (one window each).
        let other = Page { url: "data:text/html,<p>other</p>".into(), w: 300, h: 300, out: (300, 300) };
        pool.sync(&[((1, 1), page), ((1, 2), other)]);
        assert!(pool.error.is_none(), "{:?}", pool.error);
        let frames = pool.frames();
        let t0 = Instant::now();
        let img = loop {
            if let Some(i) = frames.get((1, 1)).filter(|i| i.rgba.iter().skip(3).step_by(4).any(|a| *a > 0)) {
                break i;
            }
            assert!(t0.elapsed() < Duration::from_secs(20), "no picture: {:?}", pool.page_error((1, 1)));
            std::thread::sleep(Duration::from_millis(100));
        };
        assert_eq!((img.w, img.h), (800, 400));
        let px = |x: u32, y: u32| &img.rgba[((y * img.w + x) * 4) as usize..][..4];
        assert_eq!(px(50, 40), &[255, 0, 0, 255], "the red box, drawn at twice the size");
        assert_eq!(px(600, 300)[3], 0, "see-through elsewhere");
        let v = frames.version();
        std::thread::sleep(Duration::from_millis(600));
        assert!(frames.version() >= v + 6, "about ten pictures a second, each");
        assert!(frames.get((1, 2)).is_some() && pool.page_error((1, 2)).is_none(), "{:?}", pool.page_error((1, 2)));
        pool.sync(&[]);
        assert!(pool.browser.is_none());
    }
}
