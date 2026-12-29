//! The service "TaplineUpdate": installs an update that the Tapline service has downloaded.
//!
//! It runs as LocalSystem and only while it is needed; the Tapline service may start it and nothing more. It copies
//! the files into a folder that only administrators can change, checks them there with the key in this program, and
//! starts a copy of itself, `--apply-update`: that one goes on while the installer replaces the program and
//! both services. Nothing that the Tapline service can write is trusted here, and nothing is written there.

use super::signature::{RELEASE_KEY, SIGNATURE, SUMS, installer_name, verify_release};
use super::{Places, is_newer, parse_version, read_json, unix_time, version_in, write_json};
use crate::logging;
use crate::windows_service::{report, until_stopped};
use serde_json::json;
use std::ffi::{OsStr, OsString, c_void};
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};
use tapline_ipc::edition::{PRODUCT, VERSION};
use windows::Win32::Foundation::{ERROR_SERVICE_ALREADY_RUNNING, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW, SDDL_REVISION_1,
    SE_FILE_OBJECT, SetNamedSecurityInfoW,
};
use windows::Win32::Security::*;
use windows::Win32::Storage::FileSystem::CreateDirectoryW;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::RemoteDesktop::{ProcessIdToSessionId, WTSQueryUserToken};
use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows::Win32::System::Threading::{
    CREATE_BREAKAWAY_FROM_JOB, CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW,
    DETACHED_PROCESS, PROCESS_INFORMATION, STARTUPINFOW,
};
use windows::core::{HSTRING, Owned, PCWSTR, PWSTR, w};
use windows_service::service::{ServiceAccess, ServiceState};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_service::{define_windows_service, service_dispatcher};

const NAME: &str = "TaplineUpdate";
const APP: &str = "Tapline.exe";
/// SYSTEM and administrators change it, users (and the Tapline service) read it.
const ACCESS: PCWSTR = w!("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FRFX;;;BU)");

fn start_service(name: &str) -> io::Result<()> {
    let started = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .and_then(|manager| manager.open_service(name, ServiceAccess::START))
        .and_then(|service| service.start::<&OsStr>(&[]));
    match started {
        Err(windows_service::Error::Winapi(e))
            if e.raw_os_error() == Some(ERROR_SERVICE_ALREADY_RUNNING.0 as i32) =>
        {
            Ok(())
        }
        Err(windows_service::Error::Winapi(e)) => Err(e),
        result => result.map_err(io::Error::other),
    }
}

/// Called by the Tapline service, which has written the request.
pub fn start() -> io::Result<()> {
    start_service(NAME)
}

// --- the folder ---

struct Descriptor(PSECURITY_DESCRIPTOR);

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: allocated by the function that made it, freed once
        unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
    }
}

fn access() -> io::Result<Descriptor> {
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: the result goes to a local
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(ACCESS, SDDL_REVISION_1, &mut descriptor, None)?;
    }
    Ok(Descriptor(descriptor))
}

/// A real file or folder which belongs to SYSTEM or the administrators. Everybody may make folders in
/// ProgramData, and the owner of one can always change who may write there.
fn is_trusted(path: &Path) -> io::Result<bool> {
    // (junctions count as links here)
    if std::fs::symlink_metadata(path)?.file_type().is_symlink() {
        return Ok(false);
    }
    let mut owner = PSID::default();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: the results go to locals; the owner lies in the descriptor, which lives until the end
    unsafe {
        let name = HSTRING::from(path);
        GetNamedSecurityInfoW(
            &name,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            None,
            None,
            &mut descriptor,
        )
        .ok()?;
        let _descriptor = Descriptor(descriptor);
        Ok(IsWellKnownSid(owner, WinLocalSystemSid).as_bool()
            || IsWellKnownSid(owner, WinBuiltinAdministratorsSid).as_bool())
    }
}

fn create_folder(folder: &Path) -> io::Result<()> {
    let access = access()?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: access.0.0,
        bInheritHandle: false.into(),
    };
    // SAFETY: the attributes and the descriptor in them live until the call returns. It fails if there is
    // something by that name (again), so that this is nobody else's folder.
    unsafe { CreateDirectoryW(&HSTRING::from(folder), Some(&attributes)) }.map_err(Into::into)
}

fn remove(path: &Path) -> io::Result<()> {
    if std::fs::symlink_metadata(path)?.file_type().is_dir() {
        std::fs::remove_dir_all(path) // (follows no links)
    } else {
        std::fs::remove_file(path).or_else(|_| std::fs::remove_dir(path))
    }
}

/// Removes everything that somebody else has put there.
fn clean(folder: &Path) -> io::Result<()> {
    for entry in std::fs::read_dir(folder)? {
        let path = entry?.path();
        if !is_trusted(&path)? {
            log::warn!("{} isn't from the updater, removed", path.display());
            remove(&path)?;
        } else if path.is_dir() {
            clean(&path)?;
        }
    }
    Ok(())
}

/// Makes the installer's folder, or a new one if somebody else has made it.
fn prepare_folder(folder: &Path) -> io::Result<()> {
    match is_trusted(folder) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => create_folder(folder),
        Err(e) => Err(e),
        Ok(false) => {
            remove(folder)?;
            create_folder(folder)
        }
        // that of 0.1.x has the usual rights of ProgramData: every user may add files
        Ok(true) => {
            let access = access()?;
            let (mut present, mut defaulted) = (false.into(), false.into());
            let mut list = std::ptr::null_mut();
            // SAFETY: the list lies in the descriptor, which lives until the end
            unsafe {
                GetSecurityDescriptorDacl(access.0, &mut present, &mut list, &mut defaulted)?;
                let what = DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION;
                SetNamedSecurityInfoW(
                    &HSTRING::from(folder),
                    SE_FILE_OBJECT,
                    what,
                    None,
                    None,
                    Some(list),
                    None,
                )
                .ok()?;
            }
            clean(folder)
        }
    }
}

// --- the service ---

define_windows_service!(ffi_main, service_main);

pub fn run() -> windows_service::Result<()> {
    service_dispatcher::start(NAME, ffi_main)
}

fn service_main(_: Vec<OsString>) {
    let handle = match until_stopped(NAME) {
        Ok((handle, _)) => handle,
        Err(_) => return,
    };
    report(handle, ServiceState::Running, 0);
    let places = Places::new();
    // (without the folder there is no place to tell it: the Tapline service sees that nothing happens)
    if prepare_folder(&places.secure).is_ok() {
        logging::init_in(places.secure.clone(), "update", false);
        let request = read_json(&places.request());
        let _ = std::fs::remove_file(places.request());
        let text = |key: &str| request[key].as_str().unwrap_or_default().to_owned();
        let (action, version) = (text("action"), text("version"));
        log::info!("asked for: {action} {version}");
        let result = prepare(&places, RELEASE_KEY, VERSION, &action, &version)
            .and_then(|installer| start_copy(&places, &action, &installer, &version));
        if let Err(error) = result {
            log::error!("nothing is installed: {error}");
            write_result(&places, &action, &version, &error);
        }
    }
    report(handle, ServiceState::Stopped, 0);
}

/// Checks what is asked for; returns the installer to run, in the secure folder.
fn prepare(
    places: &Places,
    key: &str,
    installed: &str,
    action: &str,
    version: &str,
) -> Result<PathBuf, String> {
    if parse_version(version).is_none() {
        return Err("bad request".into());
    }
    let name = installer_name(version);
    match action {
        "install" if !is_newer(version, installed) => {
            Err(format!("version {version} is not newer than {installed}"))
        }
        "install" => {
            // copied first and checked then: the others can still be changed
            let incoming = places.secure.join("incoming");
            let _ = std::fs::remove_dir_all(&incoming);
            std::fs::create_dir(&incoming).map_err(|e| format!("no place for the installer: {e}"))?;
            for name in [&name, SUMS, SIGNATURE] {
                std::fs::copy(places.pending().join(name), incoming.join(name))
                    .map_err(|e| format!("can't copy {name}: {e}"))?;
            }
            if let Err(e) = verify_release(key, &incoming, version) {
                let _ = std::fs::remove_dir_all(&incoming);
                return Err(format!("the check failed: {e}"));
            }
            Ok(incoming.join(name))
        }
        // (was checked when it was installed, and has been there since)
        "rollback" if version_in(&places.previous()).as_deref() == Some(version) => {
            Ok(places.previous().join(name))
        }
        "rollback" => Err(format!("no installer of {version} is kept")),
        _ => Err("bad request".into()),
    }
}

fn start_copy(places: &Places, action: &str, installer: &Path, version: &str) -> Result<(), String> {
    let copy = places.secure.join("apply.exe");
    std::env::current_exe()
        .and_then(|program| std::fs::copy(program, &copy))
        .map_err(|e| format!("can't copy the updater: {e}"))?;
    Command::new(&copy)
        .args([OsStr::new("--apply-update"), OsStr::new(action), installer.as_os_str(), OsStr::new(version)])
        .current_dir(&places.secure)
        .creation_flags((DETACHED_PROCESS | CREATE_BREAKAWAY_FROM_JOB).0)
        .spawn()
        .map(drop)
        .map_err(|e| format!("can't start the updater: {e}"))
}

/// In the errors of an installer whose programs don't run here.
const NOT_WORKING: &str = "this version doesn't work on this PC";

fn write_result(places: &Places, action: &str, version: &str, error: &str) {
    let result = json!({
        "time": unix_time(),
        "action": action,
        "version": version,
        "ok": error.is_empty(),
        "failedVersion": if error.is_empty() || action != "install" { "" } else { version },
        "error": error,
        "didNotStart": error.starts_with(NOT_WORKING),
    });
    if let Err(e) = write_json(&places.result(), &result) {
        log::error!("can't write the result: {e}");
    }
}

// --- the copy, which installs ---

/// Keeps the installer as that of the current version, and the one before to go back to.
fn keep_installers(places: &Places, action: &str, installer: &Path) -> io::Result<()> {
    let (current, previous) = (places.current(), places.previous());
    let remove = |folder: &Path| if folder.exists() { std::fs::remove_dir_all(folder) } else { Ok(()) };
    if action == "rollback" {
        remove(&current)?;
        return std::fs::rename(previous, current);
    }
    remove(&previous)?;
    if current.exists() {
        std::fs::rename(&current, previous)?;
    }
    std::fs::create_dir(&current)?;
    std::fs::rename(installer, current.join(installer.file_name().unwrap_or_default()))?;
    remove(&places.secure.join("incoming"))
}

/// The installer in a folder of the updater: a Setup.exe, or the MSI that has brought 0.1.x here.
fn kept_installer(folder: &Path) -> Option<PathBuf> {
    std::fs::read_dir(folder).ok()?.flatten().map(|entry| entry.path()).find(|file| {
        let name = file.file_name().and_then(OsStr::to_str).unwrap_or_default();
        name.starts_with("Tapline-") && (name.ends_with("-x64-setup.exe") || name.ends_with("-x64.msi"))
    })
}

/// A DLL which OBS has loaded can't be replaced, but it can get another name: OBS keeps it until it ends.
struct MovedPlugin(Vec<(PathBuf, PathBuf)>);

impl MovedPlugin {
    fn new(plugin: &Path) -> Self {
        let mut moved = Vec::new();
        for folder in [plugin.to_owned(), plugin.join(r"bin\64bit")] {
            for old in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
                if old.path().extension() == Some(OsStr::new("old")) {
                    let _ = std::fs::remove_file(old.path()); // (an OBS may still have it)
                }
            }
            let dll = folder.join("tapline-airplay.dll");
            let time = UNIX_EPOCH.elapsed().unwrap_or_default().as_millis();
            let aside = folder.join(format!("tapline-airplay.{time}.old"));
            if dll.exists() && std::fs::rename(&dll, &aside).is_ok() {
                moved.push((dll, aside));
            }
        }
        Self(moved)
    }
}

impl Drop for MovedPlugin {
    /// If the installation has failed, the plugin comes back.
    fn drop(&mut self) {
        for (dll, aside) in &self.0 {
            let _ = if dll.exists() { std::fs::remove_file(aside) } else { std::fs::rename(aside, dll) };
        }
    }
}

/// The sessions of the users whose app runs: the installer ends it.
fn sessions_with_app() -> Vec<u32> {
    let mut sessions = Vec::new();
    let mut entry = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
    // SAFETY: the size of the entry is set; the results go to locals; the handle is closed by its owner
    unsafe {
        let Ok(list) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return sessions };
        let list = Owned::new(list);
        let mut next = Process32FirstW(*list, &mut entry);
        while next.is_ok() {
            let length = entry.szExeFile.iter().position(|c| *c == 0).unwrap_or(entry.szExeFile.len());
            let mut session = 0;
            if String::from_utf16_lossy(&entry.szExeFile[..length]).eq_ignore_ascii_case(APP)
                && ProcessIdToSessionId(entry.th32ProcessID, &mut session).is_ok()
                && !sessions.contains(&session)
            {
                sessions.push(session);
            }
            next = Process32NextW(*list, &mut entry);
        }
    }
    sessions
}

/// The folder of the installed Tapline.
fn install_folder() -> Option<PathBuf> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT).ok()?;
    let service = manager.open_service(PRODUCT, ServiceAccess::QUERY_CONFIG).ok()?;
    let program = service.query_config().ok()?.executable_path;
    let program = program.to_string_lossy().trim_matches('"').to_owned();
    Path::new(&program).parent().map(Path::to_owned)
}

/// Starts the app in the tray, as the user of that session.
fn start_app(app: &Path, session: u32) -> windows::core::Result<()> {
    let mut command: Vec<u16> = OsStr::new("\"").encode_wide().chain(app.as_os_str().encode_wide()).collect();
    command.extend("\" --tray\0".encode_utf16());
    let desktop = HSTRING::from(r"winsta0\default");
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        lpDesktop: PWSTR(desktop.as_ptr().cast_mut()),
        ..Default::default()
    };
    let mut process = PROCESS_INFORMATION::default();
    // SAFETY: the strings and structures live until the call returns; the token and the handles of the process
    // are closed by their owners, the environment is freed once
    unsafe {
        let mut token = Default::default();
        WTSQueryUserToken(session, &mut token)?;
        let token = Owned::new(token);
        let mut environment: *mut c_void = std::ptr::null_mut();
        CreateEnvironmentBlock(&mut environment, Some(*token), false)?;
        let result = CreateProcessAsUserW(
            Some(*token),
            &HSTRING::from(app),
            Some(PWSTR(command.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_UNICODE_ENVIRONMENT,
            Some(environment),
            None,
            &startup,
            &mut process,
        );
        let _ = DestroyEnvironmentBlock(environment);
        result?;
        drop((Owned::new(process.hProcess), Owned::new(process.hThread)));
    }
    Ok(())
}

/// `--apply-update ACTION INSTALLER VERSION`, run by [`service_main`] from the secure folder.
pub fn apply(action: &str, installer: &str, version: &str) -> bool {
    let places = Places::new();
    logging::init_in(places.secure.clone(), "update", false);
    log::info!("{action} of {version}");
    // (the service that has started this ends first)
    std::thread::sleep(Duration::from_secs(2));
    let sessions = sessions_with_app();
    let error = {
        let plugin = crate::paths::program_data().join(r"obs-studio\plugins\tapline-airplay");
        let _moved = MovedPlugin::new(&plugin);
        run_installer(&places, Path::new(installer))
    };
    match &error {
        Ok(()) => log::info!("{version} is installed"),
        Err(e) => log::error!("{e}"),
    }
    // The Setup.exe removes an MSI version before it installs its own files: if it fails after that, the version
    // from before comes back.
    if error.is_err() && install_folder().is_none_or(|folder| !folder.join(APP).exists()) {
        match kept_installer(&places.current()) {
            Some(kept) => {
                log::info!("nothing is installed any more, back to {}", kept.display());
                if let Err(e) = run_installer(&places, &kept) {
                    log::error!("{e}");
                }
            }
            None => log::error!("nothing is installed any more, and no installer is kept"),
        }
    }
    if error.is_ok()
        && let Err(e) = keep_installers(&places, action, Path::new(installer))
    {
        log::warn!("the installers can't be kept: {e}");
    }
    write_result(&places, action, version, error.as_ref().err().map_or("", String::as_str));
    // (after an installation that failed it may have stayed as it was: stopped)
    if let Err(e) = start_service(PRODUCT) {
        log::error!("the Tapline service doesn't start: {e}");
    }
    let app = install_folder().map(|folder| folder.join(APP)).filter(|app| app.exists());
    for session in sessions {
        let result = app.as_ref().map(|app| start_app(app, session));
        log::info!("the app of session {session}: {result:?}");
    }
    error.is_ok()
}

fn system_folder() -> PathBuf {
    let mut name = [0; 260];
    // SAFETY: the name goes to a local, whose size the call knows
    let length = unsafe { GetSystemDirectoryW(Some(&mut name)) } as usize;
    OsString::from_wide(&name[..length.min(name.len())]).into()
}

fn run_installer(places: &Places, installer: &Path) -> Result<(), String> {
    let is_msi = installer.extension() == Some(OsStr::new("msi"));
    let log = places.secure.join(if is_msi { "msi.log" } else { "setup.log" });
    let mut command = if is_msi {
        let mut msiexec = Command::new(system_folder().join("msiexec.exe"));
        msiexec.raw_arg(format!("/i \"{}\" /qn /norestart /l*v \"{}\"", installer.display(), log.display()));
        msiexec
    } else {
        let mut setup = Command::new(installer);
        setup.raw_arg(format!("/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /LOG=\"{}\"", log.display()));
        setup
    };
    let status = command
        .current_dir(&places.secure)
        .creation_flags(CREATE_NO_WINDOW.0)
        .status()
        .map_err(|e| format!("the installer doesn't start: {e}"))?;
    const RESTART_NEEDED: i32 = 3010; // (says msiexec)
    if status.success() || is_msi && status.code() == Some(RESTART_NEEDED) {
        return Ok(());
    }
    // (says Setup.exe before it has changed anything, and afterwards, see Tapline.iss)
    const NOT_HERE: [i32; 2] = [7, 20];
    if !is_msi && status.code().is_some_and(|code| NOT_HERE.contains(&code)) {
        return Err(format!(
            "{NOT_WORKING}, so the one from before stays. Maybe an antivirus program has \
             blocked it, see its history or {}",
            log.display()
        ));
    }
    Err(format!("the installer failed ({}), see {}", status.code().unwrap_or(-1), log.display()))
}

#[cfg(test)]
mod tests {
    use super::super::signature::tests::make_release;
    use super::*;

    struct Temp(PathBuf);

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp(name: &str) -> (Temp, Places) {
        let folder = std::env::temp_dir().join(format!("tapline-installer-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(folder.join("secure")).unwrap();
        let places = Places { folder: folder.join("updates"), secure: folder.join("secure") };
        (Temp(folder), places)
    }

    #[test]
    fn takes_only_what_is_signed_and_newer() {
        let (_temp, places) = temp("prepare");
        let key = make_release(&places.pending(), "1.1.0");
        let ask = |action, version| prepare(&places, &key, "1.0.0", action, version);
        assert!(ask("install", "1.1.0").unwrap().starts_with(&places.secure));
        for (action, version, why) in [
            ("install", "1.0.0", "not newer"),
            ("install", "0.9", "not newer"),
            ("install", "1.2.0", "can't copy"),
            ("install", r"..\..\1", "bad"),
            ("rollback", "1.0.0", "is kept"),
            ("other", "1.1.0", "bad"),
        ] {
            assert!(ask(action, version).unwrap_err().contains(why), "{action} {version}");
        }
        std::fs::write(places.pending().join(installer_name("1.1.0")), "changed").unwrap();
        assert!(ask("install", "1.1.0").unwrap_err().contains("checksum"));
        assert!(!places.secure.join("incoming").exists());
    }

    #[test]
    fn finds_what_0_1_x_has_kept() {
        let (_temp, places) = temp("msi");
        assert_eq!(kept_installer(&places.current()), None);
        std::fs::create_dir_all(places.current()).unwrap();
        std::fs::write(places.current().join("notes.txt"), "").unwrap();
        assert_eq!(kept_installer(&places.current()), None);
        let msi = places.current().join("Tapline-0.3.1-x64.msi");
        std::fs::write(&msi, "").unwrap();
        assert_eq!(kept_installer(&places.current()), Some(msi));
        // (that one can't be rolled back to)
        assert_eq!(version_in(&places.current()), None);
    }

    #[test]
    fn keeps_the_one_before() {
        let (_temp, places) = temp("keep");
        let key = make_release(&places.pending(), "1.1.0");
        let install = |installed: &str, version: &str| {
            let _ = std::fs::remove_dir_all(places.pending());
            make_release(&places.pending(), version);
            let installer = prepare(&places, &key, installed, "install", version).unwrap();
            keep_installers(&places, "install", &installer).unwrap();
        };
        install("1.0.0", "1.1.0");
        assert_eq!(version_in(&places.previous()), None);
        install("1.1.0", "1.2.0");
        install("1.2.0", "1.3.0");
        assert_eq!(version_in(&places.previous()).unwrap(), "1.2.0");
        assert_eq!(version_in(&places.current()).unwrap(), "1.3.0");
        let installer = prepare(&places, &key, "1.3.0", "rollback", "1.2.0").unwrap();
        keep_installers(&places, "rollback", &installer).unwrap();
        assert_eq!(version_in(&places.current()).unwrap(), "1.2.0");
        assert_eq!(version_in(&places.previous()), None);
        // to a beta, to the next one, and back
        install("1.2.0", "1.4.0-beta.1");
        install("1.4.0-beta.1", "1.4.0-beta.2");
        assert_eq!(version_in(&places.previous()).unwrap(), "1.4.0-beta.1");
        assert!(prepare(&places, &key, "1.4.0-beta.2", "rollback", "1.4.0-beta.1").is_ok());
        install("1.4.0-beta.2", "1.4.0");
        make_release(&places.pending(), "1.4.0-beta.3");
        let late = prepare(&places, &key, "1.4.0", "install", "1.4.0-beta.3");
        assert!(late.unwrap_err().contains("not newer"));
    }

    #[test]
    fn folders_of_others_are_not_trusted() {
        let (temp, _) = temp("folder");
        let folder = temp.0.join("mine");
        create_folder(&folder).unwrap();
        // there is one already
        assert!(create_folder(&folder).is_err());
        assert!(is_trusted(Path::new(&std::env::var("ProgramData").unwrap())).unwrap());
        assert_eq!(is_trusted(&temp.0.join("none")).unwrap_err().kind(), io::ErrorKind::NotFound);
        // (files made by an administrator with all rights may belong to the group)
        let mine = temp.0.join(r"secure\file");
        std::fs::write(&mine, "").unwrap();
        let is_admin = is_trusted(&mine).unwrap();
        clean(&temp.0.join("secure")).unwrap();
        assert_eq!(mine.exists(), is_admin);
    }

    #[test]
    fn plugin_in_use() {
        let (temp, _) = temp("plugin");
        let dll = temp.0.join("tapline-airplay.dll");
        std::fs::write(&dll, "old").unwrap();
        let moved = MovedPlugin::new(&temp.0);
        assert!(!dll.exists());
        drop(moved);
        assert!(dll.exists());
        let moved = MovedPlugin::new(&temp.0);
        std::fs::write(&dll, "new").unwrap();
        drop(moved);
        assert_eq!(std::fs::read_to_string(&dll).unwrap(), "new");
        assert_eq!(std::fs::read_dir(&temp.0).unwrap().count(), 2); // (and the folder "secure")
    }
}
