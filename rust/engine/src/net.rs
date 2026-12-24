//! Sockets of the audio streams.

use socket2::SockRef;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::NetworkManagement::IpHelper::*;
use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows::Win32::Networking::WinSock::{AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR_IN, SOCKADDR_IN6};

/// A network interface which is up, without the loopback.
#[derive(Clone, Debug)]
pub struct Interface {
    /// for IPv6
    pub index: u32,
    pub addresses: Vec<IpAddr>,
}

pub fn interfaces() -> io::Result<Vec<Interface>> {
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size = 16 * 1024u32;
    let mut buffer: Vec<u64> = Vec::new();
    for _ in 0..4 {
        // (u64: the structures have to be aligned)
        buffer.resize(size as usize / 8 + 1, 0);
        // SAFETY: the buffer has the size given
        let status = unsafe {
            GetAdaptersAddresses(
                u32::from(AF_UNSPEC.0),
                flags,
                None,
                Some(buffer.as_mut_ptr().cast()),
                &mut size,
            )
        };
        match status {
            0 => break,
            // ERROR_BUFFER_OVERFLOW: the size needed is known now
            111 => buffer.clear(),
            // ERROR_NO_DATA
            232 => return Ok(Vec::new()),
            _ => return Err(io::Error::from_raw_os_error(status as i32)),
        }
    }
    if buffer.is_empty() {
        return Err(io::ErrorKind::OutOfMemory.into());
    }
    let mut result = Vec::new();
    let mut next = buffer.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
    // SAFETY: the list and everything it points to are in the buffer
    while let Some(adapter) = unsafe { next.as_ref() } {
        next = adapter.Next;
        if adapter.OperStatus != IfOperStatusUp || adapter.IfType == IF_TYPE_SOFTWARE_LOOPBACK {
            continue;
        }
        let mut addresses = Vec::new();
        let mut unicast = adapter.FirstUnicastAddress;
        // SAFETY: as above; the family tells the type of the address
        while let Some(entry) = unsafe { unicast.as_ref() } {
            unicast = entry.Next;
            let address = entry.Address.lpSockaddr;
            unsafe {
                match address.as_ref().map(|address| address.sa_family) {
                    Some(AF_INET) => {
                        let v4 = (*address.cast::<SOCKADDR_IN>()).sin_addr;
                        addresses.push(IpAddr::V4(Ipv4Addr::from(v4.S_un.S_addr.to_ne_bytes())));
                    }
                    Some(AF_INET6) => {
                        let v6 = (*address.cast::<SOCKADDR_IN6>()).sin6_addr;
                        addresses.push(IpAddr::V6(Ipv6Addr::from(v6.u.Byte)));
                    }
                    _ => {}
                }
            }
        }
        result.push(Interface { index: adapter.Ipv6IfIndex, addresses });
    }
    Ok(result)
}

/// The addresses of the interface with the given one, which comes first.
pub fn addresses_with(local: IpAddr) -> Vec<IpAddr> {
    let interfaces = interfaces().unwrap_or_default();
    let all = interfaces.into_iter().map(|i| i.addresses).find(|a| a.contains(&local)).unwrap_or_default();
    [local].into_iter().chain(all.into_iter().filter(|address| *address != local)).collect()
}

/// The interfaces of link-local IPv6 addresses: without it nothing can be sent there.
static SCOPES: Mutex<Vec<SocketAddrV6>> = Mutex::new(Vec::new());

/// Notes the interface of a device which has connected.
pub fn remember_scope(from: SocketAddr) {
    if let SocketAddr::V6(from) = from
        && from.scope_id() != 0
    {
        let mut scopes = SCOPES.lock().unwrap_or_else(PoisonError::into_inner);
        scopes.retain(|known| known.ip() != from.ip());
        if scopes.len() >= 64 {
            scopes.remove(0);
        }
        scopes.push(from);
    }
}

/// Where a port of a device is.
pub fn peer_address(peer: IpAddr, port: u16) -> SocketAddr {
    let IpAddr::V6(ip) = peer else { return SocketAddr::new(peer, port) };
    let scopes = SCOPES.lock().unwrap_or_else(PoisonError::into_inner);
    let scope = scopes.iter().find(|known| *known.ip() == ip).map_or(0, SocketAddrV6::scope_id);
    SocketAddrV6::new(ip, port, 0, scope).into()
}

/// Whether a connection or packet from `actual` comes from the sender `expected`. Only IPv4
/// addresses are compared: a device uses several IPv6 addresses at the same time.
pub fn is_same_peer(expected: IpAddr, actual: IpAddr) -> bool {
    match (expected.to_canonical(), actual.to_canonical()) {
        (IpAddr::V4(expected), IpAddr::V4(actual)) => expected == actual,
        _ => true,
    }
}

/// Waits for the end of a thread which is told to stop, but may wait for the network: `wake` sends it
/// something. Again and again, as that may fail, e.g. while Windows has no free port.
pub fn wake_and_join(thread: JoinHandle<()>, wake: impl Fn()) {
    while !thread.is_finished() {
        wake();
        let end = Instant::now() + Duration::from_millis(100);
        while !thread.is_finished() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    let _ = thread.join();
}

/// Any local address of the family of the peer.
pub fn any_address(peer: IpAddr) -> IpAddr {
    match peer.to_canonical() {
        IpAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        IpAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
    }
}

/// Room for more than 5 s of audio; Windows has 64 KB otherwise, half a second.
const RECEIVE_BUFFER: usize = 1024 * 1024;

/// Binds a UDP port for audio (6000 .. 12000, taking turns).
fn bind_audio_port(peer: IpAddr) -> io::Result<UdpSocket> {
    static NEXT: AtomicU16 = AtomicU16::new(0);
    let mut result = Err(io::ErrorKind::AddrInUse.into());
    for _ in 0..1024 {
        let port = 6000 + NEXT.fetch_add(1, Ordering::Relaxed) % 6000;
        result = UdpSocket::bind((any_address(peer), port));
        if result.is_ok() {
            break;
        }
    }
    result
}

/// A UDP port whose packets from the peer are handed to a function on a thread of its own.
pub struct UdpEndpoint {
    socket: Arc<UdpSocket>,
    port: u16,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

/// Sends from the port of an endpoint (e.g. from its own handler).
#[derive(Clone)]
pub struct UdpSender {
    socket: Arc<UdpSocket>,
    peer: IpAddr,
}

impl UdpSender {
    pub fn send(&self, data: &[u8], port: u16) -> bool {
        self.socket.send_to(data, peer_address(self.peer, port)).is_ok_and(|n| n == data.len())
    }
}

/// An open port which doesn't receive yet: its handler may need the ports of other endpoints.
pub struct BoundPort {
    socket: Arc<UdpSocket>,
    peer: IpAddr,
    port: u16,
}

impl BoundPort {
    pub fn new(peer: IpAddr) -> io::Result<Self> {
        let peer = peer.to_canonical();
        let socket = bind_audio_port(peer)?;
        socket.set_read_timeout(Some(Duration::from_millis(500)))?;
        // (after a break of the Wi-Fi the packets come all at once)
        SockRef::from(&socket).set_recv_buffer_size(RECEIVE_BUFFER)?;
        let port = socket.local_addr()?.port();
        Ok(Self { socket: Arc::new(socket), peer, port })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn sender(&self) -> UdpSender {
        UdpSender { socket: self.socket.clone(), peer: self.peer }
    }

    pub fn receive(
        self,
        name: &str,
        mut handler: impl FnMut(&[u8]) + Send + 'static,
    ) -> io::Result<UdpEndpoint> {
        let Self { socket, peer, port } = self;
        let stop = Arc::new(AtomicBool::new(false));
        let thread = std::thread::Builder::new().name(name.into()).spawn({
            let (socket, stop) = (socket.clone(), stop.clone());
            move || {
                let mut buffer = [0; 2048];
                while !stop.load(Ordering::Acquire) {
                    // (errors: the timeout, or an ICMP "port unreachable" for a packet we sent)
                    if let Ok((n, from)) = socket.recv_from(&mut buffer)
                        && !stop.load(Ordering::Acquire)
                        && is_same_peer(peer, from.ip())
                    {
                        handler(&buffer[..n]);
                    }
                }
            }
        })?;
        Ok(UdpEndpoint { socket, port, stop, thread: Some(thread) })
    }
}

impl UdpEndpoint {
    pub fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for UdpEndpoint {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // wakes the thread at once (otherwise its receive times out)
        let loopback: IpAddr = match self.socket.local_addr() {
            Ok(SocketAddr::V6(_)) => Ipv6Addr::LOCALHOST.into(),
            _ => Ipv4Addr::LOCALHOST.into(),
        };
        let _ = self.socket.send_to(&[0], (loopback, self.port));
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn compares_ipv4_peers_only() {
        let same = |a: &str, b: &str| is_same_peer(a.parse().unwrap(), b.parse().unwrap());
        assert!(same("192.168.1.5", "192.168.1.5"));
        assert!(!same("192.168.1.5", "192.168.1.6"));
        assert!(same("::ffff:192.168.1.5", "192.168.1.5"));
        assert!(!same("::ffff:192.168.1.5", "::ffff:192.168.1.6"));
        assert!(same("fe80::1", "fe80::2"));
    }

    #[test]
    fn knows_the_interfaces() {
        let interfaces = interfaces().unwrap();
        for interface in &interfaces {
            assert!(!interface.addresses.iter().any(IpAddr::is_loopback), "{interface:?}");
        }
        if let Some(interface) = interfaces.iter().find(|i| i.addresses.len() > 1) {
            let addresses = addresses_with(interface.addresses[1]);
            assert_eq!((addresses.len(), addresses[0]), (interface.addresses.len(), interface.addresses[1]));
        }
        let loopback = IpAddr::from(Ipv4Addr::LOCALHOST);
        assert_eq!(addresses_with(loopback), [loopback]);
    }

    #[test]
    fn link_local_addresses_need_their_interface() {
        let from: SocketAddrV6 = "[fe80::1234%7]:4000".parse().unwrap();
        assert_eq!(peer_address((*from.ip()).into(), 5), "[fe80::1234]:5".parse().unwrap());
        remember_scope(from.into());
        assert_eq!(peer_address((*from.ip()).into(), 5), "[fe80::1234%7]:5".parse().unwrap());
        assert_eq!(peer_address(Ipv4Addr::LOCALHOST.into(), 5), "127.0.0.1:5".parse().unwrap());
    }

    #[test]
    fn wakes_until_the_thread_ends() {
        let (tx, rx) = mpsc::channel();
        let thread = std::thread::spawn(move || rx.recv().unwrap());
        let attempts = std::cell::Cell::new(0);
        wake_and_join(thread, || {
            attempts.set(attempts.get() + 1);
            // (the first two get lost)
            if attempts.get() == 3 {
                tx.send(()).unwrap();
            }
        });
        assert_eq!(attempts.get(), 3);
    }

    #[test]
    fn a_burst_of_packets_fits() {
        const PACKETS: usize = 400;
        let port = BoundPort::new(Ipv4Addr::LOCALHOST.into()).unwrap();
        let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        for _ in 0..PACKETS {
            peer.send_to(&[7; 1400], ("127.0.0.1", port.port())).unwrap();
        }
        // only now somebody reads
        let (tx, rx) = mpsc::channel();
        let _endpoint = port.receive("test", move |data| tx.send(data.len()).unwrap()).unwrap();
        let received = (0..PACKETS).map_while(|_| rx.recv_timeout(Duration::from_secs(1)).ok()).count();
        assert_eq!(received, PACKETS);
    }

    #[test]
    fn receives_answers_and_stops_at_once() {
        let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let peer_port = peer.local_addr().unwrap().port();

        let port = BoundPort::new(Ipv4Addr::LOCALHOST.into()).unwrap();
        assert!((6000..12000).contains(&port.port()));
        let (sender, (tx, rx)) = (port.sender(), mpsc::channel());
        let endpoint = port
            .receive("test", move |data| {
                tx.send(data.to_vec()).unwrap();
                assert!(sender.send(b"answer", peer_port));
            })
            .unwrap();
        peer.send_to(b"hello", ("127.0.0.1", endpoint.port())).unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), b"hello");
        let mut answer = [0; 16];
        let (n, from) = peer.recv_from(&mut answer).unwrap();
        assert_eq!((&answer[..n], from.port()), (&b"answer"[..], endpoint.port()));

        let start = Instant::now();
        drop(endpoint);
        assert!(start.elapsed() < Duration::from_millis(400));
    }
}
