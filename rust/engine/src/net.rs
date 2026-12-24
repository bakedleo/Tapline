//! Sockets of the audio streams.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

/// Whether a connection or packet from `actual` comes from the sender `expected`. Only IPv4
/// addresses are compared: a device uses several IPv6 addresses at the same time.
pub fn is_same_peer(expected: IpAddr, actual: IpAddr) -> bool {
    match (expected.to_canonical(), actual.to_canonical()) {
        (IpAddr::V4(expected), IpAddr::V4(actual)) => expected == actual,
        _ => true,
    }
}

/// Any local address of the family of the peer.
pub fn any_address(peer: IpAddr) -> IpAddr {
    match peer.to_canonical() {
        IpAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        IpAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
    }
}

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
        self.socket.send_to(data, SocketAddr::new(self.peer, port)).is_ok_and(|n| n == data.len())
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
    use std::time::Instant;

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
