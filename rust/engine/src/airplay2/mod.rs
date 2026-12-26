//! AirPlay 2: pairing, the encrypted channels, timing and the audio sessions.

pub mod crypto;
pub mod decoder;
pub mod events;
pub mod fairplay_setup;
pub mod handler;
pub mod home;
pub mod pairing;
pub mod playback;
mod player;
pub mod plist;
pub mod ptp_clock;
pub mod relay;
pub mod secure_channel;
pub mod session;
pub mod srp;
pub mod tlv8;
