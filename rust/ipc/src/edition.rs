//! Which Tapline this is.
//!
//! The Rust version replaces an installed 0.1.x (C++): same service, pipe, folders and settings, and
//! its installer replaces it or is replaced by it. Test builds take no part in the updates, and must not
//! be published as a release: the installed copies would take them (0.1.x only takes an MSI). A release is built with the feature
//! "updates".

/// The names of the pipe, the service and the data folder.
pub const PRODUCT: &str = "Tapline";
/// Released builds look for updates and install them.
pub const UPDATES: bool = cfg!(feature = "updates");
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Copies of the settings as 0.1.x left them, next to the settings.
pub const BACKUP_SUFFIX: &str = ".before-rust";

/// Copies a settings file, before this version changes it for the first time.
pub fn back_up(file: &std::path::Path) -> std::io::Result<bool> {
    let mut backup = file.as_os_str().to_owned();
    backup.push(BACKUP_SUFFIX);
    if !file.exists() || std::path::Path::new(&backup).exists() {
        return Ok(false);
    }
    std::fs::copy(file, backup).map(|_| true)
}
