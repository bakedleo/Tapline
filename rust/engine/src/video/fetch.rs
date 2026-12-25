//! Fetches the parts of a stream. The addresses come from a sender, which may be anybody in the network: only
//! https, and only hosts in the internet, so that nobody uses this PC to reach something behind it.

use super::hls::Part;
use super::sizes::Speed;
use std::ffi::c_void;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, PoisonError};
use windows::Win32::Networking::WinHttp::*;
use windows::Win32::Networking::WinSock::{AF_INET, AF_INET6, SOCKADDR_IN, SOCKADDR_IN6};
use windows_core::{HSTRING, PCWSTR, w};

/// 10 seconds of 4K have about 30 MB.
pub const MAX_PART: usize = 64 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
const PORT: u16 = 443;

/// Whether an address belongs to a host in the internet.
pub fn is_public(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => is_public_v4(address),
        IpAddr::V6(address) => is_public_v6(address),
    }
}

fn is_public_v4(address: Ipv4Addr) -> bool {
    let [a, b, c, _] = address.octets();
    !(address.is_private()
        || address.is_loopback()
        || address.is_link_local()
        || address.is_multicast()
        || address.is_documentation()
        // this network; the provider's own (100.64/10, also VPNs); protocols; measurements; reserved
        || a == 0
        || (a == 100 && b & 0xC0 == 64)
        || (a, b, c) == (192, 0, 0)
        || (a == 198 && b & 0xFE == 18)
        || a >= 240)
}

fn is_public_v6(address: Ipv6Addr) -> bool {
    let parts = address.segments();
    let v4 = |high: u16, low: u16| Ipv4Addr::from(u32::from(high) << 16 | u32::from(low));
    // an IPv4 address inside: what counts is that one
    if let Some(address) = address.to_ipv4_mapped() {
        return is_public_v4(address);
    }
    match parts {
        [0x64, 0xFF9B, 0, 0, 0, 0, high, low] => is_public_v4(v4(high, low)),
        // 6to4
        [0x2002, high, low, ..] => is_public_v4(v4(high, low)),
        // Teredo, and what is for protocols; documentation
        [0x2001, second, ..] if second < 0x200 || second == 0xDB8 => false,
        // everything that is given out in the internet begins with 001
        [first, ..] => first >> 13 == 1,
    }
}

/// The host and the path of an https address. None: something else, or odd.
fn split(url: &str) -> Option<(&str, &str)> {
    let scheme = url.get(..8).filter(|scheme| scheme.eq_ignore_ascii_case("https://"))?;
    let rest = &url[scheme.len()..];
    let rest = rest.split('#').next()?;
    let (host, path) = rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len()));
    // no user, no other port, no bare address
    let host = host.strip_suffix(":443").unwrap_or(host);
    let is_name = host.contains('.')
        && host.len() <= 253
        && host.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
        && host.rsplit('.').next().is_some_and(|last| last.starts_with(|c: char| c.is_ascii_alphabetic()));
    (is_name && url.bytes().all(|b| b.is_ascii_graphic())).then_some((host, path))
}

/// Where a redirect goes to.
fn redirect(from: &str, to: &str) -> Option<String> {
    let (host, path) = split(from)?;
    // (an address in the query is none of its own)
    if to.split(['/', '?', '#']).next().is_some_and(|scheme| scheme.ends_with(':')) {
        return Some(to.into());
    }
    if let Some(rest) = to.strip_prefix("//") {
        return Some(format!("https://{rest}"));
    }
    if to.starts_with('/') {
        return Some(format!("https://{host}{to}"));
    }
    let path = path.split('?').next().unwrap_or("");
    let folder = path.rfind('/').map_or("", |at| &path[..at]);
    Some(format!("https://{host}{folder}/{to}"))
}

fn error(text: &str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, text)
}

/// Closes a WinHTTP handle.
struct Handle(*mut c_void);

impl Handle {
    fn new(handle: *mut c_void) -> io::Result<Self> {
        if handle.is_null() { Err(io::Error::last_os_error()) } else { Ok(Self(handle)) }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: a valid handle, closed once
        let _ = unsafe { WinHttpCloseHandle(self.0) };
    }
}

// SAFETY: the handles of WinHTTP may be used by any thread
unsafe impl Send for Handle {}
// SAFETY: as above
unsafe impl Sync for Handle {}

pub struct Fetcher {
    session: Handle,
    /// `None`: the real rules. Only for tests: "http://127.0.0.1:1234", the only place allowed then.
    test_server: Option<String>,
    /// bytes, of everything together
    received: AtomicU64,
    speed: Mutex<Speed>,
}

/// Asked again and again while something comes: how many bytes of how many are there. True ends it.
pub type Watch<'a> = &'a mut dyn FnMut(usize, usize) -> bool;

enum Answer {
    Data(Vec<u8>),
    Redirect(String),
}

impl Fetcher {
    pub fn new(test_server: Option<String>) -> io::Result<Self> {
        // SAFETY: the strings outlive the calls
        unsafe {
            // (no proxy: the address of the other end is checked)
            let session = Handle::new(WinHttpOpen(
                &HSTRING::from(concat!("Tapline/", env!("CARGO_PKG_VERSION"))),
                WINHTTP_ACCESS_TYPE_NO_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                0,
            ))?;
            WinHttpSetTimeouts(session.0, 5000, 5000, 10_000, 10_000)?;
            Ok(Self { session, test_server, received: AtomicU64::new(0), speed: Mutex::default() })
        }
    }

    /// All bytes that have come so far: what comes at the same time shares the way.
    pub fn received(&self) -> u64 {
        self.received.load(Relaxed)
    }

    /// How fast the internet was lately, in bits per second.
    pub fn speed(&self) -> Option<f64> {
        self.speed.lock().unwrap_or_else(PoisonError::into_inner).get()
    }

    pub fn measured(&self, bytes: usize, seconds: f64) {
        self.speed.lock().unwrap_or_else(PoisonError::into_inner).add(bytes, seconds);
    }

    /// Blocks. `max`: bytes.
    pub fn get(&self, part: &Part, max: usize, watch: Watch) -> io::Result<Vec<u8>> {
        let mut url = part.url.clone();
        for _ in 0..=MAX_REDIRECTS {
            match self.request(&url, part.range, max, watch)? {
                Answer::Data(data) => return Ok(data),
                Answer::Redirect(to) => {
                    url = redirect(&url, &to).ok_or_else(|| error("a redirect to nowhere"))?;
                }
            }
        }
        Err(error("too many redirects"))
    }

    fn request(&self, url: &str, range: Option<(u64, u64)>, max: usize, watch: Watch) -> io::Result<Answer> {
        let local = self.test_server.as_deref().and_then(|server| {
            let path = url.strip_prefix(server).filter(|path| path.starts_with('/'))?;
            let port = server.strip_prefix("http://127.0.0.1:")?.parse::<u16>().ok()?;
            Some(("127.0.0.1", port, path))
        });
        let (host, port, path) = match local {
            Some(place) => place,
            None => {
                let (host, path) = split(url).ok_or_else(|| error("not an https address of the internet"))?;
                // (also the names without an address in the internet, like those of the own network)
                let mut addresses = (host, PORT).to_socket_addrs()?.peekable();
                if addresses.peek().is_none() || addresses.any(|address| !is_public(address.ip())) {
                    return Err(error("a host which isn't in the internet"));
                }
                (host, PORT, if path.starts_with('/') { path } else { "/" })
            }
        };
        let flags = if local.is_some() { WINHTTP_OPEN_REQUEST_FLAGS(0) } else { WINHTTP_FLAG_SECURE };
        // SAFETY: the strings outlive the calls, the handles are valid until they are dropped, the buffers
        // have the sizes which are told
        unsafe {
            let connection = Handle::new(WinHttpConnect(self.session.0, &HSTRING::from(host), port, 0))?;
            let request = Handle::new(WinHttpOpenRequest(
                connection.0,
                w!("GET"),
                &HSTRING::from(path),
                PCWSTR::null(),
                PCWSTR::null(),
                std::ptr::null(),
                flags | WINHTTP_FLAG_ESCAPE_DISABLE | WINHTTP_FLAG_ESCAPE_DISABLE_QUERY,
            ))?;
            // no cookies, no signing in, and the redirects are checked here
            let off = WINHTTP_DISABLE_COOKIES | WINHTTP_DISABLE_REDIRECTS | WINHTTP_DISABLE_AUTHENTICATION;
            WinHttpSetOption(Some(request.0), WINHTTP_OPTION_DISABLE_FEATURE, Some(&off.to_ne_bytes()))?;
            let head: Vec<u16> = match range {
                Some((length, from)) => {
                    format!("Range: bytes={from}-{}\r\n", from + length - 1).encode_utf16().collect()
                }
                None => Vec::new(),
            };
            WinHttpSendRequest(
                request.0,
                Some(&head).filter(|h| !h.is_empty()).map(|h| &h[..]),
                None,
                0,
                0,
                0,
            )?;
            // The name may have got another address meanwhile. (With https nothing was sent to a host which
            // can't prove its name, but its answer isn't for the sender either.)
            if local.is_none() && !is_public(remote_address(&request)?) {
                return Err(error("a host which isn't in the internet"));
            }
            WinHttpReceiveResponse(request.0, std::ptr::null_mut())?;
            let status = number(&request, WINHTTP_QUERY_STATUS_CODE).unwrap_or(0);
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                return location(&request).map(Answer::Redirect);
            }
            let wanted = if range.is_some() { 206 } else { 200 };
            if status != wanted {
                return Err(io::Error::other(format!("HTTP status {status}")));
            }
            let promised = number(&request, WINHTTP_QUERY_CONTENT_LENGTH).unwrap_or(0) as usize;
            let mut data = Vec::with_capacity(promised.min(max));
            let mut part = vec![0u8; 64 * 1024];
            loop {
                if watch(data.len(), promised) {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                let mut read = 0;
                WinHttpReadData(request.0, part.as_mut_ptr().cast(), part.len() as u32, &mut read)?;
                if read == 0 {
                    return Ok(Answer::Data(data));
                }
                if data.len() + read as usize > max {
                    return Err(error("it's too large"));
                }
                data.extend_from_slice(&part[..read as usize]);
                self.received.fetch_add(read.into(), Relaxed);
            }
        }
    }
}

/// A number in the head of the answer.
unsafe fn number(request: &Handle, what: u32) -> Option<u32> {
    let (mut value, mut size) = (0u32, 4);
    // SAFETY: the buffer has the size which is told
    let result = unsafe {
        WinHttpQueryHeaders(
            request.0,
            what | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&raw mut value).cast()),
            &mut size,
            std::ptr::null_mut(),
        )
    };
    result.ok().map(|()| value)
}

unsafe fn location(request: &Handle) -> io::Result<String> {
    let mut text = vec![0u16; 8192];
    let mut size = (text.len() * 2) as u32;
    // SAFETY: the buffer has the size which is told
    unsafe {
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_LOCATION,
            PCWSTR::null(),
            Some(text.as_mut_ptr().cast()),
            &mut size,
            std::ptr::null_mut(),
        )?;
    }
    text.truncate(size as usize / 2);
    String::from_utf16(&text).map_err(|_| error("an odd redirect"))
}

/// The other end of the connection.
unsafe fn remote_address(request: &Handle) -> io::Result<IpAddr> {
    let mut info =
        WINHTTP_CONNECTION_INFO { cbSize: size_of::<WINHTTP_CONNECTION_INFO>() as u32, ..Default::default() };
    let mut size = info.cbSize;
    // SAFETY: the structure knows its size; it is large enough for both kinds of addresses
    unsafe {
        WinHttpQueryOption(
            request.0,
            WINHTTP_OPTION_CONNECTION_INFO,
            Some((&raw mut info).cast()),
            &mut size,
        )?;
        let address = &raw const info.RemoteAddress;
        match (&raw const info.RemoteAddress.ss_family).read_unaligned() {
            AF_INET => {
                let address = address.cast::<SOCKADDR_IN>().read_unaligned();
                Ok(Ipv4Addr::from(address.sin_addr.S_un.S_addr.to_ne_bytes()).into())
            }
            AF_INET6 => {
                let address = address.cast::<SOCKADDR_IN6>().read_unaligned();
                Ok(Ipv6Addr::from(address.sin6_addr.u.Byte).into())
            }
            _ => Err(error("an unknown kind of address")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn only_the_internet() {
        for address in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "198.18.0.1",
            "224.0.0.251",
            "255.255.255.255",
            "::1",
            "::",
            "fe80::1",
            "fd00::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:192.168.1.1",
            "64:ff9b::a00:1",
            "2002:c0a8:101::1",
            "2001::1",
            "::127.0.0.1",
        ] {
            assert!(!is_public(address.parse().unwrap()), "{address}");
        }
        for address in ["142.250.1.1", "172.32.0.1", "100.128.0.1", "2a00:1450:4001::1", "2001:4860::1"] {
            assert!(is_public(address.parse().unwrap()), "{address}");
        }
    }

    #[test]
    fn only_https_and_names() {
        assert_eq!(split("https://a.example/b?c#d"), Some(("a.example", "/b?c")));
        assert_eq!(split("HTTPS://a.example:443"), Some(("a.example", "")));
        for url in [
            "http://a.example/",
            "file:///c:/x",
            "https://localhost/",
            "https://127.0.0.1/",
            "https://2130706433/",
            "https://0x7f.1/",
            "https://[::1]/",
            "https://a.example:8443/",
            "https://user@a.example/",
            "https://a.example/a b",
            "https://",
            "https:/ä",
        ] {
            assert_eq!(split(url), None, "{url}");
        }
        let from = "https://a.example/b/c?d=/e";
        for (to, result) in [
            ("https://b.example/x", "https://b.example/x"),
            ("//b.example/x", "https://b.example/x"),
            ("/x", "https://a.example/x"),
            ("x", "https://a.example/b/x"),
            ("http://127.0.0.1/", "http://127.0.0.1/"),
        ] {
            assert_eq!(redirect(from, to).unwrap(), result);
        }
    }

    /// Answers each request with the next text, and gives the heads of the requests.
    fn server(answers: Vec<String>) -> (String, std::thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let place = format!("http://{}", listener.local_addr().unwrap());
        let thread = std::thread::spawn(move || {
            let serve = |answer: String| {
                let (mut stream, _) = listener.accept().unwrap();
                let mut head = vec![0; 4096];
                let size = stream.read(&mut head).unwrap();
                stream.write_all(answer.as_bytes()).unwrap();
                String::from_utf8_lossy(&head[..size]).into_owned()
            };
            answers.into_iter().map(serve).collect()
        });
        (place, thread)
    }

    #[test]
    fn checks_each_step() {
        let answer = |status: &str, more: &str, body: &str| {
            format!(
                "HTTP/1.1 {status}\r\n{more}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        };
        let (place, thread) = server(vec![
            answer("200 OK", "", "hello"),
            answer("200 OK", "", "too long"),
            answer("206 Partial Content", "", "ell"),
            answer("404 Not Found", "", "no"),
            answer("302 Found", "Location: http://127.0.0.1:1/x\r\n", ""),
            answer("302 Found", "Location: https://localhost/x\r\n", ""),
        ]);
        let fetcher = Fetcher::new(Some(place.clone())).unwrap();
        let get = |range| fetcher.get(&Part { url: format!("{place}/x"), range }, 5, &mut |_, _| false);
        assert_eq!(get(None).unwrap(), b"hello");
        assert!(get(None).unwrap_err().to_string().contains("too large"));
        assert_eq!(get(Some((3, 1))).unwrap(), b"ell");
        assert!(get(None).unwrap_err().to_string().contains("404"));
        for _ in 0..2 {
            assert_eq!(get(None).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        }
        let requests = thread.join().unwrap();
        assert!(requests[2].contains("Range: bytes=1-3\r\n"));

        // the real rules
        let fetcher = Fetcher::new(None).unwrap();
        for url in [format!("{place}/x"), "https://localhost/".into(), "https://localtest.localhost/x".into()]
        {
            assert!(fetcher.get(&Part { url, range: None }, 5, &mut |_, _| false).is_err());
        }
    }
}
