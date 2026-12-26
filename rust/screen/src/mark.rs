//! The place in the stack where a dragged window would go: a see-through rectangle just below it, which
//! doesn't notice the mouse. (As Porchlight's, src/app/slotmark.rs there.)

use crate::place::size_of;
use std::cell::Cell;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, FillRect, HDC, InvalidateRect, PAINTSTRUCT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows_core::{Result, w};

/// In units of 1/96 inch.
const EDGE: i32 = 4;
const OPACITY: u8 = 160;
/// So much of the inside is white.
const LIGHT: f32 = 0.55;

#[derive(Default)]
pub struct Mark {
    /// made when it's needed for the first time
    window: Cell<Option<HWND>>,
    shown: Cell<Option<RECT>>,
}

/// Red in the upper bits, as our colours are, to blue there, as Windows wants it.
fn color(rgb: u32) -> COLORREF {
    COLORREF((rgb & 0xFF) << 16 | (rgb & 0xFF00) | (rgb >> 16 & 0xFF))
}

fn lighter(rgb: u32) -> u32 {
    let part = |shift: u32| {
        let value = (rgb >> shift & 0xFF) as f32;
        ((value + (255. - value) * LIGHT).round() as u32) << shift
    };
    part(16) | part(8) | part(0)
}

fn fill(target: HDC, rect: &RECT, rgb: u32) {
    // SAFETY: calls with a valid target and place; the brush is deleted once
    unsafe {
        let brush = CreateSolidBrush(color(rgb));
        FillRect(target, rect, brush);
        let _ = DeleteObject(brush.into());
    }
}

extern "system" fn procedure(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match message {
        WM_PAINT => {
            // the colour, and the width of the edge above it
            // SAFETY: a call about our own window
            let look = unsafe { GetWindowLongPtrW(window, GWLP_USERDATA) } as u64;
            let (rgb, edge) = (look as u32 & 0xFF_FFFF, (look >> 32) as i32);
            let (mut paint, mut rect) = (PAINTSTRUCT::default(), RECT::default());
            // SAFETY: the calls belong together, with valid places
            unsafe {
                let target = BeginPaint(window, &mut paint);
                let _ = GetClientRect(window, &mut rect);
                fill(target, &rect, rgb);
                fill(target, &crate::place::shrink(&rect, edge), lighter(rgb));
                let _ = EndPaint(window, &paint);
            }
            LRESULT(0)
        }
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        // SAFETY: what Windows does with every window
        _ => unsafe { DefWindowProcW(window, message, w, l) },
    }
}

fn create() -> Result<HWND> {
    // SAFETY: valid arguments; the strings are always there. (The class may be known already.)
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(procedure),
            hInstance: instance.into(),
            lpszClassName: w!("TaplineSlot"),
            ..Default::default()
        };
        RegisterClassW(&class);
        let style = WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST;
        let instance = Some(instance.into());
        let window = CreateWindowExW(
            style,
            w!("TaplineSlot"),
            None,
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            instance,
            None,
        )?;
        SetLayeredWindowAttributes(window, COLORREF(0), OPACITY, LWA_ALPHA)?;
        Ok(window)
    }
}

impl Mark {
    pub fn show(&self, place: RECT, dragged: HWND, rgb: u32, dpi: u32) {
        if self.shown.get() == Some(place) {
            return;
        }
        // (without it everything works, too)
        let Some(window) = self.window.get().or_else(|| create().ok()) else { return };
        self.window.set(Some(window));
        self.shown.set(Some(place));
        let look = u64::from(rgb & 0xFF_FFFF) | ((EDGE * dpi as i32 / 96) as u64) << 32;
        let (width, height) = size_of(&place);
        // SAFETY: calls about our own windows
        unsafe {
            SetWindowLongPtrW(window, GWLP_USERDATA, look as isize);
            let flags = SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_NOOWNERZORDER;
            let _ = SetWindowPos(window, Some(dragged), place.left, place.top, width, height, flags);
            let _ = InvalidateRect(Some(window), None, true);
        }
    }

    pub fn hide(&self) {
        if let (Some(window), Some(_)) = (self.window.get(), self.shown.take()) {
            // SAFETY: a call about our own window
            let _ = unsafe { ShowWindow(window, SW_HIDE) };
        }
    }
}

impl Drop for Mark {
    fn drop(&mut self) {
        if let Some(window) = self.window.get() {
            // SAFETY: our own window, made by this thread. (If the thread ends, Windows has done it already.)
            let _ = unsafe { DestroyWindow(window) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors() {
        assert_eq!(color(0x12_34_56).0, 0x56_34_12);
        assert_eq!((lighter(0), lighter(0xFF_FF_FF)), (0x8C_8C_8C, 0xFF_FF_FF));
    }
}
