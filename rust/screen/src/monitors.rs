//! The screens of the PC, with ids that stay the same after a restart.

use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO,
    DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_TARGET_DEVICE_NAME, DisplayConfigGetDeviceInfo,
    GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
};
use windows::Win32::Foundation::{ERROR_SUCCESS, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    DISPLAY_DEVICEW, EnumDisplayDevicesW, EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
    MONITORINFOEXW,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{EDD_GET_DEVICE_INTERFACE_NAME, MONITORINFOF_PRIMARY};
use windows_core::{BOOL, PCWSTR};

#[derive(Clone, Debug, PartialEq)]
pub struct Monitor {
    /// The path of the device: the model and where it is plugged in. Empty if Windows doesn't tell it.
    pub id: String,
    /// for people; empty if it has none
    pub name: String,
    pub area: RECT,
    /// without the taskbar
    pub work: RECT,
    pub dpi: u32,
    pub is_main: bool,
}

fn text(letters: &[u16]) -> String {
    let end = letters.iter().position(|letter| *letter == 0).unwrap_or(letters.len());
    String::from_utf16_lossy(&letters[..end])
}

unsafe extern "system" fn collect(monitor: HMONITOR, _: HDC, _: *mut RECT, list: LPARAM) -> BOOL {
    // SAFETY: the list of `monitors`, which waits meanwhile
    unsafe { &mut *(list.0 as *mut Vec<HMONITOR>) }.push(monitor);
    true.into()
}

/// The path of the monitor at an adapter ("\\.\DISPLAY1").
fn path_of(adapter: &[u16; 32]) -> String {
    let mut device = DISPLAY_DEVICEW { cb: size_of::<DISPLAY_DEVICEW>() as u32, ..Default::default() };
    // SAFETY: the name ends with a 0, the structure knows its size
    let is_known = unsafe {
        EnumDisplayDevicesW(PCWSTR(adapter.as_ptr()), 0, &mut device, EDD_GET_DEVICE_INTERFACE_NAME).as_bool()
    };
    if is_known { text(&device.DeviceID) } else { String::new() }
}

/// The names of the monitors as the settings of Windows show them, by path.
fn names() -> Vec<(String, String)> {
    let (mut path_count, mut mode_count) = (0, 0);
    // SAFETY: the lists have the sizes Windows has told; it says how much of them it has filled
    unsafe {
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
            != ERROR_SUCCESS
        {
            return Vec::new();
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        let result = QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            modes.as_mut_ptr(),
            None,
        );
        if result != ERROR_SUCCESS {
            return Vec::new();
        }
        paths.truncate(path_count as usize);
        let name = |path: &DISPLAYCONFIG_PATH_INFO| {
            let mut name = DISPLAYCONFIG_TARGET_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
                    size: size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
                    adapterId: path.targetInfo.adapterId,
                    id: path.targetInfo.id,
                },
                ..Default::default()
            };
            (DisplayConfigGetDeviceInfo(&mut name.header) == 0)
                .then(|| (text(&name.monitorDevicePath), text(&name.monitorFriendlyDeviceName)))
        };
        paths.iter().filter_map(name).collect()
    }
}

/// Those which show something, from the left to the right.
pub fn monitors() -> Vec<Monitor> {
    let mut handles: Vec<HMONITOR> = Vec::new();
    // SAFETY: the callback is only called during the call
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(collect), LPARAM(&raw mut handles as isize));
    }
    let names = names();
    let monitor = |handle: HMONITOR| {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        let (mut dpi, mut same) = (96, 96);
        // SAFETY: the structure begins with the other one, and knows its size
        unsafe {
            if !GetMonitorInfoW(handle, (&raw mut info).cast::<MONITORINFO>()).as_bool() {
                return None;
            }
            let _ = GetDpiForMonitor(handle, MDT_EFFECTIVE_DPI, &mut dpi, &mut same);
        }
        let id = path_of(&info.szDevice);
        let name = names.iter().find(|(path, _)| path.eq_ignore_ascii_case(&id));
        Some(Monitor {
            name: name.map(|(_, name)| name.clone()).unwrap_or_default(),
            id,
            area: info.monitorInfo.rcMonitor,
            work: info.monitorInfo.rcWork,
            dpi,
            is_main: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
        })
    };
    let mut list: Vec<Monitor> = handles.into_iter().filter_map(monitor).collect();
    list.sort_by_key(|monitor| (monitor.area.left, monitor.area.top));
    list
}

/// The model part of an id: "\\?\DISPLAY#DELA0B1#5&2d1a&0&UID4353#{…}".
fn model(id: &str) -> Option<&str> {
    id.split('#').nth(1).filter(|model| !model.is_empty())
}

/// The place of the one with this id. None: it isn't there now, or no id is given. (As Porchlight does it,
/// src/core/monitor.rs there, MIT License, Copyright (c) 2026 Porchlight contributors.)
pub fn find_chosen(list: &[Monitor], id: &str) -> Option<usize> {
    if id.is_empty() {
        return None;
    }
    let known = list.iter().position(|monitor| monitor.id.eq_ignore_ascii_case(id));
    if known.is_some() {
        return known;
    }
    // the same model in another socket, or after an update of the driver, if there is no doubt
    let wanted = model(id)?;
    let is_same =
        |monitor: &Monitor| model(&monitor.id).is_some_and(|model| model.eq_ignore_ascii_case(wanted));
    let same: Vec<usize> = (0..list.len()).filter(|i| is_same(&list[*i])).collect();
    let second: Vec<usize> = same.iter().copied().filter(|i| !list[*i].is_main).collect();
    match (same.as_slice(), second.as_slice()) {
        ([one], _) | (_, [one]) => Some(*one),
        _ => None,
    }
}

/// The chosen one; the main one while it isn't there, or if none is chosen.
pub fn find<'a>(list: &'a [Monitor], id: &str) -> Option<&'a Monitor> {
    let known = find_chosen(list, id).map(|i| &list[i]);
    known.or_else(|| list.iter().find(|monitor| monitor.is_main)).or(list.first())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor(id: &str, is_main: bool) -> Monitor {
        let (area, work) = (RECT::default(), RECT::default());
        Monitor { id: id.into(), name: String::new(), area, work, dpi: 96, is_main }
    }

    const DELL: &str = r"\\?\DISPLAY#DELA0B1#5&2d1a&0&UID4353#{e6f07b5f}";
    const DELL2: &str = r"\\?\DISPLAY#DELA0B1#5&2d1a&0&UID4357#{e6f07b5f}";
    const DELL3: &str = r"\\?\DISPLAY#DELA0B1#5&2d1a&0&UID4399#{e6f07b5f}";
    const LG: &str = r"\\?\DISPLAY#GSM5B08#5&2d1a&0&UID4355#{e6f07b5f}";

    #[test]
    fn found_by_its_id() {
        let list = [monitor(LG, true), monitor(DELL, false)];
        assert_eq!(find_chosen(&list, DELL), Some(1));
        assert_eq!(find_chosen(&list, &DELL.to_lowercase()), Some(1));
        // off, or nothing is there for a moment
        assert_eq!(find_chosen(&list[..1], DELL), None);
        assert_eq!(find(&list[..1], DELL), Some(&list[0]));
        assert_eq!((find_chosen(&[], DELL), find(&[], DELL)), (None, None));
    }

    #[test]
    fn the_same_model_in_another_socket() {
        assert_eq!(find_chosen(&[monitor(LG, true), monitor(DELL2, false)], DELL), Some(1));
        // two alike: the one that isn't the main one, when that is clear
        assert_eq!(find_chosen(&[monitor(DELL2, true), monitor(DELL3, false)], DELL), Some(1));
        let list = [monitor(LG, true), monitor(DELL2, false), monitor(DELL3, false)];
        assert_eq!(find_chosen(&list, DELL), None);
        assert_eq!(find_chosen(&[monitor("", true)], "odd"), None);
    }

    #[test]
    fn falls_back_to_the_main_one() {
        let list = [monitor("a", false), monitor("b", true), monitor("", false)];
        assert_eq!(find(&list, "a"), Some(&list[0]));
        for id in ["", "gone"] {
            assert_eq!(find(&list, id), Some(&list[1]));
        }
        assert_eq!(find(&[], "a"), None);
    }

    #[test]
    fn asks_windows() {
        // (a test may run without a screen)
        for monitor in monitors() {
            assert!(monitor.area.right > monitor.area.left && monitor.dpi >= 96);
        }
    }
}
