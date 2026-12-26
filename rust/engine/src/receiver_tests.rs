use super::*;
use crate::airplay1::crypto::tests::{authorization, encrypt_for_receiver};
use crate::output::pipe::AudioPipe;
use crate::test_fuzz::{fuzz, spare_ports};
use crate::video::log::tests::{Written, test_log};
use crate::video::{OLD_RECEIVER, PROFILES, Profile};
use std::time::Instant;

const LOCAL: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const OTHER: IpAddr = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));
const SDP: &str = "v=0\r\na=rtpmap:96 AppleLossless\r\na=fmtp:96 352 0 16 40 10 14 2 255 0 0 44100\r\n";
const REMOTE: [(&str, &str); 2] = [("DACP-ID", "14413BE4996FEA4D"), ("Active-Remote", "2543110914")];

#[derive(Default)]
struct Events {
    tracks: Mutex<Vec<TrackInfo>>,
    covers: Mutex<Vec<Option<usize>>>,
    remotes: AtomicI64,
}

impl AudioHost for Events {
    fn speaker_gain(&self) -> f32 {
        1.
    }
    fn on_pcm(&self, _: &[f32], _: u32, _: i64) {}
    fn on_flush(&self) {}
    fn play(&self, _: Arc<AudioPipe>) -> io::Result<JoinHandle<()>> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

impl ReceiverEvents for Events {
    fn published(&self, _: io::Result<()>) {}
    fn track_changed(&self, track: TrackInfo) {
        lock(&self.tracks).push(track);
    }
    fn cover_changed(&self, cover: Option<Cover>) {
        lock(&self.covers).push(cover.map(|cover| cover.data.len()));
    }
    fn remote_changed(&self, _: Option<&Remote>) {
        self.remotes.fetch_add(1, Relaxed);
    }
    fn volume_changed(&self, _: i64) {}
    fn home_changed(&self, _: Vec<Controller>) {}
}

fn config() -> ReceiverConfig {
    ReceiverConfig {
        name: "Test".into(),
        identity: Identity::generate(),
        manufacturer: "Zehner Software".into(),
        model: "Tapline".into(),
        airplay1: true,
        airplay2: true,
        password: String::new(),
        home: None,
        relay: true,
        video: None,
    }
}

fn start_with(config: ReceiverConfig, first_request_ms: u64, idle_ms: u64) -> (Receiver, Arc<Events>) {
    let events = Arc::new(Events::default());
    let timeouts = Timeouts {
        first_request: Duration::from_millis(first_request_ms),
        idle: Duration::from_millis(idle_ms),
        idle_airplay2: Duration::from_millis(idle_ms),
    };
    let receiver = Receiver::start_with(config, events.clone(), -20_000, timeouts, false).unwrap();
    (receiver, events)
}

fn start(config: ReceiverConfig) -> (Receiver, Arc<Events>) {
    start_with(config, 10_000, 60_000)
}

struct Answer {
    status: u16,
    head: String,
    body: String,
}

impl Answer {
    fn header(&self, name: &str) -> &str {
        line_value(&self.head, name).unwrap_or("")
    }
}

struct Sender(TcpStream);

impl Sender {
    fn connect(receiver: &Receiver) -> Self {
        Self::connect_from(receiver, LOCAL)
    }

    fn connect_from(receiver: &Receiver, address: IpAddr) -> Self {
        let stream = {
            use socket2::{Domain, Socket, Type};
            let socket = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
            socket.bind(&std::net::SocketAddr::from((address, 0)).into()).unwrap();
            socket.connect(&std::net::SocketAddr::from((LOCAL, receiver.port())).into()).unwrap();
            TcpStream::from(socket)
        };
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        Self(stream)
    }

    fn try_request(&mut self, method: &str, headers: &[(&str, &str)], body: &[u8]) -> io::Result<Answer> {
        let mut data = format!("{method} rtsp://127.0.0.1/1 RTSP/1.0\r\nCSeq: 7\r\n");
        for (name, value) in headers {
            data += &format!("{name}: {value}\r\n");
        }
        data += &format!("Content-Length: {}\r\n\r\n", body.len());
        self.0.write_all(&[data.as_bytes(), body].concat())?;
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            self.0.read_exact(&mut byte)?;
            head.push(byte[0]);
        }
        let head = String::from_utf8(head).unwrap();
        let mut body = vec![0; line_value(&head, "Content-Length").unwrap().parse().unwrap()];
        self.0.read_exact(&mut body)?;
        let status = head.split(' ').nth(1).unwrap().parse().unwrap();
        Ok(Answer { status, head, body: String::from_utf8_lossy(&body).into() })
    }

    fn request(&mut self, method: &str, headers: &[(&str, &str)], body: &str) -> Answer {
        let answer = self.try_request(method, headers, body.as_bytes()).unwrap();
        assert_eq!(answer.header("CSeq"), "7");
        answer
    }

    fn status(&mut self, method: &str, headers: &[(&str, &str)], body: &str) -> u16 {
        self.request(method, headers, body).status
    }

    fn start_session(&mut self, remote: bool) {
        assert_eq!(self.status("ANNOUNCE", &[("Content-Type", "application/sdp")], SDP), 200);
        let mut headers = vec![(
            "Transport",
            "RTP/AVP/UDP;unicast;interleaved=0-1;mode=record;control_port=6001;timing_port=6002",
        )];
        if remote {
            headers.extend(REMOTE);
        }
        let answer = self.request("SETUP", &headers, "");
        assert_eq!(answer.status, 200);
        assert!(number_after(answer.header("Transport"), "server_port=").unwrap() > 0);
        assert_eq!(answer.header("Session"), "DEADBEEF");
        let answer = self.request("RECORD", &[("RTP-Info", "seq=1000;rtptime=88200")], "");
        assert_eq!(answer.header("Audio-Latency"), "6174");
    }

    fn end_session(mut self) {
        assert_eq!(self.request("TEARDOWN", &[], "").header("Connection"), "close");
        assert!(self.is_closed());
    }

    fn is_closed(&mut self) -> bool {
        match self.0.read(&mut [0]) {
            Ok(n) => n == 0,
            Err(e) => !matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock),
        }
    }
}

fn dacp_remote(client: IpAddr) -> Option<Remote> {
    Some(Remote::Dacp { id: REMOTE[0].1.into(), active_remote: REMOTE[1].1.into(), client })
}

/// The sender pauses, ends its session and resumes with a new one: the buttons work all along.
#[test]
fn the_remote_control_survives_pauses() {
    let (receiver, events) = start(config());
    let mut sender = Sender::connect(&receiver);
    sender.start_session(true);
    assert_eq!(receiver.remote(), dacp_remote(LOCAL));
    assert_eq!(receiver.client(), Some(LOCAL));
    let answer = sender.request("FLUSH", &[("RTP-Info", "seq=1100;rtptime=123456")], "");
    assert_eq!((answer.status, answer.header("RTP-Info")), (200, "rtptime=0"));
    assert_eq!(receiver.client(), Some(LOCAL));
    sender.end_session();
    assert_eq!(receiver.client(), None);
    assert_eq!(receiver.remote(), dacp_remote(LOCAL));

    // a session without remote control doesn't take it away
    let mut sender = Sender::connect(&receiver);
    sender.start_session(false);
    assert_eq!(receiver.remote(), dacp_remote(LOCAL));
    sender.end_session();
    let mut sender = Sender::connect(&receiver);
    sender.start_session(true);
    sender.end_session();
    assert_eq!(events.remotes.load(Relaxed), 1);
    receiver.forget_remote();
    assert!(!receiver.send(RemoteCommand::Play));
}

#[test]
fn track_info_is_cleared_for_another_sender() {
    let (receiver, events) = start(config());
    let cleared = || {
        let tracks = lock(&events.tracks).iter().filter(|track| **track == TrackInfo::default()).count();
        assert_eq!(lock(&events.covers).iter().filter(|cover| cover.is_none()).count(), tracks);
        tracks
    };
    for (address, expected) in [(LOCAL, 0), (LOCAL, 0), (OTHER, 1), (LOCAL, 2)] {
        let mut sender = Sender::connect_from(&receiver, address);
        sender.start_session(true);
        assert_eq!(receiver.client(), Some(address));
        assert_eq!(cleared(), expected);
        sender.end_session();
    }
}

#[test]
fn only_the_owner_changes_the_session() {
    let (receiver, events) = start(config());
    let mut owner = Sender::connect(&receiver);
    let mut other = Sender::connect(&receiver);
    let text = [("Content-Type", "text/parameters")];
    // without any session
    assert_eq!(other.status("SETUP", &[], ""), 455);
    assert_eq!(other.status("FLUSH", &[], ""), 455);
    assert_eq!(other.status("SET_PARAMETER", &text, "volume: -11.25\r\n"), 200);
    assert_eq!(receiver.volume(), -11_250);
    assert_eq!(other.request("GET_PARAMETER", &text, "volume\r\n").body, "volume: -11.250000\r\n");

    owner.start_session(false);
    let progress = "progress: 1000/442000/8821000\r\n";
    assert_eq!(owner.status("SET_PARAMETER", &text, progress), 200);
    assert_eq!(receiver.progress(), Some(Progress { duration: 200, position: 10 }));
    let track = b"mlit\0\0\0\x0bminm\0\0\0\x03abc";
    let dmap = [("Content-Type", "application/x-dmap-tagged")];
    let jpeg = [("Content-Type", "image/jpeg")];
    for (headers, body) in
        [(&dmap, &track[..]), (&jpeg, b"12345"), (&text, b"volume: -1"), (&text, b"progress: 1/2/3")]
    {
        assert_eq!(other.try_request("SET_PARAMETER", headers, body).unwrap().status, 455);
    }
    assert_eq!(other.status("FLUSH", &[], ""), 455);
    assert_eq!(other.status("TEARDOWN", &[], ""), 200);
    assert_eq!(receiver.client(), Some(LOCAL));
    for (headers, body) in [(&dmap, &track[..]), (&jpeg, b"12345")] {
        assert_eq!(owner.try_request("SET_PARAMETER", headers, body).unwrap().status, 200);
    }
    assert_eq!(lock(&events.tracks)[0].title, "abc");
    assert_eq!(*lock(&events.covers), [Some(5)]);
    for (volume, status) in [("nan", 400), ("inf", 400), ("x", 400), ("5", 200), ("-1000", 200)] {
        assert_eq!(owner.status("SET_PARAMETER", &text, &format!("volume: {volume}")), status);
    }
    assert_eq!(receiver.volume(), -144_000);

    // the last one to set up a session gets it
    let mut other = Sender::connect(&receiver);
    other.start_session(false);
    assert_eq!(owner.status("FLUSH", &[], ""), 455);
    drop(owner);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(receiver.client(), Some(LOCAL));
    drop(other);
    let deadline = Instant::now() + Duration::from_secs(3);
    while receiver.client().is_some() {
        assert!(Instant::now() < deadline, "the session outlives its connection");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn passwords_are_checked_per_connection() {
    let (receiver, _) =
        start(ReceiverConfig {
            password: "secret".into(), name: "Büro".into(), airplay2: false, ..config()
        });
    let mut sender = Sender::connect(&receiver);
    let nonce = |answer: &Answer| {
        assert_eq!(answer.status, 401);
        let challenge = answer.header("WWW-Authenticate");
        assert!(challenge.starts_with("Digest realm=\"Büro\", nonce=\""), "{challenge}");
        (challenge.split('"').nth(3).unwrap().to_owned(), challenge.ends_with(", stale=true"))
    };
    let (first, stale) = nonce(&sender.request("ANNOUNCE", &[], SDP));
    assert!(first.len() == 32 && !stale);
    let auth = |nonce: &str, password: &str| {
        authorization("ANNOUNCE", "rtsp://127.0.0.1/1", password, "Büro", nonce)
    };
    let wrong = auth(&first, "other");
    assert_eq!(nonce(&sender.request("ANNOUNCE", &[("Authorization", &wrong)], SDP)), (first.clone(), false));
    let right = auth(&first, "secret");
    assert_eq!(sender.status("ANNOUNCE", &[("Authorization", &right)], SDP), 200);
    assert_eq!(sender.status("SETUP", &[], ""), 401);

    // captured on another connection
    let mut other = Sender::connect(&receiver);
    other.request("OPTIONS", &[], "");
    let (second, stale) = nonce(&other.request("ANNOUNCE", &[("Authorization", &right)], SDP));
    assert!(stale && second != first);

    // AirPlay 2 is off
    assert_eq!(sender.status("POST", &[], ""), 401);
    let records = receiver.shared.raop_records();
    assert!(records.contains(&("pw", "true".into())) && !records.iter().any(|r| r.0 == "ft" || r.0 == "da"));
}

#[test]
fn a_password_works_with_both_protocols() {
    let (receiver, _) = start(ReceiverConfig { password: "secret".into(), ..config() });
    let mut sender = Sender::connect(&receiver);
    assert_eq!(sender.status("OPTIONS", &[], ""), 200);
    for method in ["ANNOUNCE", "SETUP", "SET_PARAMETER", "GET_PARAMETER"] {
        assert_eq!(sender.status(method, &[], SDP), 401, "{method}");
    }
    let records = receiver.shared.raop_records();
    assert!(records.contains(&("pw", "true".into())) && records.contains(&("sf", "0x84".into())));
}

#[test]
fn announces_both_protocols() {
    let (receiver, _) = start(config());
    let records = receiver.shared.raop_records();
    let keys: Vec<_> = records.iter().map(|r| r.0).collect();
    assert_eq!(keys.join(" "), "txtvers ch cn et sv da sr ss pw vn tp md vs sm ek ft sf am pk fv");
    assert!(records.contains(&("vn", "65537".into())) && records.contains(&("vs", "366.0".into())));
    let options = Sender::connect(&receiver).request("OPTIONS", &[], "");
    assert!(options.header("Public").contains("SETRATEANCHORTIME"));
    assert_eq!(options.header("Server"), "AirTunes/105.1");
}

#[test]
fn airplay1_encryption_and_challenge() {
    let (receiver, _) = start(config());
    let mut sender = Sender::connect(&receiver);
    let answer = sender.request("OPTIONS", &[("Apple-Challenge", "AAECAwQFBgcICQoLDA0ODw==")], "");
    assert_eq!(base64_decode(answer.header("Apple-Response")).unwrap().len(), 256);

    let mut announce = |key: &str, iv: &str| {
        sender.status("ANNOUNCE", &[], &format!("{SDP}a=rsaaeskey:{key}\r\na=aesiv:{iv}\r\n"))
    };
    let seal = |key: &[u8]| base64_encode(&encrypt_for_receiver(&receiver.shared.rsa, key));
    let iv = base64_encode(&[1; 16]);
    assert_eq!(announce(&seal(&[2; 16]), &iv), 200);
    assert_eq!(announce(&seal(&[2; 15]), &iv), 400);
    assert_eq!(announce(&seal(&[2; 16]), "AAAA"), 400);
    assert_eq!(announce("AAAA", &iv), 400);
    assert_eq!(announce("*", &iv), 400);
    // the session of the first one is still possible
    assert_eq!(sender.status("SETUP", &[("Transport", "control_port=6001")], ""), 200);
    assert!(receiver.connection_info().contains("AES-128"));
    assert_eq!(sender.status("SETUP", &[("Transport", "control_port=70000")], ""), 503);
    assert_eq!(sender.status("ANNOUNCE", &[], "a=fmtp:96 1\r\n"), 200);
    assert_eq!(sender.status("SETUP", &[("Transport", "control_port=6001")], ""), 503);
    drop(receiver);
    let (receiver, _) = start(ReceiverConfig { airplay1: false, ..config() });
    assert_eq!(Sender::connect(&receiver).status("ANNOUNCE", &[], SDP), 403);
}

#[test]
fn idle_connections_are_closed_unless_they_play() {
    let (receiver, _) = start_with(config(), 300, 400);
    let mut silent = Sender::connect(&receiver);
    let mut idle = Sender::connect(&receiver);
    let mut playing = Sender::connect(&receiver);
    // (the silent one doesn't block the others)
    assert_eq!(idle.status("OPTIONS", &[], ""), 200);
    playing.start_session(false);
    let start = Instant::now();
    assert!(silent.is_closed() && idle.is_closed());
    assert!(start.elapsed() < Duration::from_secs(2));
    std::thread::sleep(Duration::from_millis(900));
    assert_eq!(playing.status("OPTIONS", &[], ""), 200);
    playing.end_session();
}

#[test]
fn the_number_of_connections_is_limited() {
    let (receiver, _) = start(config());
    let mut senders: Vec<_> = (0..MAX_CONNECTIONS_PER_ADDRESS).map(|_| Sender::connect(&receiver)).collect();
    for sender in &mut senders {
        assert_eq!(sender.status("OPTIONS", &[], ""), 200);
    }
    assert!(Sender::connect(&receiver).is_closed());
    // from another address
    let mut other = Sender::connect_from(&receiver, OTHER);
    assert_eq!(other.status("OPTIONS", &[], ""), 200);
    drop(senders.pop());
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(Sender::connect(&receiver).status("OPTIONS", &[], ""), 200);
    // stopping doesn't wait for them
    let start = Instant::now();
    drop(receiver);
    assert!(start.elapsed() < Duration::from_secs(1));
}

#[test]
fn invalid_requests_end_the_connection() {
    let (receiver, _) = start(config());
    let mut sender = Sender::connect(&receiver);
    let answer = sender.try_request("OPTIONS", &[("Transfer-Encoding", "chunked")], b"").unwrap();
    assert_eq!((answer.status, answer.header("Connection")), (400, "close"));
    assert!(sender.is_closed());
}

#[test]
fn progress_messages() {
    assert_eq!(parse_progress("0/44100/441000", 44100), Some((10, 1)));
    // the wrong way round
    assert_eq!(parse_progress("44100/0/441000", 44100), Some((10, 1)));
    for bad in ["", "1/2", "1/2/3/4", "a/b/c", "5/6/4", "0/9/8", "-1/0/1", "0/0/99999999999999999999999"] {
        assert_eq!(parse_progress(bad, 44100), None, "{bad}");
    }
}

/// A sender's remote control service (without its announcement).
#[test]
fn dacp_commands() {
    let listener = TcpListener::bind((LOCAL, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let service = std::thread::spawn(move || {
        let mut answers = ["HTTP/1.1 204 No Content\r\n\r\n", "HTTP/1.1 403 Forbidden\r\n\r\n"].into_iter();
        std::iter::from_fn(|| {
            let answer = answers.next()?;
            let mut stream = listener.accept().unwrap().0;
            let mut data = [0; 1000];
            let n = stream.read(&mut data).unwrap();
            stream.write_all(answer.as_bytes()).unwrap();
            Some(String::from_utf8(data[..n].to_vec()).unwrap())
        })
        .collect::<Vec<_>>()
    });
    let (receiver, _) = start(config());
    receiver.shared.set_remote(dacp_remote(LOCAL).unwrap());
    receiver.shared.state().dacp_port = Some(port);
    assert!(receiver.send(RemoteCommand::Next));
    assert!(!receiver.send(RemoteCommand::Seek(1500)));
    assert_eq!(receiver.shared.state().dacp_port, None);
    let requests = service.join().unwrap();
    assert!(requests[0].starts_with("GET /ctrl-int/1/nextitem HTTP/1.1\r\n"));
    assert!(requests[0].contains("\r\nActive-Remote: 2543110914\r\n"));
    assert!(requests[1].contains("setproperty?dacp.playingtime=1500 "));
}

/// An iPhone ends the stream after half a minute of pause and stays connected.
#[test]
fn a_paused_iphone_stays_the_sender() {
    use crate::airplay2::plist::Plist;
    const PLIST: (&str, &str) = ("Content-Type", "application/x-apple-binary-plist");
    let (receiver, events) = start_with(config(), 1000, 300);
    let mut phone = Sender::connect(&receiver);
    let mut request = |method: &str, content: Plist| {
        phone.try_request(method, &[PLIST], &content.to_binary()).unwrap().status
    };
    let stream = || {
        let stream = Plist::dict([
            ("type", 103.into()),
            ("audioFormat", 0x40000.into()),
            ("shk", vec![7u8; 32].into()),
        ]);
        Plist::dict([("streams", vec![stream].into())])
    };
    let rate = |rate: i64| Plist::dict([("rate", rate.into()), ("rtpTime", 5.into())]);
    assert_eq!(request("SETUP", Plist::dict([("timingProtocol", "PTP".into())])), 200);
    // (it isn't more than a guest yet)
    assert_eq!((receiver.client(), receiver.is_paused()), (None, false));
    assert_eq!(request("SETUP", stream()), 200);
    assert_eq!(request("SETRATEANCHORTIME", rate(1)), 200);
    assert_eq!((receiver.client(), receiver.is_paused()), (Some(LOCAL), false));
    receiver.shared.state().duration = 200;
    receiver.shared.state().position = 20;

    assert_eq!(request("SETRATEANCHORTIME", rate(0)), 200);
    assert!(receiver.is_paused());
    let progress = Some(Progress { duration: 200, position: 20 });
    // (the connection isn't closed for being silent)
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(request("TEARDOWN", stream()), 200);
    assert_eq!((receiver.client(), receiver.is_paused()), (Some(LOCAL), true));
    assert_eq!(receiver.progress(), progress);
    std::thread::sleep(Duration::from_millis(700));

    assert_eq!(request("SETUP", stream()), 200);
    assert_eq!(request("SETRATEANCHORTIME", rate(1)), 200);
    assert_eq!((receiver.client(), receiver.is_paused()), (Some(LOCAL), false));
    assert_eq!(receiver.progress(), progress);
    assert!(lock(&events.tracks).is_empty());
    // another sender takes over, and what it leaves isn't the iPhone's
    assert_eq!(request("TEARDOWN", stream()), 200);
    let mut other = Sender::connect_from(&receiver, OTHER);
    other.start_session(false);
    assert_eq!((receiver.client(), receiver.is_paused()), (Some(OTHER), false));
    other.end_session();
    assert_eq!((receiver.client(), receiver.progress()), (None, None));

    assert_eq!(request("SETUP", stream()), 200);
    assert_eq!(request("TEARDOWN", stream()), 200);
    assert_eq!(receiver.client(), Some(LOCAL));
    drop(phone);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(receiver.client(), None);
}

/// Many connections with anything on them, some closed in the middle: the receiver still takes a new sender.
#[test]
fn any_connection() {
    any_connection_to(ReceiverConfig { home: Some(Vec::new()), ..config() });
}

#[test]
fn any_connection_with_video() {
    any_connection_to(video_config(&PROFILES[0]).0);
}

fn any_connection_to(config: ReceiverConfig) {
    let (receiver, _) = start(config);
    let known: Vec<Vec<u8>> = [
        ("OPTIONS", "*", "Apple-Challenge: AAECAwQFBgcICQoLDA0ODw==\r\n", ""),
        ("ANNOUNCE", "rtsp://h/1", "Content-Type: application/sdp\r\n", SDP),
        ("SETUP", "rtsp://h/1", "Transport: RTP/AVP/UDP;unicast;control_port=6001;timing_port=6002\r\n", ""),
        ("RECORD", "rtsp://h/1", "RTP-Info: seq=1000;rtptime=88200\r\n", ""),
        ("FLUSH", "rtsp://h/1", "RTP-Info: seq=1000;rtptime=88200\r\n", ""),
        ("GET_PARAMETER", "rtsp://h/1", "", "volume\r\n"),
        ("SET_PARAMETER", "rtsp://h/1", "Content-Type: text/parameters\r\n", "volume: -20.5\r\n"),
        ("SET_PARAMETER", "rtsp://h/1", "Content-Type: text/parameters\r\n", "progress: 1/44100/88200\r\n"),
        ("SET_PARAMETER", "rtsp://h/1", "Content-Type: application/x-dmap-tagged\r\n", "mlit\0\0\0\0"),
        ("SET_PARAMETER", "rtsp://h/1", "Content-Type: image/jpeg\r\n", "\u{1}\u{2}\u{3}"),
        ("GET", "/info", "", ""),
        ("POST", "/pair-setup", "", "\u{6}\u{1}\u{1}\0\u{1}\0"),
        ("POST", "/pair-verify", "", "\u{6}\u{1}\u{1}"),
        ("TEARDOWN", "rtsp://h/1", "", ""),
        ("POST", "/reverse", "X-Apple-Session-ID: 1\r\n", ""),
        ("POST", "/play", "X-Apple-Session-ID: 1\r\n", "Content-Location: mlhls://localhost/master.m3u8\n"),
        ("GET", "/server-info", "", ""),
        ("POST", "/fp-setup2", "", "abc"),
    ]
    .iter()
    .map(|(method, target, headers, body)| {
        format!(
            "{method} {target} RTSP/1.0\r\nCSeq: 1\r\n{headers}Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    })
    .collect();
    fuzz(80, |random| {
        spare_ports();
        // (not from a given address: Windows would soon run out of ports for that)
        let mut sender = Sender(TcpStream::connect((LOCAL, receiver.port())).unwrap());
        for _ in 0..random.below(12) {
            let mut data = random.pick(&known).clone();
            if random.chance(3) {
                random.damage(&mut data);
            }
            if sender.0.write_all(&data).is_err() {
                break;
            }
        }
        if random.chance(2) {
            // (what was answered so far; the sender doesn't wait for the rest)
            let _ = sender.0.set_read_timeout(Some(Duration::from_millis(5)));
            let _ = sender.0.read(&mut [0; 4096]);
        }
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while Sender::connect(&receiver).try_request("OPTIONS", &[], b"").is_err() {
        assert!(Instant::now() < deadline, "no connection is possible any more");
        std::thread::sleep(Duration::from_millis(20));
    }
    Sender::connect(&receiver).start_session(true);
}

/// One of the test receivers, and what it writes.
fn video_config(profile: &Profile) -> (ReceiverConfig, Written) {
    let (log, written) = test_log();
    let video = VideoConfig {
        features: profile.features,
        legacy: profile.legacy,
        who: "test".into(),
        log,
        screen: None,
        player: None,
    };
    let home = profile.home.then(Vec::new);
    (ReceiverConfig { name: profile.name.into(), home, video: Some(video), ..config() }, written)
}

fn read_until(stream: &mut TcpStream, end: &str) -> String {
    let mut data = Vec::new();
    while !data.ends_with(end.as_bytes()) {
        let mut byte = [0];
        stream.read_exact(&mut byte).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&data)));
        data.push(byte[0]);
    }
    String::from_utf8(data).unwrap()
}

/// What YouTube does: a reverse connection, /play with an address on the phone, and the playlist.
#[test]
fn an_app_offers_a_video() {
    for profile in [&PROFILES[0], &OLD_RECEIVER] {
        let (config, written) = video_config(profile);
        let (receiver, _) = start(config);
        let open = || Sender::connect(&receiver).0;
        let ask = |stream: &mut TcpStream, first: &str, body: &str| {
            let head =
                "X-Apple-Session-ID: 1bd6ceeb-fffd-456c-a09c-996053a7a08c\r\nUser-Agent: YouTube/1.2\r\n";
            let size = body.len();
            write!(stream, "{first} HTTP/1.1\r\n{head}Content-Length: {size}\r\n\r\n{body}").unwrap();
            read_until(stream, "\r\n\r\n")
        };
        let mut reverse = open();
        let answer = ask(&mut reverse, "POST /reverse", "");
        assert!(answer.starts_with("HTTP/1.1 101 Switching Protocols\r\n"), "{answer}");
        assert!(answer.contains("Upgrade: PTTH/1.0\r\n"), "{answer}");

        let mut control = open();
        let address = "Content-Location: mlhls://localhost/master.m3u8\nStart-Position: 0\n";
        let answer = ask(&mut control, "POST /play", address);
        assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
        let event = read_until(&mut reverse, "</plist>\n");
        assert!(event.starts_with("POST /event HTTP/1.1\r\n"), "{event}");
        assert!(event.contains("<string>mlhls://localhost/master.m3u8</string>"), "{event}");
        reverse.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").unwrap();
        reverse.write_all(b"POST /event EVENT/1.0\r\nCSeq: 4\r\nContent-Length: 0\r\n\r\n").unwrap();
        assert!(read_until(&mut reverse, "\r\n\r\n").contains("CSeq: 4\r\n"));

        // the receiver ends with both connections open
        let begin = Instant::now();
        drop(receiver);
        assert!(begin.elapsed() < Duration::from_secs(3));
        let text = written.text();
        assert!(text.contains("APP VIDEO: an app wants to play mlhls://localhost/master.m3u8"), "{text}");
        assert!(text.contains("the sender answers with 200"), "{text}");
        assert!(!text.contains("1bd6ceeb") && !text.contains("127.0.0.1"), "{text}");
    }
}

/// The old way with a screen, without a pairing (as UxPlay announces it).
#[test]
fn the_old_receiver_takes_a_screen() {
    use crate::airplay2::plist::Plist;
    let (config, written) = video_config(&OLD_RECEIVER);
    let (receiver, _) = start(config);
    assert!(receiver.shared.services().iter().any(|(_, records)| {
        records.iter().any(|(key, value)| *key == "features" && value == "0x527FFEF7,0x0")
    }));
    let mut sender = Sender::connect(&receiver);
    let kind = [("Content-Type", "application/x-apple-binary-plist")];
    let first = Plist::dict([("timingProtocol", "NTP".into()), ("timingPort", 9.into())]);
    let answer = sender.try_request("SETUP", &kind, &first.to_binary()).unwrap();
    assert_eq!((answer.status, answer.header("Server")), (200, "AirTunes/220.68"));
    let screen = Plist::dict([("type", 110.into()), ("streamConnectionID", 77.into())]);
    let sound = Plist::dict([("type", 96.into()), ("ct", 8.into())]);
    let streams = Plist::dict([("streams", vec![screen, sound].into())]);
    assert_eq!(sender.try_request("SETUP", &kind, &streams.to_binary()).unwrap().status, 200);
    assert_eq!(sender.status("RECORD", &[], ""), 200);
    assert_eq!(sender.status("GET_PARAMETER", &[], "volume\r\n"), 200);
    assert_eq!(sender.status("POST", &[], ""), 200);
    assert_eq!(sender.status("BREW", &[], ""), 501);
    assert_eq!(sender.status("TEARDOWN", &[], ""), 200);
    drop(sender);
    drop(receiver);
    let text = written.text();
    assert!(text.contains("SETUP") && text.contains("<-- 200") && text.contains("TEARDOWN"), "{text}");
}

#[test]
fn any_connection_to_the_old_receiver() {
    let (receiver, _) = start(video_config(&OLD_RECEIVER).0);
    let known =
        [("/pair-setup", 32), ("/pair-verify", 68), ("/fp-setup", 16), ("/fp-setup", 164), ("/info", 9)];
    fuzz(80, |random| {
        spare_ports();
        let mut sender = Sender(TcpStream::connect((LOCAL, receiver.port())).unwrap());
        sender.0.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        for _ in 0..random.below(8) {
            let (path, size) = *random.pick(&known);
            let mut body = random.bytes(size);
            body.resize(size, 1);
            let mut data =
                format!("POST {path} RTSP/1.0\r\nCSeq: 1\r\nContent-Length: {size}\r\n\r\n").into_bytes();
            data.extend(body);
            if random.chance(3) {
                random.damage(&mut data);
            }
            if sender.0.write_all(&data).is_err() {
                break;
            }
        }
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while Sender::connect(&receiver).try_request("OPTIONS", &[], b"").is_err() {
        assert!(Instant::now() < deadline, "no connection is possible any more");
        std::thread::sleep(Duration::from_millis(20));
    }
}
