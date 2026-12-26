//! Where the service keeps its files.

use std::path::PathBuf;
use tapline_ipc::edition::PRODUCT;

pub fn program_data() -> PathBuf {
    std::env::var_os("ProgramData").map_or_else(|| r"C:\ProgramData".into(), PathBuf::from)
}

fn existing(dir: PathBuf) -> PathBuf {
    if let Err(e) = std::fs::create_dir_all(&dir) {
        log::warn!("can't create {}: {e}", dir.display());
    }
    dir
}

pub fn data_dir() -> PathBuf {
    existing(program_data().join(PRODUCT))
}

pub fn log_dir() -> PathBuf {
    existing(data_dir().join("logs"))
}

pub fn settings_file() -> PathBuf {
    data_dir().join("config.json")
}
