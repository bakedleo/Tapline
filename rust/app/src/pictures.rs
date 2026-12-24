//! `Tapline --pictures FOLDER` (development builds only): pictures of all windows, light and dark, with
//! an example song. The windows are beside the screen meanwhile, and nothing is changed or saved.

use super::{App, Cover, with};
use crate::{tray, ui, views};
use serde_json::json;
use slint::platform::WindowEvent;
use slint::{ComponentHandle, Image, PhysicalPosition, Rgba8Pixel, SharedPixelBuffer, Timer, TimerMode};
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

const PAGES: [&str; 8] = ["overview", "routing", "obs", "receiver", "share", "player", "updates", "advanced"];

fn save(window: &slint::Window, file: &Path) {
    match window.take_snapshot() {
        Ok(picture) => write(&picture, file),
        Err(e) => log::error!("no picture for {}: {e}", file.display()),
    }
}

fn write(picture: &SharedPixelBuffer<Rgba8Pixel>, file: &Path) {
    // a BMP from top to bottom, in the byte order of the picture
    let size = picture.as_bytes().len() as u32;
    let mut data = b"BM".to_vec();
    for number in
        [size + 122, 0, 122, 108, picture.width(), picture.height().wrapping_neg(), 32 << 16 | 1, 3, size]
    {
        data.extend(number.to_le_bytes());
    }
    for number in [2835, 2835, 0, 0, 0xFF, 0xFF00, 0x00FF_0000, 0xFF00_0000, 0x7352_4742u32] {
        data.extend(number.to_le_bytes());
    }
    data.resize(122, 0);
    data.extend(picture.as_bytes());
    if let Err(e) = std::fs::write(file, data) {
        log::error!("{}: {e}", file.display());
    }
}

impl App {
    fn example(&'static self, receiving: bool) {
        let receiver = self.selected.borrow().clone();
        let id = receiver.clone().unwrap_or_default();
        let data = include_bytes!("../ui/assets/Tapline.png").to_vec();
        if let Ok(image) = Image::load_from_data(&data, None) {
            self.covers.borrow_mut().insert(format!("{id}:1"), Some(Rc::new(Cover { data, image })));
        }
        let status = json!({
            "receiver": receiver, "name": "Living room PC", "running": true, "receiving": receiving,
            "canControl": true, "airplay2": true, "seek": "yes", "track": "An example song with a long title that goes on",
            "artist": "Some Artist", "album": "The Album", "senderAddress": "192.168.1.20",
            "senderVolumeDb": -9.0, "durationMs": 243_000, "positionMs": 83_000, "hasArtwork": true,
            "artworkVersion": 1, "connection": "AirPlay 2 | buffered | AAC 44100 Hz | encrypted | PTP",
            "share": { "link": "https://music.apple.com/us/album/1", "lookup": "found", "text": "An example song by Some Artist" },
        });
        self.on_status(status, true);
    }

    fn picture_step(&'static self, step: usize, folder: &Path) -> bool {
        let (dark, step) = (step >= 20, step % 20);
        let name = |what: &str| folder.join(format!("{what}-{}.bmp", if dark { "dark" } else { "light" }));
        match step {
            0 => {
                let windows =
                    [self.main.window(), self.flyout.window(), self.mini.window(), self.popup.window()];
                for (index, window) in windows.into_iter().enumerate() {
                    window.set_position(PhysicalPosition::new(-20_000, 1000 * index as i32));
                }
                self.main.global::<ui::Theme>().invoke_use_dark(dark);
                self.flyout.global::<ui::Theme>().invoke_use_dark(dark);
                self.mini.global::<ui::Theme>().invoke_use_dark(dark);
                self.popup.global::<ui::Theme>().invoke_use_dark(dark);
                self.example(true);
                self.main.global::<ui::State>().set_page(PAGES[0].into());
            }
            1..=8 => {
                save(self.main.window(), &name(PAGES[step - 1]));
                if step < 8 {
                    self.main.global::<ui::State>().set_page(PAGES[step].into());
                }
                self.example(true);
            }
            9 => {
                self.show_look();
                self.fill_popup();
            }
            10 => {
                save(self.flyout.window(), &name("flyout"));
                save(self.mini.window(), &name("mini"));
                save(self.popup.window(), &name("popup"));
                self.example(false);
                self.flyout.set_running(false);
                let mut settings = self.settings.borrow_mut();
                for (key, value) in
                    [("miniBackground", "#203040"), ("miniAccent", "#FFB000"), ("miniText", "#FFFFFF")]
                {
                    settings.set(key, value);
                }
                settings.set("miniBackgroundOpacity", 60);
                for kind in crate::app_settings::OUTLINES {
                    settings.set(&format!("outline_{kind}_width"), 2);
                }
                let (look, _) = views::look(&settings, dark);
                self.mini.set_look(look);
            }
            11 => {
                save(self.flyout.window(), &name("flyout-stopped"));
                save(self.mini.window(), &name("mini-own"));
                self.settings.borrow_mut().reset_look();
                self.save_timer.stop();
                for state in [tray::State::Playing, tray::State::Ready, tray::State::Stopped] {
                    for size in [16, 24, 32] {
                        if let Some(picture) = tray::picture(size, state).to_rgba8() {
                            write(&picture, &folder.join(format!("tray-{state:?}-{size}.bmp")));
                        }
                    }
                }
            }
            19 if dark => return false,
            _ => {}
        }
        true
    }

    pub fn take_pictures(&'static self, folder: PathBuf) {
        let place = |window: &slint::Window, y| window.set_position(PhysicalPosition::new(-20_000, y));
        place(self.main.window(), 0);
        place(self.flyout.window(), 1000);
        place(self.mini.window(), 2000);
        place(self.popup.window(), 3000);
        self.tick.stop();
        self.popup_shows_song.set(true);
        let shown = [self.main.show(), self.flyout.show(), self.mini.show(), self.popup.show()];
        if let Some(e) = shown.into_iter().find_map(Result::err) {
            log::error!("{e}");
        }
        self.show_obs();
        self.load();
        self.main.window().dispatch_event(WindowEvent::WindowActiveChanged(false));
        let step = Cell::new(0);
        // the first answers of the service come before
        Timer::single_shot(Duration::from_secs(2), move || {
            thread_local!(static STEPS: Timer = Timer::default());
            STEPS.with(|timer| {
                timer.start(TimerMode::Repeated, Duration::from_millis(300), move || {
                    with(|app| {
                        if !app.picture_step(step.replace(step.get() + 1), &folder) {
                            let _ = slint::quit_event_loop();
                        }
                    });
                });
            });
        });
    }
}
