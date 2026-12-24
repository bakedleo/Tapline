//! TaplineRust.exe: the tray icon, the settings and the players of the Tapline service. It runs per
//! user; the service receives without it, too.
//!
//! ```text
//! TaplineRust                opens the settings window (of the running copy, if there is one)
//! TaplineRust --tray         starts in the tray only
//! TaplineRust --page NAME    opens on this page; --flyout and --mini-player open those
//! ```

#![windows_subsystem = "windows"]

mod app;
mod app_settings;
mod client;
mod desktop;
mod keys;
mod now_playing;
mod toast;
mod views;

mod ui {
    #![allow(clippy::all, clippy::pedantic)]
    slint::include_modules!();
}

use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use tapline_ipc::edition::PRODUCT;

/// `%LOCALAPPDATA%\<product>`
fn data_dir(product: &str) -> PathBuf {
    std::env::var_os("LOCALAPPDATA").map_or_else(std::env::temp_dir, PathBuf::from).join(product)
}

/// Warnings and errors go to `app.log`.
struct Log(PathBuf);

impl log::Log for Log {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Warn
    }

    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata())
            && let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&self.0)
        {
            let time = std::time::UNIX_EPOCH.elapsed().unwrap_or_default().as_secs();
            let _ = writeln!(file, "{time} {} {}", record.level(), record.args());
        }
    }

    fn flush(&self) {}
}

fn start_log() {
    let dir = data_dir(PRODUCT);
    let _ = std::fs::create_dir_all(&dir);
    let file = dir.join("app.log");
    if std::fs::metadata(&file).is_ok_and(|data| data.len() > 1 << 20) {
        let _ = std::fs::rename(&file, file.with_extension("old.log"));
    }
    if log::set_boxed_logger(Box::new(Log(file))).is_ok() {
        log::set_max_level(log::LevelFilter::Warn);
    }
    std::panic::set_hook(Box::new(|info| log::error!("{info}")));
}

fn main() {
    start_log();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(e) = app::run(&args) {
        log::error!("{e}");
        desktop::show_error(&format!("Tapline can't start: {e}"));
        std::process::exit(1);
    }
}
