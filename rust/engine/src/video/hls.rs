//! The playlists of HTTP live streams, as the phone gives them for a video of an app. The player of the
//! system gets new ones, written here: only what it can play, and with addresses of ours, so that it never
//! asks anybody but us. All of the text comes from the network.
//!
//! The short form of YouTube's addresses (#YT-EXT-CONDENSED-URL) and which parts of the list with the variants
//! to leave out follow UxPlay (https://github.com/FDH2/UxPlay, lib/airplay_video.c) and RustPlay
//! (https://github.com/alvarilloo/rustplay, crates/rx/src/video/hls.rs), both GPL-3.0.

use std::fmt::Write;

/// The hosts with this ending don't exist (RFC 6761): nothing can go out by accident.
pub const BASE: &str = "http://tapline.invalid/";
/// 12 hours of video have about 1 MB.
pub const MAX_PLAYLIST: usize = 4 * 1024 * 1024;
const MAX_LINES: usize = 100_000;
const MAX_LINE: usize = 16 * 1024;
const MAX_VARIANTS: usize = 64;
const MAX_SEGMENTS: usize = 40_000;
const MAX_URL: usize = 8 * 1024;
/// All addresses of a media playlist together.
const MAX_URLS: usize = 32 * 1024 * 1024;
const MAX_HEIGHT: u32 = 1080;
const MAX_SEGMENT_SECONDS: f64 = 600.;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Problem {
    NotAPlaylist,
    TooLarge,
    /// there is nothing in a codec that can be played
    NoCodec,
    /// a line which doesn't have what it needs
    Malformed,
    /// it needs a key
    Protected,
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotAPlaylist => "it isn't a playlist",
            Self::TooLarge => "it's too large",
            Self::NoCodec => "nothing in it can be played",
            Self::Malformed => "it's malformed",
            Self::Protected => "it's protected",
        })
    }
}

impl std::error::Error for Problem {}

fn lines(data: &[u8]) -> Result<Vec<&str>, Problem> {
    if data.len() > MAX_PLAYLIST {
        return Err(Problem::TooLarge);
    }
    let text = std::str::from_utf8(data).map_err(|_| Problem::NotAPlaylist)?;
    let mut lines =
        text.trim_start_matches('\u{FEFF}').lines().map(str::trim).filter(|line| !line.is_empty());
    if lines.next() != Some("#EXTM3U") {
        return Err(Problem::NotAPlaylist);
    }
    let lines: Vec<&str> = lines.take(MAX_LINES + 1).collect();
    if lines.len() > MAX_LINES || lines.iter().any(|line| line.len() > MAX_LINE) {
        return Err(Problem::TooLarge);
    }
    Ok(lines)
}

/// The value of an attribute in "NAME=value,OTHER="value"".
fn attribute<'a>(attributes: &'a str, wanted: &str) -> Option<&'a str> {
    let mut rest = attributes;
    loop {
        let (name, after) = rest.split_once('=')?;
        let (value, next) = match after.strip_prefix('"') {
            Some(quoted) => quoted.split_once('"')?,
            None => after.split_at(after.find(',').unwrap_or(after.len())),
        };
        if name.trim() == wanted {
            return Some(value);
        }
        rest = next.strip_prefix(',')?;
    }
}

/// Relative addresses belong to that of the playlist.
fn resolve(base: &str, address: &str) -> Option<String> {
    let has_scheme = address.split_once("://").is_some_and(|(scheme, _)| {
        !scheme.is_empty() && scheme.bytes().all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b))
    });
    let resolved = if has_scheme {
        address.to_owned()
    } else {
        let base = base.split(['?', '#']).next()?;
        let host = base.find("://")? + 3;
        let path = base[host..].find('/').map_or(base.len(), |at| host + at);
        if let Some(rest) = address.strip_prefix("//") {
            format!("{}//{rest}", &base[..host - 2])
        } else if address.starts_with('/') {
            format!("{}{address}", &base[..path])
        } else {
            let folder = base[path..].rfind('/').map_or(path, |at| path + at);
            format!("{}/{address}", &base[..folder])
        }
    };
    let is_fine = resolved.len() <= MAX_URL && resolved.bytes().all(|b| b.is_ascii_graphic());
    is_fine.then_some(resolved)
}

/// H.264 or AAC: what the player takes in such a stream.
fn is_known(codec: &str) -> bool {
    let codec = codec.trim().to_ascii_lowercase();
    ["avc1", "avc3", "mp4a.40"].iter().any(|known| codec.starts_with(known))
}

fn is_video(codec: &str) -> bool {
    !["mp4a", "ac-3", "ec-3", "opus", "flac"]
        .iter()
        .any(|sound| codec.trim().to_ascii_lowercase().starts_with(sound))
}

/// "vp09" of "vp09.00.40.08", for the log.
fn family(codec: &str) -> String {
    codec.trim().chars().take_while(char::is_ascii_alphanumeric).take(8).collect()
}

#[derive(Clone, Debug, PartialEq)]
struct Variant {
    url: String,
    bandwidth: u32,
    size: Option<(u32, u32)>,
    codecs: String,
    frame_rate: Option<f64>,
    audio: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
struct Rendition {
    group: String,
    /// None: it's in the variants
    url: Option<String>,
    language: String,
    is_default: bool,
}

impl Variant {
    fn about(&self) -> Size {
        Size { bandwidth: self.bandwidth, size: self.size }
    }
}

/// The playlist with the variants.
#[derive(Debug, PartialEq)]
pub struct Master {
    variants: Vec<Variant>,
    renditions: Vec<Rendition>,
    /// the kinds which are left out, and how many of each
    left_out: Vec<(String, u32)>,
    /// all of them as the phone has them, for the log
    order: Vec<String>,
}

/// What is known of a variant.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Size {
    /// bits per second
    pub bandwidth: u32,
    pub size: Option<(u32, u32)>,
}

impl std::fmt::Display for Size {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self.size {
            Some((width, height)) => write!(f, "{width}x{height}")?,
            None => f.write_str("no size")?,
        }
        write!(f, " ({:.1} Mbit/s)", f64::from(self.bandwidth) / 1e6)
    }
}

pub enum Playlist {
    Master(Master),
    Media(Media),
}

/// `address`: of the playlist itself.
pub fn parse(data: &[u8], address: &str) -> Result<Playlist, Problem> {
    let lines = lines(data)?;
    if lines.iter().any(|line| line.starts_with("#EXT-X-STREAM-INF:")) {
        Master::parse(&lines, address).map(Playlist::Master)
    } else {
        Media::parse(&lines, address).map(Playlist::Media)
    }
}

impl Master {
    fn parse(lines: &[&str], address: &str) -> Result<Self, Problem> {
        let mut master =
            Self { variants: Vec::new(), renditions: Vec::new(), left_out: Vec::new(), order: Vec::new() };
        let mut waiting: Option<Variant> = None;
        for line in lines {
            if let Some(attributes) = line.strip_prefix("#EXT-X-STREAM-INF:") {
                let number = |text: &str| text.parse::<u32>().ok();
                let size = attribute(attributes, "RESOLUTION").and_then(|size| size.split_once('x'));
                waiting = Some(Variant {
                    url: String::new(),
                    bandwidth: attribute(attributes, "BANDWIDTH")
                        .and_then(number)
                        .ok_or(Problem::Malformed)?,
                    size: size.and_then(|(width, height)| number(width).zip(number(height))),
                    codecs: attribute(attributes, "CODECS").unwrap_or("").into(),
                    frame_rate: attribute(attributes, "FRAME-RATE")
                        .and_then(|rate| rate.parse().ok())
                        .filter(|rate| (1. ..=240.).contains(rate)),
                    audio: attribute(attributes, "AUDIO").map(Into::into),
                });
            } else if let Some(attributes) = line.strip_prefix("#EXT-X-MEDIA:") {
                if attribute(attributes, "TYPE") == Some("AUDIO")
                    && master.renditions.len() < 4 * MAX_VARIANTS
                {
                    let text = |name| attribute(attributes, name).unwrap_or("").to_owned();
                    let url = match attribute(attributes, "URI") {
                        Some(url) => Some(resolve(address, url).ok_or(Problem::Malformed)?),
                        None => None,
                    };
                    master.renditions.push(Rendition {
                        group: text("GROUP-ID"),
                        url,
                        language: text("LANGUAGE"),
                        is_default: text("DEFAULT") == "YES",
                    });
                }
            } else if !line.starts_with('#')
                && let Some(mut variant) = waiting.take()
            {
                variant.url = resolve(address, line).ok_or(Problem::Malformed)?;
                if master.order.len() < MAX_VARIANTS {
                    let codec = family(variant.codecs.split(',').next().unwrap_or(""));
                    master.order.push(format!("{} {codec}", variant.about()));
                }
                if let Some(unknown) =
                    variant.codecs.split(',').find(|c| !c.trim().is_empty() && !is_known(c))
                {
                    let kind = family(unknown);
                    let known = master.left_out.iter().position(|(known, _)| *known == kind);
                    match known {
                        Some(at) => master.left_out[at].1 += 1,
                        None if master.left_out.len() < 8 => master.left_out.push((kind, 1)),
                        None => {}
                    }
                } else if master.variants.len() < MAX_VARIANTS {
                    master.variants.push(variant);
                }
            }
        }
        if master.variants.is_empty() {
            return Err(Problem::NoCodec);
        }
        Ok(master)
    }

    /// Only what is to be played: H.264 up to 1080p, one entry for each size, one language. `languages`: those
    /// which are wanted, the best one first; else it's the default one.
    pub fn choose(&mut self, languages: &[String]) {
        // (sound only is for bad connections: not beside a picture)
        let has_picture = |variant: &Variant| {
            variant.size.is_some() || variant.codecs.split(',').any(|c| !c.trim().is_empty() && is_video(c))
        };
        if self.variants.iter().any(has_picture) {
            self.variants.retain(has_picture);
        }
        // (a picture that stands upright counts the same way)
        let lines = |variant: &Variant| variant.size.map_or(0, |(width, height)| width.min(height));
        let smallest = self.variants.iter().map(lines).min().unwrap_or(0);
        self.variants.retain(|variant| lines(variant) <= MAX_HEIGHT.max(smallest));
        // the same picture with a better sound: once is enough, the one with the higher bandwidth
        self.variants.sort_by_key(|variant| variant.bandwidth);
        let mut kept: Vec<Variant> = Vec::new();
        for variant in self.variants.drain(..) {
            kept.retain(|other| {
                variant.size.is_none() || other.size != variant.size || other.frame_rate != variant.frame_rate
            });
            kept.push(variant);
        }
        self.variants = kept;

        let mut chosen: Vec<Rendition> = Vec::new();
        for variant in &mut self.variants {
            let Some(group) = &variant.audio else { continue };
            if chosen.iter().any(|rendition| rendition.group == *group) {
                continue;
            }
            let of_group = || self.renditions.iter().filter(|rendition| rendition.group == *group);
            let main = |language: &str| language.split(['-', '_']).next().unwrap_or("").to_ascii_lowercase();
            let speaks = |wanted: &String| {
                of_group().find(|r| r.language.eq_ignore_ascii_case(wanted)).or_else(|| {
                    of_group().find(|r| !r.language.is_empty() && main(&r.language) == main(wanted))
                })
            };
            let best = languages.iter().find_map(speaks);
            let best = best.or_else(|| of_group().find(|r| r.is_default)).or_else(|| of_group().next());
            match best {
                Some(best) => chosen.push(best.clone()),
                None => variant.audio = None,
            }
        }
        self.renditions = chosen;
    }

    /// The addresses in the order of the numbers in [`Self::text`].
    pub fn addresses(&self) -> Vec<String> {
        let sounds = self.renditions.iter().filter_map(|rendition| rendition.url.clone());
        self.variants.iter().map(|variant| variant.url.clone()).chain(sounds).collect()
    }

    /// The variants in the order of the numbers in [`Self::text`], the smallest one first.
    pub fn sizes(&self) -> Vec<Size> {
        self.variants.iter().map(Variant::about).collect()
    }

    /// All variants in the order of the phone, for the log. (Nobody knows yet what a choice in the app changes.)
    pub fn order(&self) -> String {
        self.order.join(", ")
    }

    /// The number of the first playlist with sound only; 0: there is none, the sound is with the pictures.
    pub fn first_sound(&self) -> usize {
        if self.renditions.iter().any(|rendition| rendition.url.is_some()) { self.variants.len() } else { 0 }
    }

    /// For the player: "p0", "p1" and so on are the media playlists.
    pub fn text(&self) -> String {
        let mut out = String::from("#EXTM3U\n#EXT-X-VERSION:4\n");
        let mut number = self.variants.len();
        for (i, rendition) in self.renditions.iter().enumerate() {
            let group = self.group(&rendition.group).unwrap_or(i);
            let _ = write!(
                out,
                "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"g{group}\",NAME=\"sound\",DEFAULT=YES,AUTOSELECT=YES"
            );
            if rendition.url.is_some() {
                let _ = write!(out, ",URI=\"{BASE}p{number}.m3u8\"");
                number += 1;
            }
            out.push('\n');
        }
        for (i, variant) in self.variants.iter().enumerate() {
            let _ = write!(out, "#EXT-X-STREAM-INF:BANDWIDTH={}", variant.bandwidth);
            // (known ones only have letters, digits and dots, but who knows)
            let codecs = &variant.codecs;
            if !codecs.is_empty() && codecs.bytes().all(|b| b.is_ascii_alphanumeric() || b"., ".contains(&b))
            {
                let _ = write!(out, ",CODECS=\"{codecs}\"");
            }
            if let Some((width, height)) = variant.size {
                let _ = write!(out, ",RESOLUTION={width}x{height}");
            }
            if let Some(rate) = variant.frame_rate {
                let _ = write!(out, ",FRAME-RATE={rate:.3}");
            }
            if let Some(group) = variant.audio.as_deref().and_then(|audio| self.group(audio)) {
                let _ = write!(out, ",AUDIO=\"g{group}\"");
            }
            let _ = write!(out, "\n{BASE}p{i}.m3u8\n");
        }
        out
    }

    fn group(&self, name: &str) -> Option<usize> {
        self.renditions.iter().position(|rendition| rendition.group == name)
    }

    /// For the log, without any address.
    pub fn describe(&self) -> String {
        let sizes: Vec<String> = self
            .variants
            .iter()
            .map(|variant| {
                let size =
                    variant.size.map_or("no size".into(), |(width, height)| format!("{width}x{height}"));
                size + &variant.frame_rate.map_or(String::new(), |rate| format!(" at {rate:.0}"))
            })
            .collect();
        let left_out: Vec<String> = self.left_out.iter().map(|(kind, n)| format!("{n} x {kind}")).collect();
        format!(
            "{} sizes to play ({}), {} sound of its own{}",
            sizes.len(),
            sizes.join(", "),
            if self.renditions.iter().any(|r| r.url.is_some()) { "with" } else { "no" },
            if left_out.is_empty() { String::new() } else { format!("; left out: {}", left_out.join(", ")) }
        )
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Segment {
    url: usize,
    seconds: f64,
    range: Option<(u64, u64)>,
    /// written before it: a jump of the times
    is_break: bool,
    /// the header it needs
    map: Option<usize>,
}

/// A part to fetch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Part {
    pub url: String,
    /// the length and the first byte
    pub range: Option<(u64, u64)>,
}

/// The playlist with the parts of one variant.
#[derive(Debug, Default, PartialEq)]
pub struct Media {
    target: u32,
    first: u64,
    first_break: u64,
    is_complete: bool,
    is_event: bool,
    segments: Vec<Segment>,
    /// of the segments and of the headers
    parts: Vec<Part>,
}

/// "length@from", or "length" for what follows the part before.
fn byte_range(text: &str, after: u64) -> Option<(u64, u64)> {
    let (length, from) = match text.split_once('@') {
        Some((length, from)) => (length, from.trim().parse().ok()?),
        None => (text, after),
    };
    let length: u64 = length.trim().parse().ok()?;
    (length > 0 && from.checked_add(length)? < 1 << 40).then_some((length, from))
}

/// YouTube writes "s/abc/136/7" for BASE-URI/id/abc/itag/136/sq/7, with PARAMS="id,itag,sq" and PREFIX="s/".
struct Condensed<'a> {
    base: &'a str,
    names: Vec<&'a str>,
    prefix: &'a str,
}

impl<'a> Condensed<'a> {
    fn parse(attributes: &'a str) -> Option<Self> {
        let get = |name| attribute(attributes, name).filter(|value| !value.is_empty());
        let names: Vec<&str> = get("PARAMS")?.split(',').take(65).collect();
        (names.len() <= 64).then_some(Self { base: get("BASE-URI")?, names, prefix: get("PREFIX")? })
    }

    /// None: it isn't one of them; Err: it doesn't have as many values as there are names.
    fn expand(&self, line: &str) -> Option<Result<String, Problem>> {
        let values = line.strip_prefix(self.prefix)?;
        let mut out = self.base.trim_end_matches('/').to_owned();
        let mut values = values.splitn(self.names.len(), '/');
        for name in &self.names {
            let Some(value) = values.next() else { return Some(Err(Problem::Malformed)) };
            let _ = write!(out, "/{name}/{value}");
            if out.len() > MAX_URL {
                return Some(Err(Problem::TooLarge));
            }
        }
        Some(Ok(out))
    }
}

impl Media {
    fn parse(lines: &[&str], address: &str) -> Result<Self, Problem> {
        let mut media = Self::default();
        let mut condensed = None;
        let mut next: Option<Segment> = None;
        let (mut range, mut is_break, mut map) = (None, false, None);
        // the end of the last part of an address
        let mut last_end = 0;
        let mut urls = 0;
        for line in lines {
            let (tag, value) = line.split_once(':').unwrap_or((line, ""));
            match tag {
                "#YT-EXT-CONDENSED-URL" => {
                    condensed = Some(Condensed::parse(value).ok_or(Problem::Malformed)?);
                }
                "#EXTINF" => {
                    let seconds = value.split(',').next().and_then(|v| v.trim().parse::<f64>().ok());
                    let seconds = seconds.filter(|seconds| (0. ..=MAX_SEGMENT_SECONDS).contains(seconds));
                    next =
                        Some(Segment { seconds: seconds.ok_or(Problem::Malformed)?, ..Segment::default() });
                }
                "#EXT-X-TARGETDURATION" => {
                    let target = value.trim().parse::<f64>().map_err(|_| Problem::Malformed)?;
                    media.target = target.clamp(0., MAX_SEGMENT_SECONDS).ceil() as u32;
                }
                "#EXT-X-MEDIA-SEQUENCE" => {
                    media.first = value.trim().parse().map_err(|_| Problem::Malformed)?;
                }
                "#EXT-X-DISCONTINUITY-SEQUENCE" => {
                    media.first_break = value.trim().parse().map_err(|_| Problem::Malformed)?;
                }
                "#EXT-X-DISCONTINUITY" => is_break = true,
                "#EXT-X-BYTERANGE" => {
                    range = Some(byte_range(value, last_end).ok_or(Problem::Malformed)?);
                }
                "#EXT-X-MAP" => {
                    let url = attribute(value, "URI").and_then(|url| resolve(address, url));
                    let range = match attribute(value, "BYTERANGE") {
                        Some(range) => Some(byte_range(range, 0).ok_or(Problem::Malformed)?),
                        None => None,
                    };
                    let url = url.ok_or(Problem::Malformed)?;
                    urls += url.len();
                    if urls > MAX_URLS {
                        return Err(Problem::TooLarge);
                    }
                    map = Some(media.parts.len());
                    media.parts.push(Part { url, range });
                }
                "#EXT-X-KEY" if attribute(value, "METHOD") != Some("NONE") => return Err(Problem::Protected),
                "#EXT-X-PLAYLIST-TYPE" => media.is_event = value.trim() == "EVENT",
                "#EXT-X-ENDLIST" => media.is_complete = true,
                _ if line.starts_with('#') => {}
                // (an address without a length before it)
                _ => {
                    let Some(mut segment) = next.take() else { continue };
                    let url = match condensed.as_ref().and_then(|condensed| condensed.expand(line)) {
                        Some(url) => resolve(address, &url?),
                        None => resolve(address, line),
                    };
                    let url = url.ok_or(Problem::Malformed)?;
                    urls += url.len();
                    if media.segments.len() >= MAX_SEGMENTS || urls > MAX_URLS {
                        return Err(Problem::TooLarge);
                    }
                    segment.range = range.take();
                    last_end = segment.range.map_or(0, |(length, from)| from + length);
                    segment.is_break = std::mem::take(&mut is_break);
                    segment.map = map;
                    segment.url = media.parts.len();
                    media.parts.push(Part { url, range: segment.range });
                    media.segments.push(segment);
                }
            }
        }
        if media.segments.is_empty() && media.is_complete {
            return Err(Problem::Malformed);
        }
        Ok(media)
    }

    /// The parts in the order of the numbers in [`Self::text`].
    pub fn parts(&self) -> &[Part] {
        &self.parts
    }

    /// None: it goes on, a live stream.
    pub fn duration(&self) -> Option<f64> {
        self.is_complete.then(|| self.segments.iter().map(|segment| segment.seconds).sum())
    }

    /// When a part is needed for the first time, in seconds from the beginning of the list.
    pub fn begin(&self, part: usize) -> f64 {
        let is_other = |segment: &&Segment| segment.url != part && segment.map != Some(part);
        self.segments.iter().take_while(is_other).map(|segment| segment.seconds).sum()
    }

    pub fn segments(&self) -> usize {
        self.segments.len()
    }

    /// How long a part plays, in seconds. 0: a header.
    pub fn seconds(&self, part: usize) -> f64 {
        self.segments.iter().filter(|segment| segment.url == part).map(|segment| segment.seconds).sum()
    }

    /// Whether this part of another size can take the place of ours: the same time of the video, and nothing
    /// that needs a header.
    pub fn is_same_part(&self, other: &Self, part: usize) -> bool {
        let near = |a: f64, b: f64| (a - b).abs() < 0.1;
        let is_plain = |media: &Self| media.parts.len() == media.segments.len();
        self.is_complete
            && other.is_complete
            && is_plain(self)
            && is_plain(other)
            && part < self.parts.len().min(other.parts.len())
            && near(self.begin(part), other.begin(part))
            && near(self.seconds(part), other.seconds(part))
    }

    /// For the player: the parts are "s7-0", "s7-1" and so on, with the number of this playlist.
    pub fn text(&self, number: usize) -> String {
        let longest = self.segments.iter().map(|segment| segment.seconds.round() as u32).max().unwrap_or(0);
        let mut out = format!(
            "#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-TARGETDURATION:{}\n#EXT-X-MEDIA-SEQUENCE:{}\n",
            self.target.max(longest).max(1),
            self.first
        );
        if self.first_break > 0 {
            let _ = writeln!(out, "#EXT-X-DISCONTINUITY-SEQUENCE:{}", self.first_break);
        }
        if self.is_complete {
            out.push_str("#EXT-X-PLAYLIST-TYPE:VOD\n");
        } else if self.is_event {
            out.push_str("#EXT-X-PLAYLIST-TYPE:EVENT\n");
        }
        let mut map = None;
        for segment in &self.segments {
            if segment.is_break {
                out.push_str("#EXT-X-DISCONTINUITY\n");
            }
            if segment.map != map
                && let Some(header) = segment.map
            {
                let _ = writeln!(out, "#EXT-X-MAP:URI=\"{BASE}s{number}-{header}\"");
                map = segment.map;
            }
            // (a part of a file is a file of its own here: the range is ours to ask for)
            let _ = write!(out, "#EXTINF:{:.6},\n{BASE}s{number}-{}\n", segment.seconds, segment.url);
        }
        if self.is_complete {
            out.push_str("#EXT-X-ENDLIST\n");
        }
        out
    }
}

/// What the player wants to have.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wanted {
    Playlist(usize),
    Segment(usize, usize),
}

/// One of our own addresses, as the player gives it back.
pub fn wanted(address: &str) -> Option<Wanted> {
    let name = address.strip_prefix(BASE)?;
    if let Some(number) = name.strip_prefix('p').and_then(|name| name.strip_suffix(".m3u8")) {
        return number.parse().ok().map(Wanted::Playlist);
    }
    let (playlist, part) = name.strip_prefix('s')?.split_once('-')?;
    Some(Wanted::Segment(playlist.parse().ok()?, part.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fuzz::fuzz;

    const ADDRESS: &str = "mlhls://localhost/master.m3u8";
    const MASTER: &str = r#"#EXTM3U
#EXT-X-INDEPENDENT-SEGMENTS
#EXT-X-MEDIA:URI="mlhls://localhost/234/en.m3u8",TYPE=AUDIO,GROUP-ID="234",NAME="English, original",DEFAULT=YES,LANGUAGE="en"
#EXT-X-MEDIA:URI="mlhls://localhost/234/de.m3u8",TYPE=AUDIO,GROUP-ID="234",NAME="Deutsch",DEFAULT=NO,LANGUAGE="de-DE"
#EXT-X-MEDIA:URI="mlhls://localhost/233/en.m3u8",TYPE=AUDIO,GROUP-ID="233",NAME="English",DEFAULT=YES,LANGUAGE="en"
#EXT-X-STREAM-INF:BANDWIDTH=300000,CODECS="avc1.4D400C,mp4a.40.5",RESOLUTION=256x144,FRAME-RATE=30,AUDIO="233"
mlhls://localhost/160.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=4000000,CODECS="avc1.640028,mp4a.40.5",RESOLUTION=1920x1080,FRAME-RATE=30,AUDIO="233"
mlhls://localhost/137-low.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=4100000,CODECS="avc1.640028,mp4a.40.2",RESOLUTION=1920x1080,FRAME-RATE=30,AUDIO="234"
mlhls://localhost/137.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=9000000,CODECS="avc1.640033,mp4a.40.2",RESOLUTION=3840x2160,FRAME-RATE=30,AUDIO="234"
mlhls://localhost/266.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=3000000,CODECS="vp09.00.40.08,mp4a.40.2",RESOLUTION=1920x1080,FRAME-RATE=30,AUDIO="234"
mlhls://localhost/614.m3u8
"#;
    const CONDENSED: &str = r#"#EXTM3U
#EXT-X-VERSION:3
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-TARGETDURATION:5
#YT-EXT-CONDENSED-URL:BASE-URI="https://a.example/videoplayback",PARAMS="id,itag,sq",PREFIX="s/"
#EXTINF:5.005,
s/abc/136/0
#EXTINF:4.5,
s/abc/136/1/x
#EXT-X-ENDLIST
"#;

    fn master(text: &str) -> Master {
        match parse(text.as_bytes(), ADDRESS) {
            Ok(Playlist::Master(master)) => master,
            _ => panic!("no master"),
        }
    }

    fn media(text: &str, address: &str) -> Result<Media, Problem> {
        match parse(text.as_bytes(), address)? {
            Playlist::Media(media) => Ok(media),
            Playlist::Master(_) => panic!("no media playlist"),
        }
    }

    #[test]
    fn chooses_what_can_be_played() {
        let mut list = master(MASTER);
        assert_eq!(list.left_out, [("vp09".to_owned(), 1)]);
        list.choose(&[]);
        assert_eq!(
            list.addresses(),
            [
                "mlhls://localhost/160.m3u8",
                "mlhls://localhost/137.m3u8",
                "mlhls://localhost/233/en.m3u8",
                "mlhls://localhost/234/en.m3u8"
            ]
        );
        let text = list.text();
        assert!(!text.contains("mlhls") && !text.contains("vp09"));
        assert!(text.contains(
            "GROUP-ID=\"g1\",NAME=\"sound\",DEFAULT=YES,AUTOSELECT=YES,URI=\"http://tapline.invalid/p3.m3u8\""
        ));
        assert!(text.contains(
            "RESOLUTION=1920x1080,FRAME-RATE=30.000,AUDIO=\"g1\"\nhttp://tapline.invalid/p1.m3u8\n"
        ));
        assert!(!list.describe().contains("localhost"));
        // (what we write can be read)
        assert_eq!(master(&text).variants.len(), 2);

        let languages = |wanted: &str| {
            let mut list = master(MASTER);
            list.choose(&[wanted.into()]);
            list.addresses()[3].clone()
        };
        assert_eq!(languages("de"), "mlhls://localhost/234/de.m3u8");
        assert_eq!(languages("fr"), "mlhls://localhost/234/en.m3u8");
    }

    #[test]
    fn keeps_something_to_play() {
        let one = |more: &str| format!("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1{more}\nhttps://a.example/x\n");
        assert_eq!(parse(one(",CODECS=\"av01.0\"").as_bytes(), ADDRESS).err(), Some(Problem::NoCodec));
        for more in ["", ",RESOLUTION=3840x2160", ",AUDIO=\"nobody\"", ",RESOLUTION=ax5,CODECS=\"avc1\""] {
            let mut list = master(&one(more));
            list.choose(&[]);
            assert_eq!(list.addresses(), ["https://a.example/x"], "{more}");
            assert!(!list.text().contains("AUDIO"));
        }
        // a portrait video in full size
        let mut list = master(&one(",RESOLUTION=1080x1920"));
        list.choose(&[]);
        assert_eq!(list.variants.len(), 1);
    }

    #[test]
    fn expands_the_short_form() {
        let list = media(CONDENSED, ADDRESS).unwrap();
        let urls: Vec<&str> = list.parts().iter().map(|part| &*part.url).collect();
        assert_eq!(
            urls,
            [
                "https://a.example/videoplayback/id/abc/itag/136/sq/0",
                "https://a.example/videoplayback/id/abc/itag/136/sq/1/x"
            ]
        );
        assert!((list.duration().unwrap() - 9.505).abs() < 1e-9);
        assert_eq!(
            list.text(3),
            "#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-TARGETDURATION:5\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:5.005000,\nhttp://tapline.invalid/s3-0\n#EXTINF:4.500000,\nhttp://tapline.invalid/s3-1\n#EXT-X-ENDLIST\n"
        );
        for (from, to) in
            [("PARAMS=\"id,itag,sq\",", ""), ("s/abc/136/0", "s/abc/136"), ("PREFIX=\"s/\"", "PREFIX=\"\"")]
        {
            assert_eq!(media(&CONDENSED.replace(from, to), ADDRESS), Err(Problem::Malformed), "{from}");
        }
    }

    #[test]
    fn reads_ranges_headers_and_breaks() {
        let text = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:7\n#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"100@0\"\n#EXTINF:4,\n#EXT-X-BYTERANGE:50@100\nv.mp4\n#EXT-X-DISCONTINUITY\n#EXTINF:4,\n#EXT-X-BYTERANGE:60\nv.mp4\n#EXTINF:4,\n/w.mp4\n#EXTINF:4,\n//b.example/w.mp4\n";
        let list = media(text, "https://a.example/x/y.m3u8?a=/b/c").unwrap();
        let part = |url: &str, range| Part { url: url.into(), range };
        assert_eq!(
            list.parts(),
            [
                part("https://a.example/x/init.mp4", Some((100, 0))),
                part("https://a.example/x/v.mp4", Some((50, 100))),
                part("https://a.example/x/v.mp4", Some((60, 150))),
                part("https://a.example/w.mp4", None),
                part("https://b.example/w.mp4", None),
            ]
        );
        assert_eq!(list.duration(), None);
        let text = list.text(0);
        assert!(text.contains("MEDIA-SEQUENCE:7\n#EXT-X-MAP:URI=\"http://tapline.invalid/s0-0\"\n#EXTINF"));
        assert_eq!(text.matches("#EXT-X-DISCONTINUITY\n").count(), 1);
        assert!(!text.contains("ENDLIST") && !text.contains("RANGE"));
    }

    #[test]
    fn refuses_bad_ones() {
        let one = |line: &str| media(&format!("#EXTM3U\n{line}\n#EXTINF:4,\nhttps://a/b\n"), ADDRESS);
        assert!(one("").is_ok());
        assert_eq!(one("#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://x\""), Err(Problem::Protected));
        assert!(one("#EXT-X-KEY:METHOD=NONE").is_ok());
        for line in [
            "#EXTINF:NaN,\nx",
            "#EXTINF:-1,\nx",
            "#EXTINF:1e9,\nx",
            "#EXT-X-MEDIA-SEQUENCE:-1",
            "#EXT-X-BYTERANGE:18446744073709551615@18446744073709551615",
            "#EXT-X-MAP:URI=\"a b\"",
            "#EXTINF:1,\na\u{7}b",
        ] {
            assert_eq!(one(line), Err(Problem::Malformed), "{line}");
        }
        assert_eq!(parse(b"<html>", ADDRESS).err(), Some(Problem::NotAPlaylist));
        assert_eq!(parse(&[0xFF; 10], ADDRESS).err(), Some(Problem::NotAPlaylist));
        assert_eq!(parse(&vec![b'\n'; MAX_PLAYLIST + 1], ADDRESS).err(), Some(Problem::TooLarge));
        let long = "#EXTM3U\n".to_owned() + &"#EXTINF:1,\nhttps://a/b\n".repeat(MAX_SEGMENTS + 1);
        assert_eq!(media(&long, ADDRESS), Err(Problem::TooLarge));
        // a short one must not become a very long one
        let bomb = format!(
            "#EXTM3U\n#YT-EXT-CONDENSED-URL:BASE-URI=\"https://a/{}\",PARAMS=\"a\",PREFIX=\"s\"\n{}",
            "x".repeat(8000),
            "#EXTINF:1,\ns1\n".repeat(20_000)
        );
        assert_eq!(media(&bomb, ADDRESS), Err(Problem::TooLarge));
    }

    #[test]
    fn knows_its_own_addresses() {
        assert_eq!(wanted("http://tapline.invalid/p12.m3u8"), Some(Wanted::Playlist(12)));
        assert_eq!(wanted("http://tapline.invalid/s3-456"), Some(Wanted::Segment(3, 456)));
        for other in
            ["http://tapline.invalid/", "http://tapline.invalid/s3", "https://a.example/p1.m3u8", "p1"]
        {
            assert_eq!(wanted(other), None);
        }
    }

    #[test]
    fn takes_anything() {
        for text in [MASTER, CONDENSED] {
            fuzz(3000, |random| {
                let data = random.damaged(text.as_bytes());
                match parse(&data, ADDRESS) {
                    Ok(Playlist::Master(mut master)) => {
                        master.choose(&["de".into()]);
                        master.text();
                    }
                    Ok(Playlist::Media(media)) => {
                        media.text(1);
                    }
                    Err(_) => {}
                }
            });
        }
    }
}
