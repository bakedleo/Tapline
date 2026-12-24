//! The audio output: from the PCM of a stream to a Windows sound device.

pub mod format;
pub mod gain;
pub mod mixer;
pub mod pipe;
pub mod renderer;
pub mod resampler;
pub mod wasapi;
