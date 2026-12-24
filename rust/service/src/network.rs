//! The networks of the PC, and HTTPS requests.

use std::io;
use std::net::Ipv4Addr;
use tapline_ipc::edition::VERSION;
use windows::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, NO_ERROR};
use windows::Win32::NetworkManagement::IpHelper::{
    GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses,
    IF_TYPE_SOFTWARE_LOOPBACK, IP_ADAPTER_ADDRESSES_LH,
};
use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows::Win32::Networking::NetworkListManager::{
    INetworkListManager, NLM_ENUM_NETWORK_CONNECTED, NLM_NETWORK_CATEGORY_PUBLIC, NetworkListManager,
};
use windows::Win32::Networking::WinHttp::*;
use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::core::{HSTRING, PCWSTR, PWSTR, w};

pub struct Adapter {
    pub index: u32,
    pub name: String,
    pub ipv4: Ipv4Addr,
}

/// The adapters which are connected and have an IPv4 address.
pub fn adapters() -> Vec<Adapter> {
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size = 16 * 1024;
    let (buffer, result) = loop {
        // (aligned for the structures)
        let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
        let first = buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        let mut needed = size;
        // SAFETY: the buffer has the size which is told
        let result = unsafe { GetAdaptersAddresses(AF_INET.0.into(), flags, None, Some(first), &mut needed) };
        if result != ERROR_BUFFER_OVERFLOW.0 || needed <= size {
            break (buffer, result);
        }
        size = needed;
    };
    let mut found = Vec::new();
    if result != NO_ERROR.0 {
        return found;
    }
    let mut next = buffer.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
    // SAFETY: the list was filled by the system and lies within the buffer, which lives on
    while let Some(adapter) = unsafe { next.as_ref() } {
        next = adapter.Next;
        // SAFETY: as above
        let address = unsafe { adapter.FirstUnicastAddress.as_ref() };
        let Some(address) = address else { continue };
        if adapter.OperStatus != IfOperStatusUp || adapter.IfType == IF_TYPE_SOFTWARE_LOOPBACK {
            continue;
        }
        // SAFETY: only IPv4 addresses were asked for; the name is a terminated string; the index is
        // valid in both views of the union
        let (ip, name, index) = unsafe {
            let address = &*address.Address.lpSockaddr.cast::<SOCKADDR_IN>();
            let name = adapter.FriendlyName.to_string().unwrap_or_default();
            (address.sin_addr.S_un.S_addr, name, adapter.Anonymous1.Anonymous.IfIndex)
        };
        found.push(Adapter { index, name, ipv4: Ipv4Addr::from(ip.to_ne_bytes()) });
    }
    found
}

pub struct Network {
    pub name: String,
    pub is_public: bool,
}

/// The networks which the PC is connected to.
pub fn networks() -> Vec<Network> {
    let mut found = Vec::new();
    // SAFETY: COM calls with valid pointers; the objects are released before COM is uninitialized
    unsafe {
        let com = CoInitializeEx(None, COINIT_MULTITHREADED);
        let list = || -> windows::core::Result<_> {
            let manager: INetworkListManager = CoCreateInstance(&NetworkListManager, None, CLSCTX_ALL)?;
            manager.GetNetworks(NLM_ENUM_NETWORK_CONNECTED)
        };
        if let Ok(networks) = list() {
            loop {
                let mut next = [None];
                if networks.Next(&mut next, None).is_err() {
                    break;
                }
                let [Some(network)] = next else { break };
                found.push(Network {
                    name: network.GetName().map(|name| String::from_utf16_lossy(&name)).unwrap_or_default(),
                    is_public: network.GetCategory().is_ok_and(|c| c == NLM_NETWORK_CATEGORY_PUBLIC),
                });
            }
        }
        if com.is_ok() {
            CoUninitialize();
        }
    }
    found
}

/// Closes a WinHTTP handle.
struct Http(*mut core::ffi::c_void);

impl Http {
    fn new(handle: *mut core::ffi::c_void) -> io::Result<Self> {
        if handle.is_null() { Err(io::Error::last_os_error()) } else { Ok(Self(handle)) }
    }
}

impl Drop for Http {
    fn drop(&mut self) {
        // SAFETY: a valid handle, closed once
        let _ = unsafe { WinHttpCloseHandle(self.0) };
    }
}

/// GET with the TLS and the proxy settings of the system. Returns the HTTP status. `sink` gets the
/// body, which may have at most `max` bytes.
pub fn https_get(url: &str, max: u64, sink: &mut dyn io::Write) -> io::Result<u32> {
    let error = |text: &str| io::Error::new(io::ErrorKind::InvalidInput, text.to_owned());
    let rest = url.strip_prefix("https://").ok_or_else(|| error("not an https address"))?;
    let (host, path) = rest.find('/').map_or((rest, "/"), |at| rest.split_at(at));
    let agent = HSTRING::from(format!("Tapline/{VERSION}"));
    // SAFETY: the strings outlive the calls, the handles are valid until they are dropped
    unsafe {
        let session = Http::new(WinHttpOpen(
            &agent,
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        ))?;
        WinHttpSetTimeouts(session.0, 5000, 5000, 8000, 8000)?;
        let connection = Http::new(WinHttpConnect(session.0, &HSTRING::from(host), 443, 0))?;
        let request = Http::new(WinHttpOpenRequest(
            connection.0,
            w!("GET"),
            &HSTRING::from(path),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        ))?;
        WinHttpSendRequest(request.0, None, None, 0, 0, 0)?;
        WinHttpReceiveResponse(request.0, std::ptr::null_mut())?;
        let (mut status, mut size) = (0u32, 4);
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&raw mut status).cast()),
            &mut size,
            std::ptr::null_mut(),
        )?;
        let mut data = vec![0u8; 64 * 1024];
        let mut total = 0;
        loop {
            let mut read = 0;
            WinHttpReadData(request.0, data.as_mut_ptr().cast(), data.len() as u32, &mut read)?;
            if read == 0 {
                return Ok(status);
            }
            total += u64::from(read);
            if total > max {
                return Err(error("the answer is too long"));
            }
            sink.write_all(&data[..read as usize])?;
        }
    }
}

/// The name of this PC.
pub fn computer_name() -> String {
    let mut name = [0u16; 256];
    let mut length = name.len() as u32;
    // SAFETY: the buffer has the length which is told
    let result = unsafe {
        windows::Win32::System::WindowsProgramming::GetComputerNameW(
            Some(PWSTR(name.as_mut_ptr())),
            &mut length,
        )
    };
    result.map(|()| String::from_utf16_lossy(&name[..length as usize])).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_what_the_pc_has() {
        assert!(!computer_name().is_empty());
        // (a PC without any network is fine, but no loopback)
        assert!(adapters().iter().all(|a| !a.ipv4.is_loopback() && !a.name.is_empty()));
        networks();
        assert!(https_get("http://localhost/", 1, &mut Vec::new()).is_err());
    }
}
