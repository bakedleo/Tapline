//! The event channel: a connection the sender opens to a port of ours. AirPlay 2 senders don't
//! announce a DACP service; remote control commands go to them as "POST /command" on this channel.

use super::plist::Plist;
use super::secure_channel::{SecureChannel, Side};
use crate::net::{any_address, is_same_peer};
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering::*};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Limit of a response (they are a few hundred bytes).
const MAX_RESPONSE: usize = 64 * 1024;
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(100);

struct Link {
    /// None: closed
    stream: Option<TcpStream>,
    cipher: SecureChannel,
}

pub struct EventChannel {
    link: Mutex<Link>,
    client: IpAddr,
}

/// `stream`: the number of a remote control stream; 0: none.
fn request(path: &str, stream: u32, content_type: &str, body: &[u8]) -> Vec<u8> {
    let stream = if stream == 0 { String::new() } else { format!("X-Apple-StreamID: {stream}\r\n") };
    let mut request = format!(
        "POST {path} RTSP/1.0\r\nContent-Length: {}\r\n{stream}Content-Type: {content_type}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    request.extend(body);
    request
}

/// The status of a complete response. None: more to come.
fn parse_response(data: &[u8]) -> Option<io::Result<u16>> {
    let end = data.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&data[..end]).to_ascii_lowercase();
    let length = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0usize);
    if data.len() - (end + 4) < length {
        return None;
    }
    // "RTSP/1.0 200 OK"
    let status = head.strip_prefix("rtsp/1.").and_then(|rest| rest.split(' ').nth(1)?.parse().ok());
    Some(status.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid response")))
}

impl Link {
    fn stream(&mut self) -> io::Result<&mut TcpStream> {
        self.stream.as_mut().ok_or_else(|| io::ErrorKind::NotConnected.into())
    }

    /// Appends what has arrived. Ok(false) after the timeout (none: only what's there already).
    fn receive(&mut self, timeout: Option<Duration>, plain: &mut Vec<u8>) -> io::Result<bool> {
        let mut data = [0; 4096];
        let stream = self.stream()?;
        stream.set_nonblocking(timeout.is_none())?;
        if timeout.is_some() {
            stream.set_read_timeout(timeout)?;
        }
        let result = stream.read(&mut data);
        stream.set_nonblocking(false)?;
        match result {
            Ok(0) => Err(io::ErrorKind::ConnectionAborted.into()),
            Ok(n) => match self.cipher.decrypt(&data[..n], plain) {
                Ok(()) => Ok(true),
                Err(_) => Err(io::Error::new(io::ErrorKind::InvalidData, "failed to decrypt")),
            },
            Err(e) if matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Sends a request and waits for the status of the answer.
    fn post(&mut self, request: &[u8]) -> io::Result<u16> {
        // a late answer to the previous command isn't the one to this command
        while self.receive(None, &mut Vec::new())? {}

        let mut encrypted = Vec::new();
        self.cipher.encrypt(request, &mut encrypted);
        self.stream()?.write_all(&encrypted)?;

        let deadline = Instant::now() + RESPONSE_TIMEOUT;
        let mut response = Vec::new();
        loop {
            if let Some(status) = parse_response(&response) {
                return status;
            }
            if response.len() > MAX_RESPONSE {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "the response is too large"));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || !self.receive(Some(left), &mut response)? {
                return Err(io::ErrorKind::TimedOut.into());
            }
        }
    }

    fn close(&mut self) {
        if let Some(stream) = self.stream.take() {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}

impl EventChannel {
    pub fn new(stream: TcpStream, secret: &[u8], client: IpAddr) -> io::Result<Self> {
        stream.set_nonblocking(false)?;
        stream.set_nodelay(true)?;
        stream.set_write_timeout(Some(RESPONSE_TIMEOUT))?;
        // An accessory writes with the "Events-Write" key and reads with the "Events-Read" key
        // (unlike on the control channel): that's the controller's point of view.
        let cipher = SecureChannel::for_events(secret, Side::Controller);
        Ok(Self { link: Mutex::new(Link { stream: Some(stream), cipher }), client })
    }

    fn link(&self) -> std::sync::MutexGuard<'_, Link> {
        self.link.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn client(&self) -> IpAddr {
        self.client
    }

    /// Sends a command and waits for the answer: true if the sender takes it.
    pub fn post(&self, command: &Plist) -> bool {
        self.post_to(0, command)
    }

    /// The same on a remote control stream.
    pub fn post_to(&self, stream: u32, command: &Plist) -> bool {
        let status = self.send("/command", stream, "application/x-apple-binary-plist", &command.to_binary());
        status.is_ok_and(|status| (200..300).contains(&status))
    }

    /// Any request. Gives the status of the answer.
    pub fn send(&self, path: &str, stream: u32, content_type: &str, body: &[u8]) -> io::Result<u16> {
        let mut link = self.link();
        let result = link.post(&request(path, stream, content_type, body));
        match &result {
            Ok(status) => log::debug!("AirPlay2: the sender answered a command with {status}"),
            Err(e) => {
                log::warn!("AirPlay2: command on the event channel failed: {e}");
                if e.kind() != io::ErrorKind::TimedOut {
                    link.close();
                }
            }
        }
        result
    }

    /// Reads what the sender sends without being asked. False once the connection is over.
    fn poll(&self) -> bool {
        let mut link = self.link();
        let mut plain = Vec::new();
        let result = link.receive(None, &mut plain);
        if let Err(e) = &result {
            log::debug!("AirPlay2: event channel closed: {e}");
            link.close();
        }
        result.is_ok()
    }
}

/// The current event channel: the one of the last sender that connected.
pub type CurrentChannel = Arc<Mutex<Weak<EventChannel>>>;

pub fn current(channel: &CurrentChannel) -> Option<Arc<EventChannel>> {
    channel.lock().unwrap_or_else(PoisonError::into_inner).upgrade()
}

/// The port for the sender's event channel, for one RTSP connection.
pub struct EventPort {
    port: u16,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

struct Worker {
    listener: TcpListener,
    client: IpAddr,
    secret: Option<Vec<u8>>,
    current: CurrentChannel,
    /// the remote control of the sender is available, or not any more
    on_change: Box<dyn Fn(bool) + Send>,
    channel: Option<Arc<EventChannel>>,
}

impl Worker {
    fn release(&mut self) {
        let Some(channel) = self.channel.take() else { return };
        channel.link().close();
        let was_current = {
            let mut current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
            let was_current = current.as_ptr() == Arc::as_ptr(&channel);
            if was_current {
                *current = Weak::new();
            }
            was_current
        };
        if was_current {
            (self.on_change)(false);
        }
    }

    fn accept(&mut self) {
        let Ok((stream, from)) = self.listener.accept() else { return };
        let client = self.client;
        if !is_same_peer(client, from.ip()) {
            // anyone else could take over (and block) the remote control of the sender
            log::warn!("AirPlay2: rejected an event channel connection from another host than {client}");
            return;
        }
        self.release();
        let Some(secret) = &self.secret else {
            log::warn!("AirPlay2: event channel without pairing: no remote control");
            return;
        };
        let Ok(channel) = EventChannel::new(stream, secret, client) else { return };
        log::debug!("AirPlay2: event channel connected, remote control of {client} is available");
        let channel = Arc::new(channel);
        *self.current.lock().unwrap_or_else(PoisonError::into_inner) = Arc::downgrade(&channel);
        self.channel = Some(channel);
        (self.on_change)(true);
    }
}

impl EventPort {
    pub fn open(
        client: IpAddr,
        secret: Option<Vec<u8>>,
        current: CurrentChannel,
        on_change: Box<dyn Fn(bool) + Send>,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind((any_address(client), 0))?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let stop = Arc::new(AtomicBool::new(false));
        let mut worker = Worker { listener, client, secret, current, on_change, channel: None };
        let thread = std::thread::Builder::new().name("airplay2 events".into()).spawn({
            let stop = stop.clone();
            move || {
                while !stop.load(Acquire) {
                    worker.accept();
                    if worker.channel.as_ref().is_some_and(|channel| !channel.poll()) {
                        worker.release();
                    }
                    std::thread::park_timeout(POLL_INTERVAL);
                }
                worker.release();
            }
        })?;
        Ok(Self { port, stop, thread: Some(thread) })
    }

    pub fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for EventPort {
    fn drop(&mut self) {
        self.stop.store(true, Release);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    use std::sync::mpsc;

    pub const LOCAL: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

    /// The sender's end: takes one command and answers it.
    pub fn answer_command(
        stream: &mut TcpStream,
        cipher: &mut SecureChannel,
        response: &str,
    ) -> (String, Plist) {
        let mut plain = Vec::new();
        loop {
            let mut data = [0; 4096];
            let n = stream.read(&mut data).unwrap();
            assert!(n > 0, "closed");
            cipher.decrypt(&data[..n], &mut plain).unwrap();
            let Some(end) = plain.windows(4).position(|w| w == b"\r\n\r\n") else { continue };
            let head = String::from_utf8(plain[..end].to_vec()).unwrap();
            let length = head.split("Content-Length: ").nth(1).unwrap().lines().next().unwrap();
            if plain.len() - end - 4 == length.parse::<usize>().unwrap() {
                let mut encrypted = Vec::new();
                cipher.encrypt(response.as_bytes(), &mut encrypted);
                stream.write_all(&encrypted).unwrap();
                return (head, Plist::from_binary(&plain[end + 4..]).unwrap());
            }
        }
    }

    #[test]
    fn parses_responses() {
        let status = |s: &str| parse_response(s.as_bytes()).map(|r| r.map_err(|e| e.kind()));
        assert_eq!(status("RTSP/1.0 200 OK\r\n\r\n"), Some(Ok(200)));
        assert_eq!(status("RTSP/1.0 200 OK\r\n"), None);
        assert_eq!(status("RTSP/1.0 404 x\r\nContent-Length: 3\r\n\r\nab"), None);
        assert_eq!(status("RTSP/1.0 404 x\r\ncontent-length: 3\r\n\r\nabc"), Some(Ok(404)));
        for bad in ["HTTP/1.1 200 OK\r\n\r\n", "RTSP/1.0 \r\n\r\n", "\r\n\r\n"] {
            assert_eq!(status(bad), Some(Err(io::ErrorKind::InvalidData)));
        }
    }

    #[test]
    fn sends_commands_and_reports_the_end() {
        let secret = [9; 64];
        let current = CurrentChannel::default();
        let (tx, rx) = mpsc::channel();
        let port = EventPort::open(
            LOCAL,
            Some(secret.to_vec()),
            current.clone(),
            Box::new(move |on| tx.send(on).unwrap()),
        )
        .unwrap();
        assert!(super::current(&current).is_none());

        let mut sender = TcpStream::connect((LOCAL, port.port())).unwrap();
        let mut cipher = SecureChannel::for_events(&secret, Side::Accessory);
        assert!(rx.recv_timeout(Duration::from_secs(5)).unwrap());
        let channel = super::current(&current).unwrap();

        let command = Plist::dict([("type", "test".into())]);
        std::thread::scope(|scope| {
            let commands = scope.spawn(|| (channel.post(&command), channel.post(&command)));
            let (head, body) = answer_command(&mut sender, &mut cipher, "RTSP/1.0 200 OK\r\n\r\n");
            assert!(head.starts_with("POST /command RTSP/1.0\r\n"));
            assert_eq!(body.get("type").as_str(), "test");
            answer_command(&mut sender, &mut cipher, "RTSP/1.0 501 No\r\nContent-Length: 0\r\n\r\n");
            assert_eq!(commands.join().unwrap(), (true, false));
        });
        drop(channel);
        drop(sender);
        assert!(!rx.recv_timeout(Duration::from_secs(5)).unwrap());
        assert!(super::current(&current).is_none());
    }

    #[test]
    fn needs_pairing() {
        let current = CurrentChannel::default();
        let port =
            EventPort::open(LOCAL, None, current.clone(), Box::new(|_| panic!("not available"))).unwrap();
        let mut sender = TcpStream::connect((LOCAL, port.port())).unwrap();
        // closed by the receiver
        assert!(!matches!(sender.read(&mut [0; 8]), Ok(n) if n > 0));
        assert!(super::current(&current).is_none());
    }
}
