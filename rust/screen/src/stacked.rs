//! What a window does to stand in a stack ([`crate::stack`]): its number, its place, how it slides there, and
//! how somebody drags it out and drops it in again. The same for the window of a video and for the mini
//! player of the app, which has a window of another kind; who has the window calls this on its thread, and
//! has the timers [`SLIDE_TIMER`] (starts with a slide) and [`STACK_TIMER`].

use crate::hold::Hold;
use crate::mark::Mark;
use crate::monitors::Monitor;
use crate::place::size_of;
use crate::stack::{self, Corner, Stack, Values};
use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, GetCapture, VK_LBUTTON, VK_RBUTTON};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows_core::BOOL;

/// To look at the whole stack (an app may have ended without a word), and while the window slides in it.
/// (Numbers nobody else has: the toolkit of the app may have timers of its own.)
pub const STACK_TIMER: usize = 0x5441_0001;
pub const SLIDE_TIMER: usize = 0x5441_0002;
pub const STACK_INTERVAL: u32 = 2000;
const SLIDE_INTERVAL: u32 = 10;
const SLIDE_TIME: Duration = Duration::from_millis(180);

type Point = (i32, i32);

pub fn rect_of(window: HWND) -> RECT {
    let mut rect = RECT::default();
    // SAFETY: a valid place; it stays empty if the window is gone
    let _ = unsafe { GetWindowRect(window, &mut rect) };
    rect
}

pub fn dpi_of(window: HWND) -> i32 {
    // SAFETY: a call about our own window; 0 if it's gone
    (unsafe { GetDpiForWindow(window) }).max(96) as i32
}

pub fn is_visible(window: HWND) -> bool {
    // SAFETY: a call about our own window
    unsafe { IsWindowVisible(window) }.as_bool()
}

/// Whether windows may move and fade.
pub fn has_animations() -> bool {
    let mut is_on = BOOL::from(true);
    // SAFETY: the place is one for a BOOL, as this question needs it
    let _ = unsafe {
        let place = Some((&raw mut is_on).cast());
        SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, place, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0))
    };
    is_on.as_bool()
}

/// It moves to another place in the stack.
#[derive(Clone, Copy)]
struct Slide {
    from: Point,
    to: Point,
    begin: Instant,
}

/// While somebody drags it.
pub struct Taken {
    /// where it was
    pub before: RECT,
    /// the stack it could be dropped in, and how large it would be there
    target: Option<Stack>,
    slot_size: Option<(i32, i32)>,
}

#[derive(Default)]
pub struct Stacked {
    pub hold: Hold,
    /// somebody has put it elsewhere
    is_out: Cell<bool>,
    /// its number in the stack; None: it isn't in one, or gets a new one
    order: Cell<Option<u64>>,
    /// what the others know of it
    told: Cell<Option<Values>>,
    taken: RefCell<Option<Taken>>,
    mark: Mark,
    slide: Cell<Option<Slide>>,
    /// we move it ourselves
    is_placing: Cell<bool>,
}

impl Stacked {
    pub fn is_out(&self) -> bool {
        self.is_out.get()
    }

    pub fn set_out(&self, is_out: bool) {
        self.is_out.set(is_out);
    }

    /// When it comes to a stack again, it's a new one there, at its end.
    pub fn forget_order(&self) {
        self.order.set(None);
    }

    /// The others know that it is in a stack.
    pub fn is_told(&self) -> bool {
        self.told.get().is_some()
    }

    pub fn is_placing(&self) -> bool {
        self.is_placing.get()
    }

    /// `call` moves the window: nobody else does.
    pub fn while_placing(&self, call: impl FnOnce()) {
        self.is_placing.set(true);
        call();
        self.is_placing.set(false);
    }

    /// Its place in this corner of the screen. The others hear of it, if it can be seen.
    pub fn place(&self, window: HWND, corner: Corner, monitor: &Monitor, size: (i32, i32)) -> RECT {
        let mut stack = Stack::look(corner, monitor, window);
        let order = self.order.get().unwrap_or_else(|| stack.end());
        self.order.set(Some(order));
        if is_visible(window) {
            let values = Values::new(order, corner, monitor, size);
            if self.told.replace(Some(values)) != Some(values) {
                stack::publish(window, &values);
                // (somebody may have come at the same moment)
                stack = Stack::look(corner, monitor, window);
            }
        }
        stack.place(window, order, size)
    }

    /// The others get its place.
    pub fn leave(&self, window: HWND) {
        if self.told.take().is_some() {
            stack::withdraw(window);
        }
    }

    /// The window can't be seen any more. (It keeps its number, see [`Self::forget_order`].)
    pub fn hide(&self, window: HWND) {
        self.leave(window);
        self.mark.hide();
        self.slide.set(None);
        self.hold.end_press();
    }

    // --- sliding ---

    /// To its place in the stack: it slides if it only changes its place, else `put` moves it.
    pub fn go(&self, window: HWND, place: &RECT, put: impl FnOnce(Point, (i32, i32))) {
        let (before, to) = (rect_of(window), (place.left, place.top));
        if before == *place {
            self.slide.set(None);
            return;
        }
        if !is_visible(window) || size_of(&before) != size_of(place) || !has_animations() {
            self.slide.set(None);
            return put(to, size_of(place));
        }
        if self.slide.get().is_none_or(|slide| slide.to != to) {
            self.slide.set(Some(Slide { from: (before.left, before.top), to, begin: Instant::now() }));
            // SAFETY: a call about our own window
            unsafe { SetTimer(Some(window), SLIDE_TIMER, SLIDE_INTERVAL, None) };
        }
    }

    /// With each [`SLIDE_TIMER`].
    pub fn slide(&self, window: HWND) {
        let slide = self.slide.get();
        let part = slide.map_or(1., |slide| slide.begin.elapsed().div_duration_f64(SLIDE_TIME).min(1.));
        if part >= 1. {
            // SAFETY: a call about our own window
            let _ = unsafe { KillTimer(Some(window), SLIDE_TIMER) };
        }
        let Some(Slide { from, to, .. }) = slide else { return };
        // (fast at first)
        let way = 1. - (1. - part).powi(3);
        let between = |from: i32, to: i32| from + (f64::from(to - from) * way).round() as i32;
        if part >= 1. {
            self.slide.set(None);
        }
        self.while_placing(|| {
            // SAFETY: a call about our own window
            let _ = unsafe {
                let flags = SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_NOSIZE;
                SetWindowPos(window, None, between(from.0, to.0), between(from.1, to.1), 0, 0, flags)
            };
        });
    }

    /// It stays where it is now.
    pub fn stop_slide(&self) {
        self.slide.set(None);
    }

    /// `call` changes something else than its place: a slide goes on.
    pub fn keep_slide(&self, call: impl FnOnce()) {
        let slide = self.slide.get();
        call();
        self.slide.set(slide);
    }

    // --- dragging it out of the stack, and back ---

    /// The mouse went down on it; see [`Hold::press`]. (Also in the middle of a slide: it stays where the
    /// pointer has it.)
    pub fn press(&self, at: Option<Point>) {
        self.stop_slide();
        self.hold.press(at);
    }

    /// A press counts only while the window has the mouse: a menu, another window or a locked screen may have
    /// taken it without a word. True if a press has ended that way.
    pub fn check_press(&self, window: HWND) -> bool {
        // SAFETY: a call without requirements
        let has_mouse = unsafe { GetCapture() } == window;
        !has_mouse && self.hold.end_press()
    }

    /// The same now and then ([`STACK_TIMER`]): the button may be up again, too. (Not with each message: its own
    /// message for that may be on the way.)
    pub fn check_button(&self, window: HWND) -> bool {
        // (the left one is the right one for some people)
        // SAFETY: calls without requirements
        let is_down =
            [VK_LBUTTON, VK_RBUTTON].iter().any(|key| unsafe { GetAsyncKeyState(key.0.into()) } < 0);
        self.check_press(window) || (!is_down && self.hold.end_press())
    }

    /// Windows begins to move it, or to change its size. `target`: the stack for it now, if it has one.
    pub fn grasp(&self, window: HWND, target: Option<Stack>, slot_size: Option<(i32, i32)>) {
        self.stop_slide();
        self.hold.grasp();
        self.taken.replace(Some(Taken { before: rect_of(window), target, slot_size }));
    }

    /// The stack has changed meanwhile.
    pub fn set_target(&self, target: Option<Stack>) {
        if let Some(taken) = self.taken.borrow_mut().as_mut() {
            taken.target = target;
        }
    }

    /// Its own size there has changed meanwhile.
    pub fn set_slot_size(&self, size: Option<(i32, i32)>) {
        if let Some(taken) = self.taken.borrow_mut().as_mut() {
            taken.slot_size = size;
        }
    }

    /// It's here now: shows where it would go from here.
    pub fn dragged(&self, window: HWND, rect: &RECT, accent: u32) {
        let slot = self.taken.borrow().as_ref().and_then(|taken| {
            let (_, place) = taken.target.as_ref()?.drop_slot(rect, taken.slot_size?)?;
            Some(place)
        });
        match slot {
            Some(place) => self.mark.show(place, window, accent, dpi_of(window) as u32),
            None => self.mark.hide(),
        }
    }

    /// The end of [`Self::grasp`]. None: there was no begin.
    pub fn let_go(&self) -> Option<Taken> {
        self.mark.hide();
        self.hold.let_go();
        self.taken.take()
    }

    /// It was dropped here: near a place in the stack it goes there, and has this size; else it is out.
    pub fn drop_at(&self, window: HWND, taken: Taken, rect: &RECT) -> Option<(i32, i32)> {
        let old = self.order.get().filter(|_| !self.is_out.get());
        let slot = taken.target.zip(taken.slot_size).and_then(|(stack, size)| {
            let (at, _) = stack.drop_slot(rect, size)?;
            Some((stack.order_at(at, old), size))
        });
        self.order.set(slot.map(|(order, _)| order));
        self.is_out.set(slot.is_none());
        if slot.is_none() {
            self.leave(window);
        }
        slot.map(|(_, size)| size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOBODY: HWND = HWND(std::ptr::null_mut());

    fn monitor() -> Monitor {
        // (far away, so that nobody's windows are in its stacks)
        let area = RECT { left: 900_000, top: 0, right: 901_920, bottom: 1080 };
        let work = RECT { bottom: 1032, ..area };
        Monitor { id: String::new(), name: String::new(), area, work, dpi: 96, is_main: false }
    }

    #[test]
    fn dragged_out_and_back() {
        let (monitor, size) = (monitor(), (380, 150));
        let stacked = Stacked::default();
        let home = stacked.place(NOBODY, Corner::BottomRight, &monitor, size);
        assert_eq!(home, RECT { left: 901_528, top: 870, right: 901_908, bottom: 1020 });
        let order = stacked.order.get();
        let stack = || Some(Stack::look(Corner::BottomRight, &monitor, NOBODY));
        let moved = |by: i32| RECT { left: home.left - by, right: home.right - by, ..home };

        stacked.grasp(NOBODY, stack(), Some(size));
        assert!(stacked.hold.is_dragged());
        // near its place: as if nothing had been
        let taken = stacked.let_go().unwrap();
        assert_eq!(stacked.drop_at(NOBODY, taken, &moved(20)), Some(size));
        assert!(!stacked.is_out() && stacked.order.get() == order && !stacked.hold.is_held());
        // far away
        stacked.grasp(NOBODY, stack(), Some(size));
        let taken = stacked.let_go().unwrap();
        assert_eq!(stacked.drop_at(NOBODY, taken, &moved(900)), None);
        assert!(stacked.is_out() && stacked.order.get().is_none());
        // and in again, with another size there
        stacked.grasp(NOBODY, None, None);
        stacked.set_target(stack());
        stacked.set_slot_size(Some((380, 168)));
        let taken = stacked.let_go().unwrap();
        assert_eq!(stacked.drop_at(NOBODY, taken, &moved(-20)), Some((380, 168)));
        assert!(!stacked.is_out() && stacked.order.get().is_some());
        assert!(stacked.let_go().is_none());
    }

    #[test]
    fn a_press_without_the_mouse_is_none() {
        // (a window that never had it)
        let window = HWND(std::ptr::without_provenance_mut(0x10));
        let stacked = Stacked::default();
        assert!(!stacked.check_press(window) && !stacked.check_button(window));
        stacked.press(Some((1, 1)));
        assert!(stacked.check_press(window) && !stacked.hold.is_held());
        stacked.press(None);
        assert!(stacked.check_button(window) && !stacked.hold.is_held());
        // but Windows has the mouse during a drag
        stacked.grasp(window, None, None);
        assert!(!stacked.check_press(window) && !stacked.check_button(window) && stacked.hold.is_dragged());
    }

    #[test]
    fn a_window_without_a_stack_stays_out() {
        let stacked = Stacked::default();
        stacked.grasp(NOBODY, None, None);
        let taken = stacked.let_go().unwrap();
        assert!(stacked.drop_at(NOBODY, taken, &RECT::default()).is_none() && stacked.is_out());
        assert!(!stacked.is_told() && !stacked.is_placing());
    }
}
