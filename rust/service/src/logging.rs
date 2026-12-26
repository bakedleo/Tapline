//! The log files: a new one is begun at 2 MB, five are kept.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::GetCurrentThreadId;

const MAX_SIZE: u64 = 2 * 1024 * 1024;
const OLD_FILES: u32 = 5;

struct RotatingFile {
    dir: PathBuf,
    name: String,
    file: Option<File>,
    size: u64,
}

impl RotatingFile {
    fn open(dir: PathBuf, name: &str) -> io::Result<Self> {
        let mut this = Self { dir, name: name.into(), file: None, size: 0 };
        this.reopen()?;
        Ok(this)
    }

    /// 0: the current one
    fn path(&self, number: u32) -> PathBuf {
        self.dir.join(match number {
            0 => format!("{}.log", self.name),
            n => format!("{}.{n}.log", self.name),
        })
    }

    fn reopen(&mut self) -> io::Result<()> {
        let file = OpenOptions::new().create(true).append(true).open(self.path(0))?;
        self.size = file.metadata()?.len();
        self.file = Some(file);
        Ok(())
    }

    fn write(&mut self, line: &str) -> io::Result<()> {
        if self.size > 0 && self.size + line.len() as u64 > MAX_SIZE {
            self.file = None;
            for number in (0..OLD_FILES).rev() {
                // (they may not exist yet)
                let _ = std::fs::rename(self.path(number), self.path(number + 1));
            }
        }
        if self.file.is_none() {
            self.reopen()?;
        }
        if let Some(file) = &mut self.file {
            file.write_all(line.as_bytes())?;
            self.size += line.len() as u64;
        }
        Ok(())
    }
}

struct Logger {
    file: Option<Mutex<RotatingFile>>,
    console: bool,
}

impl log::Log for Logger {
    fn enabled(&self, _: &log::Metadata) -> bool {
        true
    }

    fn log(&self, record: &log::Record) {
        // SAFETY: no pointers
        let (t, thread) = unsafe { (GetLocalTime(), GetCurrentThreadId()) };
        let line = format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03} [{thread}] {} {}\n",
            t.wYear,
            t.wMonth,
            t.wDay,
            t.wHour,
            t.wMinute,
            t.wSecond,
            t.wMilliseconds,
            record.level().as_str().to_ascii_lowercase(),
            // (a message is one line, whatever a sender puts into its name)
            record.args().to_string().replace(['\r', '\n'], " ")
        );
        if self.console {
            let _ = io::stdout().lock().write_all(line.as_bytes());
        }
        if let Some(file) = &self.file {
            // (there is no place to report an error)
            let _ = file.lock().unwrap_or_else(PoisonError::into_inner).write(&line);
        }
    }

    fn flush(&self) {}
}

pub fn set_debug(debug: bool) {
    log::set_max_level(if debug { log::LevelFilter::Debug } else { log::LevelFilter::Info });
}

pub fn init(name: &str, console: bool) {
    init_in(crate::paths::log_dir(), name, console);
}

pub fn init_in(folder: PathBuf, name: &str, console: bool) {
    let file = RotatingFile::open(folder, name).ok().map(Mutex::new);
    if log::set_boxed_logger(Box::new(Logger { file, console })).is_ok() {
        set_debug(console);
    }
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        log::error!("panic: {info}");
        default_hook(info);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates() {
        let dir = std::env::temp_dir().join(format!("tapline-log-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut file = RotatingFile::open(dir.clone(), "test").unwrap();
        let line = "x".repeat(MAX_SIZE as usize / 2);
        for i in 0..15 {
            file.write(&format!("{i:02}{line}")).unwrap();
        }
        let first = |n| std::fs::read_to_string(file.path(n)).map(|text| text[..2].to_owned());
        assert_eq!(first(0).unwrap(), "14");
        assert_eq!(first(1).unwrap(), "13");
        assert_eq!(first(5).unwrap(), "09");
        assert!(first(6).is_err());
        drop(file);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
