//! What is needed to show something, made before it's needed: the graphics card, the decoder and one hidden
//! window. The first picture of a phone would have to wait for it otherwise. There is one window for
//! everything: whoever wants it gets it, and who had it before gives it back.

use crate::decoder::Decoder;
use crate::render::{Renderer, create_device, device_name};
use crate::share::{Share, now_ns};
use crate::window::{Desk, Remote, Window};
use crate::{Libraries, Log};
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU64, Ordering::*};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::E_FAIL;
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows_core::{Error, Result};

/// The one before has this long to give the window back.
const WAIT: Duration = Duration::from_secs(10);
/// So long it goes on without a window and without anybody in OBS who takes the pictures.
const UNSEEN_TIME: Duration = Duration::from_secs(10);

/// Since when nobody sees the pictures.
struct Unseen {
    last_seen: Instant,
}

impl Unseen {
    /// True: for too long. `is_away`: somebody has put the window away.
    fn look(&mut self, is_taken: bool, is_away: bool, now: Instant) -> bool {
        if is_taken || !is_away {
            self.last_seen = now;
        }
        now.saturating_duration_since(self.last_seen) > UNSEEN_TIME
    }
}

pub struct Tools {
    pub device: ID3D11Device,
    /// the graphics card can decode, too
    pub has_video: bool,
    pub window: Window,
    pub renderer: Renderer,
    /// one that is fresh
    pub decoder: Option<Decoder>,
    /// for OBS; None: it can't be made
    share: Option<Share>,
    unseen: Unseen,
    /// whether OBS took them, and whether the window was put away, as the log has it
    told: (bool, bool),
    log: Log,
    /// the last picture is of the one that has the window now
    is_fresh: bool,
    /// see [`Self::keep`]
    is_kept: bool,
}

// SAFETY: one thread has them at a time; the threads are in the same apartment of COM (the thread of the stage
// keeps it alive), and none of the objects belongs to a thread
unsafe impl Send for Tools {}

impl Tools {
    fn new(title: &str, desk: Arc<dyn Desk>, log: &Log) -> Result<Self> {
        let start = Instant::now();
        let (device, has_video) = create_device()?;
        let window = Window::open(title.into(), desk)?;
        let renderer = Renderer::new(&device, window.handle())?;
        let share = Share::new(&device);
        let share = share.inspect_err(|e| log(format!("PROBLEM: no pictures for OBS: {e}"))).ok();
        let mut tools = Self {
            device,
            has_video,
            window,
            renderer,
            decoder: None,
            share,
            unseen: Unseen { last_seen: start },
            told: (false, false),
            log: log.clone(),
            is_fresh: false,
            is_kept: false,
        };
        tools.make_decoder(log);
        let place = if tools.decoder.as_ref().is_some_and(Decoder::is_on_card) {
            "the graphics card"
        } else {
            "the processor"
        };
        log(format!(
            "the window is ready after {} ms: {}, decoded by {place}",
            start.elapsed().as_millis(),
            device_name(&tools.device)
        ));
        Ok(tools)
    }

    /// From now on the window and OBS keep the picture they have, whatever is loaded, until this is taken back.
    /// (OBS still hears that there is one.)
    pub fn keep(&mut self, is_kept: bool) {
        self.is_kept = is_kept;
    }

    /// Shows the last picture and the controls, as the window is now.
    pub fn draw(&mut self) -> Result<()> {
        if self.is_kept {
            return Ok(());
        }
        // (what changes from now on is for the next time)
        self.window.take_dirty();
        if self.window.is_hidden() {
            return Ok(());
        }
        let overlay = self.window.overlay();
        self.renderer.draw(self.window.size(), overlay.as_ref())
    }

    /// The last picture for OBS, if a source there looks. `due`: when it's to be seen, on the clock of
    /// [`now_ns`]. What goes wrong with it isn't the window's problem.
    pub fn give(&mut self, due: i64) {
        self.is_fresh = true;
        self.give_again(due);
    }

    fn give_again(&mut self, due: i64) {
        // (that of the one before stays in the window until there is another one, but isn't for OBS)
        let Self { share: Some(share), renderer, is_fresh: true, is_kept: false, log, .. } = self else {
            return;
        };
        let Some(size) = renderer.picture_size() else { return };
        if let Err(e) = share.write(size, due, |target| renderer.draw_picture(target, size))
            && share.has_failed()
        {
            log(format!(
                "PROBLEM: OBS doesn't get the pictures from the graphics card, but from the memory: {e}"
            ));
        }
    }

    /// All the time while there is a picture.
    pub fn look_after(&mut self) {
        if self.share.as_mut().is_some_and(Share::poll) {
            self.give_again(now_ns());
        }
        let is_taken = self.share.as_ref().is_some_and(Share::is_taken);
        self.window.set_taken(is_taken);
        let is_away = self.window.is_away();
        if std::mem::replace(&mut self.told, (is_taken, is_away)) != (is_taken, is_away) {
            let obs = if is_taken { "OBS takes the pictures" } else { "OBS doesn't take the pictures" };
            (self.log)(format!("{obs}{}", if is_away { ", the window was put away" } else { "" }));
        }
        if self.unseen.look(is_taken, is_away, Instant::now()) {
            (self.log)("nobody sees the pictures any more: it ends".into());
            self.window.end();
        }
    }

    fn make_decoder(&mut self, log: &Log) {
        self.decoder = None;
        if self.has_video {
            match Decoder::new(Some(&self.device)) {
                Ok(decoder) => self.decoder = Some(decoder),
                Err(e) => {
                    self.has_video = false;
                    log(format!("the graphics card doesn't decode ({e})"));
                }
            }
        }
        if self.decoder.is_none() {
            self.decoder = Decoder::new(None).inspect_err(|e| log(format!("no decoder: {e}"))).ok();
        }
    }
}

#[derive(Default)]
struct State {
    tools: Option<Tools>,
    is_over: bool,
    /// they can't be made
    has_failed: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    /// who wants the window: the last one gets it
    turn: AtomicU64,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub struct Stage {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
    window: Arc<OnceLock<Remote>>,
}

impl Stage {
    /// Comes back at once: the work is done by a thread.
    pub fn new(title: String, desk: Arc<dyn Desk>, log: Log) -> std::io::Result<Self> {
        let shared = Arc::new(Shared::default());
        let window = Arc::<OnceLock<Remote>>::default();
        let thread = std::thread::Builder::new().name("screen stage".into()).spawn({
            let (shared, window) = (shared.clone(), window.clone());
            move || {
                let result = run(&shared, &window, &title, desk, &log);
                let mut state = shared.lock();
                state.has_failed = true;
                state.tools = None;
                shared.changed.notify_all();
                if let Err(e) = result {
                    log(format!("PROBLEM: there is no window: {e}"));
                }
            }
        })?;
        Ok(Self { shared, thread: Some(thread), window })
    }

    /// Asks for the window, for something with this name. [`Turn::take`] waits for it.
    /// `receiver`: its id, for OBS. `session`: the same number for what belongs together for a sender, or 0.
    pub fn ask(&self, name: &str, receiver: &str, session: u32) -> Turn {
        let number = self.shared.turn.fetch_add(1, AcqRel) + 1;
        Turn { shared: self.shared.clone(), number, name: name.into(), receiver: receiver.into(), session }
    }

    /// There is no window (any more), for example as the graphics card got another driver: only a new stage has one.
    pub fn failure(&self) -> impl Fn() -> bool + Send + use<> {
        let shared = self.shared.clone();
        move || shared.lock().has_failed
    }

    /// True: somebody has put the window away, nobody in OBS takes pictures, and nothing has the window that could
    /// end by itself (see [`Tools::look_after`]), as what it showed has failed or is over. For another thread, now
    /// and then.
    pub fn is_left(&self) -> impl Fn() -> bool + Send + use<> {
        let shared = self.shared.clone();
        move || {
            let mut state = shared.lock();
            let Some(tools) = &mut state.tools else { return false };
            let is_taken = tools.share.as_ref().is_some_and(Share::is_taken);
            let is_away = tools.window.is_away();
            tools.unseen.look(is_taken, is_away, Instant::now())
        }
    }

    /// The window, once there is one.
    pub fn window(&self) -> Option<Remote> {
        self.window.get().cloned()
    }

    /// [`Self::window`] for another thread.
    pub fn remote(&self) -> impl Fn() -> Option<Remote> + Send + use<> {
        let window = self.window.clone();
        move || window.get().cloned()
    }
}

fn run(
    shared: &Shared,
    window: &OnceLock<Remote>,
    title: &str,
    desk: Arc<dyn Desk>,
    log: &Log,
) -> Result<()> {
    let _libraries = Libraries::start()?;
    let tools = Tools::new(title, desk, log)?;
    let _ = window.set(tools.window.remote());
    let mut state = shared.lock();
    state.tools = Some(tools);
    loop {
        shared.changed.notify_all();
        let is_ready = |state: &mut State| {
            !state.is_over && state.tools.as_ref().is_none_or(|tools| tools.decoder.is_some())
        };
        state = shared.changed.wait_while(state, is_ready).unwrap_or_else(PoisonError::into_inner);
        if state.is_over {
            break;
        }
        if let Some(mut tools) = state.tools.take() {
            // SAFETY: the object lives, and the call has no requirements
            unsafe { tools.device.GetDeviceRemovedReason()? };
            drop(state);
            tools.make_decoder(log);
            let has_decoder = tools.decoder.is_some();
            state = shared.lock();
            state.tools = Some(tools);
            if !has_decoder {
                break;
            }
        }
    }
    // (they go before the libraries)
    state.tools = None;
    Ok(())
}

impl Drop for Stage {
    fn drop(&mut self) {
        self.shared.turn.fetch_add(1, AcqRel);
        self.shared.lock().is_over = true;
        self.shared.changed.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Somebody's wish to have the window.
pub struct Turn {
    shared: Arc<Shared>,
    number: u64,
    name: String,
    receiver: String,
    session: u32,
}

impl Turn {
    /// False: somebody else wants it now.
    pub fn is_mine(&self) -> bool {
        self.shared.turn.load(Acquire) == self.number
    }

    pub fn take(self) -> Result<Taken> {
        let end = Instant::now() + WAIT;
        let mut state = self.shared.lock();
        loop {
            if !self.is_mine() || state.is_over || state.has_failed || Instant::now() >= end {
                return Err(Error::new(E_FAIL, "the window isn't free"));
            }
            if let Some(mut tools) = state.tools.take() {
                drop(state);
                if let Some(share) = &mut tools.share {
                    share.begin(&self.receiver);
                }
                tools.window.reopen(&self.name, self.session);
                (tools.unseen.last_seen, tools.is_fresh) = (Instant::now(), false);
                return Ok(Taken { tools: Some(tools), turn: self });
            }
            let result = self.shared.changed.wait_timeout(state, Duration::from_millis(100));
            state = result.unwrap_or_else(PoisonError::into_inner).0;
        }
    }
}

/// The window while somebody has it. It's hidden and given back when this goes.
pub struct Taken {
    tools: Option<Tools>,
    turn: Turn,
}

impl Taken {
    pub fn is_mine(&self) -> bool {
        self.turn.is_mine()
    }
}

impl Deref for Taken {
    type Target = Tools;
    fn deref(&self) -> &Tools {
        self.tools.as_ref().expect("only the drop takes them")
    }
}

impl DerefMut for Taken {
    fn deref_mut(&mut self) -> &mut Tools {
        self.tools.as_mut().expect("only the drop takes them")
    }
}

impl Drop for Taken {
    fn drop(&mut self) {
        if let Some(mut tools) = self.tools.take() {
            // (if somebody else wants it, it stays where it is, with this picture until there is another one)
            let is_mine = self.turn.is_mine();
            if is_mine || std::mem::take(&mut tools.is_kept) {
                // (what was loaded last was never shown)
                tools.renderer.forget();
            }
            if is_mine {
                tools.is_kept = false;
                tools.window.hide();
                if let Some(share) = &mut tools.share {
                    share.end();
                }
            }
            let mut state = self.turn.shared.lock();
            if !state.is_over && !state.has_failed {
                state.tools = Some(tools);
            } else {
                drop(state);
                drop(tools);
            }
            self.turn.shared.changed.notify_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nobody_sees_it_for_ten_seconds() {
        let start = Instant::now();
        let at = |seconds: f64| start + Duration::from_secs_f64(seconds);
        let mut unseen = Unseen { last_seen: start };
        // the window is there, or OBS has the pictures
        assert!(!unseen.look(false, false, at(100.)));
        assert!(!unseen.look(true, true, at(200.)));
        assert!(!unseen.look(false, true, at(209.9)));
        // (a moment is enough)
        assert!(!unseen.look(true, true, at(210.)));
        assert!(!unseen.look(false, true, at(219.9)));
        assert!(unseen.look(false, true, at(220.1)));
        assert!(!unseen.look(false, false, at(221.)));
    }
}
