//! An experiment: does an iPhone take one receiver for AirPlay 2 music, for its screen and for the video
//! of apps? The streams are taken, decrypted, checked and counted, and a log tells what the sender asked for;
//! only the screen can be shown, by somebody else ([`ScreenHost`]). Without a [`VideoConfig`] a receiver is what it was before.

pub mod app;
pub mod describe;
pub mod fairplay;
pub mod legacy;
pub mod log;
pub mod ntp;
pub mod ports;
pub mod queue;
pub mod requests;
pub mod screen;
pub mod session;

use self::log::TestLog;
use self::screen::ScreenHost;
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
/// The video of apps: video, HTTP live streams.
const VIDEO: u64 = bits([0, 4]);
/// The play queue and the second version of video, see [`queue`].
const QUEUE: u64 = bits([33, 49]);
const MEDIA_CONTROL: u64 = bits([38]);

pub const PROFILES: [Profile; 3] = [
    // what 0.3.0 announces, the screen, and the video of apps with the play queue
    Profile {
        name: "Tapline Video 1",
        features: FEATURES | SCREEN | VIDEO | QUEUE,
        legacy: false,
        home: false,
    },
    // without the play queue: do apps take the old /play then?
    Profile { name: "Tapline Video 2", features: FEATURES | SCREEN | VIDEO, legacy: false, home: false },
    // ... and without the unified media control
    Profile {
        name: "Tapline Video 3",
        features: (FEATURES | SCREEN | VIDEO) & !MEDIA_CONTROL,
        legacy: false,
        home: false,
    },
];

/// The old way (Test 4 of the first test): it is known to work, without AirPlay 2 music.
pub const OLD_RECEIVER: Profile =
    Profile { name: "Tapline Old", features: 0x527F_FEE6 | bits([0, 4]), legacy: true, home: false };

/// The part of a receiver's configuration for this experiment.
#[derive(Clone)]
pub struct VideoConfig {
    pub features: u64,
    pub legacy: bool,
    pub log: Arc<TestLog>,
    /// shows the screen
    pub screen: Option<Arc<dyn ScreenHost>>,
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
        assert_eq!(masks[0] ^ FEATURES, 0x0002_0002_0000_0091);
        assert_eq!(masks[1] ^ FEATURES, 0x91);
        assert_eq!(masks[1] ^ masks[2], 1 << 38);
        assert_eq!(OLD_RECEIVER.features, 0x527F_FEF7);
        for (i, mask) in masks.iter().enumerate() {
            assert!(masks[..i].iter().all(|other| other != mask));
        }
    }
}
