use super::*;
use std::sync::mpsc::{Receiver, channel};
use tapline_engine::video::log::TestLog;
use tapline_engine::video::stream::Phase as Playing;
use tapline_ipc::RpcClient;

const TIME: Duration = Duration::from_secs(5);

fn until(what: &str, is_true: impl Fn() -> bool) {
    let end = Instant::now() + TIME;
    while !is_true() {
        assert!(Instant::now() < end, "{what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// The service with an app, which is asked to start the program.
struct Setting {
    program: Arc<VideoProgram>,
    host: ReceiverVideo,
    _server: RpcServer,
    app: Option<RpcClient>,
    starts: Receiver<String>,
    heard: Heard,
}

type Heard = Arc<Mutex<Vec<Option<(Vec<f32>, u32)>>>>;

impl Setting {
    fn new(name: &str) -> Self {
        let name = format!("TaplineTest-video-{name}-{}", std::process::id());
        let server = RpcServer::new(&name).unwrap();
        let program = VideoProgram::new(&server);
        server.start().unwrap();
        let (sender, starts) = channel();
        let app = RpcClient::connect(&name, TIME, move |method, params| {
            assert_eq!((method, &params["process"]), ("video.start", &json!(std::process::id())));
            let _ = sender.send(params["pipe"].as_str().unwrap().to_owned());
        });
        let heard = Heard::default();
        let host = ReceiverVideo {
            program: program.clone(),
            receiver: "abc".into(),
            device: Box::new(|| "speakers".into()),
            copy: Arc::new({
                let heard = heard.clone();
                move |sound| lock(&heard).push(sound.map(|(samples, rate, _)| (samples.to_vec(), rate)))
            }),
            is_low_latency: Box::new(|| false),
        };
        Self { program, host, _server: server, app: Some(app.unwrap()), starts, heard }
    }

    fn register(&self) {
        self.app.as_ref().unwrap().call("video.register", json!({ "protocol": PROTOCOL })).unwrap();
    }

    fn program(&self) -> Program {
        let name = self.starts.recv_timeout(TIME).unwrap();
        let program = Program { pipe: Pipe::connect(&name).unwrap(), arrived: Messages::default() };
        program.say(&FromVideo::Hello { protocol: PROTOCOL });
        // (it's for one only)
        assert!(Pipe::connect(&name).is_err());
        program
    }

    fn open(&self, location: &str) -> Option<Box<dyn VideoPlayer>> {
        let ask = |url: &str, _: &AtomicBool| Some(format!("list of {url}").into_bytes());
        let languages = Arc::new(Mutex::new(vec!["de".to_owned()]));
        let video = Video {
            name: "An app".into(),
            location: location.into(),
            languages,
            session: 1,
            ask: Box::new(ask),
            ending: Arc::default(),
        };
        VideoHost::open(&self.host, &reporter(), video, Start { position: 3., rate: 1., volume: 0.5 })
    }
}

fn reporter() -> Reporter {
    Reporter::new(TestLog::with_others(), "test", 1)
}

fn phone() -> ScreenInfo {
    ScreenInfo { name: "A phone".into(), ..ScreenInfo::default() }
}

/// The other side, without anything it could show.
struct Program {
    pipe: Pipe,
    arrived: Messages,
}

impl Program {
    fn say(&self, message: &FromVideo) {
        self.pipe.write_all(&message.to_bytes()).unwrap();
    }

    fn hear(&mut self) -> Option<ToVideo> {
        let mut data = [0; 4096];
        loop {
            if let Some(message) = self.arrived.pop().unwrap() {
                return Some(message);
            }
            match self.pipe.read(&mut data) {
                Ok(n @ 1..) => self.arrived.push(&data[..n]),
                _ => return None,
            }
        }
    }
}

#[test]
fn plays_a_video() {
    let setting = Setting::new("plays");
    // nobody could show it yet
    assert!(setting.open("mlhls://localhost/a").is_none() && !setting.host.is_there());
    setting.register();
    assert!(setting.host.is_there());
    let player = setting.open("mlhls://localhost/a").unwrap();
    // it's asked for once, and gets what was said meanwhile
    player.set_volume(7.);
    let mut program = setting.program();
    let open = ToVideo::Open {
        id: 1,
        session: 1,
        location: "mlhls://localhost/a".into(),
        position: 3.,
        rate: 1.,
        volume: 0.5,
        device: "speakers".into(),
        receiver: "abc".into(),
        name: "An app".into(),
    };
    assert_eq!(program.hear(), Some(open));
    assert_eq!(program.hear(), Some(ToVideo::Volume { id: 1, volume: 1. }));
    assert_eq!(setting.program.shows("abc"), Some(Shows::Video));
    assert_eq!((player.status().phase, setting.program.shows("other")), (Playing::Opening, None));

    let status = |id| FromVideo::Status {
        id,
        phase: Phase::Ready,
        position: 4.,
        duration: Some(60.),
        is_waiting: false,
    };
    program.say(&status(2));
    program.say(&status(1));
    until("the status", || player.status().phase == Playing::Ready);
    assert_eq!((player.status().position, player.status().duration), (4., Some(60.)));

    // a playlist comes from the phone; an address of the internet doesn't go there
    for (question, location) in [(1, "https://a.example/x"), (2, "mlhls://localhost/b")] {
        program.say(&FromVideo::Want { id: 1, question, location: location.into() });
    }
    let answer = ToVideo::Playlist {
        id: 1,
        question: 2,
        languages: vec!["de".into()],
        data: Some(b"list of mlhls://localhost/b".to_vec()),
    };
    assert_eq!(program.hear(), Some(answer));
    drop(player);
    assert_eq!(program.hear(), Some(ToVideo::Close { id: 1 }));
    assert_eq!(setting.program.shows("abc"), None);
    setting.program.stop();
    assert_eq!(program.hear(), None);
}

#[test]
fn a_program_that_ends() {
    let setting = Setting::new("ends");
    setting.register();
    let player = setting.open("mlhls://localhost/a").unwrap();
    let mut screen = ScreenHost::open(&setting.host, &reporter(), &phone()).unwrap();
    let mut program = setting.program();
    assert!(program.hear().is_some());
    let Some(ToVideo::Screen { id: 2, session: first, receiver, name }) = program.hear() else { panic!() };
    assert!(receiver == "abc" && name == "A phone");
    screen.format(&[1, 2], [3; 4]);
    assert!(screen.frame(vec![9; 200_000], Instant::now(), Some(77)));
    assert_eq!(program.hear(), Some(ToVideo::Format { id: 2, part: [3; 4], data: vec![1, 2] }));
    let Some(ToVideo::Frame { id: 2, arrived, due: 77, data }) = program.hear() else { panic!() };
    assert!(data.len() == 200_000 && (0..1_000_000_000).contains(&(local_time_ns() - arrived)));
    drop(program);
    // the phone is told, and the next one gets a new program
    until("the end", || player.status().phase == Playing::Failed);
    assert!(!screen.frame(vec![9], Instant::now(), None));
    let screen = ScreenHost::open(&setting.host, &reporter(), &phone()).unwrap();
    let mut program = setting.program();
    // (something new: its window comes back, if the last one was put away)
    let Some(ToVideo::Screen { id: 1, session, .. }) = program.hear() else { panic!() };
    assert_ne!(session, first);
    // the window is closed there
    program.say(&FromVideo::Gone { id: 1 });
    until("the window", || setting.program.shows("abc").is_none());
    drop(screen);
    assert_eq!(program.hear(), Some(ToVideo::Close { id: 1 }));
}

/// Only what somebody at the PC has ended ends the mirroring of the phone.
#[test]
fn who_ended_it() {
    let setting = Setting::new("ended");
    setting.register();
    let open = |info: &ScreenInfo| ScreenHost::open(&setting.host, &reporter(), info).unwrap();
    let closed = |id| {
        let phase = Phase::Closed;
        FromVideo::Status { id, phase, position: 0., duration: None, is_waiting: false }
    };
    let infos: [ScreenInfo; 5] = std::array::from_fn(|_| ScreenInfo::default());
    let first = open(&infos[0]);
    let program = setting.program();
    // something else has the window now
    program.say(&FromVideo::Gone { id: 1 });
    until("the end", || setting.program.shows("abc").is_none());
    drop(first);
    let _second = open(&infos[1]);
    program.say(&closed(2));
    program.say(&FromVideo::Gone { id: 2 });
    until("the window", || infos[1].ending.by() == Some(By::Window));
    // it was closed, and later OBS, too
    let _third = open(&infos[2]);
    program.say(&FromVideo::Hidden { is_hidden: true });
    program.say(&closed(3));
    program.say(&FromVideo::Gone { id: 3 });
    until("OBS", || infos[2].ending.by() == Some(By::Obs));
    let _fourth = open(&infos[3]);
    assert!(setting.program.act("abc", true) && !setting.program.act("abc", true));
    assert_eq!(infos[3].ending.by(), Some(By::App));
    // the program is gone
    let mut fifth = open(&infos[4]);
    drop(program);
    until("the program", || setting.program.shows("abc").is_none());
    assert!(!fifth.frame(vec![9], Instant::now(), None));
    assert_eq!((infos[0].ending.by(), infos[4].ending.by()), (None, None));
}

/// The window was put away, and then the video failed: the phone mirrors, but nothing is shown that could be ended.
#[test]
fn ended_with_nothing_there() {
    let mut setting = Setting::new("nothing");
    setting.register();
    let (ending, client) = (Ending::new(Arc::default()), "10.0.0.1".parse().unwrap());
    let show = |setting: &Setting| {
        let info = ScreenInfo { ending: ending.clone(), ..ScreenInfo::default() };
        drop(ScreenHost::open(&setting.host, &reporter(), &info).unwrap());
    };
    let closed =
        |id| FromVideo::Status { id, phase: Phase::Closed, position: 0., duration: None, is_waiting: false };
    show(&setting);
    let program = setting.program();
    let link = lock(&setting.program.link).clone().unwrap();
    let is_waiting = |is_hidden| {
        program.say(&FromVideo::Hidden { is_hidden });
        until("the window", || link.is_hidden.load(Acquire) == is_hidden);
        link.is_waiting()
    };
    // a phone that doesn't mirror goes on
    assert!(!is_waiting(true));
    program.say(&closed(1));
    program.say(&FromVideo::Gone { id: 1 });
    until("the end", || lock(&link.rest).is_none());
    assert_eq!(ending.by(), None);
    // one that mirrors has it ended, and the program is needed for that
    ending.begin(client, true, &reporter());
    show(&setting);
    assert!(!is_waiting(false) && is_waiting(true));
    // (something else has the window; another number; only one half)
    program.say(&FromVideo::Gone { id: 2 });
    program.say(&closed(1));
    program.say(&FromVideo::Gone { id: 1 });
    program.say(&closed(2));
    until("the first half", || lock(&link.rest).as_ref().is_some_and(|rest| rest.is_closed));
    assert_eq!(ending.by(), None);
    program.say(&FromVideo::Gone { id: 2 });
    until("OBS", || ending.by() == Some(By::Obs));
    setting.app = None;
}

#[test]
fn a_program_that_says_nonsense() {
    let mut setting = Setting::new("nonsense");
    setting.register();
    let nonsense: [&[u8]; 3] =
        [&[0xFF; 100], &FromVideo::Hello { protocol: PROTOCOL }.to_bytes(), &[1, 0, 0, 0, 9]];
    for bytes in nonsense {
        let player = setting.open("mlhls://localhost/a").unwrap();
        let mut program = setting.program();
        program.pipe.write_all(bytes).unwrap();
        until("the end", || player.status().phase == Playing::Failed);
        while program.hear().is_some() {}
    }
    // another version, or none of ours
    lock(&setting.program.faults).clear();
    for first in [FromVideo::Hello { protocol: PROTOCOL + 1 }, FromVideo::Gone { id: 1 }] {
        let player = setting.open("mlhls://localhost/a").unwrap();
        let pipe = Pipe::connect(&setting.starts.recv_timeout(TIME).unwrap()).unwrap();
        pipe.write_all(&first.to_bytes()).unwrap();
        until("the end", || player.status().phase == Playing::Failed);
        assert!(!matches!(pipe.read(&mut [0; 10]), Ok(1..)));
    }
    // two more, and that is too often
    lock(&setting.program.faults).extend([Instant::now(); 2]);
    assert!(setting.open("mlhls://localhost/a").is_none() && setting.starts.try_recv().is_err());
    let app = setting.app.take().unwrap();
    assert!(app.call("video.register", json!({ "protocol": 0 })).is_err());
    drop(app);
    until("the app", || !setting.host.is_there());
}

#[test]
fn a_program_that_hangs() {
    let setting = Setting::new("hangs");
    setting.register();
    let mut screen = ScreenHost::open(&setting.host, &reporter(), &phone()).unwrap();
    let _program = setting.program();
    let start = Instant::now();
    let is_ended = (0..200).any(|_| !screen.frame(vec![0; 1 << 20], Instant::now(), None));
    assert!(is_ended && start.elapsed() < TIME);
}

#[test]
fn the_sound_of_a_screen() {
    let setting = Setting::new("sound");
    setting.register();
    let info = phone();
    info.gain.set(0.);
    let player = setting.open("mlhls://localhost/a").unwrap();
    let screen = ScreenHost::open(&setting.host, &reporter(), &info).unwrap();
    // (each window begins with its sound on)
    assert_eq!(info.gain.get(), 1.);
    let program = setting.program();
    // a video has none here, and there is nothing with the number 3
    for (id, gain) in [(1, 0.1), (3, 0.2), (2, 0.5)] {
        program.say(&FromVideo::Gain { id, gain });
    }
    until("the sound", || info.gain.get() == 0.5);
    program.say(&FromVideo::Gain { id: 2, gain: 0. });
    until("the silence", || info.gain.get() == 0.);
    drop((screen, player));
    assert_eq!(info.gain.get(), 1.);
}

#[test]
fn the_sound_of_a_video() {
    let setting = Setting::new("sound-copy");
    setting.register();
    let player = setting.open("mlhls://localhost/a").unwrap();
    let mut program = setting.program();
    let Some(ToVideo::Open { id, .. }) = program.hear() else { panic!() };
    let say = |id, due| program.say(&FromVideo::Sound { id, due, rate: 44100, samples: vec![0.5; 4] });
    let now = local_time_ns();
    say(id, now + 50_000_000);
    // somebody else's, and one from another time
    say(id + 1, now);
    say(id, now - 60_000_000_000);
    program.say(&FromVideo::Flush { id });
    until("sound", || lock(&setting.heard).len() >= 2);
    assert_eq!(*lock(&setting.heard), [Some((vec![0.5; 4], 44100)), None]);
    // at the end nothing is left
    drop(player);
    assert_eq!(lock(&setting.heard).len(), 3);
    say(id, now);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(lock(&setting.heard).len(), 3);
}

#[test]
fn what_the_app_can_do() {
    let setting = Setting::new("app");
    setting.register();
    let app = setting.app.as_ref().unwrap();
    let act = |method, receiver| app.call(method, json!({ "receiver": receiver })).unwrap()["ok"] == true;
    assert!(!act("video.show", "abc") && !act("video.stop", "abc"));
    let player = setting.open("mlhls://localhost/a").unwrap();
    let mut program = setting.program();
    assert!(program.hear().is_some());
    // somebody has closed the window while OBS had the pictures
    program.say(&FromVideo::Hidden { is_hidden: true });
    until("the window", || setting.program.is_hidden());
    assert!(!act("video.show", "other") && act("video.show", "abc"));
    assert_eq!(program.hear(), Some(ToVideo::Show));
    // what was played, for the phone: in its order, and nothing odd
    let played =
        |location: &str| tapline_ipc::video::Played { location: location.into(), ..Default::default() };
    for (number, location) in [(1, "no"), (0, "mlhls://a"), (1, "mlhls://b"), (0, "mlhls://c"), (2, "x\n")] {
        program.say(&FromVideo::Played { id: 1, number, played: played(location) });
    }
    program.say(&FromVideo::Hidden { is_hidden: false });
    until("the end of that", || !setting.program.is_hidden());
    let locations: Vec<_> = player.played().into_iter().map(|played| played.location).collect();
    assert_eq!(locations, ["mlhls://c", "mlhls://b"]);
    // the end, as if the window had been closed
    assert!(act("video.stop", "abc") && !act("video.stop", "abc"));
    assert_eq!((player.status().phase, setting.program.shows("abc")), (Playing::Closed, None));
}
