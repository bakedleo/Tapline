//! The window on a thread of its own. It comes up in its corner without taking the keyboard away from anybody.
//! Who moves it or changes its size has it that way until it closes. A double click: full screen and back,
//! Esc: back.

use crate::monitors::{Monitor, find, monitors};
use crate::place::{Look, has_same_shape, inside, keep_corner, long_side, position, size_of};
use std::cell::{Cell, RefCell};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering::*};
use std::sync::mpsc::sync_channel;
use std::thread::JoinHandle;
use windows::Win32::Foundation::{ERROR_CLASS_ALREADY_EXISTS, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{ES_DISPLAY_REQUIRED, SetThreadExecutionState};
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows_core::{BOOL, Error, PCWSTR, Result, w};

/// The size of the picture has changed: the size in the parameters.
const PICTURE_SIZE: u32 = WM_APP + 1;
const END: u32 = WM_APP + 2;
const HIDE: u32 = WM_APP + 3;
/// The timers: for changed settings, and to hide the mouse.
const LOOK_TIMER: usize = 1;
const MOUSE_TIMER: usize = 2;
const LOOK_INTERVAL: u32 = 500;
const MOUSE_TIME: u32 = 2000;
const NORMAL: WINDOW_STYLE = WS_OVERLAPPEDWINDOW;
/// Above the window, in units of 1/96 inch: as much as its invisible edges on the other sides.
const TOP: i32 = 8;

/// Asked when the window opens, and now and then while it's there.
pub type Looks = Arc<dyn Fn() -> Look + Send + Sync>;

#[derive(Default)]
struct Shared {
    /// of the inside: the width in the upper half
    size: AtomicU64,
    /// by somebody at the PC; it's only hidden
    is_closed: AtomicBool,
    is_gone: AtomicBool,
    /// something was uncovered or resized
    is_dirty: AtomicBool,
    /// there was a new picture
    is_moving: AtomicBool,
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

/// The size of a window with this inside.
fn with_frame((width, height): (i32, i32), dpi: u32) -> (i32, i32) {
    let mut rect = RECT { left: 0, top: 0, right: width, bottom: height };
    // SAFETY: a valid place
    let _ = unsafe { AdjustWindowRectExForDpi(&mut rect, NORMAL, false, WINDOW_EX_STYLE(0), dpi) };
    size_of(&rect)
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

/// What the thread of the window knows. Windows calls back in the middle of its own functions, so nothing is
/// borrowed during a call.
struct Inner {
    shared: Arc<Shared>,
    looks: Looks,
    look: RefCell<Look>,
    /// of the picture
    picture: Cell<(u32, u32)>,
    /// somebody has put it elsewhere
    is_moved: Cell<bool>,
    /// what somebody has made of the longer side; 0: nothing
    long_side: Cell<i32>,
    /// where it was before the full screen
    full: Cell<Option<RECT>>,
    /// where it was before somebody took it
    taken: Cell<RECT>,
    /// we move it ourselves
    is_placing: Cell<bool>,
    is_mouse_hidden: Cell<bool>,
    mouse: Cell<(i32, i32)>,
}

impl Inner {
    fn new(shared: Arc<Shared>, looks: Looks) -> Self {
        Self {
            shared,
            look: RefCell::new(looks()),
            looks,
            picture: Cell::new((16, 9)),
            is_moved: Cell::new(false),
            long_side: Cell::new(0),
            full: Cell::new(None),
            taken: Cell::default(),
            is_placing: Cell::new(false),
            is_mouse_hidden: Cell::new(false),
            mouse: Cell::default(),
        }
    }

    fn look(&self) -> Look {
        self.look.borrow().clone()
    }

    /// On top or not, as it's wanted.
    fn level(&self) -> HWND {
        if self.look.borrow().is_on_top || self.full.get().is_some() { HWND_TOPMOST } else { HWND_NOTOPMOST }
    }

    fn put(&self, window: HWND, (x, y): (i32, i32), (width, height): (i32, i32)) {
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

    /// Into its corner, in its size.
    fn place(&self, window: HWND) {
        let (look, list) = (self.look(), monitors());
        let Some(monitor) = find(&list, &look.monitor) else { return };
        let inside = inside(self.picture.get(), long_side(&look, &monitor.work), &monitor.work);
        let size = with_frame(inside, monitor.dpi);
        let top = TOP * monitor.dpi as i32 / 96;
        self.put(window, position(look.corner, size, &monitor.work, top), size);
    }

    /// The picture has another shape, for example because the phone was turned.
    fn reshape(&self, window: HWND) {
        if !self.is_moved.get() && self.long_side.get() == 0 {
            return self.place(window);
        }
        let (look, list, before) = (self.look(), monitors(), rect_of(window));
        let Some(monitor) = monitor_of(&list, &before) else { return };
        let long = match self.long_side.get() {
            0 => long_side(&look, &monitor.work),
            long => long,
        };
        let size = with_frame(inside(self.picture.get(), long, &monitor.work), monitor.dpi);
        self.put(window, keep_corner(look.corner, &before, size, &monitor.work), size);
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
        let Some(monitor) = monitor_of(&list, &before) else { return };
        if self.full.get().is_none() {
            self.full.set(Some(before));
            Self::set_style(window, WS_POPUP);
        }
        self.put(window, (monitor.area.left, monitor.area.top), size_of(&monitor.area));
        self.show_mouse(window);
    }

    fn leave_full_screen(&self, window: HWND) {
        let Some(before) = self.full.take() else { return };
        Self::set_style(window, NORMAL);
        self.put(window, (before.left, before.top), size_of(&before));
        self.reshape(window);
        self.show_mouse(window);
    }

    fn toggle_full_screen(&self, window: HWND) {
        // SAFETY: a call about our own window
        if unsafe { IsZoomed(window) }.as_bool() {
            // SAFETY: as above
            let _ = unsafe { ShowWindow(window, SW_RESTORE) };
        }
        if self.full.get().is_some() { self.leave_full_screen(window) } else { self.fill_screen(window) }
    }

    /// The mouse is hidden after a moment, only in full screen.
    fn show_mouse(&self, window: HWND) {
        self.is_mouse_hidden.set(false);
        // SAFETY: calls about our own window
        unsafe {
            if self.full.get().is_some() {
                SetTimer(Some(window), MOUSE_TIMER, MOUSE_TIME, None);
            } else {
                let _ = KillTimer(Some(window), MOUSE_TIMER);
            }
        }
    }

    fn picture_size(&self, window: HWND, picture: (u32, u32)) {
        let before = self.picture.replace(picture);
        // SAFETY: calls about our own window
        unsafe {
            if !IsWindowVisible(window).as_bool() {
                // a new one, as if there had been none before
                self.forget(window);
                let look = (self.looks)();
                let is_full = look.is_full;
                self.look.replace(look);
                self.place(window);
                if is_full {
                    self.fill_screen(window);
                }
                SetTimer(Some(window), LOOK_TIMER, LOOK_INTERVAL, None);
                let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
                return;
            }
            let is_other = IsZoomed(window).as_bool() || IsIconic(window).as_bool();
            if !is_other && self.full.get().is_none() && !has_same_shape(before, picture) {
                self.reshape(window);
            }
        }
    }

    fn forget(&self, window: HWND) {
        self.is_moved.set(false);
        self.long_side.set(0);
        if self.full.take().is_some() {
            Self::set_style(window, NORMAL);
        }
        // SAFETY: a call about our own window
        unsafe {
            if IsZoomed(window).as_bool() || IsIconic(window).as_bool() {
                let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
                let _ = ShowWindow(window, SW_HIDE);
            }
        }
    }

    fn hide(&self, window: HWND) {
        // SAFETY: calls about our own window
        unsafe {
            let _ = KillTimer(Some(window), LOOK_TIMER);
            let _ = ShowWindow(window, SW_HIDE);
        }
        self.forget(window);
        self.show_mouse(window);
    }

    /// The settings may be others.
    fn update_look(&self, window: HWND) {
        let new = (self.looks)();
        let old = self.look.replace(new.clone());
        let is_place = (&old.monitor, old.corner, old.size) != (&new.monitor, new.corner, new.size);
        // SAFETY: calls about our own window
        let is_normal = unsafe { !IsZoomed(window).as_bool() && !IsIconic(window).as_bool() };
        if self.full.get().is_some() || !is_normal {
            return;
        }
        if is_place {
            self.is_moved.set(false);
            self.long_side.set(0);
            self.place(window);
        } else if old.is_on_top != new.is_on_top {
            let rect = rect_of(window);
            self.put(window, (rect.left, rect.top), size_of(&rect));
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
        } else if !self.is_moved.get() && self.long_side.get() == 0 {
            self.place(window);
        }
    }

    /// Somebody pulls at an edge: the window keeps the shape of the picture.
    fn keep_shape(&self, window: HWND, edge: u32, rect: &mut RECT) {
        let mut inside = RECT::default();
        // SAFETY: a valid place
        let _ = unsafe { GetClientRect(window, &mut inside) };
        let (outer, inner) = (size_of(&rect_of(window)), size_of(&inside));
        let frame = (outer.0 - inner.0, outer.1 - inner.1);
        let picture = self.picture.get();
        let shape = f64::from(picture.0.max(1)) / f64::from(picture.1.max(1));
        let (width, height) = size_of(rect);
        if matches!(edge, WMSZ_TOP | WMSZ_BOTTOM) {
            rect.right = rect.left + frame.0 + (f64::from((height - frame.1).max(1)) * shape) as i32;
        } else {
            let height = frame.1 + (f64::from((width - frame.0).max(1)) / shape) as i32;
            if matches!(edge, WMSZ_TOPLEFT | WMSZ_TOPRIGHT) {
                rect.top = rect.bottom - height;
            } else {
                rect.bottom = rect.top + height;
            }
        }
    }

    /// Somebody has let go of it.
    fn released(&self, window: HWND) {
        let (before, after) = (self.taken.get(), rect_of(window));
        if before == after {
            return;
        }
        self.is_moved.set(true);
        if size_of(&before) != size_of(&after) {
            let mut inside = RECT::default();
            // SAFETY: a valid place
            let _ = unsafe { GetClientRect(window, &mut inside) };
            let (width, height) = size_of(&inside);
            self.long_side.set(width.max(height));
        }
    }

    /// None: Windows does what it does with every window.
    fn message(&self, window: HWND, message: u32, w: WPARAM, l: LPARAM) -> Option<LRESULT> {
        const DONE: Option<LRESULT> = Some(LRESULT(0));
        let is_full = self.full.get().is_some();
        match message {
            WM_SIZE => {
                let size = l.0 as u64;
                self.shared.size.store(pack((size as u32 & 0xFFFF, size as u32 >> 16)), Release);
                self.shared.is_dirty.store(true, Release);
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
                self.shared.is_closed.store(true, Release);
                self.hide(window);
                DONE
            }
            HIDE => {
                self.hide(window);
                DONE
            }
            // the whole picture can be taken to move the window
            // SAFETY: what Windows would do itself
            WM_NCHITTEST if !is_full => match unsafe { DefWindowProcW(window, message, w, l) } {
                LRESULT(place) if place == HTCLIENT as isize => Some(LRESULT(HTCAPTION as isize)),
                place => Some(place),
            },
            WM_NCLBUTTONDBLCLK if w.0 == HTCAPTION as usize => {
                self.toggle_full_screen(window);
                DONE
            }
            WM_LBUTTONDBLCLK => {
                self.toggle_full_screen(window);
                DONE
            }
            WM_KEYDOWN if w.0 == usize::from(VK_ESCAPE.0) => {
                self.leave_full_screen(window);
                DONE
            }
            WM_ENTERSIZEMOVE => {
                self.taken.set(rect_of(window));
                DONE
            }
            WM_EXITSIZEMOVE => {
                self.released(window);
                DONE
            }
            WM_SIZING => {
                // SAFETY: with this message it's the place for the new edges
                if let Some(rect) = unsafe { (l.0 as *mut RECT).as_mut() } {
                    self.keep_shape(window, w.0 as u32, rect);
                }
                Some(LRESULT(1))
            }
            WM_DPICHANGED => {
                // SAFETY: with this message it's the place Windows proposes
                let rect = unsafe { (l.0 as *const RECT).as_ref() };
                if let Some(rect) = rect.filter(|_| !self.is_placing.get() && !is_full) {
                    let (from, to) = (size_of(&rect_of(window)).0.max(1), size_of(rect).0);
                    self.long_side.set((i64::from(self.long_side.get()) * i64::from(to) / i64::from(from)) as i32);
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
            WM_TIMER if w.0 == MOUSE_TIMER => {
                // SAFETY: a call about our own window
                let _ = unsafe { KillTimer(Some(window), MOUSE_TIMER) };
                self.is_mouse_hidden.set(is_full);
                if is_full {
                    // SAFETY: no pointer at all is a valid one
                    unsafe { hide_mouse(window) };
                }
                DONE
            }
            WM_MOUSEMOVE => {
                // (it also comes when only the window has changed)
                let place = (l.0 as i16 as i32, (l.0 >> 16) as i16 as i32);
                if self.mouse.replace(place) != place {
                    self.show_mouse(window);
                }
                None
            }
            WM_SETCURSOR if is_full && self.is_mouse_hidden.get() => {
                // SAFETY: as above
                unsafe { SetCursor(None) };
                Some(LRESULT(1))
            }
            _ => None,
        }
    }
}

/// Hides the mouse, if it is over the window.
///
/// # Safety
/// On the thread of the window.
unsafe fn hide_mouse(window: HWND) {
    let mut place = POINT::default();
    // SAFETY: a valid place
    unsafe {
        if GetCursorPos(&mut place).is_ok() && WindowFromPoint(place) == window {
            SetCursor(None);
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
            NORMAL,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            640,
            360,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        // (around a picture a bright bar would be in the way, in any theme)
        let dark = BOOL::from(true);
        let size = size_of_val(&dark) as u32;
        let _ = DwmSetWindowAttribute(window, DWMWA_USE_IMMERSIVE_DARK_MODE, (&raw const dark).cast(), size);
        SetWindowLongPtrW(window, GWLP_USERDATA, std::ptr::from_ref(inner) as isize);
        Ok(window)
    }
}

impl Window {
    /// It's shown with the first [`Self::set_picture_size`].
    pub fn open(title: String, looks: Looks) -> Result<Self> {
        let shared = Arc::new(Shared::default());
        let (sender, receiver) = sync_channel(1);
        let thread = std::thread::Builder::new().name("screen window".into()).spawn({
            let shared = shared.clone();
            move || {
                let inner = Inner::new(shared.clone(), looks);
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

    /// The size of the inside in pixels.
    pub fn size(&self) -> (u32, u32) {
        unpack(self.shared.size.load(Acquire))
    }

    pub fn is_closed(&self) -> bool {
        self.shared.is_closed.load(Acquire) || self.shared.is_gone.load(Acquire)
    }

    /// For the next picture, after somebody has closed it.
    pub fn reopen(&self) {
        self.shared.is_closed.store(false, Release);
    }

    pub fn hide(&self) {
        self.post(HIDE, 0, 0);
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
}
