//! Keeps the PC awake while it plays.

use std::marker::PhantomData;
use windows::Win32::System::Power::{
    ES_AWAYMODE_REQUIRED, ES_CONTINUOUS, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
};

/// The PC doesn't go to sleep by itself as long as this exists. It belongs to the thread which
/// created it (Windows keeps the state per thread), so it can't be sent to another one.
pub struct KeepAwake(PhantomData<*const ()>);

impl KeepAwake {
    pub fn new() -> Self {
        // SAFETY: no pointers
        let previous =
            unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_AWAYMODE_REQUIRED) };
        if previous.0 == 0 {
            log::warn!("can't keep the PC awake while playing");
        }
        Self(PhantomData)
    }
}

impl Default for KeepAwake {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        // SAFETY: no pointers
        unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
    }
}
