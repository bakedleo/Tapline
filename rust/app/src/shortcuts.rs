//! Shortcuts to Tapline on the taskbar, the desktop and in the user's Start menu get the icon that was picked. The
//! installer's own one in the Start menu is for all users and stays as it is, and so does the icon of the program file.

use crate::appearance::{ICONS, IconStyle};
use crate::tray;
use std::ffi::c_void;
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
    IPersistFile, STGM_READWRITE,
};
use windows::Win32::UI::Shell::{
    FOLDERID_Desktop, FOLDERID_Programs, FOLDERID_RoamingAppData, IShellLinkW, KF_FLAG_DEFAULT, SHCNE_UPDATEITEM,
    SHCNF_PATHW, SHChangeNotify, SHGetKnownFolderPath, ShellLink,
};
use windows::core::{GUID, HSTRING, Interface, PCWSTR};

/// Works on a thread of its own. The icons' files go to `folder`.
pub fn use_icon(icon: &'static IconStyle, folder: PathBuf) {
    static LATEST: AtomicU32 = AtomicU32::new(0);
    static ONE: Mutex<()> = Mutex::new(());
    let turn = LATEST.fetch_add(1, Ordering::SeqCst) + 1;
    std::thread::spawn(move || {
        let _one = ONE.lock();
        // (icons can be picked quickly one after the other)
        if LATEST.load(Ordering::SeqCst) == turn
            && let Err(e) = update(icon, &folder)
        {
            log::warn!("can't give the shortcuts their icon: {e}");
        }
    });
}

fn update(icon: &IconStyle, folder: &Path) -> io::Result<()> {
    let program = std::env::current_exe()?;
    // the default one is in the program
    let wanted = if icon.id == ICONS[0].id {
        program.clone()
    } else {
        // (Windows remembers icons by their path, so each has its own)
        let file = folder.join(format!("{}.ico", icon.id));
        let data = ico(icon);
        if std::fs::read(&file).ok().as_ref() != Some(&data) {
            std::fs::create_dir_all(folder)?;
            std::fs::write(&file, data)?;
        }
        file
    };
    // SAFETY: COM is ended only if it was started here, after the last use
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        for shortcut in shortcuts() {
            match set_icon(&shortcut, &program, &wanted, folder) {
                Ok(true) => {
                    let path = HSTRING::from(shortcut.as_path());
                    SHChangeNotify(SHCNE_UPDATEITEM, SHCNF_PATHW, Some(path.as_ptr().cast::<c_void>()), None);
                }
                Ok(false) => {}
                Err(e) => log::warn!("can't change the icon of a shortcut: {e}"),
            }
        }
        CoUninitialize();
    }
    Ok(())
}

/// Those that may be Tapline's.
fn shortcuts() -> Vec<PathBuf> {
    let pinned = r"Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar";
    let folders = [
        known_folder(&FOLDERID_RoamingAppData).map(|folder| folder.join(pinned)),
        known_folder(&FOLDERID_Desktop),
        known_folder(&FOLDERID_Programs),
    ];
    let is_ours = |path: &PathBuf| {
        let name = path.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
        name.contains("tapline") && name.ends_with(".lnk")
    };
    let files = folders.into_iter().flatten().filter_map(|folder| std::fs::read_dir(folder).ok()).flatten();
    files.flatten().map(|file| file.path()).filter(is_ours).collect()
}

fn known_folder(id: &GUID) -> Option<PathBuf> {
    // SAFETY: the text is Windows' until it is freed, once
    unsafe {
        let text = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
        let path = std::ffi::OsString::from_wide(text.as_wide());
        CoTaskMemFree(Some(text.as_ptr().cast()));
        Some(path.into())
    }
}

/// True if it was changed. A shortcut to another program, or with an icon the user gave it in Windows, stays.
///
/// # Safety
/// COM must have been started on this thread.
unsafe fn set_icon(shortcut: &Path, program: &Path, wanted: &Path, ours: &Path) -> windows::core::Result<bool> {
    let is_same = |a: &str, b: &Path| a.eq_ignore_ascii_case(&b.to_string_lossy());
    let text = |buffer: &[u16]| {
        String::from_utf16_lossy(buffer.split(|unit| *unit == 0).next().unwrap_or_default())
    };
    // SAFETY: the texts outlive the calls, and the buffers go with their sizes
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        let file: IPersistFile = link.cast()?;
        let path = HSTRING::from(shortcut);
        file.Load(PCWSTR(path.as_ptr()), STGM_READWRITE)?;
        let mut buffer = [0u16; 1024];
        link.GetPath(&mut buffer, std::ptr::null_mut(), 0)?;
        if !is_same(&text(&buffer), program) {
            return Ok(false);
        }
        let (mut buffer, mut index) = ([0u16; 1024], 0);
        link.GetIconLocation(&mut buffer, &mut index)?;
        let now = text(&buffer);
        let from_program = now.is_empty() || is_same(&now, program);
        let from_us = Path::new(&now.to_lowercase()).starts_with(ours.to_string_lossy().to_lowercase());
        if !(from_program || from_us) || is_same(&now, wanted) || (from_program && wanted == program) {
            return Ok(false);
        }
        link.SetIconLocation(PCWSTR(HSTRING::from(wanted).as_ptr()), 0)?;
        file.Save(PCWSTR(path.as_ptr()), true)?;
    }
    Ok(true)
}

/// An .ico file: a table, then for each size a bitmap from the bottom up, with an empty mask.
fn ico(icon: &IconStyle) -> Vec<u8> {
    const SIZES: [u32; 8] = [16, 20, 24, 32, 40, 48, 64, 256];
    let bitmaps = SIZES.map(|size| {
        let mut data = Vec::new();
        for value in [40, size, size * 2, 1 | 32 << 16, 0, 0, 0, 0, 0, 0] {
            data.extend(value.to_le_bytes());
        }
        let picture = tray::pixels(icon, size, None);
        for row in picture.as_slice().chunks(size as usize).rev() {
            data.extend(row.iter().flat_map(|pixel| [pixel.b, pixel.g, pixel.r, pixel.a]));
        }
        data.resize(data.len() + (size.div_ceil(32) * 4 * size) as usize, 0);
        data
    });
    let mut file = vec![0, 0, 1, 0, SIZES.len() as u8, 0];
    let mut at = 6 + 16 * SIZES.len();
    for (size, data) in SIZES.iter().zip(&bitmaps) {
        file.extend([*size as u8, *size as u8, 0, 0, 1, 0, 32, 0]); // (256 is written as 0)
        file.extend((data.len() as u32).to_le_bytes());
        file.extend((at as u32).to_le_bytes());
        at += data.len();
    }
    file.extend(bitmaps.concat());
    file
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_only_our_shortcuts() {
        let dir = std::env::temp_dir().join(format!("tapline-shortcuts-{}", std::process::id()));
        let ours = dir.join("icons");
        std::fs::create_dir_all(&ours).unwrap();
        let program = std::env::current_exe().unwrap();
        let picked = ours.join("ice.ico");
        std::fs::write(&picked, ico(&ICONS[12])).unwrap();
        let shortcut = dir.join("Tapline.lnk");
        // SAFETY: as in update()
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap();
            {
                let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).unwrap();
                link.SetPath(PCWSTR(HSTRING::from(program.as_path()).as_ptr())).unwrap();
                let file: IPersistFile = link.cast().unwrap();
                file.Save(PCWSTR(HSTRING::from(shortcut.as_path()).as_ptr()), true).unwrap();
            }
            let set = |program: &Path, wanted: &Path| set_icon(&shortcut, program, wanted, &ours).unwrap();
            assert!(!set(&program, &program), "it has that icon");
            assert!(!set(Path::new(r"C:\other.exe"), &picked), "of another program");
            assert!(set(&program, &picked));
            assert!(!set(&program, &picked));
            assert!(set(&program, &program), "back to the default");
            assert!(set(&program, Path::new(r"C:\own.ico")));
            assert!(!set(&program, &picked), "the user's own icon stays");
            CoUninitialize();
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn icon_file() {
        let file = ico(&ICONS[0]);
        let entry = &file[6 + 7 * 16..6 + 8 * 16];
        let number = |at: usize| u32::from_le_bytes(entry[at..at + 4].try_into().unwrap()) as usize;
        assert_eq!(entry[0], 0);
        assert_eq!(number(8) + number(12), file.len());
        assert_eq!(file[number(12)], 40);
    }
}
