#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod clip;
mod config;
mod fsutil;
mod jobs;
mod meta;
mod new_types_editor;
mod plugin;
mod settings_page;
mod shell;
mod shortcuts;
mod undo;
mod views;
mod zipfs;

use eframe::egui;

fn main() -> eframe::Result {
    let config = config::Config::load();

    // Reopen the window where it was, at the size it had.
    let mut viewport = egui::ViewportBuilder::default()
        .with_title(concat!("FileForge ", env!("CARGO_PKG_VERSION")))
        .with_inner_size([1280.0, 800.0])
        .with_min_inner_size([480.0, 320.0])
        .with_icon(app::app_icon(true));
    if let Some(w) = config.window.filter(|w| w.width >= 300.0 && w.height >= 200.0) {
        viewport = viewport.with_inner_size([w.width, w.height]).with_maximized(w.maximized);
        // Skip implausible positions (e.g. a monitor that is no longer attached
        // far off to the side) so the window never opens invisible.
        if (-8000.0..8000.0).contains(&w.x) && (-50.0..8000.0).contains(&w.y) {
            viewport = viewport.with_position([w.x, w.y]);
        }
    }

    let options = eframe::NativeOptions {
        viewport,
        // On Windows, clip.rs handles Ctrl+C, X and V: egui would ignore Ctrl+V for files.
        clipboard_shortcuts: cfg!(not(windows)),
        ..Default::default()
    };
    eframe::run_native(
        "FileForge",
        options,
        Box::new(move |cc| Ok(Box::new(app::FileForgeApp::new(cc, config)))),
    )
}
