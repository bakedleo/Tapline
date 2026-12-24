//! A connection over a named pipe which can be read and written at the same time (overlapped I/O),
//! and closed from another thread.

use crate::security::SecurityDescriptor;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::time::Duration;
use windows::Win32::Foundation::{
    ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_NONE, OPEN_EXISTING,
    PIPE_ACCESS_DUPLEX, ReadFile, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, WriteFile,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
    PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows::Win32::System::Threading::{
    CreateEventW, INFINITE, ResetEvent, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};
use windows::core::HSTRING;

const BUFFER_SIZE: u32 = 64 * 1024;

fn raw(handle: &OwnedHandle) -> HANDLE {
    HANDLE(handle.as_raw_handle())
}

fn owned(handle: HANDLE) -> OwnedHandle {
    // SAFETY: only called with a handle just created, which nobody else owns
    unsafe { OwnedHandle::from_raw_handle(handle.0) }
}

/// A manual-reset event.
pub struct Event(OwnedHandle);

impl Event {
    pub fn new() -> io::Result<Self> {
        // SAFETY: no pointers
        Ok(Self(owned(unsafe { CreateEventW(None, true, false, None) }?)))
    }

    pub fn set(&self) {
        // SAFETY: a valid handle
        let _ = unsafe { SetEvent(raw(&self.0)) };
    }

    fn reset(&self) {
        // SAFETY: a valid handle
        let _ = unsafe { ResetEvent(raw(&self.0)) };
    }

    /// True if it has been set within the time.
    pub fn wait(&self, timeout: Duration) -> bool {
        // SAFETY: a valid handle
        unsafe { WaitForSingleObject(raw(&self.0), timeout.as_millis() as u32) != WAIT_TIMEOUT }
    }
}

pub struct Pipe {
    handle: OwnedHandle,
    /// ends all operations, also later ones
    closed: Event,
}

impl Pipe {
    fn new(handle: HANDLE) -> io::Result<Self> {
        Ok(Self { handle: owned(handle), closed: Event::new()? })
    }

    /// A new instance of the server's pipe.
    pub fn serve(name: &str, security: &SecurityDescriptor) -> io::Result<Self> {
        let attributes = security.attributes();
        // SAFETY: the attributes and the name outlive the call
        let handle = unsafe {
            CreateNamedPipeW(
                &HSTRING::from(format!(r"\\.\pipe\{name}")),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                BUFFER_SIZE,
                BUFFER_SIZE,
                0,
                Some(&attributes),
            )
        };
        if handle.is_invalid() {
            return Err(io::Error::last_os_error());
        }
        Self::new(handle)
    }

    pub fn connect(name: &str) -> io::Result<Self> {
        // SAFETY: the name outlives the call
        let handle = unsafe {
            CreateFileW(
                &HSTRING::from(format!(r"\\.\pipe\{name}")),
                (FILE_GENERIC_READ | FILE_GENERIC_WRITE).0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                // (the server may ask who we are, but not act as us)
                FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                None,
            )
        }?;
        Self::new(handle)
    }

    /// Runs an overlapped operation until it's done, or `close` or `stop` end it. Returns the number
    /// of bytes.
    fn run(
        &self,
        stop: Option<&Event>,
        start: impl FnOnce(*mut OVERLAPPED) -> windows::core::Result<()>,
    ) -> io::Result<usize> {
        let done = Event::new()?;
        done.reset();
        let mut overlapped = OVERLAPPED { hEvent: raw(&done.0), ..Default::default() };
        let overlapped = &raw mut overlapped;
        match start(overlapped) {
            Ok(()) => {}
            Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {}
            Err(e) if e.code() == ERROR_PIPE_CONNECTED.to_hresult() => return Ok(0),
            Err(e) => return Err(e.into()),
        }
        let mut handles = vec![raw(&done.0), raw(&self.closed.0)];
        handles.extend(stop.map(|stop| raw(&stop.0)));
        // SAFETY: valid handles
        let finished = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) } == WAIT_OBJECT_0;
        if !finished {
            // SAFETY: the operation of this handle and this structure
            let _ = unsafe { CancelIoEx(raw(&self.handle), Some(overlapped)) };
        }
        let mut bytes = 0;
        // SAFETY: waits until the system doesn't use the structure and the buffer any more
        let result = unsafe { GetOverlappedResult(raw(&self.handle), overlapped, &mut bytes, true) };
        if !finished {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        result?;
        Ok(bytes as usize)
    }

    /// Waits for a client.
    pub fn accept(&self, stop: &Event) -> io::Result<()> {
        // SAFETY: `run` keeps the structure until the operation is over
        self.run(Some(stop), |overlapped| unsafe { ConnectNamedPipe(raw(&self.handle), Some(overlapped)) })?;
        Ok(())
    }

    /// 0: the other side has closed the connection.
    pub fn read(&self, data: &mut [u8]) -> io::Result<usize> {
        // SAFETY: `run` keeps the structure and the borrow of the buffer until the operation is over
        self.run(None, |overlapped| unsafe {
            ReadFile(raw(&self.handle), Some(data), None, Some(overlapped))
        })
    }

    pub fn write_all(&self, mut data: &[u8]) -> io::Result<()> {
        while !data.is_empty() {
            // SAFETY: as in `read`
            let written = self.run(None, |overlapped| unsafe {
                WriteFile(raw(&self.handle), Some(data), None, Some(overlapped))
            })?;
            if written == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            data = &data[written..];
        }
        Ok(())
    }

    /// Ends what other threads do with the pipe, now and later.
    pub fn close(&self) {
        self.closed.set();
    }
}

/// Splits what arrives into lines.
#[derive(Default)]
pub struct Lines {
    buffer: Vec<u8>,
    /// up to here there is no line end
    searched: usize,
}

impl Lines {
    const MAX_LINE: usize = 32 * 1024 * 1024;

    pub fn push(&mut self, data: &[u8]) {
        self.buffer.extend_from_slice(data);
    }

    pub fn next(&mut self) -> Option<Vec<u8>> {
        let Some(end) = self.buffer[self.searched..].iter().position(|&b| b == b'\n') else {
            self.searched = self.buffer.len();
            return None;
        };
        let end = self.searched + end;
        let rest = self.buffer.split_off(end + 1);
        let mut line = std::mem::replace(&mut self.buffer, rest);
        self.searched = 0;
        line.pop();
        Some(line)
    }

    /// The length of the unfinished line.
    pub fn pending(&self) -> usize {
        self.buffer.len()
    }

    pub fn is_too_long(&self) -> bool {
        self.pending() > Self::MAX_LINE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_lines() {
        let mut lines = Lines::default();
        lines.push(b"ab");
        assert_eq!(lines.next(), None);
        lines.push(b"c\n\nd");
        assert_eq!(lines.next().unwrap(), b"abc");
        assert_eq!(lines.next().unwrap(), b"");
        assert_eq!(lines.next(), None);
        lines.push(b"\n");
        assert_eq!(lines.next().unwrap(), b"d");
        assert_eq!(lines.pending(), 0);
    }
}
