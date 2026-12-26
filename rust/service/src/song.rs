//! The song which is playing, for sharing: texts for the chat, and is a song of a catalogue this one?

use serde_json::{Value, json};

/// The settings section "share".
pub fn share_defaults() -> Value {
    json!({
        "lookup": true,
        "country": "",
        "chatText": "Now playing: {title} by {artist} · {link}",
        "chatTextNoLink": "Now playing: {title} by {artist}",
        "notPlayingText": "Nothing is playing right now.",
        "lan": false,
        "http": { "enabled": true, "port": 8765 },
        "udp": { "enabled": true, "port": 8766 },
        "announce": { "enabled": false, "host": "127.0.0.1", "port": 4242, "action": "Tapline song" },
    })
}

/// Replaces {title}, {artist}, {link}, ... by the song's values. Unknown ones stay.
pub fn format_song(format: &str, song: &Value) -> String {
    let mut out = String::new();
    let mut rest = format;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        let value = rest.find('}').and_then(|end| Some((song.get(&rest[1..end])?.as_str()?, end)));
        match value {
            Some((value, end)) => {
                out.push_str(value);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('{');
                rest = &rest[1..];
            }
        }
    }
    out + rest
}

/// For comparing titles and artists: lower case words, without "(feat. ...)", "[...]",
/// " - Remastered ..." and punctuation.
pub fn normalize(text: &str) -> String {
    // " - 2011 Remaster", " - Single Version": what follows is a note on the version
    let text = match text.find(" - ") {
        Some(at @ 1..) => &text[..at],
        _ => text,
    };
    let mut plain = String::new();
    let mut depth = 0u32;
    for c in text.chars() {
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' if depth > 0 => depth -= 1,
            _ if depth > 0 => {}
            '\u{2018}' | '\u{2019}' => plain.push(' '),
            c if !c.is_ascii() || c.is_ascii_alphanumeric() => plain.extend(c.to_lowercase()),
            _ => plain.push(' '),
        }
    }
    let mut words: Vec<&str> = plain.split_whitespace().collect();
    // "Song feat Someone": the other side often leaves the featured artist out
    if let Some(at @ 1..) = words.iter().position(|word| ["feat", "ft", "featuring"].contains(word)) {
        words.truncate(at);
    }
    // "Haute & Freddy" = "Haute and Freddy" (the "&" is a space by now)
    words.retain(|&word| word != "and");
    words.join(" ")
}

/// 0: another song. The very same version counts more than another one ("Song", "Song (Live)").
pub fn match_title(a: &str, b: &str) -> u32 {
    let normalized = normalize(a);
    if normalized.is_empty() || normalized != normalize(b) {
        0
    } else if a.to_lowercase() == b.to_lowercase() {
        4
    } else {
        3
    }
}

/// 0: another artist. One may be part of the other ("M83", "M83 & Susanne Sundfør").
pub fn match_artist(a: &str, b: &str) -> u32 {
    let (a, b) = (normalize(a), normalize(b));
    if a.is_empty() || b.is_empty() {
        return 0;
    }
    if a == b {
        return 3;
    }
    // whole words only
    let (a, b) = (format!(" {a} "), format!(" {b} "));
    if a.contains(&b) || b.contains(&a) { 2 } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_must_be_the_same() {
        assert_eq!(match_title("Midnight", "Midnight City"), 0);
        assert_eq!(match_title("Go", "Going Under"), 0);
        assert_eq!(match_title("", ""), 0);
        assert!(match_title("Midnight City", "Midnight City (feat. Someone)") > 0);
        assert!(match_title("Midnight City", "Midnight City feat. Someone") > 0);
        assert!(match_title("One - 2011 Remaster", "One") > 0);
        assert!(match_title("Don’t Stop", "Don't Stop") > 0);
        // the same version first
        assert!(match_title("One (Live)", "one (live)") > match_title("One (Live)", "One"));
    }

    #[test]
    fn artists_may_be_part_of_each_other() {
        assert_eq!(match_artist("M83", "M83"), 3);
        assert_eq!(match_artist("Haute & Freddy", "Haute and Freddy"), 3);
        assert_eq!(match_artist("M83", "M83 & Susanne"), 2);
        assert_eq!(match_artist("Air", "Fairground"), 0);
        assert_eq!(match_artist("", "Air"), 0);
    }

    #[test]
    fn formats() {
        let song = json!({ "title": "A {artist}", "artist": "B", "playing": true });
        assert_eq!(format_song("{title} · {artist}!", &song), "A {artist} · B!");
        assert_eq!(format_song("{nothing} {playing} { {artist}", &song), "{nothing} {playing} { B");
    }
}
