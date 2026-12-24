//! Announces services in the network (multicast DNS), with the DNS client of Windows.

use crate::net::interfaces;
use socket2::{Domain, Protocol, Socket, Type};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use windows::Win32::Foundation::{DNS_REQUEST_PENDING, ERROR_CANCELLED, ERROR_SUCCESS};
use windows::Win32::NetworkManagement::Dns::*;
use windows::Win32::System::SystemInformation::{ComputerNameNetBIOS, GetComputerNameExW};
use windows::core::{HSTRING, PCWSTR, PWSTR};

const REGISTER_TIMEOUT: Duration = Duration::from_secs(3);
/// The goodbye needs a few ms.
const DEREGISTER_TIMEOUT: Duration = Duration::from_secs(1);

/// A service instance allocated by the DNS API.
struct Instance(*mut DNS_SERVICE_INSTANCE);

// SAFETY: the memory isn't bound to a thread, and there is one owner
unsafe impl Send for Instance {}

impl Drop for Instance {
    fn drop(&mut self) {
        // SAFETY: allocated by the API, freed once
        unsafe { DnsServiceFreeInstance(self.0) };
    }
}

#[derive(Default)]
struct Outcome {
    status: Option<u32>,
    instance: Option<Instance>,
}

/// What a callback of the API reports to. It's never freed (about 100 bytes per call): the
/// callbacks come from a thread of the system, also after a time-out, and nothing tells which one
/// is the last.
#[derive(Default)]
struct Context {
    outcome: Mutex<Outcome>,
    done: Condvar,
}

impl Context {
    fn leaked() -> &'static Self {
        Box::leak(Box::default())
    }

    fn as_query_context(&'static self) -> *mut core::ffi::c_void {
        std::ptr::from_ref(self).cast_mut().cast()
    }

    fn lock(&self) -> MutexGuard<'_, Outcome> {
        self.outcome.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The status the callback came with; None after the time.
    fn wait(&self, timeout: Duration) -> (Option<u32>, Option<Instance>) {
        let (mut outcome, _) = self
            .done
            .wait_timeout_while(self.lock(), timeout, |outcome| outcome.status.is_none())
            .unwrap_or_else(PoisonError::into_inner);
        (outcome.status, outcome.instance.take())
    }

    fn finish(&self, status: u32, instance: Option<Instance>) {
        let mut outcome = self.lock();
        outcome.status = Some(status);
        if instance.is_some() {
            outcome.instance = instance;
        }
        self.done.notify_all();
    }
}

unsafe extern "system" fn on_complete(
    status: u32,
    context: *const core::ffi::c_void,
    instance: *const DNS_SERVICE_INSTANCE,
) {
    // SAFETY: the context is a leaked `Context`
    let context = unsafe { &*context.cast::<Context>() };
    let instance = (!instance.is_null()).then(|| Instance(instance.cast_mut()));
    context.finish(status, instance);
}

/// The instance (if any) isn't touched: it may be the one of the request.
unsafe extern "system" fn on_deregistered(
    status: u32,
    context: *const core::ffi::c_void,
    _: *const DNS_SERVICE_INSTANCE,
) {
    // SAFETY: the context is a leaked `Context`
    unsafe { &*context.cast::<Context>() }.finish(status, None);
}

fn error(status: u32) -> io::Error {
    io::Error::from_raw_os_error(status as i32)
}

fn computer_name() -> io::Result<String> {
    let mut buffer = [0; 256];
    let mut size = buffer.len() as u32;
    // SAFETY: the size is the one of the buffer
    unsafe { GetComputerNameExW(ComputerNameNetBIOS, Some(PWSTR(buffer.as_mut_ptr())), &mut size) }?;
    Ok(String::from_utf16_lossy(&buffer[..size as usize]))
}

/// A service which is announced as long as this exists.
pub struct Announcement {
    instance: Option<Instance>,
    port: u16,
}

fn host_name() -> io::Result<String> {
    Ok(format!("{}.local", computer_name()?))
}

/// Appends a name; the first label may have dots.
fn write_name(out: &mut Vec<u8>, labels: &[&str]) {
    for label in labels {
        let label = &label.as_bytes()[..label.len().min(63)];
        out.push(label.len() as u8);
        out.extend(label);
    }
    out.push(0);
}

/// The answer nobody has asked for which tells that a service has changed.
fn announcement_packet(name: &str, host: &str, port: u16, records: &[(&str, String)]) -> Option<Vec<u8>> {
    // "Office 2.0._airplay._tcp.local"
    let (instance, kind) = name.split_at(name.rfind("._tcp.local").and_then(|end| name[..end].rfind("._"))?);
    let kind: Vec<&str> = kind.trim_start_matches('.').split('.').collect();
    let full: Vec<&str> = [instance].into_iter().chain(kind.iter().copied()).collect();
    let mut packet = vec![0, 0, 0x84, 0, 0, 0, 0, 3, 0, 0, 0, 0];
    let mut record = |labels: &[&str], kind: u16, class: u16, ttl: u32, data: Vec<u8>| {
        write_name(&mut packet, labels);
        packet.extend(kind.to_be_bytes());
        packet.extend(class.to_be_bytes());
        packet.extend(ttl.to_be_bytes());
        packet.extend((data.len() as u16).to_be_bytes());
        packet.extend(data);
    };
    let mut data = Vec::new();
    write_name(&mut data, &full);
    record(&kind, 12, 1, 4500, data);
    // (class 0x8001: takes the place of the one before)
    let mut data = [[0; 4].as_slice(), &port.to_be_bytes()].concat();
    write_name(&mut data, &host.split('.').collect::<Vec<_>>());
    record(&full, 33, 0x8001, 120, data);
    let mut data = Vec::new();
    for (key, value) in records {
        let text = format!("{key}={value}");
        write_text(&mut data, text.as_bytes());
    }
    record(&full, 16, 0x8001, 4500, data);
    Some(packet)
}

fn write_text(out: &mut Vec<u8>, text: &[u8]) {
    let text = &text[..text.len().min(255)];
    out.push(text.len() as u8);
    out.extend(text);
}

/// Sends a multicast DNS message on every interface.
fn multicast(packet: &[u8]) -> io::Result<()> {
    const PORT: u16 = 5353;
    // (the port is shared with the DNS client of Windows)
    let open = |domain, any: IpAddr| {
        let socket = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
        socket.set_reuse_address(true)?;
        socket.bind(&SocketAddr::new(any, PORT).into())?;
        io::Result::Ok(socket)
    };
    let v4 = open(Domain::IPV4, Ipv4Addr::UNSPECIFIED.into())?;
    let v6 = open(Domain::IPV6, Ipv6Addr::UNSPECIFIED.into());
    v4.set_multicast_ttl_v4(255)?;
    for interface in interfaces()? {
        for address in &interface.addresses {
            if let IpAddr::V4(address) = address {
                let group = SocketAddr::from((Ipv4Addr::new(224, 0, 0, 251), PORT));
                let sent = v4.set_multicast_if_v4(address).and_then(|()| v4.send_to(packet, &group.into()));
                if let Err(e) = sent {
                    log::debug!("no multicast on an interface: {e}");
                }
            }
        }
        if let Ok(v6) = &v6
            && interface.addresses.iter().any(IpAddr::is_ipv6)
        {
            let group = SocketAddr::from((Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 0xfb), PORT));
            let _ = v6
                .set_multicast_hops_v6(255)
                .and_then(|()| v6.set_multicast_if_v6(interface.index))
                .and_then(|()| v6.send_to(packet, &group.into()));
        }
    }
    Ok(())
}

impl Announcement {
    /// `name` is the full one, e.g. "Office._airplay._tcp.local".
    pub fn register(name: &str, port: u16, records: &[(&str, String)]) -> io::Result<Self> {
        let host = HSTRING::from(host_name()?);
        let keys: Vec<HSTRING> = records.iter().map(|(key, _)| HSTRING::from(*key)).collect();
        let values: Vec<HSTRING> = records.iter().map(|(_, value)| HSTRING::from(value)).collect();
        let pointers = |strings: &[HSTRING]| strings.iter().map(|s| PCWSTR(s.as_ptr())).collect::<Vec<_>>();
        // SAFETY: the strings outlive the call (the instance is a copy), the count is right
        let instance = unsafe {
            DnsServiceConstructInstance(
                &HSTRING::from(name),
                &host,
                None,
                None,
                port,
                0,
                0,
                records.len() as u32,
                pointers(&keys).as_ptr(),
                pointers(&values).as_ptr(),
            )
        };
        if instance.is_null() {
            return Err(io::Error::last_os_error());
        }
        let instance = Instance(instance);
        let context = Context::leaked();
        let request = request(&instance, on_complete, context);
        // SAFETY: the request is copied by the call; the instance and the context stay
        let status = unsafe { DnsServiceRegister(request, None) };
        if status != DNS_REQUEST_PENDING as u32 {
            return Err(error(status));
        }
        match context.wait(REGISTER_TIMEOUT) {
            // (the name has been changed if there is another service with it)
            (Some(0), registered) => Ok(Self { instance: Some(registered.unwrap_or(instance)), port }),
            (Some(status), _) => Err(error(status)),
            (None, _) => {
                log::warn!("no answer to the registration of {name} yet");
                Ok(Self { instance: Some(instance), port })
            }
        }
    }

    /// The name, which isn't the one asked for if that was taken.
    fn name(&self) -> Option<String> {
        // SAFETY: a valid instance from the API
        self.instance.as_ref().and_then(|instance| unsafe { (*instance.0).pszInstanceName.to_string() }.ok())
    }

    /// Announces other records. Windows can't change a service: it has to say goodbye and announce the
    /// service again, which takes 0.8 s. Devices forget a service one second after its goodbye, unless
    /// they hear of it again: that comes at once from here.
    pub fn update(mut self, records: &[(&str, String)]) -> io::Result<Self> {
        let name = self.name().ok_or(io::ErrorKind::InvalidData)?;
        let packet = announcement_packet(&name, &host_name()?, self.port, records);
        self.deregister();
        if let Some(packet) = packet
            && let Err(e) = multicast(&packet)
        {
            log::debug!("can't multicast the change of a service: {e}");
        }
        Self::register(&name, self.port, records)
    }

    fn deregister(&mut self) {
        let Some(instance) = self.instance.take() else { return };
        let context = Context::leaked();
        let request = request(&instance, on_deregistered, context);
        // SAFETY: as for the registration
        let status = unsafe { DnsServiceDeRegister(request, None) };
        if status == DNS_REQUEST_PENDING as u32 && context.wait(DEREGISTER_TIMEOUT).0.is_none() {
            // still in use
            std::mem::forget(instance);
        }
    }
}

/// The memory of a request stays, too: the documentation doesn't say when it's not needed any more.
fn request(
    instance: &Instance,
    callback: unsafe extern "system" fn(u32, *const core::ffi::c_void, *const DNS_SERVICE_INSTANCE),
    context: &'static Context,
) -> &'static DNS_SERVICE_REGISTER_REQUEST {
    Box::leak(Box::new(DNS_SERVICE_REGISTER_REQUEST {
        Version: DNS_QUERY_REQUEST_VERSION1.0,
        pServiceInstance: instance.0,
        pRegisterCompletionCallback: Some(callback),
        pQueryContext: context.as_query_context(),
        ..Default::default()
    }))
}

impl Drop for Announcement {
    fn drop(&mut self) {
        self.deregister();
    }
}

/// Looks up the port of a service, e.g. "iTunes_Ctrl_1234._dacp._tcp.local".
pub fn resolve_port(name: &str, timeout: Duration) -> io::Result<u16> {
    // (the API gets a mutable pointer; the memory stays, like the context)
    let query: &'static mut [u16] = name.encode_utf16().chain([0]).collect::<Vec<_>>().leak();
    let context = Context::leaked();
    let request: &'static _ = Box::leak(Box::new(DNS_SERVICE_RESOLVE_REQUEST {
        Version: DNS_QUERY_REQUEST_VERSION1.0,
        InterfaceIndex: 0,
        QueryName: PWSTR(query.as_mut_ptr()),
        pResolveCompletionCallback: Some(on_complete),
        pQueryContext: context.as_query_context(),
    }));
    let cancel: &'static mut DNS_SERVICE_CANCEL = Box::leak(Box::default());
    // SAFETY: everything passed lives forever
    let status = unsafe { DnsServiceResolve(request, cancel) };
    if status != DNS_REQUEST_PENDING {
        return Err(error(status as u32));
    }
    let (status, instance) = context.wait(timeout);
    match (status, instance) {
        // SAFETY: a valid instance from the API
        (Some(status), Some(instance)) if status == ERROR_SUCCESS.0 => Ok(unsafe { (*instance.0).wPort }),
        (Some(status), _) if status != ERROR_SUCCESS.0 && status != ERROR_CANCELLED.0 => Err(error(status)),
        (Some(_), _) => Err(io::ErrorKind::NotFound.into()),
        (None, _) => {
            // SAFETY: the handle of the pending request
            unsafe { DnsServiceResolveCancel(cancel) };
            Err(io::ErrorKind::TimedOut.into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_announcements() {
        let packet =
            announcement_packet("A 2.0._x._tcp.local", "PC.local", 0x1234, &[("k", "v".into())]).unwrap();
        let expected = [
            b"\0\0\x84\0\0\0\0\x03\0\0\0\0".as_slice(),
            b"\x02_x\x04_tcp\x05local\0\0\x0c\0\x01\0\0\x11\x94\0\x15\x05A 2.0\x02_x\x04_tcp\x05local\0",
            b"\x05A 2.0\x02_x\x04_tcp\x05local\0\0\x21\x80\x01\0\0\0\x78\0\x10\0\0\0\0\x12\x34\x02PC\x05local\0",
            b"\x05A 2.0\x02_x\x04_tcp\x05local\0\0\x10\x80\x01\0\0\x11\x94\0\x04\x03k=v",
        ]
        .concat();
        assert_eq!(packet, expected);
        assert!(announcement_packet("nonsense", "PC.local", 1, &[]).is_none());
    }

    /// With a type no sender looks for.
    #[test]
    fn announces_and_resolves() {
        let id = std::process::id();
        let name = format!("Test {id}._tapline-test._tcp.local");
        let service = Announcement::register(&name, 5123, &[("a", "1".into()), ("empty", String::new())]);
        let service = match service {
            Ok(service) => service,
            Err(e) => return eprintln!("skipped: this PC can't announce services ({e})"),
        };
        assert_eq!(resolve_port(&name, Duration::from_secs(5)).unwrap(), 5123);
        let service = service.update(&[("a", "2".into())]).unwrap();
        assert_eq!(service.name().as_deref(), Some(&*name));
        assert_eq!(resolve_port(&name, Duration::from_secs(5)).unwrap(), 5123);
        drop(service);
        let missing = format!("Missing {id}._tapline-test._tcp.local");
        assert!(resolve_port(&missing, Duration::from_millis(300)).is_err());
    }
}
