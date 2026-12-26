//! Puts what a sender sends into words, without what tells who it is: no names, ids, addresses, keys or
//! queries of URLs. Text is shown only where it's known to be harmless.

use crate::airplay2::plist::Plist;
use crate::airplay2::tlv8::{Tlv8, TlvType};
use std::net::{IpAddr, SocketAddr};

const MAX_ITEMS: usize = 60;
const MAX_ARRAY: usize = 8;
const MAX_DEPTH: usize = 5;
const MAX_TEXT: usize = 3000;

/// Keys (in lower case) whose text tells what a sender is or wants, and not who it is.
const OPEN_TEXT: [&str; 18] = [
    "property",
    "mediatype",
    "kind",
    "playbackstate",
    "model",
    "osname",
    "osversion",
    "osbuildversion",
    "sourceversion",
    "timingprotocol",
    "type",
    "category",
    "state",
    "reason",
    "clientprocname",
    "clientbundleid",
    "qualifier",
    "audiomode",
];

pub fn printable(text: &str, max: usize) -> String {
    text.chars().take(max).map(|c| if c == ' ' || c.is_ascii_graphic() { c } else { '?' }).collect()
}

fn is_address(word: &str) -> bool {
    let word = word.trim_matches(['[', ']']);
    let word = word.split('%').next().unwrap_or("");
    word.parse::<IpAddr>().is_ok() || word.parse::<SocketAddr>().is_ok()
}

fn is_mac(word: &str) -> bool {
    let is_pair = |part: &str| (1..=2).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_hexdigit());
    [':', '-'].iter().any(|&by| word.split(by).count() == 6 && word.split(by).all(is_pair))
}

/// Long numbers, UUIDs, tokens.
fn is_id(word: &str) -> bool {
    // the size of a picture
    let is_side = |side: &str| (2..=4).contains(&side.len()) && side.bytes().all(|b| b.is_ascii_digit());
    if word.split_once('x').is_some_and(|(wide, high)| is_side(wide) && is_side(high)) {
        return false;
    }
    let digits = word.bytes().filter(u8::is_ascii_digit).count();
    let is_hex = word.len() >= 10 && word.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-');
    digits >= 7 || (is_hex && digits > 0) || (word.len() >= 16 && digits >= 3) || word.len() > 48
}

/// A name for people, at most 60 letters. (It isn't for the log.)
pub fn name_for_people(name: &str) -> String {
    // (nothing that isn't visible, or turns the text around)
    let is_odd = |c: char| {
        c.is_control()
            || matches!(c, '\u{200B}'..='\u{200F}' | '\u{2028}'..='\u{202E}' | '\u{2060}'..='\u{206F}' | '\u{FEFF}')
    };
    let name: String = name.chars().take(200).filter(|c| !is_odd(*c)).take(60).collect();
    name.trim().into()
}

/// Text without addresses and ids.
pub fn safe_text(text: &str, max: usize) -> String {
    let is_inside = |c: char| c.is_ascii_alphanumeric() || "-_.:%[]/".contains(c);
    let mut out = String::new();
    let mut rest = text;
    while let Some(first) = rest.chars().next() {
        if out.len() >= max {
            out.push('…');
            break;
        }
        if !is_inside(first) {
            out += &printable(&rest[..first.len_utf8()], 1);
            rest = &rest[first.len_utf8()..];
            continue;
        }
        let end = rest.find(|c| !is_inside(c)).unwrap_or(rest.len());
        let word = rest[..end].trim_end_matches(['.', ':']);
        out += &if word.contains("://") {
            describe_url(word)
        } else if is_address(word) {
            "(address)".into()
        } else if is_mac(word) {
            "(id)".into()
        } else {
            let part =
                |part: &str| if is_id(part) || is_address(part) { "(id)".to_owned() } else { part.into() };
            word.split('/').map(part).collect::<Vec<_>>().join("/")
        };
        out += &rest[word.len()..end];
        rest = &rest[end..];
    }
    out
}

/// Scheme, host and the end of the path. (The path of a video tells which one it is, and may have the
/// address of the sender in it.)
pub fn describe_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else { return "(not a URL)".into() };
    let end = rest.find(['?', '#']).unwrap_or(rest.len());
    let (place, query) = rest.split_at(end);
    let (host, path) = place.split_once('/').unwrap_or((place, ""));
    let host = host.rsplit('@').next().unwrap_or("");
    let host = if is_address(host) {
        "(address)".into()
    } else {
        // "rr3---sn-abc.googlevideo.com": the first part may tell the provider and the place
        let names: Vec<&str> = host.split('.').collect();
        let from = names.len().saturating_sub(2);
        let more = if from > 0 { "(…)." } else { "" };
        format!("{more}{}", printable(&names[from..].join("."), 60))
    };
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    let last = parts.last().map_or(String::new(), |last| {
        // (any other name may tell what it is)
        let is_open = ["master.m3u8", "index.m3u8", "playlist.m3u8", "mediadata.m3u8"].contains(last);
        let ending = last.rsplit_once('.').map_or("", |(_, ending)| ending);
        match ending {
            _ if is_open => (*last).into(),
            "m3u8" | "mp4" | "m4s" | "ts" | "mpd" | "mov" => format!("(…).{ending}"),
            _ => "(…)".into(),
        }
    });
    let between = if parts.len() > 1 { format!("/({} parts)", parts.len() - 1) } else { String::new() };
    let query = if query.is_empty() { "" } else { " (and a query)" };
    format!("{}://{host}{between}/{last}{query}", printable(scheme, 16))
}

fn is_plain_name(text: &str) -> bool {
    (1..=100).contains(&text.len())
        && text.bytes().all(|b| b.is_ascii_alphabetic())
        && !text.bytes().all(|b| b.is_ascii_hexdigit())
}

fn value(out: &mut String, key: &str, plist: &Plist, depth: usize) {
    if out.len() > MAX_TEXT {
        if !out.ends_with('…') {
            out.push('…');
        }
        return;
    }
    let name = key.to_ascii_lowercase();
    let number = |value: u64, text: String| {
        let is_id = name.ends_with("id") && value > 0xFFFF;
        let is_open = name.contains("feature") || name.contains("format");
        if is_id || (value >= 1 << 40 && !is_open) { "(large number)".into() } else { text }
    };
    match plist {
        Plist::Null => out.push_str("null"),
        Plist::Bool(v) => *out += if *v { "true" } else { "false" },
        Plist::Integer(v) => *out += &number(v.unsigned_abs(), v.to_string()),
        Plist::UInteger(v) => *out += &number(*v, v.to_string()),
        Plist::Real(v) => *out += &number(v.abs() as u64, format!("{v:.3}")),
        Plist::Data(v) => *out += &format!("({} bytes)", v.len()),
        Plist::String(v) if name.contains("url") || name.contains("location") => *out += &describe_url(v),
        // (a plain word is a name of Apple's, however long it is; an id has digits or signs in it)
        Plist::String(v) if name == "property" && is_plain_name(v) => *out += &format!("\"{v}\""),
        Plist::String(v) if OPEN_TEXT.contains(&&*name) => *out += &format!("\"{}\"", safe_text(v, 80)),
        Plist::String(v) => *out += &format!("(text, {} characters)", v.chars().count()),
        Plist::Array(_) | Plist::Dict(_) if depth == 0 => out.push_str("(more)"),
        Plist::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().take(MAX_ARRAY).enumerate() {
                *out += if i > 0 { ", " } else { "" };
                value(out, key, item, depth - 1);
            }
            if items.len() > MAX_ARRAY {
                *out += &format!(", … {} in all", items.len());
            }
            out.push(']');
        }
        Plist::Dict(items) => {
            out.push('{');
            for (i, (key, item)) in items.iter().take(MAX_ITEMS).enumerate() {
                *out += if i > 0 { ", " } else { "" };
                *out += &format!("{}: ", safe_text(key, 60));
                value(out, key, item, depth - 1);
            }
            if items.len() > MAX_ITEMS {
                *out += &format!(", … {} in all", items.len());
            }
            out.push('}');
        }
    }
}

pub fn describe(plist: &Plist) -> String {
    let mut out = String::new();
    value(&mut out, "", plist, MAX_DEPTH);
    out
}

/// The step of a pairing.
pub fn describe_pairing(body: &[u8]) -> String {
    let step = Tlv8::decode(body).filter(|tlv| tlv.byte(TlvType::State).is_some());
    let Some(tlv) = step else { return format!("the old kind, {} bytes", body.len()) };
    let names = [
        (TlvType::State, "step"),
        (TlvType::Method, "method"),
        (TlvType::Flags, "flags"),
        (TlvType::Error, "error"),
    ];
    let parts = names.iter().filter_map(|(kind, name)| {
        let bytes = tlv.get(*kind)?;
        Some(format!("{name} {}", bytes.iter().take(8).rev().fold(0u64, |v, b| v << 8 | u64::from(*b))))
    });
    parts.collect::<Vec<_>>().join(", ")
}

/// What a playlist offers: the number of variants, codecs, sizes, encryption, and where the video is.
pub fn describe_playlist(data: &[u8]) -> String {
    let text = String::from_utf8_lossy(&data[..data.len().min(4 * 1024 * 1024)]);
    if !text.trim_start().starts_with("#EXTM3U") {
        return format!("not a playlist ({} bytes)", data.len());
    }
    let attribute = |line: &str, key: &str| {
        let value = &line[line.find(key)? + key.len()..];
        let value = match value.strip_prefix('"') {
            Some(quoted) => quoted.split('"').next(),
            None => value.split(',').next(),
        };
        value.map(|value| safe_text(value, 60))
    };
    let (mut variants, mut segments, mut lines) = (0, 0, 0);
    let (mut codecs, mut sizes, mut keys) = (Vec::new(), Vec::new(), Vec::new());
    let mut first = None;
    let note = |list: &mut Vec<String>, value: Option<String>| {
        if let Some(value) = value.filter(|value| list.len() < 12 && !list.contains(value)) {
            list.push(value);
        }
    };
    for line in text.lines().map(str::trim).take(100_000) {
        lines += 1;
        if line.starts_with("#EXT-X-STREAM-INF:") {
            variants += 1;
            note(&mut codecs, attribute(line, "CODECS="));
            note(&mut sizes, attribute(line, "RESOLUTION="));
        } else if line.starts_with("#EXTINF") {
            segments += 1;
        } else if line.starts_with("#EXT-X-KEY:") || line.starts_with("#EXT-X-SESSION-KEY:") {
            note(&mut keys, attribute(line, "METHOD="));
        } else if !line.is_empty() && !line.starts_with('#') && first.is_none() {
            first = Some(if line.contains("://") { describe_url(line) } else { "a relative address".into() });
        }
    }
    let mut parts = vec![format!("playlist with {lines} lines, {variants} variants, {segments} segments")];
    for (name, list) in [("codecs", codecs), ("sizes", sizes), ("encryption", keys)] {
        if !list.is_empty() {
            parts.push(format!("{name} {}", list.join(" | ")));
        }
    }
    parts.extend(first.map(|first| format!("first entry {first}")));
    parts.push(format!("places: {}", playlist_places(data)));
    if let Some(seconds) = playlist_seconds(data) {
        parts.push(format!("{seconds:.0} seconds"));
    }
    parts.join("; ")
}

/// The length of the video in a playlist with segments. None: it has none.
pub fn playlist_seconds(data: &[u8]) -> Option<f64> {
    let text = String::from_utf8_lossy(&data[..data.len().min(4 * 1024 * 1024)]);
    let lengths = text.lines().filter_map(|line| line.trim().strip_prefix("#EXTINF:"));
    let lengths = lengths.filter_map(|line| line.split(',').next()?.trim().parse::<f64>().ok());
    let seconds: f64 = lengths.filter(|length| length.is_finite() && *length > 0.).sum();
    (seconds > 0.).then_some(seconds)
}

/// The kinds of places a playlist has its parts at (scheme and the end of the host), with their number.
pub fn playlist_places(data: &[u8]) -> String {
    let text = String::from_utf8_lossy(&data[..data.len().min(4 * 1024 * 1024)]);
    let mut places: Vec<(String, u32)> = Vec::new();
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty() && !line.starts_with('#')) {
        let place = match line.split_once("://") {
            None => "relative".into(),
            Some((scheme, rest)) => {
                let host = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
                describe_url(&format!("{scheme}://{host}/"))
            }
        };
        if let Some((_, count)) = places.iter_mut().find(|(known, _)| *known == place) {
            *count += 1;
        } else if places.len() < 8 {
            places.push((place, 1));
        }
    }
    places.iter().map(|(place, count)| format!("{count} x {place}")).collect::<Vec<_>>().join(", ")
}

/// The first address in a playlist.
pub fn first_entry(data: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(&data[..data.len().min(4 * 1024 * 1024)]);
    let entry = text.lines().map(str::trim).find(|line| !line.is_empty() && !line.starts_with('#'))?;
    (entry.len() <= 4096 && entry.contains("://")).then(|| entry.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_for_people() {
        assert_eq!(name_for_people(" Zoë’s iPhone\n"), "Zoë’s iPhone");
        assert_eq!(name_for_people("a\u{202E}b\u{200B}\0c"), "abc");
        assert_eq!(name_for_people(&"ü".repeat(1000)).chars().count(), 60);
        assert_eq!(name_for_people(""), "");
    }
    use crate::fuzz_tests::random_plist;
    use crate::test_fuzz::fuzz;

    #[test]
    fn leaves_out_who_it_is() {
        let setup = Plist::dict([
            ("name", "Somebody's iPhone".into()),
            ("deviceID", "AA:BB:CC:DD:EE:FF".into()),
            ("macAddress", "AA:BB:CC:DD:EE:FE".into()),
            ("sessionUUID", "0F1E2D3C-AAAA-BBBB-CCCC-001122334455".into()),
            ("model", "iPhone17,1".into()),
            ("osVersion", "27.3".into()),
            ("timingProtocol", "PTP".into()),
            ("ekey", vec![0xABu8; 72].into()),
            ("timingPeerInfo", Plist::dict([("Addresses", vec![Plist::from("192.168.7.9")].into())])),
            (
                "streams",
                vec![Plist::dict([
                    ("type", 110.into()),
                    ("streamConnectionID", Plist::Integer(-5_123_456_789_012_345)),
                ])]
                .into(),
            ),
        ]);
        let text = describe(&setup);
        for secret in ["Somebody", "AA:BB", "0F1E", "192.168", "5123456", "171"] {
            assert!(!text.contains(secret), "{text}");
        }
        for open in ["iPhone17,1", "\"27.3\"", "\"PTP\"", "(72 bytes)", "type: 110", "name: (text, 17"] {
            assert!(text.contains(open), "{open}: {text}");
        }
    }

    #[test]
    fn text_without_ids() {
        let safe = |text: &str| safe_text(text, 500);
        assert_eq!(safe("AirPlay/980.71.1 (iPhone)"), "AirPlay/980.71.1 (iPhone)");
        assert_eq!(safe("stream for 192.168.2.7:5000, fe80::1%4."), "stream for (address), (address).");
        assert_eq!(safe("from ::ffff:192.168.2.7: x"), "from (address): x");
        assert_eq!(safe("in the group 0F1E2D3C-AAAA-BBBB-CCCC-001122334455"), "in the group (id)");
        assert_eq!(safe("a1:b2:c3:d4:e5:f6"), "(id)");
        assert_eq!(safe("rtsp://192.168.2.7/1234567890"), "rtsp://(address)/(…)");
        assert_eq!(safe("/some/1234567890/x"), "/some/(id)/x");
        assert!(safe(&"ab ".repeat(1000)).len() < 600);
    }

    #[test]
    fn urls() {
        assert_eq!(describe_url("mlhls://localhost/master.m3u8"), "mlhls://localhost/master.m3u8");
        assert_eq!(
            describe_url(
                "https://rr3---sn-x.googlevideo.com/ip/1.2.3.4/id/abcdef123456789/file/seg.ts?sig=SECRET"
            ),
            "https://(…).googlevideo.com/(5 parts)/(…).ts (and a query)"
        );
        assert_eq!(describe_url("http://me:pw@10.0.0.7:7001/a?b"), "http://(address)/(…) (and a query)");
        assert_eq!(describe_url("no"), "(not a URL)");
    }

    #[test]
    fn playlists() {
        let master = b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1,CODECS=\"avc1.4D401F,mp4a.40.2\",RESOLUTION=1280x720\nmlhls://localhost/itag/22/mediadata.m3u8\n#EXT-X-STREAM-INF:RESOLUTION=640x360\nx\n";
        assert_eq!(
            describe_playlist(master),
            "playlist with 5 lines, 2 variants, 0 segments; codecs avc1.4D401F,mp4a.40.2; sizes 1280x720 | 640x360; first entry mlhls://localhost/(2 parts)/mediadata.m3u8; places: 1 x mlhls://localhost/, 1 x relative"
        );
        let media = b"#EXTM3U\n#EXTINF:5.5,\nhttps://rr3---sn-x.googlevideo.com/a?sig=1\n#EXTINF:4,x\nhttps://rr3---sn-x.googlevideo.com/b\n";
        assert_eq!(playlist_places(media), "2 x https://(…).googlevideo.com/");
        assert_eq!(playlist_seconds(media), Some(9.5));
        assert_eq!(first_entry(master).unwrap(), "mlhls://localhost/itag/22/mediadata.m3u8");
        assert_eq!(describe_playlist(b"<html>"), "not a playlist (6 bytes)");
    }

    #[test]
    fn anything_can_be_described() {
        fuzz(3000, |random| {
            assert!(describe(&random_plist(random, 6)).len() < 2 * MAX_TEXT);
            let data = random.bytes(200);
            let text = String::from_utf8_lossy(&data);
            safe_text(&text, 100);
            describe_url(&format!("{text}://{text}/{text}"));
            describe_pairing(&data);
            describe_playlist(&[b"#EXTM3U\n#EXT-X-STREAM-INF:CODECS=", &data[..]].concat());
            first_entry(&data);
        });
    }
}
