//! An experiment: does an iPhone take one receiver for AirPlay 2 music, for its screen and for the video
//! of apps? Nothing is shown or played: the streams are taken, decrypted, checked and counted, and a log
//! tells what the sender asked for. Without a [`VideoConfig`] a receiver is what it was before.

pub mod app;
pub mod describe;
pub mod fairplay;
pub mod legacy;
pub mod log;
pub mod ntp;
pub mod ports;
pub mod requests;
pub mod screen;
pub mod session;

use self::log::TestLog;
use crate::airplay2::handler::FEATURES;
use crate::airplay2::plist::Plist;
use std::sync::Arc;

/// What a test receiver announces. This is the table to change for another try.
pub struct Profile {
    pub name: &'static str,
    pub features: u64,
    /// UxPlay's way: the old pairing, FairPlay keys and NTP, as an old Apple TV
    pub legacy: bool,
    /// it can be added to an Apple Home (this sets bit 46, too)
    pub home: bool,
}

const fn bits<const N: usize>(numbers: [u32; N]) -> u64 {
    let (mut mask, mut i) = (0, 0);
    while i < N {
        mask |= 1 << numbers[i];
        i += 1;
    }
    mask
}

/// The screen.
const SCREEN: u64 = bits([7]);
/// The video of apps: video, HTTP live streams, the play queue, the second version of video.
const APP_VIDEO: u64 = bits([0, 4, 33, 49]);
/// What an Apple TV 4K announces (tvOS 27.3).
const APPLE_TV_4K: u64 = 0x3C17_7FDE_4A7F_DFD5;
/// What it has and we can't answer:
/// 2 and 12 FairPlay for videos and with AES-GCM, 27 the old pairing, 34 video from the cloud, 35 TLS with a
/// shared key, 43 the pairing of Apple's own devices, 44 and 45 unknown here (44: it sends a screen itself),
/// 50 track info in another format than ours, 58 to 61 remote control, audio connections, media data and
/// redundant audio in formats which we don't read (the music would break).
const NOT_OURS: u64 = bits([2, 12, 27, 34, 35, 43, 44, 45, 50, 58, 59, 60, 61]);

pub const PROFILES: [Profile; 4] = [
    // what 0.3.0 announces, and the screen
    Profile { name: "Tapline Test 1", features: FEATURES | SCREEN, legacy: false, home: false },
    // ... and the video of apps
    Profile { name: "Tapline Test 2", features: FEATURES | SCREEN | APP_VIDEO, legacy: false, home: false },
    // an Apple TV 4K, without what we can't do
    Profile { name: "Tapline Test 3", features: APPLE_TV_4K & !NOT_OURS, legacy: false, home: true },
    // for comparison: the way which is known to work, without AirPlay 2 music
    Profile { name: "Tapline Test 4", features: 0x527F_FEE6 | bits([0, 4]), legacy: true, home: false },
];

/// The part of a receiver's configuration for this experiment.
#[derive(Clone)]
pub struct VideoConfig {
    pub features: u64,
    pub legacy: bool,
    pub log: Arc<TestLog>,
}

/// The formats of the sound which goes with a screen: what Apple TVs and HomePods announce.
pub const SCREEN_AUDIO_FORMATS: u64 = 0x144_0800;

const WIDTH: i32 = 1920;
const HEIGHT: i32 = 1080;
const FPS: i32 = 60;

/// The "displays" of /info.
pub fn displays(uuid: &str) -> Plist {
    vec![Plist::dict([
        ("uuid", uuid.into()),
        ("width", WIDTH.into()),
        ("height", HEIGHT.into()),
        ("widthPixels", WIDTH.into()),
        ("heightPixels", HEIGHT.into()),
        ("widthPixelsMax", WIDTH.into()),
        ("heightPixelsMax", HEIGHT.into()),
        ("widthPhysical", 0.into()),
        ("heightPhysical", 0.into()),
        ("rotation", false.into()),
        ("overscanned", false.into()),
        ("receiverSupports444", true.into()),
        ("refreshRate", (1. / f64::from(FPS)).into()),
        ("maxFPS", FPS.into()),
        ("features", 14.into()),
    ])]
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_masks_of_the_table() {
        let masks = PROFILES.map(|profile| profile.features);
        // music as before: every bit of 0.3.0 is still there in 1 and 2
        assert_eq!(masks[0] & FEATURES, FEATURES);
        assert_eq!(masks[0] ^ FEATURES, 0x80);
        assert_eq!(masks[1] ^ masks[0], 0x0002_0002_0000_0011);
        // pairing, buffered audio, PTP, screen
        let needed = bits([7, 9, 14, 38, 40, 41, 48]);
        assert_eq!(masks[2] & needed, needed);
        assert_eq!(masks[2] & bits([26, 51, 43]), 0);
        assert_eq!(masks[3], 0x527F_FEF7);
        for (i, mask) in masks.iter().enumerate() {
            assert!(masks[..i].iter().all(|other| other != mask));
        }
    }
}
