// ConsoleCast: stream your PS5 to Facebook Live through PS5 Remote Play.
// Hide the console window in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod browser;
mod camfx;
mod capture;
mod chat;
mod chiaki;
mod child;
mod config;
mod cpuid;
mod discovery;
mod frames;
mod ffi;
mod flv;
mod h264;
mod hotkeys;
mod media;
mod monitor;
mod overlays;
mod psn;
mod remote;
mod replay;
mod signin;
mod source;
mod streamer;
mod toast;
mod transition;
mod studio;
mod sysstats;

/// The app icon (Sample A), also used for the sidebar logo.
pub const ICON_PNG: &[u8] = include_bytes!("../assets/consolecast-256.png");

fn main() -> eframe::Result {
    // The helper watchdog runs as a copy of this program (see child.rs).
    #[cfg(unix)]
    child::run_if_watchdog();
    // So does the PlayStation sign-in window (see signin.rs).
    signin::run_if_sign_in();
    chiaki::init();
    config::migrate_from_livebridge();
    let mut viewport = eframe::egui::ViewportBuilder::default()
        .with_title("ConsoleCast")
        .with_app_id("ConsoleCast")
        .with_inner_size([1280.0, 800.0])
        .with_min_inner_size([1120.0, 720.0]);
    if let Ok(icon) = eframe::icon_data::from_png_bytes(ICON_PNG) {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions { viewport, ..Default::default() };
    eframe::run_native(
        "ConsoleCast",
        options,
        Box::new(|cc| Ok(Box::new(app::ConsoleCastApp::new(cc)))),
    )
}
