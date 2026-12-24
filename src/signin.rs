//! The PlayStation sign-in window: Sony's own page, shown by the web engine
//! built into Windows (WebView2) or macOS (WebKit).
//!
//! It runs as a second copy of this program, so a web page can never slow
//! down or take down the app while it streams. That copy only shows the page
//! and tells ConsoleCast, over a pipe, how it ended. When Sony sends the user
//! on to the landing page, its address holds the sign-in code: the window
//! hands it over and closes. Nothing typed on the page is read, and the
//! sign-in isn't kept after the window closes.

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};

const ARG: &str = "--consolecast-sign-in";

/// How the sign-in window ended.
#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    /// Sony sent the user on to this address, which holds the sign-in code.
    Landed(String),
    /// Closed before the sign-in was finished.
    Closed,
    /// The user asked for their own browser.
    Browser,
    /// The window couldn't be shown on this computer.
    Failed(String),
}

impl Outcome {
    fn to_line(&self) -> String {
        match self {
            Outcome::Landed(url) => format!("landed {url}"),
            Outcome::Closed => "closed".into(),
            Outcome::Browser => "browser".into(),
            Outcome::Failed(e) => format!("failed {}", e.replace(['\r', '\n'], " ")),
        }
    }

    fn from_line(line: &str) -> Option<Self> {
        let line = line.trim();
        let (word, rest) = line.split_once(' ').unwrap_or((line, ""));
        match word {
            "landed" => Some(Outcome::Landed(rest.into())),
            "closed" => Some(Outcome::Closed),
            "browser" => Some(Outcome::Browser),
            "failed" => Some(Outcome::Failed(rest.into())),
            _ => None,
        }
    }
}

/// The open sign-in window. Dropping it closes the window.
pub struct SignIn {
    child: Arc<Mutex<Child>>,
    outcome: Arc<Mutex<Option<Outcome>>>,
}

impl SignIn {
    /// Opens `url` in the sign-in window, centred on `center` (screen pixels).
    /// `wake` is called once the window has ended.
    pub fn open(url: &str, center: Option<(i32, i32)>, wake: impl FnOnce() + Send + 'static) -> Result<Self> {
        // A new folder each time: the last window's may still be on its way out.
        static OPENED: AtomicU32 = AtomicU32::new(0);
        let n = OPENED.fetch_add(1, Ordering::Relaxed);
        let data = std::env::temp_dir().join(format!("consolecast-sign-in-{}-{n}", std::process::id()));
        let (x, y) = center.map_or((String::new(), String::new()), |(x, y)| (x.to_string(), y.to_string()));
        let mut child = crate::child::command(std::env::current_exe()?)
            .args([ARG, url, &x, &y])
            // Without this WebView2 keeps its files next to the program.
            .env("WEBVIEW2_USER_DATA_FOLDER", &data)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("Couldn't open the sign-in window")?;
        crate::browser::tie(&child);
        let out = child.stdout.take().context("Couldn't open the sign-in window")?;
        let child = Arc::new(Mutex::new(child));
        let outcome = Arc::new(Mutex::new(None));
        let (c2, o2) = (child.clone(), outcome.clone());
        std::thread::spawn(move || {
            remove_leftovers();
            let said = BufReader::new(out).lines().map_while(|l| l.ok()).find_map(|l| Outcome::from_line(&l));
            let clean = wait(&c2);
            // Gone without a word: it crashed, or this app closed it.
            *o2.lock().unwrap() = Some(said.unwrap_or_else(|| {
                if clean { Outcome::Closed } else { Outcome::Failed("The sign-in window stopped working.".into()) }
            }));
            wake();
            remove_data(data);
        });
        Ok(Self { child, outcome })
    }

    /// How it ended, once it has.
    pub fn take_outcome(&self) -> Option<Outcome> {
        self.outcome.lock().unwrap().take()
    }
}

impl Drop for SignIn {
    fn drop(&mut self) {
        let _ = self.child.lock().unwrap().kill();
    }
}

/// Waits for the window's process without holding its lock, so that closing
/// it from the app still works. True if it ended by itself, cleanly.
fn wait(child: &Mutex<Child>) -> bool {
    loop {
        match child.lock().unwrap().try_wait() {
            Ok(Some(s)) => return s.success(),
            Ok(None) => {}
            Err(_) => return false,
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The web engine lets go of its files a moment after the window closes.
fn remove_data(dir: PathBuf) {
    for _ in 0..20 {
        if !dir.exists() || std::fs::remove_dir_all(&dir).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Folders left by windows that were open when ConsoleCast itself ended.
fn remove_leftovers() {
    let Ok(dir) = std::fs::read_dir(std::env::temp_dir()) else { return };
    for e in dir.flatten() {
        let old = e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|a| a > Duration::from_secs(3600)));
        if old && e.file_name().to_string_lossy().starts_with("consolecast-sign-in-") {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// Called at the start of `main`: in the sign-in copy, shows the window and
/// never returns.
pub fn run_if_sign_in() {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() != Some(ARG) {
        return;
    }
    let url = args.next().unwrap_or_default();
    let center = args.next().and_then(|x| x.parse().ok()).zip(args.next().and_then(|y| y.parse().ok()));
    let outcome = window::show(&url, center).unwrap_or_else(|e| Outcome::Failed(format!("{e:#}")));
    println!("{}", outcome.to_line());
    std::process::exit(0);
}

/// The site an address belongs to, for the address bar.
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
fn site(url: &str) -> &str {
    let rest = url.split_once("://").map_or("", |(_, r)| r);
    let host = rest.split(['/', '?', '#', '\\']).next().unwrap_or("");
    host.rsplit('@').next().unwrap_or("")
}

#[cfg(any(windows, target_os = "macos"))]
mod window {
    use super::{Outcome, site};
    use anyhow::{Context, Result};
    use winit::application::ApplicationHandler;
    use winit::dpi::{LogicalPosition, LogicalSize, PhysicalPosition, PhysicalSize};
    use winit::event::WindowEvent;
    use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
    use winit::window::{Icon, Theme, Window, WindowId};
    use wry::{NewWindowResponse, PageLoadEvent, Rect, WebView, WebViewBuilder};

    const SIZE: LogicalSize<f64> = LogicalSize::new(500.0, 740.0);
    /// Height of our own bar above Sony's page.
    const BAR: f64 = 48.0;

    enum Event {
        Site(String),
        End(Outcome),
    }

    struct App {
        url: String,
        center: Option<(i32, i32)>,
        proxy: EventLoopProxy<Event>,
        // The views go before the window they sit in.
        bar: Option<WebView>,
        page: Option<WebView>,
        window: Option<Window>,
        outcome: Outcome,
    }

    pub fn show(url: &str, center: Option<(i32, i32)>) -> Result<Outcome> {
        let mut b = EventLoop::<Event>::with_user_event();
        #[cfg(target_os = "macos")]
        {
            use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
            b.with_activation_policy(ActivationPolicy::Accessory); // no second Dock icon
        }
        let ev = b.build()?;
        ev.set_control_flow(ControlFlow::Wait);
        let mut app = App { url: url.into(), center, proxy: ev.create_proxy(), bar: None, page: None, window: None, outcome: Outcome::Closed };
        ev.run_app(&mut app)?;
        Ok(app.outcome.clone())
    }

    /// Where the bar and the page go in a window this big.
    fn split(size: PhysicalSize<u32>, scale: f64) -> (Rect, Rect) {
        let s: LogicalSize<f64> = size.to_logical(scale);
        let at = |y: f64, h: f64| Rect { position: LogicalPosition::new(0.0, y).into(), size: LogicalSize::new(s.width, h.max(1.0)).into() };
        (at(0.0, BAR), at(BAR, s.height - BAR))
    }

    fn icon() -> Option<Icon> {
        let i = eframe::icon_data::from_png_bytes(crate::ICON_PNG).ok()?;
        Icon::from_rgba(i.rgba, i.width, i.height).ok()
    }

    impl App {
        fn build(&mut self, el: &ActiveEventLoop) -> Result<()> {
            let mut attrs = Window::default_attributes()
                .with_title("Sign in to PlayStation")
                .with_inner_size(SIZE)
                .with_min_inner_size(LogicalSize::new(380.0, 480.0))
                .with_theme(Some(Theme::Dark))
                .with_window_icon(icon());
            if let Some((x, y)) = self.center {
                let near = el.available_monitors().find(|m| {
                    let (p, s) = (m.position(), m.size());
                    x >= p.x && y >= p.y && x < p.x + s.width as i32 && y < p.y + s.height as i32
                });
                if let Some(m) = near {
                    let s: PhysicalSize<i32> = SIZE.to_physical(m.scale_factor());
                    // Fully on that screen, title bar included.
                    let fit = |c: i32, len: i32, at: i32, room: i32| (c - len / 2).min(at + room - len - 40).max(at);
                    let pos = PhysicalPosition::new(fit(x, s.width, m.position().x, m.size().width as i32), fit(y, s.height + 40, m.position().y, m.size().height as i32));
                    attrs = attrs.with_position(pos);
                }
            }
            let window = el.create_window(attrs)?;
            let (top, rest) = split(window.inner_size(), window.scale_factor());

            let p = self.proxy.clone();
            let bar = WebViewBuilder::new()
                .with_incognito(true)
                .with_bounds(top)
                .with_html(include_str!("signin.html"))
                .with_ipc_handler(move |m| {
                    if m.body() == "browser" {
                        let _ = p.send_event(Event::End(Outcome::Browser));
                    }
                })
                .build_as_child(&window)
                .context("This computer can't show the sign-in window")?;

            let (p, p2) = (self.proxy.clone(), self.proxy.clone());
            let page = WebViewBuilder::new()
                .with_incognito(true)
                .with_bounds(rest)
                .with_focused(true)
                .with_navigation_handler(move |u| {
                    if u.starts_with(crate::psn::REDIRECT) {
                        let _ = p.send_event(Event::End(Outcome::Landed(u)));
                        return false;
                    }
                    true
                })
                .with_on_page_load_handler(move |e, u| {
                    if matches!(e, PageLoadEvent::Started | PageLoadEvent::Finished) {
                        let _ = p2.send_event(Event::Site(site(&u).into()));
                    }
                })
                // Help and privacy links open in the user's own browser.
                .with_new_window_req_handler(|u, _| {
                    if u.starts_with("https://") {
                        let _ = open::that_detached(u);
                    }
                    NewWindowResponse::Deny
                })
                .with_download_started_handler(|_, _| false)
                .with_url(&self.url)
                .build_as_child(&window)
                .context("This computer can't show the sign-in window")?;
            window.focus_window();
            (self.bar, self.page, self.window) = (Some(bar), Some(page), Some(window));
            Ok(())
        }
    }

    impl ApplicationHandler<Event> for App {
        fn resumed(&mut self, el: &ActiveEventLoop) {
            if self.window.is_none() {
                if let Err(e) = self.build(el) {
                    self.outcome = Outcome::Failed(format!("{e:#}"));
                    el.exit();
                }
            }
        }

        fn user_event(&mut self, el: &ActiveEventLoop, event: Event) {
            match event {
                Event::Site(s) => {
                    if let Some(bar) = &self.bar {
                        let _ = bar.evaluate_script(&format!("site({})", serde_json::Value::from(s)));
                    }
                }
                Event::End(o) => {
                    self.outcome = o;
                    el.exit();
                }
            }
        }

        fn window_event(&mut self, el: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
            match event {
                WindowEvent::CloseRequested => el.exit(),
                WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                    if let (Some(w), Some(bar), Some(page)) = (&self.window, &self.bar, &self.page) {
                        let (top, rest) = split(w.inner_size(), w.scale_factor());
                        let _ = bar.set_bounds(top);
                        let _ = page.set_bounds(rest);
                    }
                }
                _ => {}
            }
        }
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod window {
    pub fn show(_: &str, _: Option<(i32, i32)>) -> anyhow::Result<super::Outcome> {
        anyhow::bail!("This computer can't show the sign-in window")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcomes_survive_the_pipe() {
        for o in [
            Outcome::Landed("https://remoteplay.dl.playstation.net/remoteplay/redirect?code=a%20b&cid=1".into()),
            Outcome::Closed,
            Outcome::Browser,
            Outcome::Failed("no web engine".into()),
        ] {
            assert_eq!(Outcome::from_line(&o.to_line()), Some(o));
        }
        assert_eq!(Outcome::Failed("two\r\nlines".into()).to_line(), "failed two  lines");
        assert_eq!(Outcome::from_line("some other text"), None);
    }

    #[test]
    fn address_bar_shows_the_real_site() {
        assert_eq!(site("https://my.account.sony.com/sso/ar/?x=https://evil.example"), "my.account.sony.com");
        assert_eq!(site("https://my.account.sony.com@evil.example/"), "evil.example");
        assert_eq!(site("https://evil.example?my.account.sony.com"), "evil.example");
        assert_eq!(site("about:blank"), "");
    }
}
