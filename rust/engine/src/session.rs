//! What the audio sessions of AirPlay 1 and 2 have in common, and what they need from the receiver
//! they belong to.

use crate::output::pipe::AudioPipe;
use std::net::IpAddr;
use std::sync::Arc;
use std::thread::JoinHandle;

/// The receiver a session plays for.
pub trait AudioHost: Send + Sync {
    /// The linear gain for the speakers now (the sender's volume, unless the speakers don't follow
    /// it).
    fn speaker_gain(&self) -> f32;

    /// Every block of audio which goes to the output, as interleaved stereo at unity gain. `due_ns`
    /// is the local time the output takes its first frame.
    fn on_pcm(&self, samples: &[f32], sample_rate: u32, due_ns: i64);

    /// The audio so far won't be heard any more (pause, seek, next track, end of the session).
    fn on_flush(&self);

    /// Plays the pipe until it's closed and empty.
    fn play(&self, pipe: Arc<AudioPipe>) -> std::io::Result<JoinHandle<()>>;

    /// Without timing from the sender the playback starts after this much audio.
    fn start_fill_ns(&self) -> i64 {
        500_000_000
    }

    /// AirPlay 1: so many packets wait in the queue, for lost ones to be sent again.
    fn resend_queue_packets(&self) -> usize {
        24
    }
}

pub trait AudioSession: Send + Sync {
    /// The address of the sender.
    fn client(&self) -> IpAddr;
    fn stop(&self);
    fn flush(&self);
    fn reset_progress(&self);
    /// Seconds played since the last [`Self::reset_progress`].
    fn progress_seconds(&self) -> u32;
    fn is_playing(&self) -> bool;
    /// The sender has said so (AirPlay 2).
    fn is_paused(&self) -> bool {
        false
    }
    fn sample_rate(&self) -> u32;
    /// Description of the stream for people.
    fn connection_info(&self) -> String;
}
