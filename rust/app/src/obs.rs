//! OBS Studio and the Tapline AirPlay plugin in it: finds, installs, repairs and removes it.
//!
//! Where OBS looks for plugins (`PLUGIN` is a folder with the DLL and `data`):
//! - OBS 33 and later: `%ProgramData%\obs-studio\plugins\PLUGIN`, a portable one in its own
//!   `plugins\PLUGIN`;
//! - before: `...\PLUGIN\bin\64bit` there, a portable one in `obs-plugins\64bit` and
//!   `data\obs-plugins\PLUGIN`.
//!
//! The shared folder gets both (OBS 33 skips the older one). Only administrators may write there: that is
//! done by a copy of the app with more rights, `Tapline --obs-plugin install|remove`. The folders
//! of portable copies are in a list, to keep the plugin there at the version of the app.

use crate::desktop;
use std::fs::{self, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

const PLUGIN: &str = "tapline-airplay";
const DLL: &str = "tapline-airplay.dll";
/// The first version with the newer folders.
const NEW_FOLDERS: u32 = 33;

/// How a copy with more rights ended.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Outcome {
    Done,
    Failed,
    InUse,
    /// The user didn't allow it.
    Declined,
}

const IN_USE: u32 = 3;

pub struct Plugin {
    /// Where every installed OBS finds it.
    pub shared: PathBuf,
    /// The files which came with the app.
    bundled: PathBuf,
    /// The list of portable copies.
    list: PathBuf,
}

fn major(version: Option<&str>) -> Option<u32> {
    version?.split('.').next()?.parse().ok()
}

pub fn obs_version(folder: &Path) -> Option<String> {
    desktop::file_version(&folder.join(r"bin\64bit\obs64.exe"))
}

/// Tried with this version (or it isn't known).
pub fn is_tested(version: Option<&str>) -> bool {
    major(version).is_none_or(|major| (30..=33).contains(&major))
}

fn is_in_use(file: &Path) -> bool {
    file.exists() && OpenOptions::new().read(true).write(true).share_mode(0).open(file).is_err()
}

fn is_old_dll(file: &Path) -> bool {
    let name = file.file_name().unwrap_or_default().to_string_lossy();
    name.starts_with(PLUGIN) && name.ends_with(".old")
}

fn files_in(folder: &Path) -> io::Result<Vec<PathBuf>> {
    fs::read_dir(folder)?.map(|entry| entry.map(|entry| entry.path())).collect()
}

/// Copies a file. A DLL which OBS has loaded can't be replaced, but it can get another name: OBS keeps it until
/// it ends.
fn replace_file(from: &Path, to: &Path) -> io::Result<()> {
    let folder = to.parent().ok_or(io::ErrorKind::InvalidInput)?;
    fs::create_dir_all(folder)?;
    for old in files_in(folder)?.iter().filter(|file| is_old_dll(file)) {
        let _ = fs::remove_file(old); // (an OBS may still have it)
    }
    match fs::copy(from, to) {
        Err(_) if is_in_use(to) => {
            let time = UNIX_EPOCH.elapsed().unwrap_or_default().as_millis();
            let moved = folder.join(format!("{PLUGIN}.{time}.old"));
            fs::rename(to, &moved)?;
            fs::copy(from, to).map(drop).inspect_err(|_| {
                let _ = fs::rename(&moved, to);
            })
        }
        result => result.map(drop),
    }
}

fn copy_folder(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for file in files_in(from)? {
        let target = to.join(file.file_name().unwrap_or_default());
        if file.is_dir() {
            copy_folder(&file, &target)?;
        } else {
            replace_file(&file, &target)?;
        }
    }
    Ok(())
}

fn has_file_in_use(folder: &Path) -> bool {
    files_in(folder)
        .unwrap_or_default()
        .iter()
        .any(|file| if file.is_dir() { has_file_in_use(file) } else { is_in_use(file) })
}

fn remove_folder(folder: &Path) -> io::Result<()> {
    if folder.exists() { fs::remove_dir_all(folder) } else { Ok(()) }
}

/// The places in a portable copy of OBS.
struct Portable {
    folder: PathBuf,
    plugin: PathBuf,
    old_dll: PathBuf,
    old_data: PathBuf,
}

impl Portable {
    fn new(folder: &Path) -> Self {
        Self {
            folder: folder.into(),
            plugin: folder.join("plugins").join(PLUGIN),
            old_dll: folder.join(r"obs-plugins\64bit").join(DLL),
            old_data: folder.join(r"data\obs-plugins").join(PLUGIN),
        }
    }

    fn is_obs(&self) -> bool {
        self.folder.join(r"bin\64bit\obs64.exe").is_file()
    }

    fn has_new_folders(&self) -> bool {
        major(obs_version(&self.folder).as_deref()).is_none_or(|major| major >= NEW_FOLDERS)
    }

    fn version(&self) -> Option<String> {
        desktop::file_version(&self.plugin.join(DLL)).or_else(|| desktop::file_version(&self.old_dll))
    }

    fn remove_old(&self) -> io::Result<()> {
        if self.old_dll.exists() {
            fs::remove_file(&self.old_dll)?;
        }
        remove_folder(&self.old_data)
    }

    fn install(&self, bundled: &Path) -> io::Result<()> {
        let (dll, data) = (bundled.join(DLL), bundled.join("data"));
        if self.has_new_folders() {
            replace_file(&dll, &self.plugin.join(DLL))?;
            copy_folder(&data, &self.plugin.join("data"))?;
            // (an earlier Tapline put it there; OBS 33 would show it as "Legacy")
            self.remove_old()
        } else {
            replace_file(&dll, &self.old_dll)?;
            copy_folder(&data, &self.old_data)
        }
    }

    fn is_in_use(&self) -> bool {
        has_file_in_use(&self.plugin) || is_in_use(&self.old_dll)
    }

    fn remove(&self) -> io::Result<()> {
        remove_folder(&self.plugin)?;
        self.remove_old()
    }
}

fn is_same_folder(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

impl Plugin {
    pub fn new() -> Self {
        let data = std::env::var_os("ProgramData").unwrap_or_else(|| r"C:\ProgramData".into());
        let app = std::env::current_exe().unwrap_or_default();
        Self {
            shared: Path::new(&data).join(r"obs-studio\plugins").join(PLUGIN),
            bundled: app.with_file_name("obs-plugin").join(PLUGIN),
            list: Path::new(&data).join(tapline_ipc::edition::PRODUCT).join("obs-portable.json"),
        }
    }

    pub fn version(&self) -> Option<String> {
        desktop::file_version(&self.shared.join(DLL))
    }

    /// Of the files which came with the app; none if there are none.
    pub fn bundled_version(&self) -> Option<String> {
        desktop::file_version(&self.bundled.join(DLL))
    }

    /// `--obs-plugin ACTION`: the exit code.
    pub fn run(&self, action: &str) -> u32 {
        let result = match action {
            "install" => copy_folder(&self.bundled, &self.shared),
            // (else half of it would stay)
            "remove" if has_file_in_use(&self.shared) => return IN_USE,
            "remove" => remove_folder(&self.shared),
            // Tapline is being removed
            "remove-portable-all" => {
                for folder in self.portable() {
                    let _ = self.remove_portable(&folder);
                }
                Ok(())
            }
            _ => return 2,
        };
        u32::from(result.inspect_err(|e| log::error!("OBS plugin, {action}: {e}")).is_err())
    }

    /// Does it with the rights of an administrator, for which Windows asks. Blocks.
    pub fn run_elevated(action: &str) -> Outcome {
        let app = std::env::current_exe().unwrap_or_default();
        match desktop::run_elevated(&app.to_string_lossy(), &format!("--obs-plugin {action}")) {
            Ok(0) => Outcome::Done,
            Ok(IN_USE) => Outcome::InUse,
            Ok(_) => Outcome::Failed,
            Err(e) if desktop::is_cancelled(&e) => Outcome::Declined,
            Err(e) => {
                log::error!("OBS plugin, {action}: {e}");
                Outcome::Failed
            }
        }
    }

    /// The folders of the portable copies.
    pub fn portable(&self) -> Vec<String> {
        fs::read(&self.list).ok().and_then(|text| serde_json::from_slice(&text).ok()).unwrap_or_default()
    }

    fn save(&self, list: &[String]) -> io::Result<()> {
        if let Some(folder) = self.list.parent() {
            fs::create_dir_all(folder)?;
        }
        fs::write(&self.list, serde_json::to_vec(list)?)
    }

    pub fn portable_version(folder: &str) -> Option<String> {
        Portable::new(Path::new(folder)).version()
    }

    /// The error is a text for the user.
    pub fn add_portable(&self, folder: &str) -> Result<(), String> {
        let portable = Portable::new(Path::new(folder));
        if !portable.is_obs() {
            return Err(r"That folder doesn't contain bin\64bit\obs64.exe.".into());
        }
        let mut list = self.portable();
        portable
            .install(&self.bundled)
            .and_then(|()| {
                if list.iter().any(|other| is_same_folder(other, folder)) {
                    return Ok(());
                }
                list.push(folder.into());
                self.save(&list)
            })
            .map_err(|e| format!("The files could not be written: {e}"))
    }

    pub fn remove_portable(&self, folder: &str) -> Result<(), String> {
        let portable = Portable::new(Path::new(folder));
        if portable.is_in_use() {
            return Err("This OBS is using the plugin. Close OBS and try again.".into());
        }
        let mut list = self.portable();
        list.retain(|other| !is_same_folder(other, folder));
        portable
            .remove()
            .and_then(|()| self.save(&list))
            .map_err(|e| format!("The files could not be removed: {e}"))
    }

    /// Brings the portable copies to the version of the app, or to the newer folders after OBS itself was updated.
    pub fn update_portable(&self) {
        let Some(version) = self.bundled_version() else { return };
        for folder in self.portable() {
            let portable = Portable::new(Path::new(&folder));
            let is_misplaced = portable.old_dll.exists() && portable.has_new_folders();
            if portable.is_obs()
                && (is_misplaced || portable.version().as_ref() != Some(&version))
                && let Err(e) = portable.install(&self.bundled)
            {
                log::warn!("the plugin in {folder} stays as it is: {e}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Temp(PathBuf);

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write(file: &Path, text: &str) {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, text).unwrap();
    }

    fn setup(name: &str) -> (Temp, Plugin) {
        let temp = Temp(std::env::temp_dir().join(format!("tapline-obs-{name}-{}", std::process::id())));
        let _ = fs::remove_dir_all(&temp.0);
        let at = |path: &str| temp.0.join(path);
        let plugin =
            Plugin { shared: at("shared/tapline-airplay"), bundled: at("app"), list: at("data/list.json") };
        for file in [DLL, r"bin\64bit\tapline-airplay.dll", r"data\locale\en-US.ini"] {
            write(&plugin.bundled.join(file), "new");
        }
        (temp, plugin)
    }

    #[test]
    fn installs_and_removes() {
        let (_temp, plugin) = setup("shared");
        let file = plugin.shared.join(DLL);
        assert_eq!(plugin.run("remove"), 0);
        assert_eq!(plugin.run("install"), 0);
        assert_eq!(fs::read_to_string(plugin.shared.join(r"data\locale\en-US.ini")).unwrap(), "new");

        // OBS runs: the DLL can only be renamed
        fs::write(&file, "old").unwrap();
        let loaded = OpenOptions::new().read(true).share_mode(1 | 4).open(&file).unwrap();
        assert_eq!(plugin.run("remove"), IN_USE);
        assert_eq!(plugin.run("install"), 0);
        assert_eq!(fs::read_to_string(&file).unwrap(), "new");
        let old =
            |plugin: &Plugin| files_in(&plugin.shared).unwrap().iter().filter(|f| is_old_dll(f)).count();
        assert_eq!(old(&plugin), 1);
        drop(loaded);
        assert_eq!(plugin.run("install"), 0);
        assert_eq!(old(&plugin), 0);
        assert_eq!(plugin.run("remove"), 0);
        assert!(!plugin.shared.exists());
        assert_eq!(plugin.run("nonsense"), 2);
    }

    #[test]
    fn portable_copies() {
        let (temp, plugin) = setup("portable");
        let folder = temp.0.join("OBS");
        let name = folder.to_string_lossy().into_owned();
        assert!(plugin.add_portable(&name).unwrap_err().contains("obs64.exe"));
        // a program of version 10: the older folders
        let program = folder.join(r"bin\64bit\obs64.exe");
        fs::create_dir_all(program.parent().unwrap()).unwrap();
        let windows = std::env::var("SystemRoot").unwrap();
        fs::copy(format!(r"{windows}\System32\where.exe"), &program).unwrap();
        plugin.add_portable(&name).unwrap();
        plugin.add_portable(&name.to_uppercase()).unwrap();
        assert_eq!(plugin.portable(), [name.as_str()]);
        let portable = Portable::new(&folder);
        assert!(portable.old_dll.exists() && portable.old_data.join(r"locale\en-US.ini").exists());

        // an unknown version counts as a new one
        write(&program, "newer");
        plugin.add_portable(&name).unwrap();
        assert!(
            portable.plugin.join(DLL).exists() && portable.plugin.join(r"data\locale\en-US.ini").exists()
        );
        assert!(!portable.old_dll.exists() && !portable.old_data.exists());

        let loaded = OpenOptions::new().read(true).share_mode(1).open(portable.plugin.join(DLL)).unwrap();
        assert!(plugin.remove_portable(&name).unwrap_err().contains("Close OBS"));
        drop(loaded);
        assert_eq!(plugin.run("remove-portable-all"), 0);
        assert!(plugin.portable().is_empty() && !portable.plugin.exists() && program.exists());
    }

    #[test]
    fn versions() {
        assert!(is_tested(None) && is_tested(Some("32.0.1")) && is_tested(Some("33.1.0")));
        assert!(!is_tested(Some("29.1.0")) && !is_tested(Some("34.0.0")));
    }
}
