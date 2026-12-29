//! What the app needs from Windows itself.

use slint::winit_030::WinitWindowAccessor;
use std::ffi::c_void;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::*;
use windows::Win32::Globalization::{DATE_SHORTDATE, GetDateFormatEx, GetTimeFormatEx, TIME_NOSECONDS};
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONULL, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint,
};
use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VS_FIXEDFILEINFO, VerQueryValueW,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance, CoInitializeEx,
    CoTaskMemFree, CoUninitialize,
};
use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
use windows::Win32::System::Diagnostics::ToolHelp::*;
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::Win32::System::Registry::*;
use windows::Win32::System::Services::*;
use windows::Win32::System::Threading::*;
use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, GetSystemMetricsForDpi, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, HSTRING, Owned, PCWSTR, w};
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

/// The window, once it is shown.
pub fn handle(window: &slint::Window) -> Option<HWND> {
    window.with_winit_window(|window| match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(HWND(handle.hwnd.get() as *mut c_void)),
        _ => None,
    })?
}

/// Windows 11 and 10 have the symbols in different fonts.
pub fn icon_font() -> &'static str {
    let windows = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let is_there = Path::new(&windows).join(r"Fonts\SegoeIcons.ttf").exists();
    if is_there { "Segoe Fluent Icons" } else { "Segoe MDL2 Assets" }
}

/// Windows' theme for apps.
pub fn is_dark() -> bool {
    let mut is_light = 1u32;
    let mut size = 4;
    // SAFETY: the value goes to a u32, whose size is given
    let result = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut is_light).cast()),
            Some(&mut size),
        )
    };
    result.is_ok() && is_light == 0
}

const RUN: PCWSTR = w!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Run");
/// Where the Task Manager and the settings of Windows switch off what the other key starts.
const APPROVED: PCWSTR = w!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run");

/// The entry of the installer ("Start with Windows"), unless it is switched off in Windows.
pub fn starts_with_windows() -> bool {
    let name = HSTRING::from(tapline_ipc::edition::PRODUCT);
    // SAFETY: only asks if the value is there.
    let is_there =
        unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, RUN, &name, RRF_RT_REG_SZ, None, None, None) }.is_ok();
    let is_off = |root| {
        let mut data = [0u8; 12];
        let mut size = data.len() as u32;
        // SAFETY: the size of the buffer is given.
        let result = unsafe {
            RegGetValueW(
                root,
                APPROVED,
                &name,
                RRF_RT_REG_BINARY,
                None,
                Some(data.as_mut_ptr().cast()),
                Some(&mut size),
            )
        };
        // (an odd first byte)
        result.is_ok() && data[0] & 1 == 1
    };
    is_there && !is_off(HKEY_LOCAL_MACHINE) && !is_off(HKEY_CURRENT_USER)
}

/// `Tapline --start-with-windows on` (or `off`), with the rights of an administrator.
pub fn set_start_with_windows(is_on: bool) -> windows::core::Result<()> {
    let name = HSTRING::from(tapline_ipc::edition::PRODUCT);
    if !is_on {
        // SAFETY: the name lives until the call returns.
        return match unsafe { RegDeleteKeyValueW(HKEY_LOCAL_MACHINE, RUN, &name) } {
            ERROR_FILE_NOT_FOUND => Ok(()),
            result => result.ok(),
        };
    }
    let app = std::env::current_exe()?;
    let command: Vec<u16> = format!("\"{}\" --tray", app.display()).encode_utf16().chain([0]).collect();
    // SAFETY: the size is that of the data.
    unsafe {
        let _ = RegDeleteKeyValueW(HKEY_LOCAL_MACHINE, APPROVED, &name);
        let size = (command.len() * 2) as u32;
        RegSetKeyValueW(HKEY_LOCAL_MACHINE, RUN, &name, REG_SZ.0, Some(command.as_ptr().cast()), size).ok()
    }
}

/// Has it changed, for which Windows asks. Blocks. False if it couldn't be.
pub fn ask_start_with_windows(is_on: bool) -> bool {
    if is_on {
        let name = HSTRING::from(tapline_ipc::edition::PRODUCT);
        // (this user's own switch in Windows)
        // SAFETY: the name lives until the call returns.
        let _ = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, APPROVED, &name) };
    }
    let app = std::env::current_exe().unwrap_or_default();
    let choice = if is_on { "on" } else { "off" };
    match run_elevated(&app.to_string_lossy(), &format!("--start-with-windows {choice}")) {
        Ok(code) => code == 0,
        Err(e) => is_cancelled(&e),
    }
}

/// In pixels: 16 on a screen without scaling.
pub fn tray_icon_size() -> u32 {
    // SAFETY: plain calls; without a taskbar the DPI is 0
    let size = unsafe {
        let dpi = FindWindowW(w!("Shell_TrayWnd"), None).map_or(0, |taskbar| GetDpiForWindow(taskbar));
        GetSystemMetricsForDpi(SM_CXSMICON, if dpi == 0 { 96 } else { dpi })
    };
    size.clamp(16, 64) as u32
}

/// Where windows can be, in pixels, and the scale there.
#[derive(Clone, Copy)]
pub struct Screen {
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub scale: f32,
}

fn screen(monitor: HMONITOR) -> Option<Screen> {
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    let (mut dpi, mut dpi_y) = (96, 96);
    // SAFETY: the results go to locals; the size of the structure is set.
    unsafe {
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return None;
        }
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y);
    }
    let RECT { top, right, bottom, .. } = info.rcWork;
    Some(Screen { top, right, bottom, scale: dpi as f32 / 96.0 })
}

pub fn main_screen() -> Screen {
    // SAFETY: no pointers.
    let monitor = unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) };
    screen(monitor).unwrap_or(Screen { top: 0, right: 1280, bottom: 720, scale: 1.0 })
}

pub fn screen_at(x: i32, y: i32) -> Option<Screen> {
    // SAFETY: no pointers.
    let monitor = unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONULL) };
    if monitor.is_invalid() { None } else { screen(monitor) }
}

/// A full-screen app, a game or a presentation is in front.
pub fn is_full_screen_app_in_front() -> bool {
    // SAFETY: no pointers.
    let state = unsafe { SHQueryUserNotificationState() };
    matches!(state, Ok(QUNS_BUSY | QUNS_RUNNING_D3D_FULL_SCREEN | QUNS_PRESENTATION_MODE))
}

fn set_dwm(hwnd: HWND, attribute: DWMWINDOWATTRIBUTE, value: i32) {
    // SAFETY: the value is an i32, as is the size. (Older versions of Windows don't know all of them.)
    let _ = unsafe { DwmSetWindowAttribute(hwnd, attribute, (&raw const value).cast(), 4) };
}

/// The mini player: Windows' blur behind it, or nothing at all of Windows' own; and how much one sees
/// through the whole window (100: nothing).
pub fn style_mini_player(hwnd: HWND, has_blur: bool, corners: f64, opacity: f64) {
    let corner = match corners {
        _ if !has_blur => DWMWCP_DONOTROUND,
        ..=0.0 => DWMWCP_DONOTROUND,
        ..=4.0 => DWMWCP_ROUNDSMALL,
        _ => DWMWCP_ROUND,
    };
    set_dwm(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, corner.0);
    let kind = if has_blur { DWMSBT_TRANSIENTWINDOW } else { DWMSBT_NONE };
    set_dwm(hwnd, DWMWA_SYSTEMBACKDROP_TYPE, kind.0);
    // all of it, but from the bottom: from the top, Windows would draw its own buttons, too
    let margins = MARGINS { cyBottomHeight: if has_blur { 4000 } else { 0 }, ..Default::default() };
    // SAFETY: the window is ours; the pointers are to locals.
    unsafe {
        let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
        let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let layered = WS_EX_LAYERED.0 as isize;
        if opacity < 100.0 {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, style | layered);
            let alpha = (opacity.clamp(20.0, 100.0) * 2.55).round() as u8;
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), alpha, LWA_ALPHA);
        } else if style & layered != 0 {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, style & !layered);
        }
    }
}

/// Dark or light parts of the window that Windows draws.
pub fn set_dark(hwnd: HWND, is_dark: bool) {
    set_dwm(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, is_dark.into());
}

/// The title bar gets the colours of the window, with and without the focus (Windows 11; 10 keeps its own).
pub fn color_title_bar(hwnd: HWND, background: slint::Color, text: slint::Color) {
    let bgr = |color: slint::Color| i32::from_le_bytes([color.red(), color.green(), color.blue(), 0]);
    set_dwm(hwnd, DWMWA_CAPTION_COLOR, bgr(background));
    set_dwm(hwnd, DWMWA_TEXT_COLOR, bgr(text));
}

pub fn round_corners(hwnd: HWND) {
    set_dwm(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND.0);
}

/// A click on the window leaves the focus where it is.
pub fn never_activate(hwnd: HWND) {
    // SAFETY: the window is ours.
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, style | (WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW).0 as isize);
    }
}

/// Does nothing if it is so already.
pub fn set_on_top(hwnd: HWND, on_top: bool) {
    // SAFETY: the window is ours.
    unsafe {
        let is_on_top = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0;
        if is_on_top != on_top {
            let level = if on_top { HWND_TOPMOST } else { HWND_NOTOPMOST };
            let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER;
            let _ = SetWindowPos(hwnd, Some(level), 0, 0, 0, 0, flags);
        }
    }
}

pub fn bring_to_front(hwnd: HWND) {
    // SAFETY: the window is ours.
    let _ = unsafe { SetForegroundWindow(hwnd) };
}

/// A mouse button went down since the last call, and the mouse isn't over the window.
pub fn was_pressed_outside(hwnd: HWND) -> bool {
    let (mut at, mut rect) = (POINT::default(), RECT::default());
    // SAFETY: the results go to locals.
    unsafe {
        // (all of them, to forget what they did)
        let pressed = [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON]
            .map(|key| GetAsyncKeyState(key.0.into()) & 1 != 0)
            .contains(&true);
        pressed
            && GetCursorPos(&mut at).is_ok()
            && GetWindowRect(hwnd, &mut rect).is_ok()
            && !(rect.left..rect.right).contains(&at.x) | !(rect.top..rect.bottom).contains(&at.y)
    }
}

pub fn copy_text(text: &str) {
    let data: Vec<u16> = text.encode_utf16().chain([0]).collect();
    // SAFETY: the memory has the size of the data; it is Windows' once the clipboard has taken it.
    unsafe {
        if OpenClipboard(None).is_err() {
            return log::warn!("the clipboard is in use");
        }
        let _ = EmptyClipboard();
        if let Ok(memory) = GlobalAlloc(GMEM_MOVEABLE, data.len() * 2) {
            let to = GlobalLock(memory);
            if !to.is_null() {
                std::ptr::copy_nonoverlapping(data.as_ptr(), to.cast(), data.len());
                let _ = GlobalUnlock(memory);
                let _ = SetClipboardData(CF_UNICODETEXT.0.into(), Some(HANDLE(memory.0)));
            }
        }
        let _ = CloseClipboard();
    }
}

/// A folder, or the address of a web page.
pub fn open(what: &str) {
    // SAFETY: the strings live until the call returns.
    unsafe { ShellExecuteW(None, w!("open"), &HSTRING::from(what), None, None, SW_SHOWNORMAL) };
}

/// Runs a program as administrator (Windows asks the user) and waits for its end.
pub fn run_elevated(program: &str, args: &str) -> io::Result<u32> {
    let (program, args) = (HSTRING::from(program), HSTRING::from(args));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(program.as_ptr()),
        lpParameters: PCWSTR(args.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    let mut code = 0;
    // SAFETY: the strings live until the end of the function; the process handle is closed once.
    unsafe {
        ShellExecuteExW(&mut info)?;
        WaitForSingleObject(info.hProcess, INFINITE);
        let result = GetExitCodeProcess(info.hProcess, &mut code);
        let _ = CloseHandle(info.hProcess);
        result?;
    }
    Ok(code)
}

/// The user said no to the question of Windows.
pub fn is_cancelled(error: &io::Error) -> bool {
    error.raw_os_error() == Some(ERROR_CANCELLED.to_hresult().0)
}

/// Lets the user pick a folder. Blocks, so it has a thread of its own; the window `owner` waits meanwhile.
pub fn pick_folder(owner: Option<isize>) -> Option<String> {
    // SAFETY: COM is there for as long as its objects are; the name is freed once.
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).ok().ok()?;
        let pick = || -> windows::core::Result<String> {
            let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
            dialog.SetOptions(dialog.GetOptions()? | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)?;
            dialog.Show(owner.map(|hwnd| HWND(hwnd as *mut c_void)))?;
            let name = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
            let path = name.to_string();
            CoTaskMemFree(Some(name.0.cast()));
            Ok(path?)
        };
        let picked = pick();
        CoUninitialize();
        picked.ok()
    }
}

/// Date and time the way Windows shows them to this user, from seconds since 1970.
pub fn format_time(unix: i64, now: i64) -> Option<String> {
    let (date, time) = date_and_time(unix)?;
    let is_today = date_and_time(now).is_some_and(|(today, _)| today == date);
    Some(if is_today { time } else { format!("{date} {time}") })
}

fn date_and_time(unix: i64) -> Option<(String, String)> {
    let ticks = u64::try_from(unix).ok()?.checked_mul(10_000_000)?.checked_add(116_444_736_000_000_000)?;
    let file_time = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    let (mut utc, mut local) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    let (mut date, mut time) = ([0; 80], [0; 80]);
    // SAFETY: the results go to locals, whose sizes are known.
    let lengths = unsafe {
        FileTimeToSystemTime(&file_time, &mut utc).ok()?;
        SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).ok()?;
        [
            GetDateFormatEx(PCWSTR::null(), DATE_SHORTDATE, Some(&local), None, Some(&mut date), None),
            GetTimeFormatEx(PCWSTR::null(), TIME_NOSECONDS, Some(&local), None, Some(&mut time)),
        ]
    };
    // (with the 0 at the end)
    let text =
        |buffer: &[u16], length: i32| String::from_utf16_lossy(&buffer[..(length.max(1) - 1) as usize]);
    Some((text(&date, lengths[0]), text(&time, lengths[1])))
}

/// The installer allows the signed-in users to start and stop the service.
fn open_service(access: u32) -> windows::core::Result<Owned<SC_HANDLE>> {
    // SAFETY: the handles are closed by their owners.
    unsafe {
        let manager = Owned::new(OpenSCManagerW(None, None, SC_MANAGER_CONNECT)?);
        let name = HSTRING::from(tapline_ipc::edition::PRODUCT);
        Ok(Owned::new(OpenServiceW(*manager, &name, access)?))
    }
}

/// Without a question from Windows; does nothing if that isn't possible, or if the service runs already.
pub fn start_stopped_service() {
    // SAFETY: a valid handle
    let result = open_service(SERVICE_START).and_then(|service| unsafe { StartServiceW(*service, None) });
    match result {
        Ok(()) => log::info!("the service has been started"),
        Err(e) if e.code() == ERROR_SERVICE_ALREADY_RUNNING.to_hresult() => {}
        Err(e) => log::info!("the service can't be started without permission: {e}"),
    }
}

/// Blocks until it has stopped.
pub fn stop_service() -> Result<(), String> {
    let mut status = SERVICE_STATUS::default();
    // SAFETY: a valid handle and an own structure
    let stopped = open_service(SERVICE_STOP | SERVICE_QUERY_STATUS).and_then(|service| unsafe {
        ControlService(*service, SERVICE_CONTROL_STOP, &mut status)?;
        for _ in 0..100 {
            QueryServiceStatus(*service, &mut status)?;
            if status.dwCurrentState == SERVICE_STOPPED {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        Ok(())
    });
    let is = |e: &windows::core::Error, code: WIN32_ERROR| e.code() == code.to_hresult();
    match stopped {
        Ok(()) => Ok(()),
        Err(e) if is(&e, ERROR_SERVICE_NOT_ACTIVE) || is(&e, ERROR_SERVICE_DOES_NOT_EXIST) => Ok(()),
        // installed without that right: Windows asks
        Err(e) if is(&e, ERROR_ACCESS_DENIED) => {
            match run_elevated("sc.exe", &format!("stop {}", tapline_ipc::edition::PRODUCT)) {
                Ok(0) => Ok(()),
                Ok(code) => Err(format!("The service did not stop (error {code})")),
                Err(_) => Err("Stopping AirPlay needs your permission".into()),
            }
        }
        Err(e) => Err(format!("The service did not stop: {}", e.message())),
    }
}

/// The right mouse button on the tray icon does what the left one does: Slint only opens a menu with it, and
/// tells nobody without one. False while there is no icon yet; may be called again.
pub fn join_tray_buttons() -> bool {
    /// The message and the id of the icon in Slint.
    const TRAY_MESSAGE: u32 = WM_APP + 1;
    const TRAY_ID: usize = 1;
    unsafe extern "system" fn on_message(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _id: usize,
        _data: usize,
    ) -> LRESULT {
        let is_right =
            message == TRAY_MESSAGE && wparam.0 == TRAY_ID && lparam.0 as u32 & 0xffff == WM_RBUTTONUP;
        let lparam = if is_right { LPARAM(WM_LBUTTONUP as isize) } else { lparam };
        // SAFETY: the message as it came, or another one of the same window
        unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
    }
    unsafe extern "system" fn on_window(hwnd: HWND, found: LPARAM) -> BOOL {
        let mut name = [0; 64];
        // SAFETY: `found` is the local below
        unsafe {
            let length = GetClassNameW(hwnd, &mut name) as usize;
            if String::from_utf16_lossy(&name[..length]) == "SlintSystemTrayWindow" {
                *(found.0 as *mut bool) = SetWindowSubclass(hwnd, Some(on_message), 1, 0).as_bool();
            }
        }
        true.into()
    }
    let mut found = false;
    // SAFETY: windows of this thread only; the pointer is used during the call
    unsafe {
        let found = LPARAM(&raw mut found as isize);
        let _ = EnumThreadWindows(GetCurrentThreadId(), Some(on_window), found);
    }
    found
}

/// Blocks. The text says what went wrong.
pub fn start_service() -> Result<(), String> {
    // SAFETY: a valid handle
    if open_service(SERVICE_START).and_then(|service| unsafe { StartServiceW(*service, None) }).is_ok() {
        return Ok(());
    }
    match run_elevated("sc.exe", &format!("start {}", tapline_ipc::edition::PRODUCT)) {
        Ok(0) => Ok(()),
        Ok(code) if code == ERROR_SERVICE_ALREADY_RUNNING.0 => Ok(()),
        Ok(code) if code == ERROR_SERVICE_DOES_NOT_EXIST.0 => {
            Err("The Tapline service is not installed".into())
        }
        Ok(code) if code == ERROR_SERVICE_DISABLED.0 => {
            Err("The Tapline service is disabled in Windows Services".into())
        }
        Ok(code) => Err(format!("The service did not start (error {code})")),
        Err(e) if is_cancelled(&e) => Err("Starting the service needs your permission".into()),
        Err(e) => Err(e.to_string()),
    }
}

/// Blocks. Windows then treats the connected networks as private.
pub fn make_network_private() {
    let command = "Get-NetConnectionProfile | Where-Object NetworkCategory -eq 'Public' | Set-NetConnectionProfile -NetworkCategory Private";
    let args = format!("-NoProfile -WindowStyle Hidden -Command \"{command}\"");
    if let Err(e) = run_elevated("powershell.exe", &args) {
        log::warn!("the network stays public: {e}");
    }
}

/// Of a program or DLL.
pub fn file_version(file: &Path) -> Option<String> {
    let name: Vec<u16> = file.as_os_str().encode_wide().chain([0]).collect();
    let name = PCWSTR(name.as_ptr());
    let mut found = std::ptr::null_mut();
    let mut size = 0;
    // SAFETY: the buffer has the size Windows asked for; `found` points into it.
    unsafe {
        let mut data = vec![0u8; GetFileVersionInfoSizeW(name, None) as usize];
        if data.is_empty() {
            return None;
        }
        GetFileVersionInfoW(name, None, data.len() as u32, data.as_mut_ptr().cast()).ok()?;
        if !VerQueryValueW(data.as_ptr().cast(), w!(r"\"), &mut found, &mut size).as_bool()
            || (size as usize) < size_of::<VS_FIXEDFILEINFO>()
        {
            return None;
        }
        let info = found.cast::<VS_FIXEDFILEINFO>().read_unaligned();
        let (high, low) = (info.dwFileVersionMS, info.dwFileVersionLS);
        Some(format!("{}.{}.{}", high >> 16, high & 0xFFFF, low >> 16))
    }
}

pub fn is_running(program: &str) -> bool {
    let mut entry = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
    // SAFETY: the size of the entry is set; the handle is closed once.
    unsafe {
        let Ok(list) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return false };
        let mut next = Process32FirstW(list, &mut entry);
        let mut is_found = false;
        while next.is_ok() && !is_found {
            let len = entry.szExeFile.iter().position(|c| *c == 0).unwrap_or(entry.szExeFile.len());
            is_found = String::from_utf16_lossy(&entry.szExeFile[..len]).eq_ignore_ascii_case(program);
            next = Process32NextW(list, &mut entry);
        }
        let _ = CloseHandle(list);
        is_found
    }
}

/// The folder of the installed OBS Studio.
pub fn find_obs() -> Option<PathBuf> {
    let from_registry = |view| {
        let mut path = [0u16; 512];
        let mut size = size_of_val(&path) as u32;
        // SAFETY: the size of the buffer is given.
        let result = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                w!(r"SOFTWARE\OBS Studio"),
                None,
                RRF_RT_REG_SZ | view,
                None,
                Some(path.as_mut_ptr().cast()),
                Some(&mut size),
            )
        };
        let len = path.iter().position(|c| *c == 0)?;
        result.is_ok().then(|| PathBuf::from(String::from_utf16_lossy(&path[..len])))
    };
    let usual = std::env::var_os("ProgramFiles").map(|dir| Path::new(&dir).join("obs-studio"));
    [from_registry(RRF_SUBKEY_WOW6464KEY), from_registry(RRF_SUBKEY_WOW6432KEY), usual]
        .into_iter()
        .flatten()
        .find(|dir| dir.is_dir())
}

/// True for the first copy of the app. A later one asks the first to show its window, if it `shows`; with
/// `is_video`: on the page "Video". `on_show` gets that, too.
pub fn is_first_copy(shows: bool, is_video: bool, on_show: impl Fn(bool) + Send + 'static) -> io::Result<bool> {
    // SAFETY: the handle lives as long as the process: in the thread, or closed at its end.
    unsafe {
        // (every version of Tapline has this name; a build for tests runs beside it)
        let is_test = tapline_ipc::edition::IS_TEST;
        let product = if is_test { tapline_ipc::edition::PRODUCT } else { "Tapline" };
        let name = HSTRING::from(format!(r"Local\{product}.App.Show"));
        let event = CreateEventW(None, false, false, &name)?;
        let is_first = GetLastError() != ERROR_ALREADY_EXISTS;
        let video = CreateEventW(None, false, false, &HSTRING::from(format!(r"Local\{product}.App.Video")))?;
        if !is_first {
            if shows {
                // (its window may come to the front in our place)
                let _ = AllowSetForegroundWindow(ASFW_ANY);
                SetEvent(if is_video { video } else { event })?;
            }
            return Ok(false);
        }
        let events = [event.0 as usize, video.0 as usize];
        std::thread::spawn(move || {
            let events = events.map(|event| HANDLE(event as *mut c_void));
            loop {
                let which = WaitForMultipleObjects(&events, false, INFINITE).0.wrapping_sub(WAIT_OBJECT_0.0);
                if which >= events.len() as u32 {
                    break;
                }
                on_show(which == 1);
            }
        });
    }
    Ok(true)
}

/// Shows an error when there is no window yet.
pub fn show_error(text: &str) {
    // SAFETY: the strings live until the call returns.
    unsafe { MessageBoxW(None, &HSTRING::from(text), w!("Tapline"), MB_OK | MB_ICONERROR) };
}
