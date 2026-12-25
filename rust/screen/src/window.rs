//! The window on a thread of its own: only the picture, without a frame, as Porchlight's camera windows
//! (src/app/camview.rs there, MIT License, Copyright (c) 2026 Porchlight contributors). It comes up in its
//! corner without taking the keyboard away from anybody. Who moves it or changes its size has it that way
//! until it closes. The controls come with the mouse; this thread says what they look like, and whoever
//! draws the picture draws them with it. In its corner it stands in one stack with the popup windows of
//! other apps ([`crate::stack`]).

use crate::controls::Controls;
use crate::hold::Hold;
use crate::mark::Mark;
use crate::menu::{Entry, choose};
use crate::monitors::{Monitor, find, monitors};
use crate::overlay::{Button, Fonts, Scene};
use crate::place::{
    GAP, Look, has_same_shape, inside, keep_corner, keep_shape, long_side, position, shrink, size_of,
};
use crate::render::Overlay;
use crate::stack::{self, Stack, Values, changed_message};
use std::cell::{Cell, OnceCell, RefCell};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU8, AtomicU32, AtomicU64, Ordering::*};
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{
    COLORREF, ERROR_CLASS_ALREADY_EXISTS, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{ES_DISPLAY_REQUIRED, SetThreadExecutionState};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows_core::{BOOL, Error, PCWSTR, Result, w};

/// The size of the picture has changed: the size in the parameters.
const PICTURE_SIZE: u32 = WM_APP + 1;
const END: u32 = WM_APP + 2;
const HIDE: u32 = WM_APP + 3;
const SHOW: u32 = WM_APP + 10;
/// The timers: for changed settings, to look where the mouse is, and while the controls come or go.
const LOOK_TIMER: usize = 1;
const HOVER_TIMER: usize = 2;
const FADE_TIMER: usize = 3;
/// To look at the whole stack (an app may have ended without a word), and while the window slides in it.
const STACK_TIMER: usize = 4;
const SLIDE_TIMER: usize = 5;
const LOOK_INTERVAL: u32 = 500;
const HOVER_INTERVAL: u32 = 80;
const FADE_INTERVAL: u32 = 15;
const STACK_INTERVAL: u32 = 2000;
const SLIDE_INTERVAL: u32 = 10;
const SLIDE_TIME: Duration = Duration::from_millis(180);
/// The controls go when the mouse rests for this long, or is somewhere else for a moment.
const REST_TIME: Duration = Duration::from_millis(2600);
const LEAVE_TIME: Duration = Duration::from_millis(400);
/// They come faster than they go.
const COME_TIME: f32 = 0.12;
const GO_TIME: f32 = 0.25;
/// How long the volume is told instead of the name.
const VOLUME_TIME: Duration = Duration::from_millis(1500);
const VOLUME_STEP: u32 = 5;
/// When a phone changes the quality, its video ends and another one begins: it's the same window for people.
const PAUSE: Duration = Duration::from_secs(4);
/// In units of 1/96 inch: the edges for another size, the shorter side at least, and how near to its place in
/// the middle of the screen the window jumps there.
const GRIP: i32 = 7;
const MIN_SIDE: i32 = 112;
const NEAR: i32 = 32;
/// Without a frame of its own; the thick one lets Windows change the size.
const STYLE: WINDOW_STYLE = WINDOW_STYLE(WS_POPUP.0 | WS_CLIPCHILDREN.0 | WS_THICKFRAME.0 | WS_SYSMENU.0);

/// What the window needs from the app.
pub trait Desk: Send + Sync {
    /// Asked when the window opens, and now and then while it's there.
    fn look(&self) -> Look;
    /// Somebody wants to see the settings of the window.
    fn open_settings(&self) {}
}

impl<F: Fn() -> Look + Send + Sync> Desk for F {
    fn look(&self) -> Look {
        self()
    }
}

#[derive(Default)]
struct Shared {
    /// in pixels: the width in the upper half
    size: AtomicU64,
    /// by somebody at the PC; it's only hidden
    is_closed: AtomicBool,
    is_gone: AtomicBool,
    /// something was uncovered or resized
    is_dirty: AtomicBool,
    /// there was a new picture
    is_moving: AtomicBool,
    /// it goes on with what was there a moment ago
    is_same: AtomicBool,
    /// there is no window, as the settings say or as somebody has put it away
    is_hidden: AtomicBool,
    /// what somebody wants for this session, whatever the settings say: see [`Wish`]
    wish: AtomicU8,
    /// a source in OBS takes the pictures: closing the window doesn't end them
    is_taken: AtomicBool,
    is_muted: AtomicBool,
    /// the volume of the window alone, in percent
    level: AtomicU32,
    name: Mutex<Name>,
    /// None: the controls aren't visible
    overlay: Mutex<Option<Overlay>>,
}

/// Whether there should be a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Wish {
    AsSet,
    Shown,
    /// closed while OBS has the pictures
    Away,
}

#[derive(Default)]
struct Name {
    /// what belongs together for the sender: another quality or the next video doesn't bring back a window
    /// that was put away. 0: nothing does.
    session: u32,
    text: String,
    /// when it was given back
    hidden: Option<Instant>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    fn wishes(&self, wish: Wish) -> bool {
        self.wish.load(Acquire) == wish as u8
    }

    fn hides(&self, look: &Look) -> bool {
        self.wishes(Wish::Away) || (look.is_hidden && !self.wishes(Wish::Shown))
    }
}

/// For somebody who doesn't have the window.
#[derive(Clone)]
pub struct Remote {
    handle: isize,
    shared: Arc<Shared>,
}

impl Remote {
    /// Shows it for this session, though it was put away or the settings want none.
    pub fn show(&self) {
        self.shared.wish.store(Wish::Shown as u8, Release);
        // SAFETY: at worst the window is gone, and the call fails
        unsafe {
            let _ = PostMessageW(Some(HWND(self.handle as *mut _)), SHOW, WPARAM(0), LPARAM(0));
        }
    }

    pub fn is_hidden(&self) -> bool {
        self.shared.is_hidden.load(Acquire)
    }
}

pub struct Window {
    handle: AtomicIsize,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

fn pack((width, height): (u32, u32)) -> u64 {
    u64::from(width) << 32 | u64::from(height)
}

fn unpack(size: u64) -> (u32, u32) {
    ((size >> 32) as u32, size as u32)
}

fn rect_of(window: HWND) -> RECT {
    let mut rect = RECT::default();
    // SAFETY: a valid place; it stays empty if the window is gone
    let _ = unsafe { GetWindowRect(window, &mut rect) };
    rect
}

fn dpi_of(window: HWND) -> i32 {
    // SAFETY: a call about our own window; 0 if it's gone
    (unsafe { GetDpiForWindow(window) }).max(96) as i32
}

fn mouse() -> (i32, i32) {
    let mut place = POINT::default();
    // SAFETY: a valid place; it stays 0, 0 if the desktop belongs to somebody else now
    let _ = unsafe { GetCursorPos(&mut place) };
    (place.x, place.y)
}

/// Where on the screen the mouse was at the message that is handled now.
fn message_place() -> (i32, i32) {
    // SAFETY: a call without requirements
    let place = unsafe { GetMessagePos() };
    (place as i16 as i32, (place >> 16) as i16 as i32)
}

/// Whether the mouse is over the window, and not over another one in front of it.
fn is_over(window: HWND, (x, y): (i32, i32)) -> bool {
    // SAFETY: a call with a valid place
    unsafe { WindowFromPoint(POINT { x, y }) == window }
}

/// Whether windows may move and fade.
fn has_animations() -> bool {
    let mut is_on = BOOL::from(true);
    // SAFETY: the place is one for a BOOL, as this question needs it
    let _ = unsafe {
        let place = Some((&raw mut is_on).cast());
        SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, place, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0))
    };
    is_on.as_bool()
}

/// The screen which has most of it, else the main one.
fn monitor_of<'a>(list: &'a [Monitor], rect: &RECT) -> Option<&'a Monitor> {
    let common = |monitor: &&Monitor| {
        let area = &monitor.area;
        let width = rect.right.min(area.right) - rect.left.max(area.left);
        let height = rect.bottom.min(area.bottom) - rect.top.max(area.top);
        i64::from(width.max(0)) * i64::from(height.max(0))
    };
    list.iter().max_by_key(common).filter(|monitor| common(monitor) > 0).or_else(|| find(list, ""))
}

/// It moves to another place in the stack.
#[derive(Clone, Copy)]
struct Slide {
    from: (i32, i32),
    to: (i32, i32),
    begin: Instant,
}

/// What the thread of the window knows. Windows calls back in the middle of its own functions, so nothing is
/// borrowed during a call.
struct Inner {
    shared: Arc<Shared>,
    desk: Arc<dyn Desk>,
    look: RefCell<Look>,
    /// of the picture
    picture: Cell<(u32, u32)>,
    /// somebody has put it elsewhere
    is_moved: Cell<bool>,
    /// what somebody has made of the longer side; 0: nothing
    long_side: Cell<i32>,
    /// the pin of this window; None: as in the settings
    is_pinned: Cell<Option<bool>>,
    /// where it was before the full screen
    full: Cell<Option<RECT>>,
    /// where it was before somebody took it
    taken: Cell<Option<RECT>>,
    /// and it got another size since then
    is_resized: Cell<bool>,
    /// its number in the stack; None: it isn't in one, or gets a new one
    order: Cell<Option<u64>>,
    /// what the others know of it
    told: Cell<Option<Values>>,
    /// the stack while somebody drags the window
    target: RefCell<Option<Stack>>,
    /// how large the window would be there
    slot_size: Cell<Option<(i32, i32)>>,
    mark: Mark,
    slide: Cell<Option<Slide>>,
    /// we move it ourselves
    is_placing: Cell<bool>,

    /// made when they're needed for the first time
    fonts: OnceCell<Option<Fonts>>,
    /// the last ones that were drawn, and what they look like
    controls: RefCell<Option<(Controls, Arc<Scene>)>>,
    is_shown: Cell<bool>,
    opacity: Cell<f32>,
    last_fade: Cell<Instant>,
    mouse: Cell<(i32, i32)>,
    last_move: Cell<Instant>,
    last_over: Cell<Instant>,
    hot: Cell<Option<Button>>,
    pressed: Cell<Option<Button>>,
    hold: Hold,
    /// the picture has got another shape meanwhile
    is_shape_late: Cell<bool>,
    volume_until: Cell<Option<Instant>>,
    is_menu_open: Cell<bool>,
}

impl Inner {
    fn new(shared: Arc<Shared>, desk: Arc<dyn Desk>) -> Self {
        let now = Instant::now();
        Self {
            shared,
            look: RefCell::new(desk.look()),
            desk,
            picture: Cell::new((16, 9)),
            is_moved: Cell::new(false),
            long_side: Cell::new(0),
            is_pinned: Cell::new(None),
            full: Cell::new(None),
            taken: Cell::new(None),
            is_resized: Cell::new(false),
            order: Cell::new(None),
            told: Cell::new(None),
            target: RefCell::new(None),
            slot_size: Cell::new(None),
            mark: Mark::default(),
            slide: Cell::new(None),
            is_placing: Cell::new(false),
            fonts: OnceCell::new(),
            controls: RefCell::new(None),
            is_shown: Cell::new(false),
            opacity: Cell::new(0.),
            last_fade: Cell::new(now),
            mouse: Cell::default(),
            last_move: Cell::new(now),
            last_over: Cell::new(now),
            hot: Cell::new(None),
            pressed: Cell::new(None),
            hold: Hold::default(),
            is_shape_late: Cell::new(false),
            volume_until: Cell::new(None),
            is_menu_open: Cell::new(false),
        }
    }

    fn look(&self) -> Look {
        self.look.borrow().clone()
    }

    fn is_on_top(&self) -> bool {
        self.is_pinned.get().unwrap_or(self.look.borrow().is_on_top)
    }

    /// On top or not, as it's wanted.
    fn level(&self) -> HWND {
        if self.is_on_top() || self.full.get().is_some() { HWND_TOPMOST } else { HWND_NOTOPMOST }
    }

    fn put(&self, window: HWND, (x, y): (i32, i32), (width, height): (i32, i32)) {
        self.slide.set(None);
        self.is_placing.set(true);
        // (it may come to a screen with another scale, which would change its size once more)
        for _ in 0..2 {
            // SAFETY: a call about our own window
            let _ = unsafe {
                let flags = SWP_NOACTIVATE | SWP_FRAMECHANGED | SWP_NOOWNERZORDER;
                SetWindowPos(window, Some(self.level()), x, y, width, height, flags)
            };
            if size_of(&rect_of(window)) == (width, height) {
                break;
            }
        }
        self.is_placing.set(false);
    }

    /// The size for the picture on this screen, as somebody has made it or as the settings have it.
    fn wanted_size(&self, look: &Look, monitor: &Monitor) -> (i32, i32) {
        self.size_for(look, monitor, self.long_side.get())
    }

    fn size_for(&self, look: &Look, monitor: &Monitor, long: i32) -> (i32, i32) {
        let long = match long {
            0 => long_side(look, &monitor.work),
            long => long,
        };
        inside(self.picture.get(), long, &shrink(&monitor.work, GAP * monitor.dpi as i32 / 96))
    }

    /// Into its corner, where the stack begins, or to the middle.
    fn place(&self, window: HWND) {
        // (nobody pulls it out of a hand)
        if self.hold.is_held() {
            return;
        }
        let (look, list) = (self.look(), monitors());
        let Some(monitor) = find(&list, &look.monitor) else { return };
        let size = self.wanted_size(&look, monitor);
        let Some(corner) = stack::Corner::of(look.corner) else {
            self.leave_stack(window);
            self.order.set(None);
            let gap = GAP * monitor.dpi as i32 / 96;
            if self.full.get().is_none() {
                self.put(window, position(look.corner, size, &monitor.work, gap), size);
            }
            return;
        };
        let mut stack = Stack::look(corner, monitor, window);
        let order = self.order.get().unwrap_or_else(|| stack.end());
        self.order.set(Some(order));
        // SAFETY: a call about our own window
        if unsafe { IsWindowVisible(window) }.as_bool() {
            let values = Values::new(order, corner, monitor, size);
            if self.told.replace(Some(values)) != Some(values) {
                stack::publish(window, &values);
                // (somebody may have come at the same moment)
                stack = Stack::look(corner, monitor, window);
            }
        }
        if self.full.get().is_none() {
            self.move_to(window, &stack.place(window, order, size));
        }
    }

    /// The others get its place.
    fn leave_stack(&self, window: HWND) {
        if self.told.take().is_some() {
            stack::withdraw(window);
        }
    }

    /// To its place in the stack: it slides if it only changes its place.
    fn move_to(&self, window: HWND, place: &RECT) {
        let (before, to) = (rect_of(window), (place.left, place.top));
        if before == *place {
            self.slide.set(None);
            return;
        }
        // SAFETY: a call about our own window
        let is_visible = unsafe { IsWindowVisible(window) }.as_bool();
        if !is_visible || size_of(&before) != size_of(place) || !has_animations() {
            return self.put(window, to, size_of(place));
        }
        if self.slide.get().is_none_or(|slide| slide.to != to) {
            self.slide.set(Some(Slide { from: (before.left, before.top), to, begin: Instant::now() }));
            // SAFETY: a call about our own window
            unsafe { SetTimer(Some(window), SLIDE_TIMER, SLIDE_INTERVAL, None) };
        }
    }

    fn slide(&self, window: HWND) {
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
        self.is_placing.set(true);
        // SAFETY: a call about our own window
        let _ = unsafe {
            let flags = SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_NOSIZE;
            SetWindowPos(window, None, between(from.0, to.0), between(from.1, to.1), 0, 0, flags)
        };
        self.is_placing.set(false);
    }

    /// Something in a stack is new, or time has passed.
    fn stack_changed(&self, window: HWND) {
        // SAFETY: a call about our own window
        if !unsafe { IsWindowVisible(window) }.as_bool() {
            return;
        }
        if self.hold.is_dragged() {
            self.find_target(window);
        } else if self.told.get().is_some() {
            self.place(window);
        }
    }

    /// Nobody holds it any more: what had to wait meanwhile.
    fn settle(&self, window: HWND) {
        // SAFETY: a call about our own window
        if !unsafe { IsWindowVisible(window) }.as_bool() {
            return;
        }
        let is_shape_late = self.is_shape_late.take();
        if !self.is_moved.get() {
            self.place(window);
        } else if is_shape_late && self.full.get().is_none() {
            self.reshape(window);
        }
    }

    // --- dragging it out of the stack, and back ---

    /// The stack it could be dropped in.
    fn find_target(&self, window: HWND) {
        let (look, list) = (self.look(), monitors());
        let corner = stack::Corner::of(look.corner).filter(|_| self.full.get().is_none());
        let monitor = find(&list, &look.monitor);
        let target = corner.zip(monitor).map(|(corner, monitor)| Stack::look(corner, monitor, window));
        self.target.replace(target);
    }

    /// Its size in the stack: from somewhere else it comes back as the settings have it.
    fn size_in_stack(&self) -> Option<(i32, i32)> {
        let (look, list) = (self.look(), monitors());
        let long_side = if self.is_moved.get() { 0 } else { self.long_side.get() };
        Some(self.size_for(&look, find(&list, &look.monitor)?, long_side))
    }

    /// Shows where it would go from here.
    fn dragged(&self, window: HWND, rect: &RECT) {
        let target = self.target.borrow();
        let slot =
            target.as_ref().zip(self.slot_size.get()).and_then(|(stack, size)| stack.drop_slot(rect, size));
        match slot {
            Some((_, place)) => {
                let accent = self.look.borrow().colors.accent;
                self.mark.show(place, window, accent, dpi_of(window) as u32);
            }
            None => self.mark.hide(),
        }
    }

    /// The picture has another shape, for example because the phone was turned.
    fn reshape(&self, window: HWND) {
        if self.taken.get().is_some() {
            self.slot_size.set(self.size_in_stack());
        }
        if !self.is_moved.get() {
            return self.place(window);
        }
        self.is_shape_late.set(self.hold.is_held());
        if self.hold.is_held() {
            return;
        }
        let (look, list, before) = (self.look(), monitors(), rect_of(window));
        let Some(monitor) = monitor_of(&list, &before) else { return };
        let size = self.wanted_size(&look, monitor);
        self.put(window, keep_corner(look.corner, &before, size, &monitor.work), size);
    }

    /// Round corners as other windows have them, but not in full screen. (Windows 10 has none.)
    fn set_corners(window: HWND, is_full: bool) {
        let corners = if is_full { DWMWCP_DONOTROUND } else { DWMWCP_ROUND };
        let border = COLORREF(if is_full { DWMWA_COLOR_NONE } else { DWMWA_COLOR_DEFAULT });
        // SAFETY: calls about our own window, with values of the size that is told
        unsafe {
            let size = size_of_val(&corners) as u32;
            let place = (&raw const corners).cast();
            let _ = DwmSetWindowAttribute(window, DWMWA_WINDOW_CORNER_PREFERENCE, place, size);
            let size = size_of_val(&border) as u32;
            let _ = DwmSetWindowAttribute(window, DWMWA_BORDER_COLOR, (&raw const border).cast(), size);
        }
    }

    fn set_style(window: HWND, style: WINDOW_STYLE) {
        // SAFETY: calls about our own window
        unsafe {
            let visible = GetWindowLongPtrW(window, GWL_STYLE) as u32 & WS_VISIBLE.0;
            SetWindowLongPtrW(window, GWL_STYLE, (style.0 | visible) as isize);
        }
    }

    fn fill_screen(&self, window: HWND) {
        let (list, before) = (monitors(), rect_of(window));
        // (where somebody has put it, else on the chosen one, also when that comes back)
        let monitor = if self.is_moved.get() {
            monitor_of(&list, &before)
        } else {
            find(&list, &self.look.borrow().monitor)
        };
        let Some(monitor) = monitor else { return };
        if self.full.get().is_none() {
            self.full.set(Some(before));
            Self::set_style(window, WS_POPUP);
            Self::set_corners(window, true);
        }
        self.put(window, (monitor.area.left, monitor.area.top), size_of(&monitor.area));
    }

    fn leave_full_screen(&self, window: HWND) {
        let Some(before) = self.full.take() else { return };
        Self::set_style(window, STYLE);
        Self::set_corners(window, false);
        self.put(window, (before.left, before.top), size_of(&before));
        self.reshape(window);
    }

    fn toggle_full_screen(&self, window: HWND) {
        if self.full.get().is_some() {
            self.leave_full_screen(window)
        } else {
            self.fill_screen(window)
        }
        self.wake(window);
    }

    fn picture_size(&self, window: HWND, picture: (u32, u32)) {
        let before = self.picture.replace(picture);
        // SAFETY: a call about our own window
        if unsafe { IsWindowVisible(window) }.as_bool() {
            // (in full screen the others have to know what it will be afterwards)
            let is_there = self.full.get().is_none() || !self.is_moved.get();
            if is_there && !has_same_shape(before, picture) {
                self.reshape(window);
            }
            return;
        }
        let look = self.desk.look();
        let (is_full, is_hidden) = (look.is_full, self.shared.hides(&look));
        self.look.replace(look);
        self.shared.is_hidden.store(is_hidden, Release);
        if is_hidden {
            // SAFETY: a call about our own window. (The settings may change.)
            unsafe { SetTimer(Some(window), LOOK_TIMER, LOOK_INTERVAL, None) };
            return;
        }
        self.shared.is_dirty.store(true, Release);
        if !self.shared.is_same.load(Acquire) {
            // a new one, as if there had been none before
            self.forget(window);
        }
        if self.full.get().is_none() {
            self.reshape(window);
            if is_full && !self.shared.is_same.load(Acquire) {
                self.fill_screen(window);
            }
        }
        // (the mouse may be there already: only when it moves, somebody wants something)
        let now = Instant::now();
        self.mouse.set(mouse());
        self.last_move.set(now.checked_sub(REST_TIME).unwrap_or(now));
        // SAFETY: calls about our own window
        unsafe {
            SetTimer(Some(window), LOOK_TIMER, LOOK_INTERVAL, None);
            SetTimer(Some(window), HOVER_TIMER, HOVER_INTERVAL, None);
            // (a window that others can cover has its place in the taskbar)
            let style = if self.is_on_top() { WS_EX_TOOLWINDOW } else { WS_EX_APPWINDOW };
            let level = GetWindowLongPtrW(window, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0;
            SetWindowLongPtrW(window, GWL_EXSTYLE, (style.0 | level) as isize);
            let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
            SetTimer(Some(window), STACK_TIMER, STACK_INTERVAL, None);
        }
        // (only now the others see it)
        if !self.is_moved.get() {
            self.place(window);
        }
    }

    fn forget(&self, window: HWND) {
        self.is_moved.set(false);
        self.order.set(None);
        self.long_side.set(0);
        self.is_pinned.set(None);
        if self.full.take().is_some() {
            Self::set_style(window, STYLE);
            Self::set_corners(window, false);
        }
    }

    fn hide(&self, window: HWND) {
        // (it keeps its number: with another quality it comes back to the same place)
        self.leave_stack(window);
        self.mark.hide();
        self.slide.set(None);
        // SAFETY: calls about our own window
        unsafe {
            for timer in [LOOK_TIMER, HOVER_TIMER, FADE_TIMER, STACK_TIMER, SLIDE_TIMER] {
                let _ = KillTimer(Some(window), timer);
            }
            let _ = ShowWindow(window, SW_HIDE);
        }
        self.is_shown.set(false);
        self.opacity.set(0.);
        self.hot.set(None);
        self.pressed.set(None);
        self.hold.end_press();
        self.volume_until.set(None);
        self.publish(window);
    }

    /// Somebody at the PC has had enough: of the window, if OBS has the pictures, else of the video.
    fn close(&self, window: HWND) {
        if self.shared.is_taken.load(Acquire) {
            self.shared.wish.store(Wish::Away as u8, Release);
            return self.update_look(window);
        }
        self.shared.is_closed.store(true, Release);
        self.hide(window);
        self.forget(window);
    }

    /// The settings may be others.
    fn update_look(&self, window: HWND) {
        let new = self.desk.look();
        let old = self.look.replace(new.clone());
        let is_place = (&old.monitor, old.corner, old.size) != (&new.monitor, new.corner, new.size);
        let is_level = old.is_on_top != new.is_on_top;
        let hides = self.shared.hides(&new);
        if self.shared.is_hidden.load(Acquire) != hides {
            if hides {
                self.hide(window);
                if self.shared.wishes(Wish::Away) {
                    // (it comes back as it was)
                    self.leave_full_screen(window);
                } else {
                    self.forget(window);
                    // (nobody could change it there)
                    self.shared.is_muted.store(false, Release);
                    self.shared.level.store(100, Release);
                }
            }
            // (it does what the settings say, with what is shown now)
            return self.picture_size(window, self.picture.get());
        }
        if hides {
            return;
        }
        if is_level {
            self.is_pinned.set(None);
        }
        if old.colors != new.colors || is_level {
            self.publish(window);
        }
        if self.full.get().is_some() {
            // (its place in the stack is another one already)
            if is_place && !self.is_moved.get() {
                self.long_side.set(0);
                self.place(window);
            }
            return;
        }
        if is_place {
            self.is_moved.set(false);
            self.long_side.set(0);
            self.place(window);
        } else if is_level {
            self.stay(window);
        }
    }

    /// The same place, with another level.
    fn stay(&self, window: HWND) {
        let (rect, slide) = (rect_of(window), self.slide.get());
        self.put(window, (rect.left, rect.top), size_of(&rect));
        self.slide.set(slide);
    }

    // --- the controls ---

    /// Tells whoever draws the picture what is over it now.
    fn publish(&self, window: HWND) {
        let opacity = self.opacity.get();
        let overlay =
            if opacity > 0. { self.scene(window).map(|scene| Overlay { scene, opacity }) } else { None };
        *lock(&self.shared.overlay) = overlay;
        self.shared.is_dirty.store(true, Release);
    }

    fn scene(&self, window: HWND) -> Option<Arc<Scene>> {
        let fonts = self.fonts.get_or_init(|| Fonts::new().ok()).as_ref()?;
        let is_volume = self.volume_until.get().is_some_and(|end| Instant::now() < end);
        let controls = Controls {
            size: size_of(&rect_of(window)),
            scale: dpi_of(window) as f32 / 96.,
            colors: self.look.borrow().colors,
            name: if self.hot.get() == Some(Button::Close) {
                self.closing().into()
            } else if is_volume {
                format!("Volume {} %", self.shared.level.load(Acquire))
            } else {
                lock(&self.shared.name).text.clone()
            },
            is_muted: self.shared.is_muted.load(Acquire),
            is_on_top: self.is_on_top(),
            is_full: self.full.get().is_some(),
            is_moved: self.is_moved.get(),
            hot: self.hot.get(),
            pressed: self.pressed.get(),
        };
        let mut last = self.controls.borrow_mut();
        if let Some((_, scene)) = last.as_ref().filter(|(known, _)| *known == controls) {
            return Some(scene.clone());
        }
        let scene = Arc::new(controls.scene(fonts));
        *last = Some((controls, scene.clone()));
        Some(scene)
    }

    /// What the button does.
    fn closing(&self) -> &'static str {
        if self.shared.is_taken.load(Acquire) { "Close window, OBS keeps the video" } else { "Stop video" }
    }

    fn show_controls(&self, window: HWND, is_shown: bool) {
        if self.is_shown.replace(is_shown) != is_shown {
            self.last_fade.set(Instant::now());
            // SAFETY: a call about our own window
            unsafe { SetTimer(Some(window), FADE_TIMER, FADE_INTERVAL, None) };
        }
    }

    /// Somebody does something: the controls come, or stay.
    fn wake(&self, window: HWND) {
        let now = Instant::now();
        self.last_move.set(now);
        self.last_over.set(now);
        self.show_controls(window, true);
        self.publish(window);
    }

    fn fade(&self, window: HWND) {
        let now = Instant::now();
        let time = now.saturating_duration_since(self.last_fade.replace(now)).as_secs_f32();
        let (end, way) = if self.is_shown.get() { (1., time / COME_TIME) } else { (0., -time / GO_TIME) };
        let opacity = if has_animations() { (self.opacity.get() + way).clamp(0., 1.) } else { end };
        self.opacity.set(opacity);
        if opacity == end {
            // SAFETY: a call about our own window
            let _ = unsafe { KillTimer(Some(window), FADE_TIMER) };
        }
        self.publish(window);
    }

    /// Now and then: where is the mouse?
    fn hover(&self, window: HWND) {
        let (now, place) = (Instant::now(), mouse());
        let is_over = is_over(window, place);
        if self.mouse.replace(place) != place && is_over {
            self.last_move.set(now);
        }
        if is_over {
            self.last_over.set(now);
        } else if self.pressed.get().is_none() {
            self.set_hot(window, None);
        }
        let is_busy = self.hold.is_held() || self.is_menu_open.get();
        let is_near = now.saturating_duration_since(self.last_over.get()) < LEAVE_TIME;
        let is_resting = now.saturating_duration_since(self.last_move.get()) >= REST_TIME;
        let is_volume = self.volume_until.get().is_some_and(|end| now < end);
        let is_shown =
            is_busy || is_volume || (is_near && (!is_resting || (is_over && self.hot.get().is_some())));
        self.show_controls(window, is_shown);
        if !is_volume && self.volume_until.take().is_some() {
            self.publish(window);
        }
        if !is_shown && is_over && self.full.get().is_some() {
            // SAFETY: no pointer at all is a valid one
            unsafe { SetCursor(None) };
        }
    }

    fn set_hot(&self, window: HWND, button: Option<Button>) {
        if self.hot.replace(button) != button {
            self.publish(window);
        }
    }

    /// The button at this place of the window, if it can be seen.
    fn button_at(&self, (x, y): (i32, i32)) -> Option<Button> {
        if !self.is_shown.get() {
            return None;
        }
        self.controls.borrow().as_ref().and_then(|(_, scene)| scene.button_at(x, y))
    }

    fn act(&self, window: HWND, button: Button) {
        match button {
            Button::Sound => {
                self.shared.is_muted.fetch_xor(true, AcqRel);
            }
            Button::OnTop => {
                self.is_pinned.set(Some(!self.is_on_top()));
                if self.full.get().is_none() {
                    self.stay(window);
                }
            }
            Button::BackToCorner => {
                self.is_moved.set(false);
                self.order.set(None);
                self.long_side.set(0);
                self.place(window);
            }
            Button::FullScreen => self.toggle_full_screen(window),
            Button::Close => return self.close(window),
        }
        self.wake(window);
    }

    fn change_volume(&self, window: HWND, is_up: bool) {
        let level = self.shared.level.load(Acquire);
        let level = if is_up { level + VOLUME_STEP } else { level.saturating_sub(VOLUME_STEP) };
        self.shared.level.store(level.min(100), Release);
        self.shared.is_muted.store(false, Release);
        self.volume_until.set(Some(Instant::now() + VOLUME_TIME));
        self.wake(window);
    }

    /// False: a key that means nothing here.
    fn key(&self, window: HWND, key: u16) -> bool {
        // SAFETY: a call without requirements
        let has_ctrl = unsafe { GetKeyState(VK_CONTROL.0.into()) } < 0;
        match VIRTUAL_KEY(key) {
            VK_W if has_ctrl => self.close(window),
            _ if has_ctrl => return false,
            VK_ESCAPE => {
                self.leave_full_screen(window);
                self.publish(window);
            }
            VK_F | VK_F11 => self.act(window, Button::FullScreen),
            VK_M => self.act(window, Button::Sound),
            VK_P | VK_T => self.act(window, Button::OnTop),
            VK_UP => self.change_volume(window, true),
            VK_DOWN => self.change_volume(window, false),
            _ => return false,
        }
        true
    }

    fn menu(&self, window: HWND, place: (i32, i32)) {
        const SETTINGS: u32 = 10;
        let is_full = self.full.get().is_some();
        let sound = if self.shared.is_muted.load(Acquire) { "Sound on" } else { "Sound off" };
        let size = if is_full { "Leave full screen" } else { "Full screen" };
        let mut buttons = vec![(Button::Sound, sound, false)];
        if !is_full {
            buttons.push((Button::OnTop, "Always on top", self.is_on_top()));
            if self.is_moved.get() {
                let is_stack = stack::Corner::of(self.look.borrow().corner).is_some();
                let text = if is_stack { "Back to stack" } else { "Back to its place" };
                buttons.push((Button::BackToCorner, text, false));
            }
        }
        buttons.push((Button::FullScreen, size, false));
        buttons.push((Button::Close, self.closing(), false));
        let mut entries = Vec::new();
        for (number, (button, text, is_on)) in (1..).zip(&buttons) {
            if *button == Button::Close {
                entries.push(Entry::Line);
                entries.push(Entry::Item(SETTINGS, "Video settings".into(), false));
                entries.push(Entry::Line);
            }
            entries.push(Entry::Item(number, (*text).into(), *is_on));
        }
        let is_dark = self.look.borrow().colors.is_dark;
        self.is_menu_open.set(true);
        let chosen = choose(window, &entries, place, is_dark);
        self.is_menu_open.set(false);
        if chosen == SETTINGS {
            self.desk.open_settings();
        } else if let Some((button, ..)) = (chosen as usize).checked_sub(1).and_then(|at| buttons.get(at)) {
            self.act(window, *button);
        }
    }

    // --- the mouse ---

    fn mouse_moved(&self, window: HWND, place: (i32, i32)) {
        if !self.hold.is_held() || self.pressed.get().is_some() {
            return self.set_hot(window, self.button_at(place));
        }
        // SAFETY: calls without requirements
        let far = unsafe { (GetSystemMetrics(SM_CXDRAG).max(3), GetSystemMetrics(SM_CYDRAG).max(3)) };
        if !self.hold.is_pulled(message_place(), far) {
            return;
        }
        // Windows moves it from now on, as if it was taken at its title
        // SAFETY: calls about our own window; nothing is borrowed
        unsafe {
            let _ = ReleaseCapture();
            let what = WPARAM(SC_MOVE as usize | HTCAPTION as usize);
            SendMessageW(window, WM_SYSCOMMAND, Some(what), Some(LPARAM(0)));
        }
        // (if Windows didn't begin at all)
        if self.hold.let_go() {
            self.settle(window);
        }
    }

    fn mouse_down(&self, window: HWND, place: (i32, i32)) {
        let button = self.button_at(place);
        self.pressed.set(button);
        // (also in the middle of a slide: it stays where the pointer has it)
        self.slide.set(None);
        self.hold.press((button.is_none() && self.full.get().is_none()).then(message_place));
        // SAFETY: a call about our own window
        unsafe { SetCapture(window) };
        self.publish(window);
    }

    fn mouse_up(&self, window: HWND, place: (i32, i32)) {
        let pressed = self.pressed.take();
        self.hold.end_press();
        // SAFETY: a call without requirements
        let _ = unsafe { ReleaseCapture() };
        match pressed.filter(|button| self.button_at(place) == Some(*button)) {
            Some(button) => self.act(window, button),
            None => self.publish(window),
        }
        self.settle(window);
    }

    /// The edges are for another size.
    fn hit_test(&self, window: HWND, (x, y): (i32, i32)) -> u32 {
        let (rect, grip) = (rect_of(window), GRIP * dpi_of(window) / 96);
        let (is_left, is_right) = (x < rect.left + grip, x >= rect.right - grip);
        let (is_top, is_bottom) = (y < rect.top + grip, y >= rect.bottom - grip);
        match (is_left, is_right, is_top, is_bottom) {
            (true, _, true, _) => HTTOPLEFT,
            (_, true, true, _) => HTTOPRIGHT,
            (true, _, _, true) => HTBOTTOMLEFT,
            (_, true, _, true) => HTBOTTOMRIGHT,
            (true, ..) => HTLEFT,
            (_, true, ..) => HTRIGHT,
            (_, _, true, _) => HTTOP,
            (.., true) => HTBOTTOM,
            _ => HTCLIENT,
        }
    }

    /// Screens have come, gone or changed.
    fn update_screens(&self, window: HWND) {
        // SAFETY: a call about our own window
        if !unsafe { IsWindowVisible(window) }.as_bool() {
            return;
        }
        if self.full.get().is_some() {
            self.fill_screen(window);
        } else if !self.is_moved.get() {
            self.place(window);
        }
    }

    /// Somebody takes it, to move it or to change its size.
    fn grasped(&self, window: HWND) {
        // (also in the middle of a slide)
        self.slide.set(None);
        self.hold.grasp();
        self.taken.set(Some(rect_of(window)));
        self.is_resized.set(false);
        self.slot_size.set(self.size_in_stack());
        self.find_target(window);
    }

    /// Somebody has let go of it. Near a place in the stack it goes there, else it stays where it is.
    fn released(&self, window: HWND) {
        self.mark.hide();
        self.hold.let_go();
        let (Some(before), after) = (self.taken.take(), rect_of(window)) else { return };
        let (target, slot_size) = (self.target.take(), self.slot_size.take());
        if self.is_resized.replace(false) {
            let size = size_of(&after);
            self.long_side.set(size.0.max(size.1));
        } else if before != after {
            let (look, list) = (self.look(), monitors());
            if stack::Corner::of(look.corner).is_some() {
                let old = self.order.get().filter(|_| !self.is_moved.get());
                let slot = target.zip(slot_size).and_then(|(stack, size)| {
                    let (at, _) = stack.drop_slot(&after, size)?;
                    Some((stack.order_at(at, old), size))
                });
                if let Some((order, (width, height))) = slot {
                    self.order.set(Some(order));
                    let is_own_size = !self.is_moved.get() && self.long_side.get() != 0;
                    self.long_side.set(if is_own_size { width.max(height) } else { 0 });
                } else {
                    self.order.set(None);
                    self.leave_stack(window);
                }
                self.is_moved.set(slot.is_none());
            } else {
                let home = find(&list, &look.monitor).map(|monitor| {
                    let scale = monitor.dpi as i32;
                    let gap = GAP * scale / 96;
                    (position(look.corner, size_of(&after), &monitor.work, gap), NEAR * scale / 96)
                });
                self.is_moved.set(!home.is_some_and(|((x, y), near)| {
                    (x - after.left).abs() <= near && (y - after.top).abs() <= near
                }));
            }
        }
        // (the others may have moved meanwhile)
        self.settle(window);
        self.wake(window);
    }

    /// None: Windows does what it does with every window.
    fn message(&self, window: HWND, message: u32, w: WPARAM, l: LPARAM) -> Option<LRESULT> {
        const DONE: Option<LRESULT> = Some(LRESULT(0));
        let is_full = self.full.get().is_some();
        // (for the messages of the mouse)
        let place = (l.0 as i16 as i32, (l.0 >> 16) as i16 as i32);
        match message {
            _ if message == changed_message() && message != 0 => {
                self.stack_changed(window);
                DONE
            }
            WM_SIZE => {
                let size = l.0 as u64;
                self.shared.size.store(pack((size as u32 & 0xFFFF, size as u32 >> 16)), Release);
                self.publish(window);
                DONE
            }
            WM_PAINT => {
                self.shared.is_dirty.store(true, Release);
                None
            }
            PICTURE_SIZE => {
                self.picture_size(window, (w.0 as u32, l.0 as u32));
                DONE
            }
            WM_CLOSE => {
                self.close(window);
                DONE
            }
            HIDE => {
                self.hide(window);
                DONE
            }
            SHOW => {
                self.update_look(window);
                DONE
            }
            // the picture has the whole window
            WM_NCCALCSIZE if w.0 != 0 => DONE,
            // (Windows would draw a frame)
            // SAFETY: what Windows would do itself, with the value for that
            WM_NCACTIVATE => Some(unsafe { DefWindowProcW(window, message, w, LPARAM(-1)) }),
            WM_NCHITTEST if !is_full => Some(LRESULT(self.hit_test(window, place) as isize)),
            WM_MOUSEMOVE => {
                self.mouse_moved(window, place);
                None
            }
            WM_LBUTTONDOWN => {
                self.mouse_down(window, place);
                None
            }
            WM_LBUTTONDBLCLK => {
                if self.button_at(place).is_some() {
                    self.mouse_down(window, place);
                } else {
                    self.toggle_full_screen(window);
                }
                DONE
            }
            WM_LBUTTONUP => {
                self.mouse_up(window, place);
                DONE
            }
            WM_CAPTURECHANGED => {
                self.pressed.set(None);
                if self.hold.end_press() {
                    self.settle(window);
                }
                DONE
            }
            // (after the right button, or a key: then there is no place)
            WM_CONTEXTMENU => {
                let rect = rect_of(window);
                self.menu(window, if l.0 == -1 { (rect.left, rect.top) } else { place });
                DONE
            }
            WM_KEYDOWN if self.key(window, w.0 as u16) => DONE,
            WM_ENTERSIZEMOVE => {
                self.grasped(window);
                DONE
            }
            WM_MOVING => {
                // SAFETY: with this message it's the place where the window goes
                if let Some(rect) = unsafe { (l.0 as *const RECT).as_ref() } {
                    self.dragged(window, rect);
                }
                None
            }
            WM_EXITSIZEMOVE => {
                self.released(window);
                DONE
            }
            WM_SIZING => {
                self.is_resized.set(true);
                // SAFETY: with this message it's the place for the new edges
                if let Some(rect) = unsafe { (l.0 as *mut RECT).as_mut() } {
                    let picture = self.picture.get();
                    let shape = f64::from(picture.0.max(1)) / f64::from(picture.1.max(1));
                    keep_shape(w.0 as u32, rect, shape, MIN_SIDE * dpi_of(window) / 96);
                }
                Some(LRESULT(1))
            }
            WM_DPICHANGED => {
                // SAFETY: with this message it's the place Windows proposes
                let rect = unsafe { (l.0 as *const RECT).as_ref() };
                if let Some(rect) = rect.filter(|_| !self.is_placing.get() && !is_full) {
                    let (from, to) = (size_of(&rect_of(window)).0.max(1), size_of(rect).0);
                    self.long_side
                        .set((i64::from(self.long_side.get()) * i64::from(to) / i64::from(from)) as i32);
                    self.put(window, (rect.left, rect.top), size_of(rect));
                }
                DONE
            }
            WM_DISPLAYCHANGE => {
                self.update_screens(window);
                DONE
            }
            WM_SETTINGCHANGE if w.0 == SPI_SETWORKAREA.0 as usize => {
                self.update_screens(window);
                DONE
            }
            WM_TIMER if w.0 == LOOK_TIMER => {
                self.update_look(window);
                if self.shared.is_moving.swap(false, AcqRel) {
                    // (as any player: the screen saver has to wait)
                    // SAFETY: a call without requirements
                    unsafe { SetThreadExecutionState(ES_DISPLAY_REQUIRED) };
                }
                DONE
            }
            WM_TIMER if w.0 == STACK_TIMER => {
                self.stack_changed(window);
                DONE
            }
            WM_TIMER if w.0 == SLIDE_TIMER => {
                self.slide(window);
                DONE
            }
            WM_TIMER if w.0 == HOVER_TIMER => {
                self.hover(window);
                DONE
            }
            WM_TIMER if w.0 == FADE_TIMER => {
                self.fade(window);
                DONE
            }
            WM_SETCURSOR if is_full && !self.is_shown.get() => {
                // SAFETY: no pointer at all is a valid one
                unsafe { SetCursor(None) };
                Some(LRESULT(1))
            }
            _ => None,
        }
    }
}

extern "system" fn procedure(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: the pointer is that of the thread, which outlives its window; NULL before it's set
    unsafe {
        let inner = (GetWindowLongPtrW(window, GWLP_USERDATA) as *const Inner).as_ref();
        match message {
            WM_ERASEBKGND => return LRESULT(1),
            END => {
                if let Some(inner) = inner {
                    inner.leave_stack(window);
                }
                let _ = DestroyWindow(window);
                return LRESULT(0);
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                return LRESULT(0);
            }
            _ => {}
        }
        let result = inner.and_then(|inner| inner.message(window, message, w, l));
        result.unwrap_or_else(|| DefWindowProcW(window, message, w, l))
    }
}

/// `inner` has to outlive the window.
fn create(inner: &Inner, title: &str) -> Result<HWND> {
    let title: Vec<u16> = title.encode_utf16().chain([0]).collect();
    // SAFETY: valid arguments; the strings live as long as the calls
    unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let instance = GetModuleHandleW(None)?;
        // (the first icon of the program, if it has one)
        let icon = LoadIconW(Some(instance.into()), PCWSTR(std::ptr::without_provenance(1)));
        let class = WNDCLASSW {
            style: CS_DBLCLKS,
            lpfnWndProc: Some(procedure),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hIcon: icon.unwrap_or_default(),
            lpszClassName: w!("TaplineScreen"),
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 {
            let error = Error::from_thread();
            if error.code() != ERROR_CLASS_ALREADY_EXISTS.to_hresult() {
                return Err(error);
            }
        }
        let window = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("TaplineScreen"),
            PCWSTR(title.as_ptr()),
            STYLE,
            0,
            0,
            640,
            360,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        Inner::set_corners(window, false);
        SetWindowLongPtrW(window, GWLP_USERDATA, std::ptr::from_ref(inner) as isize);
        Ok(window)
    }
}

impl Window {
    /// It's shown with the first [`Self::set_picture_size`].
    pub fn open(title: String, desk: Arc<dyn Desk>) -> Result<Self> {
        let shared = Arc::new(Shared::default());
        let (sender, receiver) = sync_channel(1);
        let thread = std::thread::Builder::new().name("screen window".into()).spawn({
            let shared = shared.clone();
            move || {
                let inner = Inner::new(shared.clone(), desk);
                let window = create(&inner, &title);
                let is_open = window.is_ok();
                let _ = sender.send(window.map(|window| window.0 as isize));
                let mut message = MSG::default();
                // SAFETY: the message loop of the window of this thread
                unsafe {
                    while is_open && GetMessageW(&mut message, None, 0, 0).0 > 0 {
                        let _ = TranslateMessage(&message);
                        DispatchMessageW(&message);
                    }
                }
                shared.is_gone.store(true, Release);
            }
        });
        let thread = thread.map_err(Error::from)?;
        let window = receiver.recv().map_err(|_| Error::from_thread())??;
        Ok(Self { handle: AtomicIsize::new(window), shared, thread: Some(thread) })
    }

    pub fn handle(&self) -> HWND {
        HWND(self.handle.load(Relaxed) as *mut _)
    }

    fn post(&self, message: u32, w: usize, l: isize) {
        if !self.shared.is_gone.load(Acquire) {
            // SAFETY: at worst the window is gone, and the call fails
            unsafe {
                let _ = PostMessageW(Some(self.handle()), message, WPARAM(w), LPARAM(l));
            }
        }
    }

    pub fn set_picture_size(&self, (width, height): (u32, u32)) {
        self.post(PICTURE_SIZE, width as usize, height as isize);
    }

    /// Nobody sees what is drawn: the picture is for OBS only.
    pub fn is_hidden(&self) -> bool {
        self.shared.is_hidden.load(Acquire)
    }

    /// In pixels.
    pub fn size(&self) -> (u32, u32) {
        unpack(self.shared.size.load(Acquire))
    }

    pub fn remote(&self) -> Remote {
        Remote { handle: self.handle.load(Relaxed), shared: self.shared.clone() }
    }

    /// Whether a source in OBS takes the pictures now.
    pub fn set_taken(&self, is_taken: bool) {
        self.shared.is_taken.store(is_taken, Release);
    }

    /// Somebody has closed it while OBS had the pictures.
    pub fn is_away(&self) -> bool {
        self.shared.wishes(Wish::Away)
    }

    /// As if somebody had closed it, and there was nobody else.
    pub fn end(&self) {
        self.shared.is_closed.store(true, Release);
    }

    /// Somebody at the PC has had enough of it, or see [`Self::end`]; it isn't that the window has failed.
    pub fn is_ended(&self) -> bool {
        self.shared.is_closed.load(Acquire)
    }

    pub fn is_closed(&self) -> bool {
        self.shared.is_closed.load(Acquire) || self.shared.is_gone.load(Acquire)
    }

    /// For the next picture, after somebody has closed it, or for something else. `name`: for people.
    /// `session`: see [`Name`].
    pub fn reopen(&self, name: &str, session: u32) {
        let shared = &self.shared;
        let mut last = lock(&shared.name);
        let is_there = last.hidden.take().is_none_or(|at| at.elapsed() < PAUSE);
        let is_same = !shared.is_closed.swap(false, AcqRel) && is_there && last.text == name;
        if std::mem::replace(&mut last.session, session) != session || session == 0 {
            shared.wish.store(Wish::AsSet as u8, Release);
        }
        name.clone_into(&mut last.text);
        shared.is_same.store(is_same, Release);
        if !is_same {
            shared.is_muted.store(false, Release);
            shared.level.store(100, Release);
        }
    }

    pub fn hide(&self) {
        lock(&self.shared.name).hidden = Some(Instant::now());
        self.post(HIDE, 0, 0);
    }

    /// What somebody at the window has made of its sound, 0 to 1.
    pub fn gain(&self) -> f64 {
        if self.shared.is_muted.load(Acquire) {
            0.
        } else {
            f64::from(self.shared.level.load(Acquire)) / 100.
        }
    }

    /// What is over the picture now.
    pub fn overlay(&self) -> Option<Overlay> {
        lock(&self.shared.overlay).clone()
    }

    /// There is a new picture in it.
    pub fn set_moving(&self) {
        self.shared.is_moving.store(true, Release);
    }

    /// Whether it has to be drawn again (once).
    pub fn take_dirty(&self) -> bool {
        self.shared.is_dirty.swap(false, AcqRel)
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        self.post(END, 0, 0);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(unpack(pack((1920, 1080))), (1920, 1080));
    }

    #[test]
    fn what_a_window_remembers() {
        let window = Window::open("Tapline test".into(), Arc::new(Look::default)).unwrap();
        window.reopen("YouTube", 0);
        assert_eq!(window.gain(), 1.);
        window.shared.is_muted.store(true, Release);
        window.shared.level.store(50, Release);
        // another quality
        window.hide();
        window.reopen("YouTube", 0);
        assert_eq!(window.gain(), 0.);
        window.shared.is_muted.store(false, Release);
        assert_eq!(window.gain(), 0.5);
        // something else, or closed by somebody
        window.reopen("Another app", 0);
        assert_eq!(window.gain(), 1.);
        window.shared.level.store(50, Release);
        window.shared.is_closed.store(true, Release);
        window.reopen("Another app", 0);
        assert!(window.gain() == 1. && !window.is_closed() && window.overlay().is_none());
    }

    #[test]
    fn stays_away_for_a_session() {
        let hidden = Look { is_hidden: true, ..Look::default() };
        let window = Window::open("Tapline test".into(), Arc::new(Look::default)).unwrap();
        let shared = &window.shared;
        window.reopen("YouTube", 7);
        assert!(!shared.hides(&Look::default()) && shared.hides(&hidden));
        // closed while OBS has it: another quality and the next video don't bring it back, a new session does
        shared.wish.store(Wish::Away as u8, Release);
        window.hide();
        window.reopen("YouTube", 7);
        assert!(window.is_away() && shared.hides(&Look::default()) && !window.is_closed());
        window.reopen("YouTube", 8);
        assert!(!window.is_away() && !shared.hides(&Look::default()));
        // wanted, though the settings say no: for this session
        window.remote().show();
        window.reopen("Another app", 8);
        assert!(!shared.hides(&hidden));
        window.reopen("Another app", 9);
        assert!(shared.hides(&hidden));
    }
}
