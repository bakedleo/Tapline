//! Tapline.exe: the tray icon, the settings and the players of the Tapline service. It runs per
//! user; the service receives without it, too.
//!
//! ```text
//! Tapline                opens the settings window (of the running copy, if there is one)
//! Tapline --tray         starts in the tray only
//! Tapline --page NAME    opens on this page; --flyout and --mini-player open those
//! Tapline --video PIPE SERVICE  shows screens and videos, started by the running copy (see [`video`])
//! Tapline --obs-plugin ACTION  changes the OBS plugin, as administrator (see [`obs`])
//! ```

#![windows_subsystem = "windows"]

mod app;
mod appearance;
mod app_settings;
mod client;
mod desktop;
mod keys;
mod mini;
mod now_playing;
mod obs;
mod toast;
mod shortcuts;
mod tray;
mod video;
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
    let args: Vec<String> = std::env::args().skip(1).collect();
    // (the installer: does this program start here?)
    if args == ["--check"] {
        return;
    }
    start_log();
    if let [option, action, ..] = args.as_slice()
        && option == "--obs-plugin"
    {
        std::process::exit(obs::Plugin::new().run(action) as i32);
    }
    if let [option, choice] = args.as_slice()
        && option == "--start-with-windows"
    {
        let result = desktop::set_start_with_windows(choice == "on");
        if let Err(e) = &result {
            log::error!("start with Windows, {choice}: {e}");
        }
        std::process::exit(i32::from(result.is_err()));
    }
    if let Some((option, args)) = args.split_first()
        && option == video::OPTION
    {
        let result = video::run(args).inspect_err(|e| log::error!("the video program: {e}"));
        // (what is still playing ends with it)
        std::process::exit(i32::from(result.is_err()));
    }
    if let Err(e) = app::run(&args) {
        log::error!("{e}");
        desktop::show_error(&format!("Tapline can't start: {e}"));
        std::process::exit(1);
    }
}
