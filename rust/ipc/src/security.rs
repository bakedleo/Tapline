//! Security descriptors for the objects other programs open: who may do what.

use std::io;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_GROUPS, TOKEN_QUERY, TokenLogonSid,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::{HSTRING, PWSTR};

/// The id of the logon this program belongs to ("S-1-5-5-…"): its programs have it, with or without the rights
/// of an administrator, and nobody else, not even the same user in another session.
pub fn logon_sid() -> io::Result<String> {
    // (u64: aligned for the structure)
    let mut data = [0u64; 32];
    let mut size = 0;
    // SAFETY: the buffer is as large as told, and has the list with one entry if the call succeeds; the text
    // is allocated by the conversion, ends with a 0, and is freed once
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?;
        let place = Some(data.as_mut_ptr().cast());
        let result = GetTokenInformation(token, TokenLogonSid, place, size_of_val(&data) as u32, &mut size);
        let _ = CloseHandle(token);
        result?;
        let groups = &*data.as_ptr().cast::<TOKEN_GROUPS>();
        if groups.GroupCount == 0 {
            return Err(io::Error::new(io::ErrorKind::NotFound, "this program has no logon"));
        }
        let mut text = PWSTR::null();
        ConvertSidToStringSidW(groups.Groups[0].Sid, &mut text)?;
        let sid = text.to_string();
        LocalFree(Some(HLOCAL(text.0.cast())));
        sid.map_err(|_| io::ErrorKind::InvalidData.into())
    }
}

pub struct SecurityDescriptor(PSECURITY_DESCRIPTOR);

// SAFETY: plain memory, never changed after its creation
unsafe impl Send for SecurityDescriptor {}
// SAFETY: as above
unsafe impl Sync for SecurityDescriptor {}

impl SecurityDescriptor {
    pub fn from_sddl(sddl: &str) -> io::Result<Self> {
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: the out pointer is valid for the call
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                &HSTRING::from(sddl),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
        }?;
        Ok(Self(descriptor))
    }

    /// Valid as long as `self`.
    pub fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0.0,
            bInheritHandle: false.into(),
        }
    }
}

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        // SAFETY: allocated by the conversion, freed once
        unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
    }
}
