//! Which Tapline this is.
//!
//! The Rust version is being tested on PCs which have the released one: it has a service, a pipe and
//! a data folder of its own, so nothing of the released version is touched, and it doesn't take part
//! in the updates. The shared memory for OBS is the same in both, for the plugin to find it: only
//! one of the two can run at a time.

/// The names of the pipe, the service and the data folder.
pub const PRODUCT: &str = "TaplineRust";
/// The released version, whose settings are taken over at the first start.
pub const RELEASED_PRODUCT: &str = "Tapline";
/// Released builds look for updates and install them.
pub const UPDATES: bool = false;
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
