//! The video program, `Tapline.exe --video`: it shows the screen of a phone and the videos of apps, see
//! docs/VIDEO.md. The service asks the app to start it, as it has no windows itself. It ends with its
//! pipe, or with the app.

use crate::app_settings::AppSettings;
use crate::appearance::Appearance;
use crate::{data_dir, desktop, ui, views};
use serde_json::Value;
use std::error::Error;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime};
use tapline_ipc::edition::{IS_TEST, PRODUCT};
use tapline_screen::monitors::{Monitor, find_chosen, monitors};
use tapline_screen::overlay;
use tapline_screen::place::{Corner, Look, size_of};
use tapline_screen::window::Desk;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, SetInformationJobObject,
};
use windows::Win32::System::Threading::CREATE_NO_WINDOW;

pub const OPTION: &str = "--video";
/// As the settings have them, in the order of the page.
const CORNERS: [(&str, Corner); 5] = [
    ("top-left", Corner::TopLeft),
    ("top-right", Corner::TopRight),
    ("bottom-left", Corner::BottomLeft),
    ("bottom-right", Corner::BottomRight),
    ("centre", Corner::Centre),
];

fn settings_file() -> PathBuf {
    data_dir(PRODUCT).join("app.json")
}

/// Those of the theme: over a picture they are translucent, as in Porchlight.
fn colors(settings: &AppSettings, is_windows_dark: bool) -> overlay::Colors {
    let colors = Appearance::new(settings).colors(is_windows_dark);
    let plain = |color: slint::Color| u32::from_be_bytes([0, color.red(), color.green(), color.blue()]);
    let (back, hot, pressed) = (plain(colors.card), plain(colors.control_line), plain(colors.line));
    let (thin, thick) = if colors.dark { (0.55, 0.9) } else { (0.88, 1.) };
    overlay::Colors {
        is_dark: colors.dark,
        back: (back, thin),
        hot: (hot, thick),
        pressed: (pressed, 1.),
        text: plain(colors.text),
        accent: plain(colors.accent),
        on_accent: plain(colors.on_accent),
    }
}

pub fn look(settings: &AppSettings, is_windows_dark: bool) -> Look {
    let corner = CORNERS.iter().find(|(name, _)| *name == settings.text("videoCorner"));
    Look {
        monitor: settings.text("videoScreen").into(),
        corner: corner.map_or(Corner::BottomRight, |(_, corner)| *corner),
        size: settings.number("videoSize").clamp(10., 100.) / 100.,
        is_on_top: settings.is_on("videoOnTop"),
        is_full: settings.is_on("videoFullScreen"),
        is_hidden: settings.is_on("videoObsOnly"),
        colors: colors(settings, is_windows_dark),
    }
}

/// The last look, and the time of the file it's from.
type Known = Option<((SystemTime, bool), Look)>;

/// The settings as the file has them; the app changes it while a video is shown.
fn current_look() -> Look {
    static LAST: Mutex<Known> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(PoisonError::into_inner);
    look_of(settings_file(), desktop::is_dark(), &mut last)
}

fn look_of(file: PathBuf, is_dark: bool, last: &mut Known) -> Look {
    let time = std::fs::metadata(&file).and_then(|data| data.modified()).ok();
    match (&*last, time) {
        (Some((known, look)), Some(time)) if *known == (time, is_dark) => look.clone(),
        (Some((_, look)), None) => look.clone(),
        (_, time) => {
            // A file that can't be read isn't one without settings: the window would show itself to somebody
            // who wants none. Until it can be read, nothing is known by it.
            let mut settings = AppSettings::read_all(file.clone());
            for _ in 0..if last.is_some() { 0 } else { 10 } {
                if settings.is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
                settings = AppSettings::read_all(file.clone());
            }
            let Some(settings) = settings else {
                let before = last.as_ref().map(|(_, look)| look.clone());
                return before.unwrap_or_else(|| look(&AppSettings::read(file), is_dark));
            };
            let look = look(&settings, is_dark);
            *last = Some(((time.unwrap_or(SystemTime::UNIX_EPOCH), is_dark), look.clone()));
            look
        }
    }
}

/// What the window has from the app.
struct Settings;

impl Desk for Settings {
    fn look(&self) -> Look {
        current_look()
    }

    /// The app that runs shows its page.
    fn open_settings(&self) {
        let result = std::env::current_exe().and_then(|app| {
            Command::new(app).args(["--page", "video"]).creation_flags(CREATE_NO_WINDOW.0).spawn()
        });
        if let Err(e) = result {
            log::warn!("the settings can't be opened: {e}");
        }
    }
}

/// `Tapline.exe --video PIPE SERVICE`, with the id of the process of the service.
pub fn run(args: &[String]) -> Result<(), Box<dyn Error>> {
    let [pipe, service] = args else { return Err("--video is for Tapline itself".into()) };
    let test_server = if IS_TEST { std::env::var("TAPLINE_TEST_SERVER").ok() } else { None };
    Ok(tapline_video::process::run(pipe, service.parse()?, Arc::new(Settings), test_server)?)
}

/// Everything in it ends with this process, however that ends.
fn job() -> windows::core::Result<HANDLE> {
    static JOB: OnceLock<usize> = OnceLock::new();
    if let Some(job) = JOB.get() {
        return Ok(HANDLE(*job as *mut _));
    }
    // SAFETY: the structure has the size that is told; the handle stays open until this process ends
    let job = unsafe {
        let job = CreateJobObjectW(None, None)?;
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of_val(&limits) as u32,
        )?;
        job
    };
    Ok(HANDLE(*JOB.get_or_init(|| job.0 as usize) as *mut _))
}

/// The service needs it.
pub fn start(params: &Value) -> Result<(), Box<dyn Error>> {
    let pipe = params["pipe"].as_str().unwrap_or_default();
    let is_ours = pipe
        .strip_prefix(&format!("{PRODUCT}-video-"))
        .is_some_and(|random| random.len() == 32 && random.bytes().all(|letter| letter.is_ascii_hexdigit()));
    let service = params["process"].as_u64().and_then(|id| u32::try_from(id).ok());
    let (true, Some(service)) = (is_ours, service) else {
        return Err("the service asks for something odd".into());
    };
    let mut child = Command::new(std::env::current_exe()?)
        .args([OPTION, pipe, &service.to_string()])
        .creation_flags(CREATE_NO_WINDOW.0)
        .spawn()?;
    // SAFETY: both handles are open
    let in_job =
        job().and_then(|job| unsafe { AssignProcessToJobObject(job, HANDLE(child.as_raw_handle())) });
    if let Err(e) = in_job {
        // (without it: it still ends with its pipe, which the service closes when the app is gone)
        log::warn!("the video program may stay for a moment after the app: {e}");
    }
    std::thread::spawn(move || {
        if let Ok(status) = child.wait()
            && !status.success()
        {
            log::warn!("the video program has ended: {status}");
        }
    });
    Ok(())
}

/// One to choose.
#[derive(Clone, Debug, PartialEq)]
pub struct Screen {
    /// empty: the main one, whichever it is
    pub id: String,
    /// for while it's off
    pub name: String,
    label: String,
}

impl Screen {
    fn new(index: usize, monitor: &Monitor) -> Self {
        let (width, height) = size_of(&monitor.area);
        let size = format!("{width} × {height}");
        let name = if monitor.name.is_empty() { size.clone() } else { format!("{}, {size}", monitor.name) };
        let main = if monitor.is_main { " (primary)" } else { "" };
        Self { id: monitor.id.clone(), label: format!("{} - {name}{main}", index + 1), name }
    }
}

/// The screens to choose from, the main one first.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Screens {
    list: Vec<Screen>,
    chosen: usize,
    is_missing: bool,
}

impl Screens {
    fn new(monitors: &[Monitor], id: &str, name: &str) -> Self {
        let mut list =
            vec![Screen { id: String::new(), name: String::new(), label: "Primary Monitor".into() }];
        let known = monitors.iter().enumerate().filter(|(_, monitor)| !monitor.id.is_empty());
        list.extend(known.map(|(index, monitor)| Screen::new(index, monitor)));
        let found = if id.is_empty() {
            Some(0)
        } else {
            let id = find_chosen(monitors, id).map(|index| monitors[index].id.as_str());
            id.and_then(|id| list.iter().position(|screen| screen.id == id))
        };
        // (it stays chosen while it's off, until somebody takes another one)
        let chosen = found.unwrap_or_else(|| {
            let name = if name.is_empty() { "Your Chosen Monitor" } else { name };
            let label = format!("{name} (not connected)");
            list.push(Screen { id: id.into(), name: name.into(), label });
            list.len() - 1
        });
        Self { list, chosen, is_missing: found.is_none() }
    }

    pub fn now(settings: &AppSettings) -> Self {
        Self::new(&monitors(), settings.text("videoScreen"), settings.text("videoScreenName"))
    }

    pub fn get(&self, index: usize) -> Option<&Screen> {
        self.list.get(index)
    }
}

pub fn corner(index: usize) -> Option<&'static str> {
    CORNERS.get(index).map(|(name, _)| *name)
}

/// `service`: its settings for videos.
pub fn view(settings: &AppSettings, screens: &Screens, service: &Value) -> ui::VideoSettings {
    let look = look(settings, false);
    ui::VideoSettings {
        enabled: service["enabled"] == true,
        screens: views::strings(screens.list.iter().map(|screen| screen.label.clone())),
        screen: screens.chosen as i32,
        screen_missing: screens.is_missing,
        corner: CORNERS.iter().position(|(_, corner)| *corner == look.corner).unwrap_or(0) as i32,
        size: (look.size * 100.) as f32,
        on_top: look.is_on_top,
        full_screen: look.is_full,
        obs_only: look.is_hidden,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use windows::Win32::Foundation::RECT;

    #[test]
    fn settings_of_the_window() {
        let mut settings = AppSettings::read(PathBuf::from("none"));
        let look_now = look(&settings, true);
        assert_eq!(
            (look_now.corner, look_now.is_on_top, look_now.is_full),
            (Corner::BottomRight, true, false)
        );
        assert!((look_now.size - 1. / 3.).abs() < 0.01);
        settings.set("videoCorner", "centre");
        settings.set("videoSize", 1000);
        assert_eq!((look(&settings, true).corner, look(&settings, true).size), (Corner::Centre, 1.));
        settings.set("videoCorner", 7);
        assert_eq!(look(&settings, true).corner, Corner::BottomRight);
    }

    #[test]
    fn a_file_that_cant_be_read_changes_nothing() {
        use std::os::windows::fs::OpenOptionsExt;
        let file = std::env::temp_dir().join(format!("tapline-look-{}.json", std::process::id()));
        std::fs::write(&file, r#"{"videoObsOnly":true}"#).unwrap();
        let mut last = None;
        assert!(look_of(file.clone(), true, &mut last).is_hidden);

        // somebody has it for themselves, and it's a newer one
        let ours = std::fs::File::options().write(true).share_mode(0).open(&file).unwrap();
        ours.set_modified(SystemTime::now() + Duration::from_secs(5)).unwrap();
        assert!(look_of(file.clone(), true, &mut last).is_hidden);
        // even at the start, if it isn't for long
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            drop(ours);
        });
        assert!(look_of(file.clone(), true, &mut None).is_hidden);
        release.join().unwrap();

        std::fs::write(&file, r#"{"videoObsOnly":false}"#).unwrap();
        assert!(!look_of(file.clone(), true, &mut last).is_hidden);
        std::fs::remove_file(&file).unwrap();
        assert!(!look_of(file, true, &mut None).is_hidden);
    }

    #[test]
    fn screens() {
        let monitor = |id: &str, name: &str| Monitor {
            id: id.into(),
            name: name.into(),
            area: RECT { left: 0, top: 0, right: 1920, bottom: 1080 },
            work: RECT::default(),
            dpi: 96,
            is_main: id == "a",
        };
        let list = [monitor("a", "Dell"), monitor("b", ""), monitor("", "?")];
        let screens = Screens::new(&list, "b", "old");
        assert_eq!((screens.list.len(), screens.chosen, screens.is_missing), (3, 2, false));
        assert_eq!(screens.get(0).unwrap().label, "Primary Monitor");
        assert_eq!(screens.get(1).unwrap().label, "1 - Dell, 1920 × 1080 (primary)");
        assert_eq!(screens.get(2).unwrap().label, "2 - 1920 × 1080");
        let screens = Screens::new(&list, "c", "TV");
        assert_eq!(screens.get(screens.chosen).unwrap().label, "TV (not connected)");
        // nothing at all for a moment: the choice is still there
        let screens = Screens::new(&[], "b", "TV");
        assert_eq!((screens.get(1).unwrap().id.as_str(), screens.chosen, screens.is_missing), ("b", 1, true));
        assert_eq!(Screens::new(&list, "", "").chosen, 0);
    }

    #[test]
    fn starts_nothing_else() {
        for pipe in ["", "Tapline-video-1", r"Tapline-video-..\..\00000000000000000000000000"] {
            assert!(start(&json!({ "pipe": pipe, "process": 4 })).is_err());
        }
    }
}
