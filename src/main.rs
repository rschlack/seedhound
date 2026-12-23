#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod ui;

use anyhow::Context;
use eframe::egui;
use seedhound::config;

fn main() -> anyhow::Result<()> {
    let data = config::data_dir();
    std::fs::create_dir_all(&data)?;
    start_log(&data);

    // Two copies would fight over the same downloads.
    let lock = std::fs::File::create(data.join("lock"))?;
    if lock.try_lock().is_err() {
        rfd::MessageDialog::new().set_title("Seedhound").set_description("Seedhound is already running.").show();
        return Ok(());
    }

    let rt = tokio::runtime::Runtime::new().context("could not start background tasks")?;
    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png"))?;
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Seedhound")
            .with_icon(icon)
            .with_inner_size([1040.0, 740.0])
            .with_min_inner_size([760.0, 520.0]),
        ..Default::default()
    };
    let handle = rt.handle().clone();
    let result = eframe::run_native("Seedhound", options, Box::new(move |cc| Ok(Box::new(ui::App::new(cc, handle)))));
    if let Err(e) = result {
        tracing::error!("window error: {e}");
        rfd::MessageDialog::new()
            .set_title("Seedhound")
            .set_description(format!("Seedhound could not open its window.\n\n{e}"))
            .show();
    }
    rt.shutdown_timeout(std::time::Duration::from_secs(2));
    drop(lock);
    Ok(())
}

/// One log file per run. It stays on this PC.
fn start_log(dir: &std::path::Path) {
    let Ok(file) = std::fs::File::create(dir.join("seedhound.log")) else { return };
    let filter =
        tracing_subscriber::EnvFilter::try_from_env("SEEDHOUND_LOG").unwrap_or_else(|_| "warn,seedhound=info".into());
    tracing_subscriber::fmt().with_ansi(false).with_env_filter(filter).with_writer(std::sync::Mutex::new(file)).init();
}
