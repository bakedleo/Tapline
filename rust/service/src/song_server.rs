//! The song API for chat bots and overlays (docs/SONG-API.md): HTTP and UDP, on this PC or for the
//! network; and announcements to Streamer.bot.

use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::os::windows::io::AsRawSocket;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::*};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tapline_engine::net::wake_and_join;
use windows::Win32::Networking::WinSock::{SO_EXCLUSIVEADDRUSE, SOCKET, SOL_SOCKET, setsockopt};

const MAX_REQUEST: usize = 16 * 1024;
const MAX_CONNECTIONS: usize = 64;
/// Browsers open spare connections which send nothing.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// What the server tells about.
pub trait Songs: Send + Sync {
    /// The song of a receiver (its id or name; empty: the one that plays). None: no such receiver.
    fn song(&self, receiver: &str) -> Option<Value>;
    fn receivers(&self) -> Value;
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// No other program may open the same port on top of this one.
fn use_exclusively(socket: &impl AsRawSocket) -> io::Result<()> {
    let on = 1u32.to_ne_bytes();
    let socket = SOCKET(socket.as_raw_socket() as usize);
    // SAFETY: a valid socket; the value is passed with its length
    match unsafe { setsockopt(socket, SOL_SOCKET, SO_EXCLUSIVEADDRUSE, Some(&on)) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// A socket which is being served on a thread of its own.
struct Listener {
    port: u16,
    stop: Arc<AtomicBool>,
    /// lets the thread notice that it has to stop
    wake: fn(SocketAddr),
    thread: Option<JoinHandle<()>>,
}

impl Listener {
    fn start(
        port: u16,
        wake: fn(SocketAddr),
        run: impl FnOnce(&AtomicBool) + Send + 'static,
    ) -> io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let thread = std::thread::Builder::new().name("song server".into()).spawn({
            let stop = stop.clone();
            move || run(&stop)
        })?;
        Ok(Self { port, stop, wake, thread: Some(thread) })
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop.store(true, Release);
        if let Some(thread) = self.thread.take() {
            wake_and_join(thread, || (self.wake)((Ipv4Addr::LOCALHOST, self.port).into()));
        }
    }
}

/// One of the two ways to ask.
struct Endpoint {
    name: &'static str,
    enabled: bool,
    port: u16,
    state: Result<Listener, String>,
}

impl Endpoint {
    fn open(
        name: &'static str,
        settings: &Value,
        address: Ipv4Addr,
        start: impl FnOnce(SocketAddr) -> io::Result<Listener>,
    ) -> Self {
        let enabled = settings["enabled"].as_bool().unwrap_or(true);
        let port = settings["port"].as_u64().and_then(|port| u16::try_from(port).ok()).unwrap_or(0);
        let state = if !enabled {
            Err(String::new())
        } else if port == 0 {
            Err("not a valid port".into())
        } else {
            start((address, port).into()).map_err(|e| match e.kind() {
                ErrorKind::AddrInUse | ErrorKind::PermissionDenied => format!("port {port} is in use"),
                _ => format!("port {port}: {e}"),
            })
        };
        match &state {
            Ok(_) => log::info!("song API: {name} on {address}:{port}"),
            Err(e) if enabled => log::warn!("song API: {name}: {e}"),
            Err(_) => {}
        }
        Self { name, enabled, port, state }
    }
}

struct Open {
    settings: Value,
    endpoints: Vec<Endpoint>,
}

pub struct SongServer {
    songs: Arc<dyn Songs>,
    open: Mutex<Option<Open>>,
}

impl SongServer {
    pub fn new(songs: Arc<dyn Songs>) -> Self {
        Self { songs, open: Mutex::default() }
    }

    /// Opens the sockets as the settings section "share" tells.
    pub fn configure(&self, share: &Value) {
        let settings = json!([share["lan"], share["http"], share["udp"]]);
        let mut open = lock(&self.open);
        if open.as_ref().is_some_and(|open| open.settings == settings) {
            return;
        }
        // (the ports must be free first)
        *open = None;
        let address = if share["lan"] == json!(true) { Ipv4Addr::UNSPECIFIED } else { Ipv4Addr::LOCALHOST };
        let http = Endpoint::open("HTTP", &share["http"], address, |at| serve_http(at, self.songs.clone()));
        let udp = Endpoint::open("UDP", &share["udp"], address, |at| serve_udp(at, self.songs.clone()));
        *open = Some(Open { settings, endpoints: vec![http, udp] });
    }

    pub fn close(&self) {
        *lock(&self.open) = None;
    }

    /// Entries for the list of checks.
    pub fn health(&self) -> Vec<Value> {
        let open = lock(&self.open);
        let Some(Open { settings, endpoints }) = &*open else { return Vec::new() };
        let from = if settings[0] == json!(true) { "this PC and the network" } else { "this PC" };
        let enabled = endpoints.iter().filter(|endpoint| endpoint.enabled);
        enabled
            .map(|endpoint| {
                let detail = match &endpoint.state {
                    Ok(_) => format!("Port {}, from {from}", endpoint.port),
                    Err(e) => e.clone(),
                };
                json!({
                    "id": format!("song-{}", endpoint.name.to_ascii_lowercase()),
                    "label": format!("Song API ({})", endpoint.name),
                    "ok": endpoint.state.is_ok(),
                    "detail": detail,
                })
            })
            .collect()
    }
}

// --- HTTP ---

fn serve_http(address: SocketAddr, songs: Arc<dyn Songs>) -> io::Result<Listener> {
    let listener = bind_tcp(address)?;
    let wake = |address: SocketAddr| {
        let _ = TcpStream::connect_timeout(&address, Duration::from_secs(1));
    };
    Listener::start(address.port(), wake, move |stop| {
        let open = Arc::new(AtomicUsize::new(0));
        loop {
            let connection = listener.accept();
            if stop.load(Acquire) {
                return;
            }
            let Ok((stream, _)) = connection else {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            };
            if open.load(Relaxed) >= MAX_CONNECTIONS {
                continue;
            }
            open.fetch_add(1, Relaxed);
            let (songs, count) = (songs.clone(), open.clone());
            let thread = std::thread::Builder::new().name("song request".into()).spawn(move || {
                // (the sender may leave at any time)
                let _ = answer_http(stream, &*songs);
                count.fetch_sub(1, Relaxed);
            });
            if thread.is_err() {
                open.fetch_sub(1, Relaxed);
            }
        }
    })
}

/// (The option has to be set before the socket is bound, which std has no way for.)
fn bind_tcp(address: SocketAddr) -> io::Result<TcpListener> {
    let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None)?;
    use_exclusively(&socket)?;
    socket.bind(&address.into())?;
    socket.listen(16)?;
    Ok(socket.into())
}

fn url_decode(text: &str) -> String {
    let mut out = Vec::new();
    let mut rest = text.as_bytes();
    while let [first, tail @ ..] = rest {
        rest = tail;
        let digit = |i: usize| tail.get(i).and_then(|&b| char::from(b).to_digit(16));
        match (first, digit(0), digit(1)) {
            (b'%', Some(high), Some(low)) => {
                out.push((high * 16 + low) as u8);
                rest = &tail[2..];
            }
            (b'+', ..) => out.push(b' '),
            (&b, ..) => out.push(b),
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

struct Answer {
    status: &'static str,
    content_type: &'static str,
    body: String,
}

impl Answer {
    fn text(status: &'static str, body: impl Into<String>) -> Self {
        Self { status, content_type: "text/plain", body: body.into() }
    }

    fn json(value: &Value) -> Self {
        Self { status: "200 OK", content_type: "application/json", body: value.to_string() }
    }
}

fn song_text(song: &Value) -> &str {
    song["text"].as_str().unwrap_or("")
}

fn answer(target: &str, songs: &dyn Songs) -> Answer {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let query: HashMap<_, _> = query
        .split('&')
        .map(|pair| pair.split_once('=').unwrap_or((pair, "")))
        .map(|(key, value)| (url_decode(key), url_decode(value)))
        .collect();
    let argument = |name: &str| query.get(name).map_or("", |value| value);
    match path {
        "/receivers" => Answer::json(&songs.receivers()),
        "/" | "/song" | "/song.json" | "/song.txt" => match songs.song(argument("receiver")) {
            None => Answer::text("404 Not Found", "unknown receiver"),
            Some(song) if path == "/song.txt" || argument("format") == "text" => {
                Answer::text("200 OK", song_text(&song))
            }
            Some(song) => Answer::json(&song),
        },
        _ => Answer::text(
            "404 Not Found",
            "Tapline song API: GET /song, /song.txt or /receivers (see docs/SONG-API.md)",
        ),
    }
}

fn answer_http(mut stream: TcpStream, songs: &dyn Songs) -> io::Result<()> {
    let deadline = Instant::now() + REQUEST_TIMEOUT;
    let mut request = Vec::new();
    while !request.windows(4).any(|end| end == b"\r\n\r\n") {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || request.len() >= MAX_REQUEST {
            return Err(ErrorKind::TimedOut.into());
        }
        stream.set_read_timeout(Some(left))?;
        let mut data = [0; 2048];
        match stream.read(&mut data)? {
            0 => return Ok(()),
            n => request.extend_from_slice(&data[..n]),
        }
    }
    let request = String::from_utf8_lossy(&request);
    let mut words = request.lines().next().unwrap_or("").split(' ');
    let (method, target) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
    let Answer { status, content_type, body } = match method {
        "GET" | "HEAD" => answer(target, songs),
        _ => Answer::text("400 Bad Request", "bad request"),
    };
    let mut response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}; charset=utf-8\r\nContent-Length: {}\r\n\
         Access-Control-Allow-Origin: *\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    if method != "HEAD" {
        response.push_str(&body);
    }
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    stream.write_all(response.as_bytes())?;
    stream.shutdown(std::net::Shutdown::Write)
}

// --- UDP ---

fn serve_udp(address: SocketAddr, songs: Arc<dyn Songs>) -> io::Result<Listener> {
    let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, None)?;
    use_exclusively(&socket)?;
    socket.bind(&address.into())?;
    let socket = UdpSocket::from(socket);
    let wake = |address: SocketAddr| {
        let _ = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).and_then(|socket| socket.send_to(&[], address));
    };
    Listener::start(address.port(), wake, move |stop| {
        let mut data = [0; 4096];
        loop {
            let request = socket.recv_from(&mut data);
            if stop.load(Acquire) {
                return;
            }
            match request {
                Ok((length, from)) => {
                    let mut reply = answer_datagram(&data[..length], &*songs);
                    reply.truncate(reply.floor_char_boundary(65_000));
                    let _ = socket.send_to(reply.as_bytes(), from);
                }
                // (an earlier reply had no receiver, or a datagram is too long for a request)
                Err(_) => std::thread::sleep(Duration::from_millis(5)),
            }
        }
    })
}

/// A JSON object { "request": "song" | "receivers", "receiver": "...", "format": "json" | "text" },
/// or plain text: "song", "!song", "song <receiver>", "receivers".
fn answer_datagram(data: &[u8], songs: &dyn Songs) -> String {
    let text = String::from_utf8_lossy(data);
    let request = serde_json::from_slice::<Value>(data).unwrap_or_default();
    let (kind, receiver, as_text) = if request.is_object() {
        let word = |key: &str| request[key].as_str();
        (word("request").unwrap_or("song"), word("receiver").unwrap_or(""), word("format") == Some("text"))
    } else {
        let text = text.trim_end();
        let (kind, receiver) = text.split_once(' ').unwrap_or((text, ""));
        match kind.strip_prefix('!') {
            Some(kind) => (kind, receiver, true),
            None => (kind, receiver, false),
        }
    };
    if kind == "receivers" {
        return songs.receivers().to_string();
    }
    match songs.song(receiver) {
        None => json!({ "error": "unknown receiver" }).to_string(),
        Some(song) if as_text => song_text(&song).into(),
        Some(song) => song.to_string(),
    }
}

/// Sends the song to Streamer.bot's UDP server, as the arguments of the action which the settings
/// ("announce") name.
pub fn announce(settings: &Value, song: &Value) -> io::Result<()> {
    let host = settings["host"].as_str().unwrap_or("127.0.0.1");
    let port = settings["port"].as_u64().and_then(|port| u16::try_from(port).ok()).unwrap_or(4242);
    let message = json!({
        "request": "DoAction",
        "action": { "name": settings["action"] },
        "args": song,
    });
    let mut addresses = std::net::ToSocketAddrs::to_socket_addrs(&(host, port))?;
    let address = addresses.find(SocketAddr::is_ipv4).ok_or(ErrorKind::AddrNotAvailable)?;
    let any: IpAddr = Ipv4Addr::UNSPECIFIED.into();
    UdpSocket::bind((any, 0))?.send_to(message.to_string().as_bytes(), address)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake;

    impl Songs for Fake {
        fn song(&self, receiver: &str) -> Option<Value> {
            (receiver.is_empty() || receiver == "Büro 1")
                .then(|| json!({ "title": "Go", "text": "Now: Gö", "receiver": receiver }))
        }
        fn receivers(&self) -> Value {
            json!([{ "id": "a" }])
        }
    }

    fn free_port() -> u16 {
        TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
    }

    fn get(port: u16, request: &str) -> (String, String) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.write_all(format!("{request} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes()).unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        let (head, body) = answer.split_once("\r\n\r\n").unwrap();
        (head.lines().next().unwrap().into(), body.into())
    }

    #[test]
    fn http() {
        let server = SongServer::new(Arc::new(Fake));
        let port = free_port();
        let share = |enabled: bool| json!({ "lan": false, "http": { "enabled": enabled, "port": port }, "udp": { "enabled": false } });
        server.configure(&share(true));
        // spare connections don't hold up the others
        let _spare: Vec<_> = (0..5).map(|_| TcpStream::connect(("127.0.0.1", port)).unwrap()).collect();
        let ok = |body: &str| ("HTTP/1.1 200 OK".to_owned(), body.to_owned());
        assert_eq!(get(port, "GET /song.txt"), ok("Now: Gö"));
        assert_eq!(get(port, "GET /song?format=text&receiver=B%C3%BCro+1"), ok("Now: Gö"));
        assert_eq!(get(port, "GET /receivers"), ok(r#"[{"id":"a"}]"#));
        assert_eq!(get(port, "HEAD /song"), ok(""));
        assert_eq!(get(port, "GET /song?receiver=x").0, "HTTP/1.1 404 Not Found");
        assert_eq!(get(port, "GET /other").0, "HTTP/1.1 404 Not Found");
        assert_eq!(get(port, "POST /song").0, "HTTP/1.1 400 Bad Request");
        assert_eq!(server.health()[0]["detail"], format!("Port {port}, from this PC"));

        // taken by another program
        let second = SongServer::new(Arc::new(Fake));
        second.configure(&share(true));
        assert_eq!(second.health()[0]["detail"], format!("port {port} is in use"));

        server.configure(&share(false));
        assert!(server.health().is_empty());
        assert!(TcpListener::bind(("127.0.0.1", port)).is_ok());
    }

    #[test]
    fn udp() {
        let server = SongServer::new(Arc::new(Fake));
        let port = free_port();
        server.configure(&json!({ "http": { "enabled": false }, "udp": { "enabled": true, "port": port } }));
        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let ask = |request: &str| {
            client.send_to(request.as_bytes(), ("127.0.0.1", port)).unwrap();
            let mut data = [0; 1000];
            let length = client.recv(&mut data).unwrap();
            String::from_utf8(data[..length].to_vec()).unwrap()
        };
        assert_eq!(ask("!song\r\n"), "Now: Gö");
        assert_eq!(ask("song Büro 1"), Fake.song("Büro 1").unwrap().to_string());
        assert_eq!(ask("receivers"), r#"[{"id":"a"}]"#);
        assert_eq!(ask(r#"{"request":"song","format":"text"}"#), "Now: Gö");
        assert_eq!(ask(r#"{"request":5,"receiver":"x"}"#), r#"{"error":"unknown receiver"}"#);
        // a request whose sender doesn't wait for the answer
        drop(UdpSocket::bind("127.0.0.1:0").unwrap().send_to(b"song", ("127.0.0.1", port)));
        assert_eq!(ask("!song"), "Now: Gö");
    }

    #[test]
    fn announces() {
        let bot = UdpSocket::bind("127.0.0.1:0").unwrap();
        bot.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let port = bot.local_addr().unwrap().port();
        let settings = json!({ "host": "127.0.0.1", "port": port, "action": "Song" });
        announce(&settings, &json!({ "title": "Go" })).unwrap();
        let mut data = [0; 1000];
        let length = bot.recv(&mut data).unwrap();
        let message: Value = serde_json::from_slice(&data[..length]).unwrap();
        let expected =
            json!({ "request": "DoAction", "action": { "name": "Song" }, "args": { "title": "Go" } });
        assert_eq!(message, expected);
    }

    #[test]
    fn decodes() {
        assert_eq!(url_decode("a+b%20c%C3%BC%2"), "a b cü%2");
        assert_eq!(url_decode("%zz%4"), "%zz%4");
    }
}
