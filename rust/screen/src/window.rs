//! A plain window on a thread of its own. It comes up without taking the keyboard away from anybody.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering::*};
use std::sync::mpsc::sync_channel;
use std::thread::JoinHandle;
use windows::Win32::Foundation::{ERROR_CLASS_ALREADY_EXISTS, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint,
    MonitorFromWindow,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow,
    SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows_core::{Error, Result, w};

/// The size of the picture has changed: the size in the parameters.
const PICTURE_SIZE: u32 = WM_APP + 1;
const END: u32 = WM_APP + 2;
const HIDE: u32 = WM_APP + 3;
/// The part of the screen a new window takes at most.
const PART: f64 = 0.7;

#[derive(Default)]
struct Shared {
    /// of the inside: the width in the upper half
    size: AtomicU64,
    /// by somebody at the PC; it's only hidden
    is_closed: AtomicBool,
    is_gone: AtomicBool,
    /// something was uncovered or resized
    is_dirty: AtomicBool,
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

fn work_area(window: HWND) -> RECT {
    let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    // SAFETY: the structure knows its size
    unsafe {
        let monitor = if window.is_invalid() {
            MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY)
        } else {
            MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST)
        };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return RECT { left: 0, top: 0, right: 1280, bottom: 720 };
        }
    }
    info.rcWork
}

/// The inside for a picture: not larger than it is, and not larger than a part of the screen.
fn inside((width, height): (u32, u32), (wide, high): (i32, i32)) -> (i32, i32) {
    let (width, height) = (f64::from(width.max(1)), f64::from(height.max(1)));
    let scale = (f64::from(wide) * PART / width).min(f64::from(high) * PART / height).min(1.);
    (((width * scale) as i32).max(160), ((height * scale) as i32).max(120))
}

/// Gives the window the shape of the picture, in the middle of where it was.
fn resize(window: HWND, picture: (u32, u32)) {
    let area = work_area(window);
    let (width, height) = inside(picture, (area.right - area.left, area.bottom - area.top));
    let mut outside = RECT { left: 0, top: 0, right: width, bottom: height };
    let mut before = RECT::default();
    // SAFETY: calls about our own window
    unsafe {
        // (somebody who has made it as large as the screen wants that)
        if IsZoomed(window).as_bool() || IsIconic(window).as_bool() {
            return;
        }
        let _ = AdjustWindowRectExForDpi(
            &mut outside,
            WS_OVERLAPPEDWINDOW,
            false,
            WINDOW_EX_STYLE(0),
            GetDpiForWindow(window),
        );
        let _ = GetWindowRect(window, &mut before);
        let (w, h) = (outside.right - outside.left, outside.bottom - outside.top);
        let middle = |from: i32, to: i32, size: i32, low: i32, high: i32| {
            (from + (to - from - size) / 2).min(high - size).max(low)
        };
        let x = middle(before.left, before.right, w, area.left, area.right);
        let y = middle(before.top, before.bottom, h, area.top, area.bottom);
        let _ = SetWindowPos(window, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
    }
}

extern "system" fn procedure(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: the pointer is that of `serve`, which outlives its window; NULL before it's set
    unsafe {
        let shared = (GetWindowLongPtrW(window, GWLP_USERDATA) as *const Shared).as_ref();
        match (message, shared) {
            (WM_SIZE, Some(shared)) => {
                let size = l.0 as u64;
                shared.size.store(pack((size as u32 & 0xFFFF, size as u32 >> 16)), Release);
                shared.is_dirty.store(true, Release);
                LRESULT(0)
            }
            (WM_ERASEBKGND, _) => LRESULT(1),
            (WM_PAINT, Some(shared)) => {
                shared.is_dirty.store(true, Release);
                DefWindowProcW(window, message, w, l)
            }
            (PICTURE_SIZE, _) => {
                resize(window, (w.0 as u32, l.0 as u32));
                let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
                LRESULT(0)
            }
            (WM_CLOSE, Some(shared)) => {
                shared.is_closed.store(true, Release);
                let _ = ShowWindow(window, SW_HIDE);
                LRESULT(0)
            }
            (HIDE, _) => {
                let _ = ShowWindow(window, SW_HIDE);
                LRESULT(0)
            }
            (END, _) => {
                let _ = DestroyWindow(window);
                LRESULT(0)
            }
            (WM_DESTROY, _) => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(window, message, w, l),
        }
    }
}

fn create(shared: &Arc<Shared>, title: &str) -> Result<HWND> {
    let title: Vec<u16> = title.encode_utf16().chain([0]).collect();
    // SAFETY: valid arguments; the strings live as long as the calls
    unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let instance = GetModuleHandleW(None)?.into();
        let class = WNDCLASSW {
            lpfnWndProc: Some(procedure),
            hInstance: instance,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: w!("TaplineScreen"),
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 {
            let error = Error::from_thread();
            if error.code() != ERROR_CLASS_ALREADY_EXISTS.to_hresult() {
                return Err(error);
            }
        }
        let area = work_area(HWND::default());
        let (width, height) = ((area.right - area.left) / 2, (area.bottom - area.top) / 2);
        let window = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("TaplineScreen"),
            windows_core::PCWSTR(title.as_ptr()),
            WS_OVERLAPPEDWINDOW,
            area.left + width / 2,
            area.top + height / 2,
            width,
            height,
            None,
            None,
            Some(instance),
            None,
        )?;
        SetWindowLongPtrW(window, GWLP_USERDATA, Arc::as_ptr(shared) as isize);
        Ok(window)
    }
}

impl Window {
    /// It's shown with the first [`Self::set_picture_size`].
    pub fn open(title: String) -> Result<Self> {
        let shared = Arc::new(Shared::default());
        let (sender, receiver) = sync_channel(1);
        let thread = std::thread::Builder::new().name("screen window".into()).spawn({
            let shared = shared.clone();
            move || {
                let window = create(&shared, &title);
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
        assert_eq!(inside((498, 1080), (1920, 1040)), (335, 728));
        assert_eq!(inside((640, 360), (1920, 1040)), (640, 360));
        assert_eq!(inside((0, 0), (1920, 1040)), (160, 120));
    }
}
