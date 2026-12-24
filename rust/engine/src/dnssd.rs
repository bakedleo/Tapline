//! Announces services in the network (multicast DNS), with the DNS client of Windows.

use std::collections::BTreeMap;
use std::io;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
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
}

/// When the services of this process said goodbye, by name.
static WITHDRAWN: Mutex<BTreeMap<String, Instant>> = Mutex::new(BTreeMap::new());

/// How long ago the last service with this name said goodbye.
pub fn since_goodbye(name: &str) -> Option<Duration> {
    let withdrawn = WITHDRAWN.lock().unwrap_or_else(PoisonError::into_inner);
    withdrawn.get(&name.to_lowercase()).map(Instant::elapsed)
}

fn host_name() -> io::Result<String> {
    Ok(format!("{}.local", computer_name()?))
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
            (Some(0), registered) => {
                Ok(Self { instance: Some(registered.unwrap_or(instance)) })
            }
            (Some(status), _) => Err(error(status)),
            (None, _) => {
                log::warn!("no answer to the registration of {name} yet");
                Ok(Self { instance: Some(instance) })
            }
        }
    }

    /// The other name Windows has given it if `name` was taken.
    pub fn renamed_from(&self, name: &str) -> Option<String> {
        let plain = |name: &str| name.replace('\\', "").to_lowercase();
        self.name().filter(|given| plain(given) != plain(name))
    }

    /// The name, which isn't the one asked for if that was taken.
    fn name(&self) -> Option<String> {
        // SAFETY: a valid instance from the API
        self.instance.as_ref().and_then(|instance| unsafe { (*instance.0).pszInstanceName.to_string() }.ok())
    }

    fn deregister(&mut self) {
        let name = self.name();
        let Some(instance) = self.instance.take() else { return };
        let context = Context::leaked();
        let request = request(&instance, on_deregistered, context);
        // SAFETY: as for the registration
        let status = unsafe { DnsServiceDeRegister(request, None) };
        if status == DNS_REQUEST_PENDING as u32 && context.wait(DEREGISTER_TIMEOUT).0.is_none() {
            // still in use
            std::mem::forget(instance);
        }
        if let Some(name) = name {
            let mut withdrawn = WITHDRAWN.lock().unwrap_or_else(PoisonError::into_inner);
            withdrawn.retain(|_, when| when.elapsed() < Duration::from_secs(60));
            withdrawn.insert(name.to_lowercase(), Instant::now());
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
        assert_eq!(service.renamed_from(&name), None);
        assert_eq!(service.renamed_from(&name.to_uppercase()), None);
        assert_eq!(service.renamed_from("Other._tapline-test._tcp.local").as_deref(), Some(&*name));
        assert!(since_goodbye(&name).is_none());
        drop(service);
        assert!(since_goodbye(&name).unwrap() < Duration::from_secs(5));
        let service = Announcement::register(&name, 5123, &[("a", "2".into())]).unwrap();
        assert_eq!(resolve_port(&name, Duration::from_secs(5)).unwrap(), 5123);
        drop(service);
        let missing = format!("Missing {id}._tapline-test._tcp.local");
        assert!(resolve_port(&missing, Duration::from_millis(300)).is_err());
    }
}
