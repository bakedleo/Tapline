//! The menu of the right mouse button.

use windows::Win32::Foundation::HWND;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows_core::{HSTRING, PCSTR, w};

pub enum Entry {
    /// its number (from 1), the text, whether it has a tick
    Item(u32, String, bool),
    Line,
}

/// Menus follow the app's theme only with functions of uxtheme.dll which have a number and no name. Without
/// them they stay light. (From Porchlight, src/app/overlay.rs, MIT License, Copyright (c) 2026 Porchlight
/// contributors.)
fn set_dark(is_dark: bool) {
    const SET_PREFERRED_APP_MODE: usize = 135;
    const FLUSH_MENU_THEMES: usize = 136;
    const FORCE_DARK: i32 = 2;
    const FORCE_LIGHT: i32 = 3;
    // SAFETY: the library stays loaded; the functions have these types since Windows 10 1903, and every
    // Windows with Tapline is newer
    unsafe {
        let Ok(library) = LoadLibraryExW(w!("uxtheme.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) else {
            return;
        };
        let find = |number| GetProcAddress(library, PCSTR(std::ptr::without_provenance(number)));
        if let (Some(set), Some(flush)) = (find(SET_PREFERRED_APP_MODE), find(FLUSH_MENU_THEMES)) {
            let set: extern "system" fn(i32) -> i32 = std::mem::transmute(set);
            let flush: extern "system" fn() = std::mem::transmute(flush);
            set(if is_dark { FORCE_DARK } else { FORCE_LIGHT });
            flush();
        }
    }
}

/// Waits until something is chosen: its number; 0: nothing.
pub fn choose(window: HWND, entries: &[Entry], (x, y): (i32, i32), is_dark: bool) -> u32 {
    set_dark(is_dark);
    // SAFETY: calls about our own window and menu; the strings live as long as the calls
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return 0 };
        for entry in entries {
            let _ = match entry {
                Entry::Item(number, text, is_on) => {
                    let flags = if *is_on { MF_STRING | MF_CHECKED } else { MF_STRING };
                    AppendMenuW(menu, flags, *number as usize, &HSTRING::from(text.as_str()))
                }
                Entry::Line => AppendMenuW(menu, MF_SEPARATOR, 0, None),
            };
        }
        // (it closes with a click elsewhere only if its window has the focus)
        let _ = SetForegroundWindow(window);
        let chosen = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, x, y, None, window, None);
        let _ = DestroyMenu(menu);
        chosen.0 as u32
    }
}
