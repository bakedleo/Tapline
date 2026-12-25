use super::super::events::tests::answer_command;
use super::super::secure_channel::{SecureChannel, Side};
use super::super::srp::SrpClient;
use super::super::tlv8::{Tlv8, TlvError, TlvType};
use super::*;
use crate::fuzz_tests::random_plist;
use crate::output::pipe::AudioPipe;
use crate::receiver::Identity;
use crate::rtsp::Headers;
use crate::test_fuzz::{Fuzzer, fuzz, spare_ports};
use crate::video::ending::By;
use crate::video::log::tests::test_log;
use crate::video::{PROFILES, VideoConfig, screen};
use std::io::Write;
use std::net::{Ipv4Addr, TcpStream};
use std::sync::atomic::AtomicUsize;

const LOCAL: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

#[derive(Default)]
struct Host {
    started: AtomicUsize,
    ended: AtomicUsize,
    details: Mutex<String>,
    remotes: Mutex<Vec<(IpAddr, bool)>>,
    homes: Mutex<Vec<Vec<Controller>>>,
}

impl Ap2Host for Host {
    fn session_started(&self, _: u64, _: Arc<Ap2Session>) {
        self.started.fetch_add(1, Relaxed);
    }
    fn session_ended(&self, _: &Arc<Ap2Session>) {
        self.ended.fetch_add(1, Relaxed);
    }
    fn remote_control(&self, client: IpAddr, available: bool) {
        lock(&self.remotes).push((client, available));
    }
    fn sender_details(&self, details: String) {
        *lock(&self.details) = details;
    }
    fn announcement_changed(&self) {}
    fn home_changed(&self, controllers: Vec<Controller>) {
        lock(&self.homes).push(controllers);
    }
    fn has_session(&self) -> bool {
        self.started.load(Relaxed) > self.ended.load(Relaxed)
    }
}

struct Silent;
impl AudioHost for Silent {
    fn speaker_gain(&self) -> f32 {
        1.
    }
    fn on_pcm(&self, _: &[f32], _: u32, _: i64) {}
    fn on_flush(&self) {}
    fn play(&self, _: Arc<AudioPipe>) -> std::io::Result<std::thread::JoinHandle<()>> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

fn service() -> (Ap2Service, Arc<Host>) {
    service_with("")
}

fn service_with(password: &str) -> (Ap2Service, Arc<Host>) {
    service_in(password, None)
}

fn service_in(password: &str, home: Option<Vec<Controller>>) -> (Ap2Service, Arc<Host>) {
    service_of(password, home, None)
}

fn service_of(
    password: &str,
    home: Option<Vec<Controller>>,
    video: Option<VideoConfig>,
) -> (Ap2Service, Arc<Host>) {
    let config = ReceiverConfig {
        name: "Test".into(),
        identity: Identity { hw_address: [0x00, 0x11, 0x22, 0xaa, 0xbb, 0xcc], ..Identity::generate() },
        manufacturer: "Zehner Software".into(),
        model: "Tapline".into(),
        airplay1: true,
        airplay2: true,
        password: password.into(),
        home,
        relay: true,
        video,
    };
    let host = Arc::new(Host::default());
    let weak: Weak<Host> = Arc::downgrade(&host);
    (Ap2Service::new(Arc::new(config), weak, Arc::new(Silent)), host)
}

fn request(method: &str, target: &str, body: Option<&Plist>) -> Request {
    let mut headers = Headers::default();
    headers.set("Content-Type", PLIST_TYPE);
    let body = body.map(Plist::to_binary).unwrap_or_default();
    Request { method: method.into(), target: target.into(), version: "RTSP/1.0".into(), headers, body }
}

fn send(service: &Ap2Service, connection: &mut Ap2Connection, request: &Request) -> (u16, Plist) {
    assert!(service.accepts(connection, request));
    let mut response = Response::default();
    service.handle(connection, request, (LOCAL, LOCAL), -12.5, &mut response);
    (response.status, Plist::from_binary(&response.body).unwrap_or(Plist::Bool(false)))
}

fn setup(plist: &Plist) -> Request {
    request("SETUP", "rtsp://127.0.0.1/1", Some(plist))
}

fn stream(items: &[(&str, Plist)]) -> Request {
    let mut stream = Plist::dict([("shk", vec![7u8; 32].into())]);
    for (key, value) in items {
        stream.set(key, value.clone());
    }
    setup(&Plist::dict([("streams", vec![stream].into())]))
}

fn record(records: &TxtRecords, key: &str) -> String {
    records.iter().find(|(k, _)| *k == key).unwrap().1.clone()
}

#[test]
fn describes_itself() {
    let (service, _) = service();
    let records = service.airplay_records();
    assert_eq!(record(&records, "features"), "0x405FCA00,0x18340");
    assert_eq!(record(&records, "deviceid"), "00:11:22:AA:BB:CC");
    assert_eq!(record(&records, "manufacturer"), "Zehner Software");
    let pk = record(&records, "pk");
    assert!(pk.len() == 64 && !pk.contains(char::is_uppercase));

    let mut connection = service.connection(1);
    let (status, info) = send(&service, &mut connection, &request("GET", "/info", None));
    assert_eq!(status, 200);
    assert_eq!(info.get("deviceID").as_str(), "00:11:22:AA:BB:CC");
    assert_eq!(info.get("features").as_uint(), Some(FEATURES));
    assert_eq!(info.get("name").as_str(), "Test");
    assert_eq!(info.get("pk").as_data().len(), 32);
    assert_eq!(info.get("initialVolume").as_real(), Some(-12.5));
    assert!(!connection.in_use);
    for method in ["ANNOUNCE", "TEARDOWN", "RECORD", "OPTIONS"] {
        assert!(!service.accepts(&connection, &request(method, "rtsp://127.0.0.1/1", None)), "{method}");
    }
}

#[test]
fn group_and_session_are_told() {
    const GROUP: &str = "F1E2D3C4-B5A6-4798-8899-AABBCCDDEEFF";
    let (service, host) = service();
    let announced = || {
        let records = service.airplay_records();
        let flags = record(&records, "flags");
        // (what's announced in the network stays the same)
        let fixed = service.announced_records();
        assert_eq!(record(&fixed, "gid"), service.config.identity.pi);
        assert_eq!([record(&fixed, "flags"), record(&service.raop_records(), "sf")], ["0x4", "0x4"]);
        (record(&records, "gid"), record(&records, "gcgl"), flags)
    };
    let alone = (service.config.identity.pi.clone(), "0".to_owned(), "0x4".to_owned());
    assert_eq!(announced(), alone);

    let mut plist = Plist::dict([
        ("timingProtocol", "PTP".into()),
        ("groupUUID", GROUP.into()),
        ("groupContainsGroupLeader", true.into()),
        ("model", "iPhone14,2".into()),
        ("osName", "iPhone OS".into()),
        ("osVersion", "18.2".into()),
        ("sourceVersion", "770.8.1".into()),
        ("name", "private".into()),
    ]);
    let mut connection = service.connection(1);
    let (status, answer) = send(&service, &mut connection, &setup(&plist));
    assert_eq!(status, 200);
    assert!(answer.get("eventPort").as_int().unwrap() > 0);
    assert_eq!(answer.get("timingPeerInfo").get("ID").as_str(), "127.0.0.1");
    assert_eq!(*lock(&host.details), "iPhone14,2, iPhone OS 18.2, AirPlay 770.8.1");
    assert_eq!(announced(), (GROUP.into(), "1".into(), "0x4".into()));

    // an invalid id is ignored, and another connection doesn't end the group
    let mut other = service.connection(2);
    plist.set("groupUUID", "not a uuid; really");
    assert_eq!(send(&service, &mut other, &setup(&plist)).0, 200);
    service.connection_closed(&mut other);
    assert_eq!(announced().0, GROUP);

    let play = stream(&[("type", 103.into()), ("audioFormat", 0x40000.into()), ("spf", 352.into())]);
    let (status, answer) = send(&service, &mut connection, &play);
    assert_eq!(status, 200);
    let answer = &answer.get("streams").as_array()[0];
    assert!(answer.get("dataPort").as_int().unwrap() > 0);
    assert_eq!(answer.get("audioBufferSize").as_uint(), Some(AUDIO_BUFFER_SIZE as u64));
    assert_eq!(announced().2, "0x20004");

    // only the stream ends
    let end = Plist::dict([("streams", vec![Plist::dict([("type", 103.into())])].into())]);
    assert_eq!(
        send(&service, &mut connection, &request("TEARDOWN", "rtsp://127.0.0.1/1", Some(&end))).0,
        200
    );
    assert_eq!(announced(), (GROUP.into(), "1".into(), "0x4".into()));
    assert!(connection.events.is_some());
    assert_eq!((host.started.load(Relaxed), host.ended.load(Relaxed)), (1, 1));

    service.connection_closed(&mut connection);
    assert_eq!(announced(), alone);
}

/// An Apple TV looks in while an iPhone plays (or has paused): the iPhone stays in control.
#[test]
fn only_a_stream_takes_the_control() {
    const VISITOR: IpAddr = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));
    let (service, host) = service();
    let details = |model: &str, group: &str| {
        setup(&Plist::dict([
            ("timingProtocol", "PTP".into()),
            ("model", model.into()),
            ("groupUUID", group.into()),
        ]))
    };
    let play = stream(&[("type", 103.into()), ("audioFormat", 0x40000.into())]);
    let from = |connection: &mut Ap2Connection, client, request: &Request| {
        let mut response = Response::default();
        service.handle(connection, request, (client, LOCAL), 0., &mut response);
        assert_eq!(response.status, 200);
    };
    let state = || (lock(&host.details).clone(), record(&service.airplay_records(), "gid"));
    let phone = || ("iPhone17,3".to_owned(), "AAAA".to_owned());

    let mut first = service.connection(1);
    from(&mut first, LOCAL, &details("iPhone17,3", "AAAA"));
    from(&mut first, LOCAL, &play);
    assert_eq!(state(), phone());
    lock(&host.remotes).clear();

    for paused in [false, true] {
        if paused {
            service.end_session(&mut first);
        }
        let mut visitor = service.connection(2);
        from(&mut visitor, VISITOR, &details("AppleTV14,1", "BBBB"));
        assert_eq!((state(), service.control.lock().unwrap().owner), (phone(), 1));
        service.connection_closed(&mut visitor);
        assert_eq!((state(), service.control.lock().unwrap().owner), (phone(), 1));
    }
    assert!(lock(&host.remotes).is_empty());

    // it plays: now it has the control, whatever becomes of the first one
    let mut second = service.connection(3);
    from(&mut second, VISITOR, &details("AppleTV14,1", "BBBB"));
    from(&mut second, VISITOR, &play);
    assert_eq!(state(), ("AppleTV14,1".into(), "BBBB".into()));
    service.connection_closed(&mut first);
    assert_eq!(state().1, "BBBB");
    service.connection_closed(&mut second);
    assert_eq!(state().1, service.config.identity.pi);
    assert_eq!(*lock(&host.remotes), [(LOCAL, false), (VISITOR, false)]);

    // somebody plays with AirPlay 1
    host.started.fetch_add(1, Relaxed);
    let mut visitor = service.connection(4);
    from(&mut visitor, VISITOR, &details("AppleTV14,1", "BBBB"));
    assert_eq!(service.control.lock().unwrap().owner, 0);
}

/// Runs the transient pair-setup; whether the answer to the proof is the receiver's, or its error.
fn pair(service: &Ap2Service, connection: &mut Ap2Connection, password: &str) -> Result<(), u8> {
    let mut post = |tlv: Tlv8| {
        let mut request = request("POST", "/pair-setup", None);
        request.body = tlv.encode();
        let mut response = Response::default();
        service.handle(connection, &request, (LOCAL, LOCAL), 0., &mut response);
        assert_eq!(response.status, 200);
        let answer = Tlv8::decode(&response.body).unwrap();
        answer.byte(TlvType::Error).map_or(Ok(answer), Err)
    };
    let m2 = post(Tlv8::new().with_byte(TlvType::State, 1).with_byte(TlvType::Flags, 0x10))?;
    let client = SrpClient::new("Pair-Setup", password);
    let (salt, key) = (m2.get(TlvType::Salt).unwrap(), m2.get(TlvType::PublicKey).unwrap());
    let (proof, _) = client.process_challenge(salt, key).unwrap();
    post(
        Tlv8::new()
            .with_byte(TlvType::State, 3)
            .with(TlvType::PublicKey, client.public_key())
            .with(TlvType::Proof, proof),
    )
    .map(|_| ())
}

#[test]
fn a_home_adds_and_removes_the_receiver() {
    let (service, host) = service_in("", Some(Vec::new()));
    let records = service.airplay_records();
    assert_eq!(record(&records, "features"), "0x405FCA00,0x1C340");
    assert_eq!(record(&records, "serialNumber"), "001122AABBCC");
    assert_eq!(record(&records, "flags"), "0x4");
    let ask = |connection: &mut Ap2Connection, path: &str| {
        let mut request = request("POST", path, None);
        request.body =
            Tlv8::new().with(TlvType::Identifier, *b"phone").with(TlvType::PublicKey, [1; 32]).encode();
        let mut response = Response::default();
        service.handle(connection, &request, (LOCAL, LOCAL), 0., &mut response);
        Tlv8::decode(&response.body).unwrap().byte(TlvType::Error)
    };
    let mut connection = service.connection(1);
    assert!(ask(&mut connection, "/pair-add").is_some());
    assert_eq!(send(&service, &mut connection, &request("POST", "/configure", None)).0, 470);
    assert_eq!(pair(&service, &mut connection, "3939"), Ok(()));
    assert!(ask(&mut connection, "/pair-list").is_some());
    assert!(lock(&host.homes).is_empty());
    assert_eq!(ask(&mut connection, "/pair-add"), None);
    // as the Home app does it, on the same connection
    assert_eq!(ask(&mut connection, "/pair-list"), None);
    assert_eq!(*lock(&host.homes), [[Controller { id: "phone".into(), key: [1; 32], admin: true }]]);
    assert_eq!(record(&service.airplay_records(), "flags"), "0x404");
    let configure =
        Plist::dict([("ConfigurationDictionary", Plist::dict([("Enable_HK_Access_Control", false.into())]))]);
    // that isn't the end of it on the connection which has just added the receiver
    let (status, answer) = send(&service, &mut connection, &request("POST", "/configure", Some(&configure)));
    assert_eq!((status, answer.get("Enable_HK_Access_Control").as_bool()), (200, Some(true)));
    assert_eq!(answer.get("Identifier").as_str(), service.config.identity.pi);
    assert_eq!(answer.get("PublicKey").as_data().len(), 32);

    // everybody can still play, but not change the home
    let mut connection = service.connection(2);
    assert_eq!(pair(&service, &mut connection, "3939"), Ok(()));
    assert!(ask(&mut connection, "/pair-list").is_some());
    assert!(ask(&mut connection, "/pair-remove").is_some());
    let phase1 = setup(&Plist::dict([("timingProtocol", "PTP".into())]));
    assert_eq!(send(&service, &mut connection, &phase1).0, 200);
    assert_eq!(lock(&host.homes).len(), 1);
}

#[test]
fn a_password_is_needed_first() {
    let (service, host) = service_with("secret");
    assert_eq!(record(&service.airplay_records(), "flags"), "0x84");
    let phase1 = setup(&Plist::dict([("timingProtocol", "PTP".into())]));
    let play = stream(&[("type", 103.into()), ("audioFormat", 0x40000.into())]);
    let mut connection = service.connection(1);
    assert_eq!(send(&service, &mut connection, &request("GET", "/info", None)).0, 200);
    assert_eq!(send(&service, &mut connection, &request("POST", "/pair-pin-start", None)).0, 200);
    let refused = |connection: &mut Ap2Connection| {
        for request in [&phase1, &play, &request("SETPEERS", "/", None), &request("POST", "/command", None)] {
            assert_eq!(send(&service, connection, request).0, 470);
        }
    };
    refused(&mut connection);
    assert_eq!(pair(&service, &mut connection, "3939"), Err(TlvError::Authentication as u8));
    refused(&mut connection);
    assert_eq!(pair(&service, &mut connection, "secret"), Ok(()));
    assert_eq!(send(&service, &mut connection, &phase1).0, 200);
    assert_eq!(send(&service, &mut connection, &play).0, 200);
    assert_eq!(host.started.load(Relaxed), 1);

    // guessing is slow
    let mut guesser = service.connection(2);
    for _ in 0..MAX_WRONG_PASSWORDS {
        assert_eq!(pair(&service, &mut guesser, "guess"), Err(TlvError::Authentication as u8));
    }
    let mut again = service.connection(3);
    assert_eq!(pair(&service, &mut again, "secret"), Err(TlvError::Backoff as u8));
    lock(&service.wrong_passwords)[0].2 -= WRONG_PASSWORD_WAIT;
    assert_eq!(pair(&service, &mut again, "secret"), Ok(()));
}

#[test]
fn rejects_what_it_cannot_play() {
    let (service, host) = service();
    let mut connection = service.connection(1);
    let mut status = |request: Request| send(&service, &mut connection, &request).0;
    let alac = |sr: i64, spf: i64| {
        stream(&[("type", 96.into()), ("ct", 2.into()), ("sr", sr.into()), ("spf", spf.into())])
    };
    for (rate, frames) in [(0, 352), (-1, 352), (96000, 352), (44100, 0), (44100, 8193), (44100, -1)] {
        assert_eq!(status(alac(rate, frames)), 501);
    }
    assert_eq!(status(stream(&[("type", 96.into())])), 501);
    assert_eq!(status(stream(&[("type", 110.into()), ("ct", 2.into())])), 501);
    assert_eq!(status(stream(&[("type", 96.into()), ("ct", 2.into()), ("shk", vec![1u8; 31].into())])), 400);
    let mut garbage = setup(&Plist::Bool(true));
    assert_eq!(status(garbage.clone()), 400);
    garbage.body = b"bplist00garbage".to_vec();
    assert_eq!(status(garbage), 400);

    let post = |path: &str, body: &[u8]| Request { body: body.to_vec(), ..request("POST", path, None) };
    for path in ["/pair-setup", "/pair-verify", "/fp-setup"] {
        assert_eq!(status(post(path, b"\x01")), 400, "{path}");
    }
    assert_eq!(status(post("/pair-add", b"")), 501);
    assert_eq!(status(post("/feedback", b"")), 200);
    let anchor = Plist::dict([("rate", 1.into())]);
    assert_eq!(status(request("SETRATEANCHORTIME", "x", Some(&anchor))), 455);
    assert_eq!(status(request("SETRATEANCHORTIME", "x", None)), 400);
    assert_eq!(status(request("FLUSHBUFFERED", "x", Some(&anchor))), 200);
    assert_eq!(status(request("SETRATE", "x", None)), 501);
    assert_eq!(host.started.load(Relaxed), 0);
}

#[test]
fn reads_the_network_time() {
    let time = |secs: u64, fraction: u64| {
        network_time_ns(&Plist::dict([
            ("networkTimeSecs", secs.into()),
            ("networkTimeFrac", fraction.into()),
        ]))
    };
    assert_eq!(time(5, 1 << 63), Some(5_500_000_000));
    assert_eq!(time((1 << 32) - 1, u64::MAX), Some(4_294_967_295_999_999_999));
    assert_eq!(time(1 << 32, 0), None);
    assert_eq!(network_time_ns(&Plist::dict([])), None);
}

#[test]
fn remote_commands() {
    let (service, _) = service();
    assert!(!service.send(RemoteCommand::Play));
    assert!(!service.send_volume(0.5));
    let command = RemoteCommand::Seek(61_500).plist("GROUP");
    assert_eq!(command.get("modernMediaRemoteCommand").as_str(), "24");
    let params = command.get("params");
    assert_eq!(params.get("kMRMediaRemoteOptionPlaybackPosition").as_real(), Some(61.5));
    assert_eq!(params.get("kMRMediaRemoteOptionCommandID").as_str().len(), 36);
    let archive =
        Plist::from_binary(params.get("kMRMediaRemoteOptionDestinationDeviceUIDs").as_data()).unwrap();
    assert_eq!(archive.get("$objects").as_array()[2].as_str(), "GROUP");
    assert_eq!(create_uuid().as_bytes()[14], b'4');
}

/// Another device sees and controls what an iPhone plays.
#[test]
fn passes_messages_between_other_devices_and_the_sender() {
    const OK: &str = "RTSP/1.0 200 OK\r\n\r\n";
    let (service, _) = service();
    let flags = || record(&service.airplay_records(), "flags");
    let data = |bytes: &[u8]| Plist::dict([("params", Plist::dict([("data", bytes.to_vec().into())]))]);
    let post = |connection: &mut Ap2Connection, stream: &str, bytes: &[u8]| {
        let mut request = request("POST", "/command", Some(&data(bytes)));
        request.headers.set("X-Apple-StreamID", stream);
        assert_eq!(send(&service, connection, &request).0, 200);
    };
    let read = |(stream, cipher): &mut (TcpStream, SecureChannel), answer: &str| {
        let (head, body) = answer_command(stream, cipher, answer);
        let id = head.split("X-Apple-StreamID: ").nth(1).map(|rest| rest.lines().next().unwrap().to_owned());
        (id.unwrap_or_default(), body)
    };
    // paired, and connected to the event port of phase 1
    let connect = |id: u64, phase1: &Plist| {
        let mut connection = service.connection(id);
        assert_eq!(pair(&service, &mut connection, "3939"), Ok(()));
        let (status, answer) = send(&service, &mut connection, &setup(phase1));
        assert_eq!(status, 200);
        let port = answer.get("eventPort").as_uint().unwrap() as u16;
        let stream = TcpStream::connect((LOCAL, port)).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let secret = connection.pairing.shared_secret().unwrap();
        let events = (stream, SecureChannel::for_events(secret, Side::Accessory));
        let start = Instant::now();
        while current(&connection.channel).is_none() {
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(5));
        }
        (connection, events)
    };
    let sender = Plist::dict([("timingProtocol", "PTP".into()), ("senderSupportsRelay", true.into())]);
    let controller = Plist::dict([("timingProtocol", "None".into()), ("isRemoteControlOnly", true.into())]);
    let play = stream(&[("type", 103.into()), ("audioFormat", 0x40000.into())]);
    let control = setup(&Plist::dict([("streams", vec![Plist::dict([("type", 130.into())])].into())]));

    let (mut phone, mut phone_events) = connect(1, &sender);
    assert_eq!(flags(), "0x4");
    assert_eq!(send(&service, &mut phone, &play).0, 200);
    assert_eq!(flags(), "0x20804");

    let (mut pad, mut pad_events) = connect(2, &controller);
    assert_eq!(service.control.lock().unwrap().owner, 1);
    for id in 1..=2 {
        let (_, answer) = send(&service, &mut pad, &control);
        assert_eq!(answer.get("streams").as_array()[0].get("streamID").as_uint(), Some(id));
    }
    // every stream of the controller is a session of its own with the sender
    for (stream, sender_stream) in [("1", 1), ("2", 2)] {
        post(&mut pad, stream, b"hello");
        let (id, create) = read(&mut phone_events, OK);
        assert_eq!((&*id, create.get("type").as_str()), ("", "remoteConrolSessionCreate"));
        assert_eq!(create.get("streamID").as_uint(), Some(sender_stream));
        assert_eq!(read(&mut phone_events, OK), (sender_stream.to_string(), data(b"hello")));
    }
    post(&mut pad, "2", b"pause");
    // (a refusal of the sender changes nothing)
    assert_eq!(read(&mut phone_events, "RTSP/1.0 400 Bad\r\n\r\n"), ("2".into(), data(b"pause")));
    post(&mut phone, "2", b"the song");
    assert_eq!(read(&mut pad_events, OK), ("2".into(), data(b"the song")));
    post(&mut phone, "9", b"for nobody");
    assert!(!pad.closing().load(Acquire));

    // the iPhone ends its stream in a longer pause, but stays connected
    let teardown =
        Plist::dict([("streams", vec![Plist::dict([("type", 103.into()), ("streamID", 1.into())])].into())]);
    let teardown = request("TEARDOWN", "rtsp://127.0.0.1/1", Some(&teardown));
    assert_eq!(send(&service, &mut phone, &teardown).0, 200);
    assert_eq!(flags(), "0x804");
    post(&mut pad, "1", b"play");
    assert_eq!(read(&mut phone_events, OK), ("1".into(), data(b"play")));

    // a controller that refuses a message has left
    post(&mut phone, "1", b"news");
    read(&mut pad_events, "RTSP/1.0 400 Bad\r\n\r\n");
    let start = Instant::now();
    while !pad.closing().load(Acquire) {
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(5));
    }
    service.connection_closed(&mut pad);

    // the controllers go with the sender
    let (mut watch, _watch_events) = connect(3, &controller);
    send(&service, &mut watch, &control);
    post(&mut watch, "1", b"hello");
    assert!(!watch.closing().load(Acquire));
    service.connection_closed(&mut phone);
    assert!(watch.closing().load(Acquire));
    assert_eq!(flags(), "0x4");

    // a sender which doesn't take part
    let (mut other, _other_events) = connect(4, &Plist::dict([("timingProtocol", "PTP".into())]));
    send(&service, &mut other, &play);
    assert_eq!(flags(), "0x20004");
}

/// Changes some values of a plist to other ones of any type.
fn change(plist: &mut Plist, random: &mut Fuzzer) {
    let count = match plist {
        Plist::Dict(items) => items.len(),
        Plist::Array(items) => items.len(),
        _ => 0,
    };
    if count == 0 || random.chance(4) {
        *plist = if random.chance(2) { random.number().into() } else { random_plist(random, 2) };
        return;
    }
    let at = random.below(count);
    match plist {
        Plist::Dict(items) if random.chance(6) => drop(items.remove(at)),
        Plist::Dict(items) => change(&mut items[at].1, random),
        Plist::Array(items) => change(&mut items[at], random),
        _ => {}
    }
}

/// Requests in any order, with values that don't fit: they are answered, and the service still works.
#[test]
fn any_requests() {
    let address = |a: &str| Plist::dict([("Addresses", Plist::Array(vec![a.into()])), ("ID", a.into())]);
    let first = Plist::dict([
        ("timingProtocol", "PTP".into()),
        ("groupUUID", "F1E2D3C4-B5A6-4798-8899-AABBCCDDEEFF".into()),
        ("groupContainsGroupLeader", true.into()),
        ("senderSupportsRelay", true.into()),
        ("isRemoteControlOnly", false.into()),
        ("model", "iPhone".into()),
        ("timingPeerInfo", address("127.0.0.1")),
        ("timingPeerList", vec![address("127.0.0.1"), address("fe80::1%5")].into()),
    ]);
    let of_type = |kind: u64| {
        Plist::dict([(
            "streams",
            vec![Plist::dict([
                ("type", kind.into()),
                ("shk", vec![7u8; 32].into()),
                ("audioFormat", 0x40000.into()),
                ("ct", 2.into()),
                ("sr", 44100.into()),
                ("spf", 352.into()),
                ("controlPort", 9.into()),
                ("streamID", 1.into()),
            ])]
            .into(),
        )])
    };
    let anchor = Plist::dict([
        ("rate", 1.into()),
        ("rtpTime", 5000.into()),
        ("networkTimeSecs", 100.into()),
        ("networkTimeFrac", (1u64 << 63).into()),
        ("networkTimeTimelineID", 66.into()),
    ]);
    let flush = Plist::dict([("flushFromSeq", 5.into()), ("flushUntilSeq", 9.into())]);
    let messages = Plist::dict([("params", Plist::dict([("data", vec![1u8; 9].into())]))]);
    let access =
        Plist::dict([("ConfigurationDictionary", Plist::dict([("Enable_HK_Access_Control", false.into())]))]);
    let known = [
        ("SETUP", "/1", &first),
        ("SETUP", "/1", &of_type(103)),
        ("SETUP", "/1", &of_type(96)),
        ("SETUP", "/1", &of_type(130)),
        ("SETUP", "/1", &Plist::dict([("isRemoteControlOnly", true.into())])),
        ("SETRATEANCHORTIME", "/1", &anchor),
        ("FLUSHBUFFERED", "/1", &flush),
        ("FLUSH", "/1", &Plist::Null),
        ("SETPEERS", "/1", &Plist::Array(vec!["127.0.0.1".into(), "::1".into()])),
        ("SETPEERSX", "/1", &vec![address("127.0.0.1")].into()),
        ("SETRATE", "/1", &anchor),
        ("RECORD", "/1", &Plist::Null),
        ("TEARDOWN", "/1", &of_type(103)),
        ("TEARDOWN", "/1", &Plist::dict([])),
        ("POST", "/command", &messages),
        ("POST", "/feedback", &Plist::Null),
        ("POST", "/configure", &access),
        ("POST", "/pair-add", &Plist::Null),
        ("POST", "/pair-list", &Plist::Null),
        ("GET", "/info", &Plist::Null),
    ];
    // music only, and with a screen
    any_requests_to(&service_in("", Some(Vec::new())), &known);
    let screen = Plist::dict([("streamConnectionID", (-5).into()), ("type", 110.into())]);
    let sound = Plist::dict([("type", 96.into()), ("streamConnections", Plist::dict([])), ("ct", 8.into())]);
    let mut first = first.clone();
    first.set("isScreenMirroringSession", true);
    first.set("combinedGetInfoWithControlSetup", true);
    first.set("ekey", vec![1u8; 72]);
    first.set("timingPort", 9);
    let both = Plist::dict([("streams", vec![screen, sound].into())]);
    let of_screen = [("SETUP", "/1", &first), ("SETUP", "/1", &both), ("TEARDOWN", "/1", &both)];
    let known = [&of_screen[..], &known].concat();
    let (log, _) = test_log();
    let video = video_config(log);
    any_requests_to(&service_of("", Some(Vec::new()), Some(video)), &known);
}

fn any_requests_to((service, host): &(Ap2Service, Arc<Host>), known: &[(&str, &str, &Plist)]) {
    fuzz(60, |random| {
        spare_ports();
        let mut connections = [service.connection(1), service.connection(2)];
        for _ in 0..12 {
            let connection = &mut connections[random.below(2)];
            let (method, path, body) = random.pick(known);
            let mut body = (*body).clone();
            if !random.chance(3) {
                change(&mut body, random);
            }
            let mut request = request(method, path, Some(&body));
            if random.chance(8) {
                random.damage(&mut request.body);
            }
            if random.chance(2) {
                request.headers.set("X-Apple-StreamID", random.number().to_string());
            }
            if service.accepts(connection, &request) {
                let mut response = Response::default();
                service.handle(connection, &request, (LOCAL, LOCAL), -12.5, &mut response);
                assert!(matches!(response.status, 200 | 400 | 455 | 470 | 501), "{}", response.status);
            }
        }
        for connection in &mut connections {
            service.connection_closed(connection);
        }
        assert!(!host.has_session() && service.player().is_none());
    });
}

/// The screen with its sound beside the music, on the connection of an AirPlay 2 sender.
#[test]
fn takes_a_screen_and_music() {
    let (log, written) = test_log();
    let video = video_config(log);
    let (service, host) = service_of("", None, Some(video));
    let mut connection = service.connection(1);
    pair(&service, &mut connection, "3939").unwrap();
    let secret = connection.pairing.shared_secret().unwrap().to_vec();
    let (_, info) = send(&service, &mut connection, &request("GET", "/info", None));
    assert_eq!(info.get("features").as_uint(), Some(PROFILES[0].features));
    assert_eq!(info.get("displays").as_array()[0].get("widthPixels").as_int(), Some(1920));
    assert!(
        info.get("supportedFormats").has("screenStream") && info.get("supportedFormats").has("bufferStream")
    );

    let first = Plist::dict([
        ("timingProtocol", "PTP".into()),
        ("isScreenMirroringSession", true.into()),
        ("combinedGetInfoWithControlSetup", true.into()),
    ]);
    let (status, answer) = send(&service, &mut connection, &setup(&first));
    assert!(status == 200 && answer.get("eventPort").as_int() > Some(0));
    assert_eq!(answer.get("info").get("name").as_str(), "Test");

    // (a negative number is the same as the large one)
    let id = -5i64;
    let screen = Plist::dict([("type", 110.into()), ("streamConnectionID", id.into())]);
    let unknown = Plist::dict([("type", 120.into())]);
    let streams = Plist::dict([("streams", vec![screen.clone(), unknown.clone()].into())]);
    let (status, answer) = send(&service, &mut connection, &setup(&streams));
    assert_eq!((status, answer.get("streams").as_array().len()), (200, 1));
    let port = answer.get("streams").as_array()[0].get("dataPort").as_int().unwrap() as u16;
    let mut sender = TcpStream::connect((LOCAL, port)).unwrap();
    for counter in 0..3 {
        let frame = screen::tests::frame(0x65, 5000);
        let (header, data) = screen::tests::sealed(&secret, id as u64, counter, &frame);
        sender.write_all(&[&header[..], &data].concat()).unwrap();
    }
    drop(sender);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !written.text().contains("3 decrypted, 3 valid frames") {
        assert!(Instant::now() < deadline, "{}", written.text());
        std::thread::sleep(Duration::from_millis(5));
    }

    let alone = |stream: Plist| setup(&Plist::dict([("streams", vec![stream].into())]));
    let sound = Plist::dict([("type", 96.into()), ("ct", 8.into()), ("streamConnections", Plist::dict([]))]);
    let (status, answer) = send(&service, &mut connection, &alone(sound));
    let ports = answer.get("streams").as_array()[0].get("streamConnections").clone();
    assert!(status == 200 && ports.has("streamConnectionTypeRTP") && ports.has("streamConnectionTypeRTCP"));
    assert_eq!(send(&service, &mut connection, &alone(unknown)).0, 501);
    assert!(!host.has_session());

    let music = stream(&[("type", 103.into()), ("audioFormat", 0x40000.into()), ("ct", 2.into())]);
    let (status, answer) = send(&service, &mut connection, &music);
    assert!(status == 200 && answer.get("streams").as_array()[0].get("dataPort").as_int() > Some(0));
    assert!(host.has_session());
    // the end of the screen isn't that of the music
    let end = |kinds: &[i64]| {
        let streams = kinds.iter().map(|kind| Plist::dict([("type", (*kind).into())])).collect::<Vec<_>>();
        request("TEARDOWN", "rtsp://127.0.0.1/1", Some(&Plist::dict([("streams", streams.into())])))
    };
    assert_eq!(send(&service, &mut connection, &end(&[110, 96])).0, 200);
    assert!(host.has_session());
    assert_eq!(send(&service, &mut connection, &end(&[103])).0, 200);
    assert!(!host.has_session());
    service.connection_closed(&mut connection);
}

/// The play queue for the videos of apps: its commands come on the same connection, its end isn't that of
/// the music.
#[test]
fn takes_a_video_queue_beside_music() {
    let (log, written) = test_log();
    let video = video_config(log);
    let (service, host) = service_of("", None, Some(video));
    let mut connection = service.connection(1);
    pair(&service, &mut connection, "3939").unwrap();
    let first = Plist::dict([("timingProtocol", "PTP".into())]);
    assert_eq!(send(&service, &mut connection, &setup(&first)).0, 200);
    let music = stream(&[("type", 103.into()), ("audioFormat", 0x40000.into()), ("ct", 2.into())]);
    assert_eq!(send(&service, &mut connection, &music).0, 200);

    let queue =
        [("type", 130.into()), ("controlType", 1.into()), ("channelID", "AA:BB:CC:DD:EE:FF-RCS-1".into())];
    let (status, answer) = send(&service, &mut connection, &stream(&queue));
    let answer = &answer.get("streams").as_array()[0];
    assert_eq!(
        (status, answer.get("type").as_int(), answer.get("streamID").as_int()),
        (200, Some(130), Some(1))
    );
    // (another kind of control isn't known)
    let other = [("type", 130.into()), ("controlType", 2.into())];
    assert_eq!(send(&service, &mut connection, &stream(&other)).0, 501);

    let message = Plist::dict([("type", "setProperty".into()), ("property", "actionAtItemEnd".into())]);
    let body = Plist::dict([("params", Plist::dict([("data", message.to_binary().into())]))]);
    assert_eq!(send(&service, &mut connection, &request("POST", "/command", Some(&body))).0, 200);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !written.text().contains("property: \"actionAtItemEnd\"") {
        assert!(Instant::now() < deadline, "{}", written.text());
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(written.text().contains("ends with -RCS-1") && !written.text().contains("AA:BB"));

    let end = Plist::dict([("streams", vec![Plist::dict([("type", 130.into())])].into())]);
    let end = request("TEARDOWN", "rtsp://127.0.0.1/1", Some(&end));
    assert_eq!(send(&service, &mut connection, &end).0, 200);
    assert!(host.has_session() && connection.queue.is_none());
    service.connection_closed(&mut connection);
}

/// Shows nothing, but knows what it was given.
#[derive(Default)]
struct Shown(Mutex<Vec<Arc<Ending>>>);

struct Nothing;

impl screen::ScreenSink for Nothing {
    fn format(&mut self, _: &[u8], _: [u32; 4]) {}
    fn frame(&mut self, _: Vec<u8>, _: Instant, _: Option<i64>) -> bool {
        true
    }
}

impl screen::ScreenHost for Shown {
    fn open(&self, _: &Reporter, info: &screen::ScreenInfo) -> Option<Box<dyn screen::ScreenSink>> {
        lock(&self.0).push(info.ending.clone());
        Some(Box::new(Nothing))
    }
}

/// Somebody at the PC closes the window of a mirrored screen: the whole connection ends, and nothing else.
#[test]
fn a_mirrored_screen_is_ended_here() {
    let (log, written) = test_log();
    let shown = Arc::new(Shown::default());
    let video = VideoConfig { screen: Some(shown.clone()), ..video_config(log) };
    let (service, host) = service_of("", None, Some(video));
    let first = |is_mirroring: bool| {
        setup(&Plist::dict([
            ("timingProtocol", "PTP".into()),
            ("isScreenMirroringSession", is_mirroring.into()),
        ]))
    };
    let of_kind = |kind: i64| {
        let items = [("type", kind.into()), ("streamConnectionID", 5.into()), ("ct", 2.into())];
        stream(
            &[&items[..], &[("audioFormat", 0x40000.into()), ("sr", 44100.into()), ("spf", 352.into())]]
                .concat(),
        )
    };
    let is_closing = |connection: &Ap2Connection| connection.closing().load(Acquire);
    // another device has the connection for its music
    let mut other = service.connection(9);
    pair(&service, &mut other, "3939").unwrap();
    assert_eq!(send(&service, &mut other, &first(false)).0, 200);

    // twice: the receiver is free again at once
    for round in 0..2usize {
        let mut connection = service.connection(1 + round as u64);
        pair(&service, &mut connection, "3939").unwrap();
        assert_eq!(send(&service, &mut connection, &first(true)).0, 200);
        let (status, answer) = send(&service, &mut connection, &of_kind(110));
        let port = answer.get("streams").as_array()[0].get("dataPort").as_int().unwrap() as u16;
        assert_eq!((status, send(&service, &mut connection, &of_kind(96)).0), (200, 200));
        assert!(host.has_session());
        let _data = TcpStream::connect((LOCAL, port)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while lock(&shown.0).len() <= round {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!is_closing(&connection) && !connection.is_ended_here());
        lock(&shown.0)[round].end_screen(By::Obs);
        assert!(is_closing(&connection) && connection.is_ended_here() && !is_closing(&other));
        // what the phone still asks for is answered, but it gets no new window
        assert_eq!(send(&service, &mut connection, &request("POST", "/feedback", None)).0, 200);
        assert_eq!(send(&service, &mut connection, &of_kind(110)).0, 503);
        service.connection_closed(&mut connection);
        assert!(!host.has_session());
        assert!(service.player().is_none_or(|(owner, _)| owner != connection.id));
    }
    let text = written.text();
    let line = "OBS doesn't take it any more. Closed: picture, sound, event channel, control connection";
    assert_eq!((text.matches(line).count(), text.matches("and mirrors again").count()), (2, 1), "{text}");
    service.connection_closed(&mut other);
    assert_eq!(written.text().matches("MIRRORING: ended here").count(), 2);
}

struct NoVideo(Mutex<Vec<Arc<Ending>>>);

impl crate::video::stream::VideoHost for NoVideo {
    fn open(
        &self,
        _: &Reporter,
        video: crate::video::stream::Video,
        _: crate::video::stream::Start,
    ) -> Option<Box<dyn crate::video::stream::VideoPlayer>> {
        lock(&self.0).push(video.ending);
        None
    }
}

/// The same for a video of an app: only if it was begun out of mirroring.
#[test]
fn a_video_is_ended_here() {
    for is_mirroring in [true, false] {
        let (log, written) = test_log();
        let player = Arc::new(NoVideo(Mutex::default()));
        let video = VideoConfig { player: Some(player.clone()), ..video_config(log) };
        let (service, _) = service_of("", None, Some(video));
        let mut connection = service.connection(1);
        pair(&service, &mut connection, "3939").unwrap();
        let first = Plist::dict([
            ("timingProtocol", "PTP".into()),
            ("isScreenMirroringSession", is_mirroring.into()),
        ]);
        let (status, answer) = send(&service, &mut connection, &setup(&first));
        assert_eq!(status, 200);
        // (the phone answers what it's told)
        let port = answer.get("eventPort").as_int().unwrap() as u16;
        let mut events = TcpStream::connect((LOCAL, port)).unwrap();
        let secret = connection.pairing.shared_secret().unwrap().to_vec();
        std::thread::spawn(move || {
            let mut cipher = SecureChannel::for_events(&secret, Side::Controller);
            for _ in 0..2 {
                answer_command(&mut events, &mut cipher, "RTSP/1.0 200 OK\r\nContent-Length: 0\r\n\r\n");
            }
        });
        let queue = [("type", 130.into()), ("controlType", 1.into())];
        assert_eq!(send(&service, &mut connection, &stream(&queue)).0, 200);
        let item = Plist::dict([
            ("uuid", "ITEM".into()),
            ("mediaType", "streaming".into()),
            ("Content-Location", "https://a.example/x.m3u8".into()),
        ]);
        let insert = Plist::dict([("type", "insertPlayQueueItem".into()), ("item", item)]);
        let body = Plist::dict([("params", Plist::dict([("data", insert.to_binary().into())]))]);
        assert_eq!(send(&service, &mut connection, &request("POST", "/command", Some(&body))).0, 200);
        let deadline = Instant::now() + Duration::from_secs(5);
        while lock(&player.0).is_empty() {
            assert!(Instant::now() < deadline, "{}", written.text());
            std::thread::sleep(Duration::from_millis(5));
        }
        lock(&player.0)[0].end_video(By::Window);
        assert_eq!(connection.closing().load(Acquire), is_mirroring);
        service.connection_closed(&mut connection);
        assert_eq!(written.text().contains("Closed: video of an app, event channel"), is_mirroring);
    }
}

fn video_config(log: Arc<crate::video::log::TestLog>) -> VideoConfig {
    let features = PROFILES[0].features;
    VideoConfig { features, legacy: false, log, who: "test".into(), screen: None, player: None }
}
