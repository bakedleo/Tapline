//! Keys for AirPlay:
//!  - a Windows media session: the keyboard's media keys, the Windows media flyout, the lock screen
//!    and the buttons of a headset reach the sender. It is there while AirPlay plays and a minute
//!    longer, so the keys go back to other apps then;
//!  - Ctrl+Alt+M (mini player), Ctrl+Alt+Up and Down (AirPlay volume);
//!  - if turned on: the keyboard's volume keys change the AirPlay volume while something is received.

use crate::now_playing::NowPlaying;
use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Media::*;
use windows::Storage::Streams::{DataWriter, InMemoryRandomAccessStream, RandomAccessStreamReference};
use windows::Win32::Foundation::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::WinRT::ISystemMediaTransportControlsInterop;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Result, w};

#[derive(Clone, Copy, Debug)]
pub enum Key {
    MiniPlayer,
    VolumeUp,
    VolumeDown,
    Mute,
    Command(&'static str),
    Seek(i64),
}

pub struct Keys {
    window: HWND,
    session: Option<SystemMediaTransportControls>,
    hook: Cell<Option<HHOOK>>,
    was_receiving: Cell<bool>,
    stopped_at: Cell<Option<Instant>>,
    shown_art: RefCell<Option<String>>,
}

thread_local! {
    /// For the functions Windows calls (on the thread of the user interface, as everything here).
    static ON_KEY: Cell<Option<fn(Key)>> = const { Cell::new(None) };
    static TAKES_VOLUME_KEYS: Cell<bool> = const { Cell::new(false) };
}

const HOTKEYS: [(i32, HOT_KEY_MODIFIERS, VIRTUAL_KEY, Key); 3] = [
    (1, MOD_NOREPEAT, VK_M, Key::MiniPlayer),
    (2, HOT_KEY_MODIFIERS(0), VK_UP, Key::VolumeUp),
    (3, HOT_KEY_MODIFIERS(0), VK_DOWN, Key::VolumeDown),
];

fn tell(key: Key) {
    // (later: not inside of the call from Windows)
    if let Some(on_key) = ON_KEY.get() {
        slint::Timer::single_shot(Duration::ZERO, move || on_key(key));
    }
}

unsafe extern "system" fn on_message(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if message == WM_HOTKEY {
        if let Some((.., key)) = HOTKEYS.iter().find(|(id, ..)| *id as usize == wparam.0) {
            tell(*key);
        }
        return LRESULT(0);
    }
    // SAFETY: the parameters are passed on as they came.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

/// Every key passes, except the volume keys while something is received.
unsafe extern "system" fn on_keyboard(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && TAKES_VOLUME_KEYS.get() {
        // SAFETY: Windows passes this structure for the codes from 0 on.
        let vk = unsafe { (*(lparam.0 as *const KBDLLHOOKSTRUCT)).vkCode } as u16;
        let key = match VIRTUAL_KEY(vk) {
            VK_VOLUME_UP => Some(Key::VolumeUp),
            VK_VOLUME_DOWN => Some(Key::VolumeDown),
            VK_VOLUME_MUTE => Some(Key::Mute),
            _ => None,
        };
        if let Some(key) = key {
            if matches!(wparam.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN) {
                tell(key);
            }
            return LRESULT(1);
        }
    }
    // SAFETY: the parameters are passed on as they came.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

fn create_window() -> Result<HWND> {
    // SAFETY: the class has a valid procedure and a static name; it stays for the whole process.
    unsafe {
        let instance = GetModuleHandleW(None)?.into();
        let class = WNDCLASSW {
            lpfnWndProc: Some(on_message),
            hInstance: instance,
            lpszClassName: w!("TaplineRustKeys"),
            ..Default::default()
        };
        RegisterClassW(&class);
        // never shown, but a real window: the media session wants one
        let style = WINDOW_STYLE(0);
        let name = class.lpszClassName;
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            name,
            w!("Tapline"),
            style,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            None,
        )
    }
}

fn create_session(window: HWND, on_key: fn(Key)) -> Result<SystemMediaTransportControls> {
    let interop =
        windows::core::factory::<SystemMediaTransportControls, ISystemMediaTransportControlsInterop>()?;
    // SAFETY: the window is ours and stays.
    let session: SystemMediaTransportControls = unsafe { interop.GetForWindow(window) }?;
    session.SetIsEnabled(false)?;
    session.SetIsPlayEnabled(true)?;
    session.SetIsPauseEnabled(true)?;
    session.SetIsStopEnabled(true)?;
    session.SetIsNextEnabled(true)?;
    session.SetIsPreviousEnabled(true)?;
    // these come on threads of Windows
    let tell = move |key| {
        let _ = slint::invoke_from_event_loop(move || on_key(key));
    };
    session.ButtonPressed(&TypedEventHandler::new(
        move |_, args: windows::core::Ref<SystemMediaTransportControlsButtonPressedEventArgs>| {
            match args.ok()?.Button()? {
                SystemMediaTransportControlsButton::Play => tell(Key::Command("play")),
                // (Stop pauses, too: it doesn't disconnect)
                SystemMediaTransportControlsButton::Pause | SystemMediaTransportControlsButton::Stop => {
                    tell(Key::Command("pause"));
                }
                SystemMediaTransportControlsButton::Next => tell(Key::Command("nextitem")),
                SystemMediaTransportControlsButton::Previous => tell(Key::Command("previtem")),
                _ => {}
            }
            Ok(())
        },
    ))?;
    session.PlaybackPositionChangeRequested(&TypedEventHandler::new(
        move |_, args: windows::core::Ref<PlaybackPositionChangeRequestedEventArgs>| {
            tell(Key::Seek(args.ok()?.RequestedPlaybackPosition()?.duration / 10_000));
            Ok(())
        },
    ))?;
    Ok(session)
}

impl Keys {
    pub fn new(on_key: fn(Key)) -> Result<Self> {
        ON_KEY.set(Some(on_key));
        let window = create_window()?;
        let session =
            create_session(window, on_key).inspect_err(|e| log::warn!("no Windows media session: {e}")).ok();
        Ok(Self {
            window,
            session,
            hook: Cell::default(),
            was_receiving: Cell::default(),
            stopped_at: Cell::default(),
            shown_art: RefCell::default(),
        })
    }

    pub fn configure(&self, hotkeys: bool, volume_keys: bool) {
        // SAFETY: the window and the hook are ours, on this thread.
        unsafe {
            for (id, modifiers, key, _) in HOTKEYS {
                let _ = UnregisterHotKey(Some(self.window), id);
                if hotkeys
                    && let Err(e) =
                        RegisterHotKey(Some(self.window), id, MOD_CONTROL | MOD_ALT | modifiers, key.0.into())
                {
                    log::warn!("hotkey {id}: {e}");
                }
            }
            match (volume_keys, self.hook.get()) {
                (true, None) => {
                    let module = GetModuleHandleW(None).ok().map(Into::into);
                    self.hook.set(SetWindowsHookExW(WH_KEYBOARD_LL, Some(on_keyboard), module, 0).ok());
                }
                (false, Some(hook)) => {
                    let _ = UnhookWindowsHookEx(hook);
                    self.hook.set(None);
                }
                _ => {}
            }
        }
    }

    /// `art`: the cover, once it is there.
    pub fn show(&self, playing: &NowPlaying, is_wanted: bool, art: Option<&[u8]>) {
        TAKES_VOLUME_KEYS.set(playing.receiving);
        if self.was_receiving.replace(playing.receiving) && !playing.receiving {
            self.stopped_at.set(Some(Instant::now()));
        }
        // after a pause, Play brings the music back
        let is_paused = self.stopped_at.get().is_some_and(|at| at.elapsed() < Duration::from_secs(60));
        let is_active = is_wanted && playing.can_control && (playing.receiving || is_paused);
        if let Some(session) = &self.session
            && let Err(e) = self.show_session(session, playing, is_active, art)
        {
            log::warn!("the Windows media session: {e}");
        }
    }

    fn show_session(
        &self,
        session: &SystemMediaTransportControls,
        playing: &NowPlaying,
        is_active: bool,
        art: Option<&[u8]>,
    ) -> Result<()> {
        if session.IsEnabled()? != is_active {
            session.SetIsEnabled(is_active)?;
        }
        if !is_active {
            self.shown_art.take();
            return Ok(());
        }
        session.SetPlaybackStatus(match playing.receiving {
            true => MediaPlaybackStatus::Playing,
            false => MediaPlaybackStatus::Paused,
        })?;
        let title = if playing.title.is_empty() { "AirPlay" } else { &playing.title };
        // (the display flickers when it is set again and again)
        let shown =
            format!("{title}\n{}\n{}\n{}", playing.artist, playing.album, art.map_or("", |_| &playing.art));
        if self.shown_art.borrow().as_ref() != Some(&shown) {
            let display = session.DisplayUpdater()?;
            display.SetType(MediaPlaybackType::Music)?;
            let music = display.MusicProperties()?;
            music.SetTitle(&title.into())?;
            music.SetArtist(&playing.artist.as_str().into())?;
            music.SetAlbumTitle(&playing.album.as_str().into())?;
            match art {
                Some(art) => {
                    let stream = InMemoryRandomAccessStream::new()?;
                    let writer = DataWriter::CreateDataWriter(&stream)?;
                    writer.WriteBytes(art)?;
                    // (in memory: it is done at once)
                    writer.StoreAsync()?.join()?;
                    writer.DetachStream()?;
                    display.SetThumbnail(&RandomAccessStreamReference::CreateFromStream(&stream)?)?;
                }
                None => display.SetThumbnail(None)?,
            }
            display.Update()?;
            self.shown_art.replace(Some(shown));
        }
        if let Some(position) = playing.position_ms(Instant::now()).filter(|_| playing.duration_ms > 0) {
            let time = |ms: i64| TimeSpan { duration: ms * 10_000 };
            let timeline = SystemMediaTransportControlsTimelineProperties::new()?;
            timeline.SetStartTime(time(0))?;
            timeline.SetMinSeekTime(time(0))?;
            timeline.SetEndTime(time(playing.duration_ms))?;
            timeline.SetMaxSeekTime(time(playing.duration_ms))?;
            timeline.SetPosition(time(position))?;
            session.UpdateTimelineProperties(&timeline)?;
        }
        Ok(())
    }
}

impl Drop for Keys {
    fn drop(&mut self) {
        self.configure(false, false);
        // SAFETY: the window is ours, on this thread.
        let _ = unsafe { DestroyWindow(self.window) };
    }
}
