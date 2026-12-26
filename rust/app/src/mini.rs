//! Where the mini player is: in the popup stack, together with the window of a video and the windows of other
//! apps (docs/popup-stack.md), or where somebody has put it. The stack is the same code as for the video
//! ([`tapline_screen::stacked`]); this joins it to a window of Slint, which knows nothing of it.
//!
//! Windows calls `on_message` in the middle of its own functions, also while the app has its settings
//! borrowed: nothing here asks the app directly. [`App`](crate::app) hears of it a moment later.

use slint::Timer;
use std::cell::{Cell, RefCell};
use std::time::Duration;
use tapline_screen::menu::{Entry, choose};
use tapline_screen::monitors::{Monitor, find, monitors};
use tapline_screen::place::{Look, size_of};
use tapline_screen::stack::{Corner, Stack, changed_message};
use tapline_screen::stacked::{
    SLIDE_TIMER, STACK_INTERVAL, STACK_TIMER, Stacked, dpi_of, is_visible, rect_of,
};
use windows::Win32::Foundation::*;
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::*;

/// In units of 1/96 inch, as in player.slint: while there is no window yet.
const SIZE: (i32, i32) = (380, 150);
const SUBCLASS: usize = 2;
/// Starts when the window loses the mouse. Slint gives it away and then sends the message that begins a drag;
/// timers come only after all messages, so if nobody drags the window by then, the press is over.
const PRESS_TIMER: usize = 0x5441_0003;

/// What the app is told.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// into the stack or out of it, or to another place outside
    Moved,
    /// chosen in the menu: the same names as the buttons in the window have
    Run(&'static str),
}

pub struct Mini {
    stacked: Stacked,
    /// the settings of the video window: the same screen, the same corner
    look: RefCell<Look>,
    is_on_top: Cell<bool>,
    /// it's shown, and in the stack if it isn't out
    is_here: Cell<bool>,
    tell: fn(Event),
}

/// A window has no stack in the middle of the screen, where only the video may be.
fn corner_of(look: &Look) -> Corner {
    Corner::of(look.corner).unwrap_or(Corner::BottomRight)
}

/// As large as on a screen with another scale.
fn scaled((width, height): (i32, i32), from: i32, to: i32) -> (i32, i32) {
    let scale = |side: i32| (f64::from(side) * f64::from(to) / f64::from(from.max(1))).round() as i32;
    (scale(width).max(1), scale(height).max(1))
}

impl Mini {
    pub fn new(tell: fn(Event)) -> Self {
        Self {
            stacked: Stacked::default(),
            look: RefCell::default(),
            is_on_top: Cell::new(true),
            is_here: Cell::new(false),
            tell,
        }
    }

    pub fn is_out(&self) -> bool {
        self.stacked.is_out()
    }

    /// Before it's shown.
    pub fn set_out(&self, is_out: bool) {
        self.stacked.set_out(is_out);
    }

    /// The settings may be others.
    pub fn set_look(&self, window: Option<HWND>, look: Look, is_on_top: bool) {
        self.is_on_top.set(is_on_top);
        let old = self.look.replace(look.clone());
        if (old.monitor, old.corner) != (look.monitor, look.corner)
            && let Some(window) = window
        {
            Self::look_soon(window);
        }
    }

    /// Its screen, and its size there.
    fn home(&self, window: Option<HWND>) -> Option<(Monitor, Corner, (i32, i32))> {
        let (look, list) = (self.look.borrow(), monitors());
        let monitor = find(&list, &look.monitor)?.clone();
        let (size, dpi) = window.map_or((SIZE, 96), |window| (size_of(&rect_of(window)), dpi_of(window)));
        let size = scaled(size, dpi, monitor.dpi as i32);
        Some((monitor, corner_of(&look), size))
    }

    /// Where it will be in the stack, before anybody sees it.
    pub fn first_place(&self, window: Option<HWND>) -> Option<(i32, i32)> {
        let (monitor, corner, size) = self.home(window)?;
        let own = window.unwrap_or_default();
        let stack = Stack::look(corner, &monitor, own);
        let place = stack.place(own, stack.end(), size);
        Some((place.left, place.top))
    }

    /// It's shown now. May be called again.
    pub fn join(&'static self, window: HWND) {
        if self.is_here.replace(true) {
            return;
        }
        self.stacked.forget_order();
        // SAFETY: a window of this thread; `self` is there until the process ends
        unsafe {
            if !SetWindowSubclass(window, Some(on_message), SUBCLASS, std::ptr::from_ref(self) as usize)
                .as_bool()
            {
                return log::warn!("the mini player can't stand in the stack");
            }
            SetTimer(Some(window), STACK_TIMER, STACK_INTERVAL, None);
        }
        self.place(window);
    }

    /// Before it's hidden.
    pub fn leave(&self, window: Option<HWND>) {
        if !self.is_here.replace(false) {
            return;
        }
        let Some(window) = window else { return };
        self.stacked.hide(window);
        for timer in [STACK_TIMER, SLIDE_TIMER, PRESS_TIMER] {
            // SAFETY: a call about our own window
            let _ = unsafe { KillTimer(Some(window), timer) };
        }
    }

    /// To its place in the stack, if it belongs there and nobody holds it.
    fn place(&self, window: HWND) {
        let is_free = self.is_here.get() && !self.is_out() && !self.stacked.hold.is_held();
        if !is_free || !is_visible(window) {
            return;
        }
        // (on a screen with another scale it gets another size)
        for _ in 0..2 {
            let Some((monitor, corner, size)) = self.home(Some(window)) else { return };
            let place = self.stacked.place(window, corner, &monitor, size);
            self.stacked.go(window, &place, |to, _| self.put(window, to));
            if size_of(&rect_of(window)) == size {
                break;
            }
        }
    }

    fn put(&self, window: HWND, (x, y): (i32, i32)) {
        self.stacked.while_placing(|| {
            for _ in 0..2 {
                // SAFETY: a call about our own window
                let _ = unsafe {
                    let flags = SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_NOSIZE;
                    SetWindowPos(window, None, x, y, 0, 0, flags)
                };
                let now = rect_of(window);
                if (now.left, now.top) == (x, y) {
                    break;
                }
            }
        });
    }

    /// Not in the middle of what happens to the window now.
    fn look_soon(window: HWND) {
        let message = changed_message();
        if message != 0 {
            // SAFETY: at worst the window is gone, and the call fails
            let _ = unsafe { PostMessageW(Some(window), message, WPARAM(0), LPARAM(0)) };
        }
    }

    fn tell_soon(&self, event: Event) {
        let tell = self.tell;
        Timer::single_shot(Duration::ZERO, move || tell(event));
    }

    // --- dragging ---

    fn target(&self, window: HWND) -> (Option<Stack>, Option<(i32, i32)>) {
        let home = self.home(Some(window));
        let stack = home.as_ref().map(|(monitor, corner, _)| Stack::look(*corner, monitor, window));
        (stack, home.map(|(.., size)| size))
    }

    /// Something in a stack is new, or time has passed.
    fn stack_changed(&self, window: HWND) {
        if self.stacked.hold.is_dragged() {
            return self.stacked.set_target(self.target(window).0);
        }
        self.place(window);
    }

    fn released(&self, window: HWND) {
        let Some(taken) = self.stacked.let_go() else { return };
        let after = rect_of(window);
        if taken.before != after {
            self.stacked.drop_at(window, taken, &after);
            self.tell_soon(Event::Moved);
        }
        self.place(window);
    }

    fn end_press(&self, window: HWND) {
        if self.stacked.hold.end_press() {
            self.place(window);
        }
    }

    // --- the menu ---

    fn menu(&self, window: HWND) {
        const COMMANDS: [&str; 4] = ["", "pin", "settings", "hide"];
        let item = |number, text: &str, is_on| Entry::Item(number, text.into(), is_on);
        let mut entries = vec![item(2, "Always on Top", self.is_on_top.get())];
        if self.is_out() {
            entries.push(item(1, "Back to Stack", false));
        }
        entries.extend([Entry::Line, item(3, "Player Settings", false), Entry::Line]);
        entries.push(item(4, "Hide the Mini Player", false));
        // SAFETY: a call without requirements
        let at = unsafe { GetMessagePos() };
        let at = (at as i16 as i32, (at >> 16) as i16 as i32);
        let is_dark = self.look.borrow().colors.is_dark;
        match choose(window, &entries, at, is_dark) {
            0 => {}
            1 => {
                self.stacked.set_out(false);
                self.stacked.forget_order();
                self.place(window);
                self.tell_soon(Event::Moved);
            }
            number => {
                if let Some(command) = COMMANDS.get(number as usize - 1) {
                    self.tell_soon(Event::Run(command));
                }
            }
        }
    }

    // --- the messages of the window ---

    /// Before Slint has the message. True: it's only for us.
    fn before(&self, window: HWND, message: u32, w: WPARAM, l: LPARAM) -> bool {
        match message {
            _ if message == changed_message() && message != 0 => self.stack_changed(window),
            WM_TIMER if w.0 == STACK_TIMER => {
                self.stacked.check_button(window);
                self.stack_changed(window);
            }
            WM_TIMER if w.0 == PRESS_TIMER => {
                // SAFETY: a call about our own window
                let _ = unsafe { KillTimer(Some(window), PRESS_TIMER) };
                self.end_press(window);
            }
            WM_TIMER if w.0 == SLIDE_TIMER => self.stacked.slide(window),
            // (Slint knows what moves the window, and what is a button)
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
                self.stacked.press(None);
                return false;
            }
            WM_ENTERSIZEMOVE => {
                let (stack, size) = self.target(window);
                self.stacked.grasp(window, stack, size);
                return false;
            }
            WM_MOVING => {
                // SAFETY: with this message it's the place where the window goes
                if let Some(rect) = unsafe { (l.0 as *const RECT).as_ref() } {
                    self.stacked.dragged(window, rect, self.look.borrow().colors.accent);
                }
                return false;
            }
            WM_DESTROY => {
                self.leave(Some(window));
                return false;
            }
            _ => return false,
        }
        true
    }

    fn after(&self, window: HWND, message: u32, w: WPARAM) {
        match message {
            WM_LBUTTONUP => self.end_press(window),
            WM_CAPTURECHANGED if self.stacked.hold.is_held() => {
                // SAFETY: a call about our own window
                unsafe { SetTimer(Some(window), PRESS_TIMER, 10, None) };
            }
            // Windows has moved it, or didn't begin at all
            WM_NCLBUTTONDOWN if self.stacked.hold.let_go() => self.place(window),
            WM_EXITSIZEMOVE => self.released(window),
            WM_RBUTTONUP => self.menu(window),
            // (its height follows what is in it)
            WM_SIZE | WM_DPICHANGED if !self.stacked.is_placing() => {
                if self.stacked.hold.is_dragged() {
                    self.stacked.set_slot_size(self.target(window).1);
                }
                Self::look_soon(window);
            }
            WM_DISPLAYCHANGE => Self::look_soon(window),
            WM_SETTINGCHANGE if w.0 == SPI_SETWORKAREA.0 as usize => Self::look_soon(window),
            _ => {}
        }
    }
}

unsafe extern "system" fn on_message(
    window: HWND,
    message: u32,
    w: WPARAM,
    l: LPARAM,
    _id: usize,
    data: usize,
) -> LRESULT {
    // SAFETY: `join` has put it there, and it's never freed
    let mini = unsafe { &*(data as *const Mini) };
    if mini.is_here.get() && mini.before(window, message, w, l) {
        return LRESULT(0);
    }
    if message == WM_NCDESTROY {
        // SAFETY: our own window, which ends
        let _ = unsafe { RemoveWindowSubclass(window, Some(on_message), SUBCLASS) };
    }
    // SAFETY: the message as it came
    let result = unsafe { DefSubclassProc(window, message, w, l) };
    if mini.is_here.get() {
        mini.after(window, message, w);
    }
    result
}

/// Whether it begins in the stack. `is_in`: what somebody has decided; `place`: where it was the last time;
/// `untouched`: where Tapline itself used to put it, and has saved that as if somebody had chosen it.
pub fn begins_in_stack(
    is_in: Option<bool>,
    place: Option<(i32, i32)>,
    untouched: (i32, i32),
    is_reachable: bool,
) -> bool {
    match place {
        None => true,
        // (its screen is gone: only for now, the place is still known)
        Some(_) if !is_reachable => true,
        Some(place) => is_in.unwrap_or(place == untouched),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tapline_screen::place;

    #[test]
    fn where_it_begins() {
        let untouched = (1524, 866);
        // nobody has moved it: a new one, and one of an earlier version
        assert!(begins_in_stack(None, None, untouched, false));
        assert!(begins_in_stack(None, Some(untouched), untouched, true));
        // somebody has
        assert!(!begins_in_stack(None, Some((40, 50)), untouched, true));
        assert!(!begins_in_stack(Some(false), Some(untouched), untouched, true));
        assert!(begins_in_stack(Some(true), Some((40, 50)), untouched, true));
        // the screen is gone
        assert!(begins_in_stack(Some(false), Some((-3000, 50)), untouched, false));
    }

    #[test]
    fn its_size_on_another_screen() {
        assert_eq!(scaled((380, 150), 96, 144), (570, 225));
        assert_eq!(scaled((570, 252), 144, 96), (380, 168));
        assert_eq!(scaled((475, 188), 120, 120), (475, 188));
        assert_eq!(scaled((0, 0), 0, 96), (1, 1));
    }

    #[test]
    fn the_corner_of_the_video() {
        let look = |corner| Look { corner, ..Look::default() };
        assert_eq!(corner_of(&look(place::Corner::TopLeft)), Corner::TopLeft);
        assert_eq!(corner_of(&look(place::Corner::Centre)), Corner::BottomRight);
    }
}
