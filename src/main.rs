#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

use eframe::egui;
use mirra_pc::ui::app::{APP_TITLE, MirraApp};
use mirra_pc::ui::theme;
use tracing_subscriber::EnvFilter;

fn main() -> eframe::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let mut viewport = egui::ViewportBuilder::default()
        .with_title(APP_TITLE)
        .with_app_id("mirra-pc")
        .with_inner_size([1120.0, 720.0])
        .with_min_inner_size([760.0, 520.0]);
    // 窗口 / 任务栏 / Dock 图标
    match eframe::icon_data::from_png_bytes(theme::LOGO_PNG) {
        Ok(icon) => viewport = viewport.with_icon(icon),
        Err(e) => tracing::warn!("加载应用图标失败: {e}"),
    }

    let native_options = eframe::NativeOptions {
        viewport,
        renderer: eframe::Renderer::Wgpu,
        ..Default::default()
    };

    eframe::run_native(
        APP_TITLE,
        native_options,
        Box::new(|cc| Ok(Box::new(MirraApp::new(cc)))),
    )
}
