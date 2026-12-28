//! AirPlay 1 and 2 receiver engine: a Rust port of SonoraPlay (https://github.com/nrksu1tan/SonoraPlay, GPL-3.0). The
//! C++ code it was ported from, with Tapline's changes, is in `engine/sonoraplay` under the tag `v0.1.27`.

pub mod airplay1;
pub mod airplay2;
pub mod clock;
pub mod dmap;
pub mod dnssd;
#[cfg(test)]
mod fuzz_tests;
pub mod net;
pub mod output;
pub mod power;
pub mod receiver;
pub mod rtsp;
pub mod session;
#[cfg(test)]
mod test_fuzz;
#[cfg(test)]
mod test_output;
pub mod video;
