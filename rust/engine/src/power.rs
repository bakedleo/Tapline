//! Keeps the PC awake while it plays, and the audio going while the PC is busy.

use std::marker::PhantomData;
use windows::Win32::System::Power::{
    ES_AWAYMODE_REQUIRED, ES_CONTINUOUS, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
};
use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL};

/// For threads which do little work, but have to do it on time: the calling one goes before all normal
/// programs. (Next to a game or a build that uses all cores, it would come too late now and then.)
pub fn never_wait_for_other_programs() {
    // SAFETY: the handle of the calling thread needs no closing
    if let Err(e) = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL) } {
        log::warn!("can't raise the priority of an audio thread: {e}");
    }
}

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
