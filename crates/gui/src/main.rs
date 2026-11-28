#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod backend;
mod icon;
mod theme;

use std::sync::Arc;

use anistream_core::AppConfig;
use anyhow::{Context, Result};
use eframe::egui;

use crate::app::AnistreamGuiApp;
use crate::backend::spawn_backend;
use crate::icon::generate_app_icon_data;
use crate::theme::{ThemePreset, apply_modular_theme};

fn main() -> Result<()> {
    anistream_core::install_panic_hook();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("failed to initialize tokio runtime")?;
    let initial_config = runtime
        .block_on(AppConfig::load_or_create_default())
        .unwrap_or_default();
    let initial_preset = ThemePreset::from_id(&initial_config.theme);
    let rt_handle = runtime.handle().clone();

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("anistream")
            .with_icon(Arc::new(generate_app_icon_data()))
            .with_inner_size([1220.0, 760.0])
            .with_min_inner_size([860.0, 540.0]),
        ..Default::default()
    };

    eframe::run_native(
        "anistream",
        native_options,
        Box::new(move |cc| {
            apply_modular_theme(&cc.egui_ctx, &initial_preset.palette());
            let (cmd_tx, evt_rx) = spawn_backend(&rt_handle, cc.egui_ctx.clone());
            Ok(Box::new(AnistreamGuiApp::new(
                cmd_tx,
                evt_rx,
                initial_config,
                rt_handle.clone(),
            )))
        }),
    )
    .map_err(|err| anyhow::anyhow!("GUI launch failed (eframe): {err}"))?;

    Ok(())
}
