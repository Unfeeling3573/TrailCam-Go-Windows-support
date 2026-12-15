#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod ble;
mod config;
mod discovery;
mod network;
mod parser;
mod ui;

use eframe::egui;
use ui::CameraApp;

fn main() -> eframe::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("Impossible d'initialiser le runtime Tokio");

    let _guard = runtime.enter();

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(config::APP_TITLE)
            .with_inner_size([1080.0, 800.0])
            .with_min_inner_size([900.0, 680.0]),
        ..Default::default()
    };

    eframe::run_native(
        config::APP_TITLE,
        native_options,
        Box::new(move |cc| Ok(Box::new(CameraApp::new(cc, runtime.handle().clone())))),
    )
}
