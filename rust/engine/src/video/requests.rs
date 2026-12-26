//! The requests to a test receiver: into the log, and to the parts which answer them.

use super::VideoConfig;
use super::app::{About, Answer, AppVideo, Reverse};
use super::describe::{describe, describe_pairing, printable, safe_text};
use super::legacy::{self, LegacyConnection};
use super::log::Reporter;
use crate::airplay2::handler::{SOURCE_VERSION, TxtRecords};
use crate::airplay2::plist::Plist;
use crate::receiver::ReceiverConfig;
use crate::rtsp::{Request, Response, RtspStream};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Instant;

/// A request which comes again and again is written out so many times, then only counted.
const REPEATS: u32 = 3;
const MAX_KINDS: usize = 100;

/// Headers which tell what the sender is or wants.
const OPEN_HEADERS: [&str; 6] = [
    "User-Agent",
    "Content-Type",
    "X-Apple-ProtocolVersion",
    "X-Apple-Purpose",
    "X-Apple-StreamID",
    "Upgrade",
];

pub struct VideoReceiver {
    config: Arc<ReceiverConfig>,
    video: VideoConfig,
    app: AppVideo,
}

/// The log of one connection, and its state for the old receiver.
pub struct VideoConnection {
    reporter: Reporter,
    legacy: Option<LegacyConnection>,
    kinds: Vec<(String, u32)>,
    is_silent: bool,
    start: Instant,
}

/// The method and the path, without the number of the session in it.
fn kind_of(request: &Request) -> String {
    let path = safe_text(request.path(), 80);
    let query =
        request.target.split_once('?').map_or("", |(_, query)| query.split(['=', '&']).next().unwrap_or(""));
    // (of a query only the name: "/setProperty?isInterestedInDateRange", "/rate?value")
    let query = if query.is_empty() { String::new() } else { format!("?{}", safe_text(query, 40)) };
    format!("{} {path}{query}", safe_text(&request.method, 30))
}

fn describe_body(request: &Request) -> String {
    let body = &request.body;
    if body.is_empty() {
        return String::new();
    }
    let path = request.path();
    let content = if path.starts_with("/pair-") {
        describe_pairing(body)
    } else if let Some(plist) = Plist::from_binary(body) {
        describe(&plist)
    } else if request.content_type() == "text/parameters" {
        // "volume: -12.5": the names only
        let text = String::from_utf8_lossy(&body[..body.len().min(4096)]);
        let names = text.lines().take(10).map(|line| safe_text(line.split(':').next().unwrap_or(""), 40));
        names.collect::<Vec<_>>().join(", ")
    } else {
        String::new()
    };
    format!(", {} bytes {content}", body.len())
}

impl VideoConnection {
    pub fn request(&mut self, request: &Request) {
        let kind = kind_of(request);
        let known = self.kinds.iter().position(|(known, _)| *known == kind);
        let count = match known {
            Some(i) => {
                self.kinds[i].1 += 1;
                self.kinds[i].1
            }
            None if self.kinds.len() < MAX_KINDS => {
                self.kinds.push((kind.clone(), 1));
                1
            }
            None => u32::MAX,
        };
        self.is_silent = count > REPEATS;
        if self.is_silent {
            return;
        }
        let headers: Vec<String> = OPEN_HEADERS
            .iter()
            .filter_map(|name| {
                let value = request.headers.get(name);
                (!value.is_empty()).then(|| format!("{name}: {}", safe_text(value, 80)))
            })
            .collect();
        let headers = if headers.is_empty() { String::new() } else { format!(" ({})", headers.join("; ")) };
        let version = printable(&request.version, 12);
        self.reporter.say(format!("--> {kind} {version}{headers}{}", describe_body(request)));
    }

    pub fn response(&mut self, request: &Request, response: &Response) {
        if self.is_silent && response.status < 400 {
            return;
        }
        let body = &response.body;
        let content = match Plist::from_binary(body) {
            Some(plist) if request.method == "SETUP" => describe(&plist),
            _ if body.is_empty() => String::new(),
            _ if request.path().starts_with("/pair-") => describe_pairing(body),
            _ => format!("({} bytes)", body.len()),
        };
        self.reporter.say(format!("<-- {} {content}", response.status));
    }
}

impl Drop for VideoConnection {
    fn drop(&mut self) {
        let counts: Vec<String> = self.kinds.iter().map(|(kind, count)| format!("{kind} x{count}")).collect();
        let seconds = self.start.elapsed().as_secs_f64();
        self.reporter.say(format!("connection closed after {seconds:.1} s: {}", counts.join(", ")));
    }
}

impl VideoReceiver {
    pub fn new(config: Arc<ReceiverConfig>, video: VideoConfig) -> Self {
        Self { config, video, app: AppVideo::default() }
    }

    pub fn connection(&self, id: u64) -> VideoConnection {
        let reporter = Reporter::new(self.video.log.clone(), &self.video.who, id);
        let legacy = self.video.legacy.then(|| LegacyConnection::new(&self.config, reporter.clone()));
        VideoConnection { reporter, legacy, kinds: Vec::new(), is_silent: false, start: Instant::now() }
    }

    /// Not a request which music has, too. (It needs the password, if there is one.)
    pub fn is_for_videos(request: &Request) -> bool {
        AppVideo::is_known(request)
    }

    /// None: it's for the receiver of music.
    pub fn handle(
        &self,
        connection: &mut VideoConnection,
        request: &Request,
        client: IpAddr,
    ) -> Option<Answer> {
        let about = About {
            device_id: self.config.identity.device_id(),
            model: &self.config.model,
            version: if self.video.legacy { legacy::SOURCE_VERSION } else { SOURCE_VERSION },
        };
        if let Some(mut answer) = self.app.handle(request, &about, &connection.reporter) {
            answer.response.headers.set("Server", format!("AirTunes/{}", about.version));
            let cseq = request.headers.get("CSeq");
            if !cseq.is_empty() {
                answer.response.headers.set("CSeq", cseq);
            }
            return Some(answer);
        }
        let legacy = connection.legacy.as_mut()?;
        Some(Answer { response: legacy.handle(&self.config, request, client), reverse: None })
    }

    /// See [`AppVideo::without_reverse`].
    pub fn without_reverse(&self, request: &Request) -> Option<String> {
        self.app.without_reverse(request)
    }

    pub fn serve_reverse(
        &self,
        stream: &mut RtspStream,
        reverse: &Reverse,
        connection: Option<&VideoConnection>,
    ) {
        if let Some(connection) = connection {
            self.app.serve_reverse(stream, reverse, &connection.reporter);
        }
    }

    /// The services of the old receiver: names and records.
    pub fn legacy_services(&self) -> Option<Vec<(String, TxtRecords)>> {
        let config = &self.config;
        self.video.legacy.then(|| {
            vec![
                (format!("{}._raop._tcp.local", legacy::raop_name(config)), legacy::raop_records(config)),
                (format!("{}._airplay._tcp.local", config.name), legacy::airplay_records(config)),
            ]
        })
    }
}
