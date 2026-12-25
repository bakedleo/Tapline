//! The video of apps, the way UxPlay and RustPlay know it: HTTP requests with an address to play. The
//! playlist of YouTube is on the phone: the receiver asks for it over a "reverse" connection. Nothing is
//! played here; the log tells which way an app takes, and what it offers.
//!
//! Requests and answers follow UxPlay (https://github.com/FDH2/UxPlay, lib/http_handlers.h and
//! fcup_request.h) and RustPlay (https://github.com/alvarilloo/rustplay, crates/rx/src/video), both GPL-3.0.

use super::describe::{describe, describe_playlist, describe_url, first_entry, printable, safe_text};
use super::log::Reporter;
use crate::airplay2::plist::Plist;
use crate::rtsp::{Request, Response, RtspStream};
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, sync_channel};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

pub const XML_TYPE: &str = "text/x-apple-plist+xml";
const SESSION_HEADER: &str = "X-Apple-Session-ID";
/// Of all senders: they stay open without a word, and take the places of other connections.
const MAX_LINKS: usize = 3;
const MAX_HEAD: usize = 16 * 1024;
const MAX_EVENT: usize = 1024 * 1024;
/// How many playlists are asked for: the one with the variants, and one of them.
const MAX_PLAYLISTS: u32 = 2;

fn escaped(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .map(|c| match c {
            '&' => "&amp;".into(),
            '<' => "&lt;".into(),
            '>' => "&gt;".into(),
            c => c.to_string(),
        })
        .collect()
}

/// The property list as XML. (Data isn't needed here.)
pub fn xml(plist: &Plist) -> Vec<u8> {
    fn write(out: &mut String, plist: &Plist) {
        match plist {
            Plist::Dict(items) => {
                out.push_str("<dict>");
                for (key, value) in items {
                    *out += &format!("<key>{}</key>", escaped(key));
                    write(out, value);
                }
                out.push_str("</dict>");
            }
            Plist::Array(items) => {
                out.push_str("<array>");
                items.iter().for_each(|item| write(out, item));
                out.push_str("</array>");
            }
            Plist::Bool(v) => *out += if *v { "<true/>" } else { "<false/>" },
            Plist::Integer(v) => *out += &format!("<integer>{v}</integer>"),
            Plist::UInteger(v) => *out += &format!("<integer>{v}</integer>"),
            Plist::Real(v) => *out += &format!("<real>{v}</real>"),
            Plist::String(v) => *out += &format!("<string>{}</string>", escaped(v)),
            Plist::Null | Plist::Data(_) => out.push_str("<string></string>"),
        }
    }
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">",
    );
    write(&mut out, plist);
    out += "</plist>\n";
    out.into_bytes()
}

fn post_event(session: &str, plist: &Plist) -> Vec<u8> {
    let body = xml(plist);
    let head = format!(
        "POST /event HTTP/1.1\r\nX-Apple-Session-ID: {}\r\nContent-Type: {XML_TYPE}\r\nContent-Length: {}\r\n\r\n",
        printable(session, 100),
        body.len()
    );
    [head.into_bytes(), body].concat()
}

/// The question for a playlist. `session`: that of the old way; None: the queue has none.
pub fn playlist_request_body(url: &str, id: u32, session: Option<&str>) -> Plist {
    const AGENT: &str = "AppleCoreMedia/1.0.0.11B554a (Apple TV; U; CPU OS 7_0_4 like Mac OS X; en_us";
    let mut headers = Plist::dict([("User-Agent", AGENT.into())]);
    let mut request = Plist::dict([
        ("FCUP_Response_ClientInfo", 1.into()),
        ("FCUP_Response_ClientRef", 40_030_004.into()),
        ("FCUP_Response_RequestID", id.into()),
        ("FCUP_Response_URL", url.into()),
    ]);
    if let Some(session) = session {
        headers.set("X-Playback-Session-Id", session);
        request.set("sessionID", 1);
    } else {
        request.set("FCUP_Response_IsContentKeyRequest", false);
    }
    request.set("FCUP_Response_Headers", headers);
    request
}

/// The message of the old way with it.
pub fn playlist_event(url: &str, id: u32, session: &str) -> Plist {
    Plist::dict([
        ("sessionID", 1.into()),
        ("type", "unhandledURLRequest".into()),
        ("request", playlist_request_body(url, id, Some(session))),
    ])
}

/// Asks the sender for the playlist at `url`. It answers with POST /action.
fn playlist_request(session: &str, url: &str, id: u32) -> Vec<u8> {
    post_event(session, &playlist_event(url, id, session))
}

/// What /play asks for.
#[derive(Debug, Default, PartialEq)]
struct Play {
    location: String,
    client: String,
}

fn parse_play(request: &Request) -> Option<Play> {
    if let Some(plist) = Plist::from_binary(&request.body) {
        let text = |key| plist.get(key).as_str().to_owned();
        return Some(Play { location: text("Content-Location"), client: text("clientProcName") })
            .filter(|play| !play.location.is_empty());
    }
    // "text/parameters": lines
    let body = String::from_utf8_lossy(&request.body[..request.body.len().min(64 * 1024)]);
    let value = body.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim().eq_ignore_ascii_case("Content-Location").then(|| value.trim().to_owned())
    })?;
    Some(Play { location: value, client: String::new() })
}

struct Link {
    id: u64,
    session: String,
    sender: SyncSender<Vec<u8>>,
}

#[derive(Default)]
struct State {
    links: Vec<Link>,
    last_link: u64,
    /// for a reverse connection which doesn't exist yet
    waiting: Option<(String, Vec<u8>)>,
    asked: u32,
}

impl State {
    /// Over the reverse connection of the session.
    fn send(&mut self, session: &str, message: Vec<u8>, reporter: &Reporter) {
        let link = self.links.iter().rev().find(|link| link.session == session);
        if link.is_some_and(|link| link.sender.try_send(message.clone()).is_ok()) {
            return;
        }
        reporter.say("app video: no reverse connection yet, the playlist is asked for when it's there");
        self.waiting = Some((session.to_owned(), message));
    }
}

/// The video requests to one receiver, on all its connections.
#[derive(Default)]
pub struct AppVideo(Mutex<State>);

/// The connection becomes a reverse one after the answer.
pub struct Reverse {
    id: u64,
    messages: Receiver<Vec<u8>>,
}

pub struct Answer {
    pub response: Response,
    pub reverse: Option<Reverse>,
}

/// Who the receiver is, for /server-info.
pub struct About<'a> {
    pub device_id: String,
    pub model: &'a str,
    pub version: &'a str,
}

fn with_xml(plist: &Plist) -> Response {
    let mut response = Response::default();
    response.set_body(XML_TYPE, xml(plist));
    response
}

impl AppVideo {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn is_known(request: &Request) -> bool {
        const PATHS: [&str; 11] = [
            "/reverse", "/play", "/action", "/server-info", "/setProperty", "/getProperty", "/playback-info",
            "/rate", "/scrub", "/stop", "/fp-setup2",
        ];
        PATHS.contains(&request.path())
    }

    /// None: it isn't one of the requests for videos.
    pub fn handle(&self, request: &Request, about: &About, reporter: &Reporter) -> Option<Answer> {
        let session = printable(request.headers.get(SESSION_HEADER), 100);
        let mut reverse = None;
        let response = match (&*request.method, request.path()) {
            ("POST", "/reverse") => {
                let (response, connection) = self.open_reverse(&session, reporter);
                reverse = connection;
                response
            }
            ("POST", "/play") => self.play(request, &session, reporter),
            ("POST", "/action") => self.action(request, &session, reporter),
            ("GET", "/server-info") => with_xml(&Plist::dict([
                // (what UxPlay answers)
                ("features", 0x27F.into()),
                ("macAddress", about.device_id.as_str().into()),
                ("model", about.model.into()),
                ("osBuildVersion", "12B435".into()),
                ("protovers", "1.0".into()),
                ("srcvers", about.version.into()),
                ("vv", 2.into()),
                ("deviceid", about.device_id.as_str().into()),
            ])),
            ("PUT", "/setProperty") => with_xml(&Plist::dict([("errorCode", 0.into())])),
            // (empty: nothing plays yet)
            (_, "/getProperty" | "/playback-info" | "/rate" | "/scrub" | "/stop") => Response::default(),
            // FairPlay for protected videos
            ("POST", "/fp-setup2") => Response::with_status(421),
            _ => return None,
        };
        Some(Answer { response, reverse })
    }

    fn open_reverse(&self, session: &str, reporter: &Reporter) -> (Response, Option<Reverse>) {
        let mut state = self.state();
        if state.links.len() >= MAX_LINKS {
            // (the oldest one ends: it notices that nobody can send anything there any more)
            reporter.say("app video: too many reverse connections");
            state.links.remove(0);
        }
        let (sender, messages) = sync_channel(8);
        state.last_link += 1;
        let id = state.last_link;
        if let Some((_, message)) = state.waiting.take_if(|(waiting, _)| waiting == session) {
            // (there is room for the first one)
            let _ = sender.try_send(message);
        }
        state.links.push(Link { id, session: session.to_owned(), sender });
        let mut response = Response::with_status(101);
        response.headers.set("Connection", "Upgrade");
        response.headers.set("Upgrade", "PTTH/1.0");
        (response, Some(Reverse { id, messages }))
    }

    fn play(&self, request: &Request, session: &str, reporter: &Reporter) -> Response {
        let Some(play) = parse_play(request) else {
            reporter.say("APP VIDEO: /play without an address");
            return Response::with_status(400);
        };
        let client = safe_text(&play.client, 60);
        let by = if client.is_empty() { "an app".into() } else { format!("\"{client}\"") };
        let is_private = !play.location.starts_with("http");
        let way = if is_private { "the playlist is on the sender" } else { "a public address" };
        reporter.say(format!("APP VIDEO: {by} wants to play {} ({way})", describe_url(&play.location)));
        let mut state = self.state();
        (state.asked, state.waiting) = (0, None);
        if is_private && play.location.contains("://") && play.location.len() <= 4096 {
            state.asked = 1;
            state.send(session, playlist_request(session, &play.location, 1), reporter);
        }
        Response::default()
    }

    fn action(&self, request: &Request, session: &str, reporter: &Reporter) -> Response {
        let Some(action) = Plist::from_binary(&request.body).filter(Plist::is_dict) else {
            return Response::with_status(400);
        };
        let params = action.get("params");
        if action.get("type").as_str() != "unhandledURLResponse" {
            return Response::default();
        }
        let data = params.get("FCUP_Response_Data").as_data();
        let status = params.get("FCUP_Response_StatusCode").as_int().unwrap_or(0);
        reporter.say(format!(
            "APP VIDEO: the sender gives a playlist (status {status}): {}",
            describe_playlist(data)
        ));
        let mut state = self.state();
        let next = first_entry(data).filter(|url| !url.starts_with("http"));
        if let Some(url) = next.filter(|_| (1..MAX_PLAYLISTS).contains(&state.asked)) {
            state.asked += 1;
            let message = playlist_request(session, &url, state.asked);
            state.send(session, message, reporter);
        }
        Response::default()
    }

    /// The address of a /play whose playlist can't be asked for: there is no reverse connection.
    pub fn without_reverse(&self, request: &Request) -> Option<String> {
        let is_waiting = request.path() == "/play" && self.state().waiting.is_some();
        parse_play(request).filter(|_| is_waiting).map(|play| play.location)
    }

    /// Serves a connection on which we send the requests now, until it's over.
    pub fn serve_reverse(&self, stream: &mut RtspStream, reverse: &Reverse, reporter: &Reporter) {
        reporter.say("app video: this is a reverse connection now");
        let mut events = 0;
        'connection: loop {
            loop {
                match reverse.messages.try_recv() {
                    Ok(message) => {
                        reporter.say("app video: asking the sender for a playlist");
                        if stream.write_raw(&message).is_err() {
                            break 'connection;
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => break 'connection,
                }
            }
            loop {
                match take_message(stream.raw_buffer()) {
                    Ok(None) => break,
                    Ok(Some(Message::Response(status))) => {
                        reporter.say(format!("app video: the sender answers with {status}"));
                    }
                    Ok(Some(Message::Request { what, cseq, body })) => {
                        events += 1;
                        if events <= 100 {
                            reporter.say(format!(
                                "app video: the sender tells: {what} {}",
                                describe_event(&body)
                            ));
                        }
                        let cseq = if cseq.is_empty() { cseq } else { format!("CSeq: {cseq}\r\n") };
                        let answer = format!("EVENT/1.0 200 OK\r\nContent-Length: 0\r\n{cseq}\r\n");
                        if stream.write_raw(answer.as_bytes()).is_err() {
                            break 'connection;
                        }
                    }
                    Err(()) => {
                        reporter.say("app video: something else came on the reverse connection: closed");
                        break 'connection;
                    }
                }
            }
            if stream.wait_for_more(Duration::from_millis(100)).is_err() {
                break;
            }
        }
        self.state().links.retain(|link| link.id != reverse.id);
        reporter.say("app video: the reverse connection is over");
    }
}

#[derive(Debug, PartialEq)]
enum Message {
    Response(u16),
    Request { what: String, cseq: String, body: Vec<u8> },
}

/// The next complete message on a reverse connection. None: more to come.
fn take_message(buffer: &mut Vec<u8>) -> Result<Option<Message>, ()> {
    let limit = buffer.len().min(MAX_HEAD);
    let Some(end) = buffer[..limit].windows(4).position(|w| w == b"\r\n\r\n") else {
        return if buffer.len() >= MAX_HEAD { Err(()) } else { Ok(None) };
    };
    let head = String::from_utf8_lossy(&buffer[..end]).into_owned();
    let value = |name: &str| {
        head.lines().skip(1).find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim().eq_ignore_ascii_case(name).then(|| value.trim().to_owned())
        })
    };
    let length = match value("Content-Length") {
        Some(length) => length.parse::<usize>().ok().filter(|length| *length <= MAX_EVENT).ok_or(())?,
        None => 0,
    };
    let start = end + 4;
    if buffer.len() < start + length {
        return Ok(None);
    }
    let body = buffer[start..start + length].to_vec();
    buffer.drain(..start + length);
    let first = head.lines().next().unwrap_or("");
    if first.starts_with("HTTP/") || first.starts_with("RTSP/") {
        let status = first.split(' ').nth(1).and_then(|status| status.parse().ok()).ok_or(())?;
        return Ok(Some(Message::Response(status)));
    }
    let what = first.split(' ').take(2).map(|word| safe_text(word, 60)).collect::<Vec<_>>().join(" ");
    Ok(Some(Message::Request { what, cseq: printable(&value("CSeq").unwrap_or_default(), 20), body }))
}

/// The keys of an XML property list, with the values which are harmless.
fn describe_event(body: &[u8]) -> String {
    if let Some(plist) = Plist::from_binary(body) {
        return describe(&plist);
    }
    let text = String::from_utf8_lossy(&body[..body.len().min(64 * 1024)]);
    let mut parts = Vec::new();
    for part in text.split("<key>").skip(1).take(40) {
        let Some((key, rest)) = part.split_once("</key>") else { continue };
        let key = safe_text(key, 60);
        let value = rest.split_once("<string>").and_then(|(before, value)| {
            let value = value.split('<').next()?;
            let is_open = matches!(&*key, "category" | "state" | "type" | "reason");
            (is_open && before.trim().is_empty()).then(|| format!(": {}", safe_text(value, 60)))
        });
        parts.push(key + &value.unwrap_or_default());
    }
    format!("{} bytes [{}]", body.len(), parts.join(", "))
}

#[cfg(test)]
mod tests {
    use super::super::log::tests::test_log;
    use super::*;
    use crate::rtsp::Headers;
    use crate::test_fuzz::fuzz;
    use std::sync::Arc;

    const ABOUT: About = About { device_id: String::new(), model: "Tapline", version: "1" };

    fn request(method: &str, target: &str, body: Vec<u8>) -> Request {
        let mut headers = Headers::default();
        headers.set(SESSION_HEADER, "S1");
        Request { method: method.into(), target: target.into(), version: "HTTP/1.1".into(), headers, body }
    }

    fn action(playlist: &[u8]) -> Vec<u8> {
        let params = Plist::dict([
            ("FCUP_Response_StatusCode", 200.into()),
            ("FCUP_Response_Data", playlist.to_vec().into()),
        ]);
        Plist::dict([("type", "unhandledURLResponse".into()), ("params", params)]).to_binary()
    }

    #[test]
    fn asks_for_the_playlists_of_a_private_address() {
        let (log, written) = test_log();
        let reporter = Reporter::new(log, "Test", 1);
        let video = AppVideo::default();
        let send = |request: &Request| video.handle(request, &ABOUT, &reporter).unwrap();
        let play = Plist::dict([
            ("Content-Location", "mlhls://localhost/master.m3u8".into()),
            ("clientProcName", "YouTube".into()),
        ]);
        // (the reverse connection comes later)
        assert_eq!(send(&request("POST", "/play", play.to_binary())).response.status, 200);
        let answer = send(&request("POST", "/reverse", Vec::new()));
        assert_eq!((answer.response.status, answer.response.headers.get("Upgrade")), (101, "PTTH/1.0"));
        let reverse = answer.reverse.unwrap();
        let next = || String::from_utf8(reverse.messages.try_recv().unwrap()).unwrap();
        let asked = next();
        assert!(asked.starts_with("POST /event HTTP/1.1\r\nX-Apple-Session-ID: S1\r\n"), "{asked}");
        assert!(asked.contains("<string>mlhls://localhost/master.m3u8</string>"), "{asked}");
        assert!(asked.contains("<string>unhandledURLRequest</string>"));

        let master =
            b"#EXTM3U\n#EXT-X-STREAM-INF:RESOLUTION=1280x720\nmlhls://localhost/itag/22/mediadata.m3u8\n";
        send(&request("POST", "/action", action(master)));
        assert!(next().contains("mlhls://localhost/itag/22/mediadata.m3u8"));
        let media = b"#EXTM3U\n#EXTINF:5,\nhttps://a.googlevideo.com/x/seg.ts?key=SECRET\n";
        send(&request("POST", "/action", action(media)));
        assert!(reverse.messages.try_recv().is_err());

        let text = written.text();
        assert!(
            text.contains("APP VIDEO: \"YouTube\" wants to play mlhls://localhost/master.m3u8"),
            "{text}"
        );
        assert!(
            text.contains("first entry https://(…).googlevideo.com/(1 parts)/(…).ts (and a query)"),
            "{text}"
        );
        assert!(!text.contains("SECRET"));
    }

    #[test]
    fn answers_of_the_others() {
        let (log, _) = test_log();
        let reporter = Reporter::new(log, "Test", 1);
        let video = AppVideo::default();
        let status = |method, target, body: &[u8]| {
            video
                .handle(&request(method, target, body.to_vec()), &ABOUT, &reporter)
                .map(|a| a.response.status)
        };
        assert_eq!(status("GET", "/server-info", b""), Some(200));
        assert_eq!(status("PUT", "/setProperty?isInterestedInDateRange", b""), Some(200));
        assert_eq!(status("POST", "/rate?value=1.000000", b""), Some(200));
        assert_eq!(status("GET", "/playback-info", b""), Some(200));
        assert_eq!(status("POST", "/fp-setup2", b""), Some(421));
        assert_eq!(
            status("POST", "/play", b"Content-Location: http://x/y.mp4\nStart-Position: 0\n"),
            Some(200)
        );
        assert_eq!(status("POST", "/play", b"?"), Some(400));
        assert_eq!(status("GET", "/info", b""), None);
        assert_eq!(status("POST", "/feedback", b""), None);
        let open = || video.handle(&request("POST", "/reverse", Vec::new()), &ABOUT, &reporter).unwrap().reverse;
        let links: Vec<_> = (0..=MAX_LINKS).map(|_| open().unwrap()).collect();
        let is_over = |link: &Reverse| link.messages.try_recv() == Err(TryRecvError::Disconnected);
        assert!(is_over(&links[0]) && !links[1..].iter().any(is_over));
    }

    #[test]
    fn messages_on_the_reverse_connection() {
        let mut data = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\nPOST /event EVENT/1.0\r\nCSeq: 7\r\nContent-Length: 3\r\n\r\nabcPO".to_vec();
        assert_eq!(take_message(&mut data), Ok(Some(Message::Response(200))));
        let event = Message::Request { what: "POST /event".into(), cseq: "7".into(), body: b"abc".to_vec() };
        assert_eq!(take_message(&mut data), Ok(Some(event)));
        assert_eq!((take_message(&mut data), &*data), (Ok(None), &b"PO"[..]));
        assert_eq!(take_message(&mut b"A /b C\r\nContent-Length: 99999999\r\n\r\n".to_vec()), Err(()));
        assert_eq!(take_message(&mut vec![b'x'; MAX_HEAD]), Err(()));
        let event = "<dict><key>category</key><string>video</string><key>params</key><dict><key>uuid</key><string>1234</string></dict><key>state</key><string>stopped</string>";
        assert!(
            describe_event(event.as_bytes()).ends_with("[category: video, params, uuid, state: stopped]")
        );
    }

    #[test]
    fn damaged_requests() {
        let (log, _) = test_log();
        let reporter = Reporter::new(log, "Test", 1);
        let video = Arc::new(AppVideo::default());
        let play = Plist::dict([("Content-Location", "mlhls://localhost/master.m3u8".into())]).to_binary();
        let action = action(b"#EXTM3U\nmlhls://localhost/x.m3u8\n");
        let event =
            b"POST /event EVENT/1.0\r\nCSeq: 7\r\nContent-Length: 30\r\n\r\n<key>state</key><string>a</str";
        fuzz(2000, |random| {
            for (target, body) in [("/play", &play), ("/action", &action)] {
                video.handle(&request("POST", target, random.damaged(body)), &ABOUT, &reporter);
            }
            let mut data = random.damaged(event);
            while let Ok(Some(message)) = take_message(&mut data) {
                if let Message::Request { body, .. } = message {
                    describe_event(&body);
                }
            }
        });
    }
}
