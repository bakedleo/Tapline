//! The screen of a phone and the videos of apps, on the receiver for AirPlay 2 music. The streams are taken,
//! decrypted, checked and counted, and a log tells what the sender asked for; somebody else shows them
//! ([`ScreenHost`], [`VideoHost`]). Without a [`VideoConfig`] a receiver is one for music only.

pub mod app;
pub mod describe;
pub mod ending;
pub mod fairplay;
pub mod fetch;
pub mod hls;
pub mod legacy;
pub mod log;
pub mod ntp;
pub mod ports;
pub mod queue;
pub mod requests;
pub mod screen;
pub mod session;
pub mod sizes;
pub mod sound;
pub mod stream;

use self::log::TestLog;
use self::screen::ScreenHost;
use self::stream::VideoHost;
use crate::airplay2::handler::FEATURES;
use crate::airplay2::plist::Plist;
use std::sync::Arc;

/// What a receiver announces. This is the table to change for another try.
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

/// What Tapline announces with video: what it has without, the screen, and the videos of apps with the play queue.
pub const VIDEO_FEATURES: u64 = FEATURES | SCREEN | VIDEO | QUEUE;

/// For the test program.
pub const PROFILES: [Profile; 1] = [
    // what 0.3.0 announces with its Apple Home, the screen, and the video of apps with the play queue. An
    // iPhone with iOS 27 takes it for all three. (Without the bits 33 and 49 it asks for a stream of the type
    // 120 for the videos of apps, without 38 as well for the old pairing: we have neither.)
    Profile { name: "Tapline Video", features: VIDEO_FEATURES, legacy: false, home: true },
];

/// The old way (Test 4 of the first test): it is known to work, without AirPlay 2 music.
pub const OLD_RECEIVER: Profile =
    Profile { name: "Tapline Old", features: 0x527F_FEE6 | bits([0, 4]), legacy: true, home: false };

/// The part of a receiver's configuration for screens and videos.
#[derive(Clone)]
pub struct VideoConfig {
    pub features: u64,
    pub legacy: bool,
    pub log: Arc<TestLog>,
    /// what the receiver is called there
    pub who: String,
    /// shows the screen
    pub screen: Option<Arc<dyn ScreenHost>>,
    /// plays the videos of apps; None: only a clock runs
    pub player: Option<Arc<dyn VideoHost>>,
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
        // music as before: every bit of 0.3.0 is still there
        assert_eq!(PROFILES[0].features ^ FEATURES, 0x0002_0002_0000_0091);
        assert_eq!(PROFILES[0].features & FEATURES, FEATURES);
        assert_eq!(OLD_RECEIVER.features, 0x527F_FEF7);
    }
}
