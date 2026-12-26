//! The RTSP connection of a sender: reads requests and writes responses, encrypted once an AirPlay 2
//! sender is paired. Anyone on the network can connect, so everything has a limit.

use crate::airplay2::secure_channel::SecureChannel;
use socket2::{SockRef, TcpKeepalive};
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Acquire};
use std::time::{Duration, Instant};

const MAX_LINE: usize = 8192;
const MAX_HEADERS: usize = 100;
/// Artwork may have several MB.
pub const MAX_BODY: usize = 16 * 1024 * 1024;
/// A request which has begun has to be complete after this time.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Without any data in the middle of a request the connection is given up after this time.
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// (a shutdown of the socket doesn't wake up a thread which reads from it)
/// For a sender to see that we have ended the connection.
const FINISH_TIME: Duration = Duration::from_millis(500);
const STOP_INTERVAL: Duration = Duration::from_millis(200);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Headers(Vec<(String, String)>);

impl Headers {
    /// The first value, empty if there is none.
    pub fn get(&self, name: &str) -> &str {
        self.0.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map_or("", |(_, v)| v)
    }

    pub fn set(&mut self, name: &str, value: impl Into<String>) {
        let value = value.into();
        match self.0.iter_mut().find(|(n, _)| n.eq_ignore_ascii_case(name)) {
            Some((_, old)) => *old = value,
            None => self.0.push((name.to_owned(), value)),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Request {
    pub method: String,
    pub target: String,
    pub version: String,
    pub headers: Headers,
    pub body: Vec<u8>,
}

impl Request {
    /// The target without "rtsp://host" and the query.
    pub fn path(&self) -> &str {
        let target = match self.target.split_once("://") {
            Some((_, rest)) => rest.find('/').map_or("/", |slash| &rest[slash..]),
            None => &self.target,
        };
        target.split(['?', '#']).next().unwrap_or("")
    }

    pub fn content_type(&self) -> String {
        self.headers.get("Content-Type").trim().to_ascii_lowercase()
    }

    /// The headers can't be understood: the status for the answer.
    fn parse_head(head: &str) -> Result<Self, u16> {
        let mut lines = head.split("\r\n");
        let mut words = lines.next().unwrap_or("").split(' ');
        let (Some(method), Some(target), Some(version), None) =
            (words.next(), words.next(), words.next(), words.next())
        else {
            return Err(400);
        };
        let mut request = Self {
            method: method.into(),
            target: target.into(),
            version: version.into(),
            ..Default::default()
        };
        for line in lines {
            let (name, value) = line.split_once(':').ok_or(400u16)?;
            if name.is_empty() || request.headers.0.len() >= MAX_HEADERS {
                return Err(400);
            }
            request.headers.0.push((name.to_owned(), value.trim_matches([' ', '\t']).to_owned()));
        }
        Ok(request)
    }

    /// Only bodies with a valid Content-Length are accepted.
    fn body_length(&self) -> Result<usize, u16> {
        let mut length = None;
        for (_, value) in self.headers.0.iter().filter(|(n, _)| n.eq_ignore_ascii_case("Content-Length")) {
            if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                return Err(400);
            }
            // (digits only: it fails if the number is too large)
            let value = value.parse().unwrap_or(usize::MAX);
            if length.replace(value).is_some_and(|other| other != value) {
                return Err(400);
            }
        }
        if !self.headers.get("Transfer-Encoding").is_empty() {
            return Err(if length.is_some() { 400 } else { 501 });
        }
        match length.unwrap_or(0) {
            length if length > MAX_BODY => Err(413),
            length => Ok(length),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub headers: Headers,
    pub body: Vec<u8>,
}

impl Default for Response {
    fn default() -> Self {
        Self { status: 200, headers: Headers::default(), body: Vec::new() }
    }
}

impl Response {
    pub fn with_status(status: u16) -> Self {
        Self { status, ..Default::default() }
    }

    pub fn set_body(&mut self, content_type: &str, body: Vec<u8>) {
        self.headers.set("Content-Type", content_type);
        self.body = body;
    }

    fn encode(&self, version: &str) -> Vec<u8> {
        let mut head = format!("{version} {} {}\r\n", self.status, reason(self.status));
        for (name, value) in &self.headers.0 {
            // (what came from the sender or the settings must not start another header)
            let value: String = value.chars().filter(|c| !c.is_control()).collect();
            head += &format!("{name}: {value}\r\n");
        }
        head += &format!("Content-Length: {}\r\n\r\n", self.body.len());
        let mut data = head.into_bytes();
        data.extend_from_slice(&self.body);
        data
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        101 => "Switching Protocols",
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        413 => "Payload Too Large",
        421 => "Misdirected Request",
        455 => "Method Not Valid in This State",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    }
}

#[derive(Debug)]
pub enum ReadError {
    /// Closed, too slow, or the encryption failed.
    Closed,
    /// To be answered with this status, then the connection is over.
    Invalid(u16),
}

impl From<io::Error> for ReadError {
    fn from(_: io::Error) -> Self {
        Self::Closed
    }
}

const KEEPALIVE: Duration = Duration::from_secs(60);

pub struct RtspStream {
    stream: TcpStream,
    /// the connection ends soon after this is set
    stop: Arc<AtomicBool>,
    /// only this connection should end
    closing: Option<Arc<AtomicBool>>,
    channel: Option<SecureChannel>,
    /// received (and decrypted), not used yet
    buffer: Vec<u8>,
}

fn is_timeout(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock)
}

impl RtspStream {
    pub fn new(stream: TcpStream, stop: Arc<AtomicBool>) -> io::Result<Self> {
        stream.set_write_timeout(Some(READ_TIMEOUT))?;
        // (a sender in a pause may be silent for hours: Windows finds out whether it's still there)
        let keepalive = TcpKeepalive::new().with_time(KEEPALIVE).with_interval(KEEPALIVE / 10);
        SockRef::from(&stream).set_tcp_keepalive(&keepalive)?;
        Ok(Self { stream, stop, closing: None, channel: None, buffer: Vec::new() })
    }

    /// The connection ends when this is set.
    pub fn close_with(&mut self, closing: Arc<AtomicBool>) {
        self.closing = Some(closing);
    }

    /// The end from our side, so that the sender still gets the last answer. (With something unread left, Windows would
    /// break the connection off.)
    pub fn finish(mut self) {
        if self.stream.shutdown(Shutdown::Write).is_err() {
            return;
        }
        let end = Instant::now() + FINISH_TIME;
        let mut data = [0; 8192];
        while let Some(left) = end.checked_duration_since(Instant::now()).filter(|left| !left.is_zero())
            && self.stream.set_read_timeout(Some(left)).is_ok()
            && matches!(self.stream.read(&mut data), Ok(1..))
        {}
    }

    /// Everything from now on is encrypted.
    pub fn encrypt(&mut self, channel: SecureChannel) {
        self.channel = Some(channel);
    }

    /// Reads what's there. Ok(false) after the timeout.
    fn receive(&mut self, timeout: Duration) -> Result<bool, ReadError> {
        let deadline = Instant::now() + timeout;
        let mut data = [0; 8192];
        let n = loop {
            if self.stop.load(Acquire) || self.closing.as_ref().is_some_and(|c| c.load(Acquire)) {
                return Err(ReadError::Closed);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            self.stream.set_read_timeout(Some(left.clamp(Duration::from_millis(1), STOP_INTERVAL)))?;
            match self.stream.read(&mut data) {
                Ok(0) => return Err(ReadError::Closed),
                Ok(n) => break n,
                Err(e) if is_timeout(&e) => {
                    if Instant::now() >= deadline {
                        return Ok(false);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e.into()),
            }
        };
        match &mut self.channel {
            None => self.buffer.extend_from_slice(&data[..n]),
            Some(channel) => {
                if channel.decrypt(&data[..n], &mut self.buffer).is_err() {
                    log::error!("AirPlay2: failed to decrypt the control channel");
                    return Err(ReadError::Closed);
                }
            }
        }
        Ok(true)
    }

    /// Waits until a request begins. False if there is none within the time.
    pub fn wait(&mut self, timeout: Duration) -> Result<bool, ReadError> {
        Ok(!self.buffer.is_empty() || self.receive(timeout)?)
    }

    fn receive_more(&mut self, deadline: Instant) -> Result<(), ReadError> {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || !self.receive(left.min(READ_TIMEOUT))? {
            return Err(ReadError::Closed);
        }
        Ok(())
    }

    /// The position after the empty line which ends the headers.
    fn read_head(&mut self, deadline: Instant) -> Result<usize, ReadError> {
        let (mut line_start, mut at, mut lines) = (0, 0, 0);
        loop {
            while let Some(byte) = self.buffer.get(at) {
                at += 1;
                if at - line_start > MAX_LINE {
                    return Err(ReadError::Invalid(400));
                }
                if *byte != b'\n' {
                    continue;
                }
                if at - line_start == 2 && self.buffer[line_start] == b'\r' {
                    return Ok(at);
                }
                line_start = at;
                lines += 1;
                if lines > MAX_HEADERS + 1 {
                    return Err(ReadError::Invalid(400));
                }
            }
            self.receive_more(deadline)?;
        }
    }

    pub fn read_request(&mut self) -> Result<Request, ReadError> {
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        let end = self.read_head(deadline)?;
        let head = self.buffer.get(..end.saturating_sub(4)).unwrap_or(&[]);
        let mut request = Request::parse_head(&String::from_utf8_lossy(head)).map_err(ReadError::Invalid)?;
        let length = request.body_length().map_err(ReadError::Invalid)?;
        while self.buffer.len() < end + length {
            self.receive_more(deadline)?;
        }
        let rest = self.buffer.split_off(end + length);
        let mut data = std::mem::replace(&mut self.buffer, rest);
        request.body = data.split_off(end);
        Ok(request)
    }

    // --- for a connection which isn't one with requests any more ---

    /// What has come and isn't used yet.
    pub fn raw_buffer(&mut self) -> &mut Vec<u8> {
        &mut self.buffer
    }

    /// Adds what comes to the buffer. False: nothing within the time.
    pub fn wait_for_more(&mut self, timeout: Duration) -> Result<bool, ReadError> {
        self.receive(timeout)
    }

    pub fn write_raw(&mut self, data: &[u8]) -> io::Result<()> {
        self.write(data.to_vec())
    }

    pub fn write_response(&mut self, response: &Response, version: &str) -> io::Result<()> {
        self.write(response.encode(if version.is_empty() { "RTSP/1.0" } else { version }))
    }

    fn write(&mut self, mut data: Vec<u8>) -> io::Result<()> {
        if let Some(channel) = &mut self.channel {
            let plain = std::mem::take(&mut data);
            channel.encrypt(&plain, &mut data);
        }
        self.stream.write_all(&data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn pair() -> (TcpStream, RtspStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        (client, RtspStream::new(listener.accept().unwrap().0, Arc::default()).unwrap())
    }

    /// The last answer arrives, though the sender has said something more that nobody reads.
    #[test]
    fn finishes_in_order() {
        let (mut client, mut server) = pair();
        client.write_all(&[7; 5000]).unwrap();
        server.write_response(&Response::default(), "RTSP/1.0").unwrap();
        let start = Instant::now();
        let end = std::thread::spawn(move || server.finish());
        let mut answer = String::new();
        client.read_to_string(&mut answer).unwrap();
        assert!(answer.starts_with("RTSP/1.0 200"), "{answer}");
        drop(client);
        end.join().unwrap();
        assert!(start.elapsed() < FINISH_TIME);
        // one that doesn't care isn't waited for
        let (_client, server) = pair();
        let start = Instant::now();
        server.finish();
        assert!(start.elapsed() < FINISH_TIME * 4);
    }

    fn read(request: &str) -> Result<Request, u16> {
        let (mut client, mut server) = pair();
        client.write_all(request.as_bytes()).unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        server.read_request().map_err(|e| match e {
            ReadError::Closed => 0,
            ReadError::Invalid(status) => status,
        })
    }

    #[test]
    fn reads_requests() {
        let request = read(
            "SET_PARAMETER rtsp://127.0.0.1/34?x=1 RTSP/1.0\r\nCSeq: 2\r\ncontent-length: 5\r\nX-Test: a%0D%0Ab%41 \r\n\r\nhello",
        )
        .unwrap();
        assert_eq!(
            (&*request.method, request.path(), &*request.version),
            ("SET_PARAMETER", "/34", "RTSP/1.0")
        );
        assert_eq!(request.body, b"hello");
        assert_eq!(request.headers.get("cseq"), "2");
        assert_eq!(request.headers.get("X-Test"), "a%0D%0Ab%41");
        assert!(read("POST /x RTSP/1.0\r\n\r\n").unwrap().body.is_empty());
        assert_eq!(read("OPTIONS * RTSP/1.0\r\n\r\n").unwrap().path(), "*");
        assert_eq!(read("GET rtsp://host RTSP/1.0\r\n\r\n").unwrap().path(), "/");
    }

    #[test]
    fn rejects_invalid_requests() {
        let status = |headers: &str| read(&format!("POST /x RTSP/1.0\r\n{headers}\r\n")).unwrap_err();
        assert_eq!(status("Transfer-Encoding: chunked\r\n"), 501);
        assert_eq!(status("Content-Length: 5\r\nTransfer-Encoding: chunked\r\n"), 400);
        assert_eq!(status("Content-Length: 5\r\nContent-Length: 6\r\n"), 400);
        for length in ["-1", "+1", "0x10", ""] {
            assert_eq!(status(&format!("Content-Length: {length}\r\n")), 400);
        }
        for length in ["20000000", "18446744073709551616"] {
            assert_eq!(status(&format!("Content-Length: {length}\r\n")), 413);
        }
        assert_eq!(status(&format!("X-Long: {}\r\n", "a".repeat(10000))), 400);
        assert_eq!(status(&"X: x\r\n".repeat(MAX_HEADERS + 1)), 400);
        assert_eq!(status("no colon\r\n"), 400);
        assert_eq!(read("OPTIONS *\r\n\r\n").unwrap_err(), 400);
        assert_eq!(read("\r\n").unwrap_err(), 400);
        // incomplete
        assert_eq!(read("OPTIONS * RTSP/1.0\r\n").unwrap_err(), 0);
        assert_eq!(status("Content-Length: 5\r\n"), 0);
    }

    #[test]
    fn keeps_what_follows_a_request() {
        let (mut client, mut server) = pair();
        client.write_all(b"A /1 RTSP/1.0\r\nContent-Length: 2\r\n\r\nhiB /2 RTSP/1.0\r\n\r\n").unwrap();
        assert_eq!(server.read_request().unwrap().body, b"hi");
        assert!(server.wait(Duration::ZERO).unwrap());
        assert_eq!(server.read_request().unwrap().path(), "/2");
        assert!(!server.wait(Duration::from_millis(20)).unwrap());
    }

    #[test]
    fn a_value_cannot_add_headers() {
        let mut response = Response::with_status(455);
        response.headers.set("CSeq", "1\r\nX: y");
        response.headers.set("cseq", "2\r\nX: y");
        response.set_body("text/plain", b"abc".to_vec());
        assert_eq!(
            String::from_utf8(response.encode("RTSP/1.0")).unwrap(),
            "RTSP/1.0 455 Method Not Valid in This State\r\nCSeq: 2X: y\r\nContent-Type: text/plain\r\nContent-Length: 3\r\n\r\nabc"
        );
    }
}
