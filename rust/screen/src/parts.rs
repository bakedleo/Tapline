//! The sound in the parts of a stream (HTTP Live Streaming): finds the AAC in what the player of Windows gets
//! anyway, with its times. Three kinds of parts have it: packed sound (ADTS after an ID3 tag with the time),
//! an MPEG transport stream, and fragments of MP4. All of it comes from the network.

use std::ops::Range;

/// The frame length of ADTS has 13 bits.
const MAX_FRAME: usize = 8191;
/// Half an hour of sound: more isn't in one part.
const MAX_FRAMES: usize = 100_000;
const MAX_STREAMS: usize = 64;
const PACKET: usize = 188;
pub const RATES: [u32; 13] =
    [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350];
/// Samples in a frame, before the tricks of HE-AAC.
const FRAME_SAMPLES: i64 = 1024;
const TIME_OWNER: &[u8] = b"com.apple.streaming.transportStreamTimestamp\0";

/// AAC with its header (ADTS). `time`: that in the stream, in microseconds.
#[derive(Clone, Debug, PartialEq)]
pub struct Frame {
    pub time: i64,
    pub data: Vec<u8>,
}

/// What the header of an MP4 says about its sound.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Track {
    id: u32,
    /// units of a second
    scale: u32,
    /// index of the rate, and the channels, for the header of the frames
    rate: u8,
    channels: u8,
    default_size: u32,
    default_duration: u32,
}

fn bytes<const N: usize>(data: &[u8], at: usize) -> Option<[u8; N]> {
    data.get(at..at.checked_add(N)?)?.try_into().ok()
}

fn u16_at(data: &[u8], at: usize) -> Option<u16> {
    bytes(data, at).map(u16::from_be_bytes)
}

fn u32_at(data: &[u8], at: usize) -> Option<u32> {
    bytes(data, at).map(u32::from_be_bytes)
}

fn u64_at(data: &[u8], at: usize) -> Option<u64> {
    bytes(data, at).map(u64::from_be_bytes)
}

/// From units of a second to microseconds.
fn micros(units: u64, scale: u32) -> i64 {
    (u128::from(units) * 1_000_000 / u128::from(scale.max(1))).min(1 << 60) as i64
}

/// The length of the frame that begins here, and that of its sound in microseconds.
fn frame(data: &[u8]) -> Option<(usize, i64)> {
    let head: [u8; 7] = bytes(data, 0)?;
    // the mark, and "layer" is always 0
    if head[0] != 0xFF || head[1] & 0xF6 != 0xF0 {
        return None;
    }
    let rate = RATES.get(usize::from(head[2] >> 2 & 15))?;
    let length = usize::from(head[3] & 3) << 11 | usize::from(head[4]) << 3 | usize::from(head[5] >> 5);
    let blocks = i64::from(head[6] & 3) + 1;
    (length > 7).then_some((length, blocks * FRAME_SAMPLES * 1_000_000 / i64::from(*rate)))
}

/// Of a frame, in microseconds.
pub fn length(frame: &[u8]) -> i64 {
    self::frame(frame).map_or(0, |(_, duration)| duration)
}

/// Frames one after the other. `times`: where in the data a time belongs to the next frame that begins.
fn frames(data: &[u8], times: &[(usize, i64)]) -> Vec<Frame> {
    let mut found = Vec::new();
    let (mut at, mut next, mut time) = (0, 0, None);
    while at < data.len() && found.len() < MAX_FRAMES {
        while let Some((_, new)) = times.get(next).filter(|(from, _)| *from <= at) {
            time = Some(*new);
            next += 1;
        }
        let Some((length, duration)) = frame(&data[at..]) else {
            // to the next mark
            at += 1 + data[at + 1..].iter().position(|b| *b == 0xFF).unwrap_or(data.len());
            continue;
        };
        let Some(content) = data.get(at..at + length) else { break };
        if let Some(now) = time {
            found.push(Frame { time: now, data: content.to_vec() });
            time = Some(now + duration);
        }
        at += length;
    }
    found
}

/// ID3 tags, then the frames.
fn packed(data: &[u8]) -> Vec<Frame> {
    let (mut at, mut time) = (0, None);
    while data[at..].starts_with(b"ID3") {
        let Some(size) = bytes::<4>(data, at + 6) else { return Vec::new() };
        let size = size.iter().fold(0, |size, b| size << 7 | usize::from(b & 0x7F));
        let Some(tag) = data.get(at + 10..at + 10 + size) else { return Vec::new() };
        let place = tag.windows(TIME_OWNER.len()).position(|part| part == TIME_OWNER);
        if let Some(value) = place.and_then(|place| u64_at(tag, place + TIME_OWNER.len())) {
            time = Some(micros(value & ((1 << 33) - 1), 90_000));
        }
        at += 10 + size;
    }
    time.map_or(Vec::new(), |time| frames(&data[at..], &[(0, time)]))
}

/// The time in the header of a unit (PES), and where its content begins.
fn unit(data: &[u8]) -> Option<(Option<i64>, usize)> {
    if !data.starts_with(&[0, 0, 1]) {
        return None;
    }
    let (flags, length) = (*data.get(7)?, usize::from(*data.get(8)?));
    let time = if flags & 0x80 != 0 {
        let b: [u8; 5] = bytes(data, 9)?;
        let time = u64::from(b[0] >> 1 & 7) << 30
            | u64::from(b[1]) << 22
            | u64::from(b[2] >> 1) << 15
            | u64::from(b[3]) << 7
            | u64::from(b[4] >> 1);
        Some(micros(time, 90_000))
    } else {
        None
    };
    (9 + length <= data.len()).then_some((time, 9 + length))
}

/// The table after its pointer, without the checksum. Each of ours fits into one packet.
fn table(content: &[u8], kind: u8) -> Option<&[u8]> {
    let table = content.get(1 + usize::from(*content.first()?)..)?;
    let length = usize::from(u16_at(table, 1)? & 0xFFF);
    (table[0] == kind).then_some(())?;
    table.get(..(3 + length).min(table.len()).checked_sub(4)?)
}

fn transport(data: &[u8]) -> Vec<Frame> {
    let (mut map, mut sound) = (None, None);
    let mut content = Vec::new();
    let mut times = Vec::new();
    for packet in data.chunks_exact(PACKET) {
        let Some(head) = bytes::<4>(packet, 0).filter(|head| head[0] == 0x47) else { break };
        let id = u16::from(head[1] & 0x1F) << 8 | u16::from(head[2]);
        let is_start = head[1] & 0x40 != 0;
        let skipped = if head[3] & 0x20 != 0 { 1 + usize::from(packet[4]) } else { 0 };
        let Some(part) = packet.get(4 + skipped..).filter(|_| head[3] & 0x10 != 0) else { continue };
        if id == 0 && is_start && map.is_none() {
            // the first program there is
            map = table(part, 0).and_then(|table| {
                let mut programs = table.get(8..)?.chunks_exact(4).take(MAX_STREAMS);
                programs.find(|p| p[..2] != [0, 0]).map(|p| u16::from(p[2] & 0x1F) << 8 | u16::from(p[3]))
            });
        } else if Some(id) == map && is_start && sound.is_none() {
            sound = table(part, 2).and_then(|table| {
                let mut at = 12 + usize::from(u16_at(table, 10)? & 0xFFF);
                for _ in 0..MAX_STREAMS {
                    let stream = bytes::<5>(table, at)?;
                    // AAC with headers
                    if stream[0] == 0x0F {
                        return Some(u16::from(stream[1] & 0x1F) << 8 | u16::from(stream[2]));
                    }
                    at += 5 + (usize::from(stream[3] & 15) << 8 | usize::from(stream[4]));
                }
                None
            });
        } else if Some(id) == sound {
            if !is_start {
                content.extend_from_slice(part);
            } else if let Some((time, begin)) = unit(part) {
                times.extend(time.map(|time| (content.len(), time)));
                content.extend_from_slice(&part[begin..]);
            }
        }
    }
    frames(&content, &times)
}

/// The boxes of an MP4: the kind and the place of the content of each.
fn boxes(data: &[u8], range: Range<usize>) -> impl Iterator<Item = ([u8; 4], Range<usize>)> + '_ {
    let mut at = range.start;
    std::iter::from_fn(move || {
        let kind = bytes::<4>(data, at + 4)?;
        let (head, size) = match u32_at(data, at)? {
            0 => (8, (range.end - at) as u64),
            1 => (16, u64_at(data, at + 8)?),
            size => (8, u64::from(size)),
        };
        let end = at.checked_add(usize::try_from(size).ok()?).filter(|end| *end <= range.end)?;
        let content = at.checked_add(head).filter(|begin| *begin <= end)?..end;
        at = end;
        Some((kind, content))
    })
    .take(10_000)
}

fn child(data: &[u8], range: &Range<usize>, wanted: &[u8; 4]) -> Option<Range<usize>> {
    boxes(data, range.clone()).find(|(kind, _)| kind == wanted).map(|(_, content)| content)
}

/// Rate and channels out of the description of the decoder in an "esds": tags with lengths of 7 bits per byte.
fn description(data: &[u8]) -> Option<(u8, u8)> {
    let mut at = 4;
    loop {
        let tag = *data.get(at)?;
        at += 1;
        let mut length = 0;
        for _ in 0..4 {
            let b = *data.get(at)?;
            at += 1;
            length = length << 7 | usize::from(b & 0x7F);
            if b & 0x80 == 0 {
                break;
            }
        }
        match tag {
            // the stream: its number, and flags for more fields
            3 => {
                let flags = *data.get(at + 2)?;
                at += 3;
                at += if flags & 0x80 != 0 { 2 } else { 0 };
                at += if flags & 0x40 != 0 { 1 + usize::from(*data.get(at)?) } else { 0 };
                at += if flags & 0x20 != 0 { 2 } else { 0 };
            }
            4 => at += 13,
            5 => {
                let bits = u16_at(data, at).filter(|_| length >= 2)?;
                let (kind, rate, channels) = (bits >> 11, (bits >> 7 & 15) as u8, (bits >> 3 & 15) as u8);
                // LC, and HE, which begins with the rate of its LC part
                let is_known = matches!(kind, 2 | 5 | 29) && usize::from(rate) < RATES.len();
                return (is_known && (1..=7).contains(&channels)).then_some((rate, channels));
            }
            _ => at += length,
        }
    }
}

fn track(data: &[u8], range: &Range<usize>) -> Option<Track> {
    let head = child(data, range, b"tkhd")?;
    let id = u32_at(data, head.start + if *data.get(head.start)? == 1 { 20 } else { 12 })?;
    let media = child(data, range, b"mdia")?;
    let head = child(data, &media, b"mdhd")?;
    let scale = u32_at(data, head.start + if *data.get(head.start)? == 1 { 20 } else { 12 })?;
    let info = child(data, &media, b"minf")?;
    let list = child(data, &child(data, &info, b"stbl")?, b"stsd")?;
    let entry = child(data, &(list.start.checked_add(8)?..list.end.max(list.start + 8)), b"mp4a")?;
    // the first version of the entry has 28 bytes before its boxes
    let inner = entry.start + 28..entry.end;
    let place = child(data, &inner, b"esds")?;
    let (rate, channels) = description(&data[place])?;
    (scale > 0).then_some(Track { id, scale, rate, channels, default_size: 0, default_duration: 0 })
}

fn movie(data: &[u8], range: &Range<usize>) -> Option<Track> {
    let mut tracks = boxes(data, range.clone()).filter(|(kind, _)| kind == b"trak");
    let mut track = tracks.find_map(|(_, content)| track(data, &content))?;
    if let Some(more) = child(data, range, b"mvex") {
        for (_, content) in boxes(data, more).filter(|(kind, _)| kind == b"trex") {
            if u32_at(data, content.start + 4) == Some(track.id) {
                track.default_duration = u32_at(data, content.start + 12)?;
                track.default_size = u32_at(data, content.start + 16)?;
            }
        }
    }
    Some(track)
}

fn with_header(track: &Track, data: &[u8]) -> Option<Vec<u8>> {
    let size = data.len() + 7;
    if data.is_empty() || size > MAX_FRAME {
        return None;
    }
    let mut out = Vec::with_capacity(size);
    out.extend([
        0xFF,
        0xF1,
        0x40 | track.rate << 2 | track.channels >> 2,
        track.channels << 6 | (size >> 11) as u8,
        (size >> 3) as u8,
        (size << 5) as u8 | 0x1F,
        0xFC,
    ]);
    out.extend_from_slice(data);
    Some(out)
}

/// The sound of one "traf". `begin`: of the "moof" it belongs to.
fn fragment(
    data: &[u8],
    range: &Range<usize>,
    begin: usize,
    track: &Track,
    out: &mut Vec<Frame>,
) -> Option<()> {
    let head = child(data, range, b"tfhd")?;
    let flags = u32_at(data, head.start)?;
    if u32_at(data, head.start + 4)? != track.id {
        return None;
    }
    let mut at = head.start + 8;
    let mut base = begin;
    if flags & 1 != 0 {
        base = usize::try_from(u64_at(data, at)?).ok()?;
        at += 8;
    }
    at += if flags & 2 != 0 { 4 } else { 0 };
    let (mut duration, mut size) = (track.default_duration, track.default_size);
    if flags & 8 != 0 {
        duration = u32_at(data, at)?;
        at += 4;
    }
    if flags & 0x10 != 0 {
        size = u32_at(data, at)?;
    }
    let place = child(data, range, b"tfdt")?;
    let mut time = match *data.get(place.start)? {
        1 => u64_at(data, place.start + 4)?,
        _ => u64::from(u32_at(data, place.start + 4)?),
    };
    let mut from = base;
    for (_, run) in boxes(data, range.clone()).filter(|(kind, _)| kind == b"trun") {
        let flags = u32_at(data, run.start)?;
        let count = u32_at(data, run.start + 4)? as usize;
        let mut at = run.start + 8;
        if flags & 1 != 0 {
            from = base.checked_add_signed(u32_at(data, at)? as i32 as isize)?;
            at += 4;
        }
        at += if flags & 4 != 0 { 4 } else { 0 };
        for _ in 0..count.min(MAX_FRAMES) {
            let mut field = |flag, usual| {
                if flags & flag == 0 {
                    return Some(usual);
                }
                at += 4;
                u32_at(data, at - 4).filter(|_| at <= run.end)
            };
            let duration = field(0x100, duration)?;
            let size = field(0x200, size)? as usize;
            field(0x400, 0)?;
            field(0x800, 0)?;
            let content = data.get(from..from.checked_add(size)?)?;
            if out.len() >= MAX_FRAMES {
                return None;
            }
            out.extend(
                with_header(track, content).map(|data| Frame { time: micros(time, track.scale), data }),
            );
            from += size;
            time = time.checked_add(duration.into())?;
        }
    }
    Some(())
}

/// The sound in a part. `track`: from the header which came before, or is in it.
pub fn sound(data: &[u8], track: &mut Option<Track>) -> Vec<Frame> {
    if data.starts_with(b"ID3") {
        return packed(data);
    }
    if data.first() == Some(&0x47) {
        return transport(data);
    }
    let mut found = Vec::new();
    for (kind, content) in boxes(data, 0..data.len()) {
        match &kind {
            b"moov" => *track = movie(data, &content),
            b"moof" => {
                let Some(track) = track else { continue };
                for (_, part) in boxes(data, content.clone()).filter(|(kind, _)| kind == b"traf") {
                    // (its head has 8 bytes: it's never a long one)
                    let _ = fragment(data, &part, content.start - 8, track, &mut found);
                }
            }
            _ => {}
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    const TIME: u64 = 900_000;

    fn aac() -> Vec<Vec<u8>> {
        (0..5u8).map(|i| vec![i; 100 + usize::from(i)]).collect()
    }

    fn expect(frames: &[Frame]) {
        assert_eq!(frames.len(), 5);
        for (i, frame) in frames.iter().enumerate() {
            assert_eq!(frame.data[7..], aac()[i]);
            assert_eq!(super::frame(&frame.data).unwrap().0, frame.data.len());
            let wanted = 10_000_000 + i as i64 * 1024 * 1_000_000 / 44100;
            assert!((frame.time - wanted).abs() <= 25, "{i}: {}", frame.time);
        }
    }

    fn adts(data: &[u8]) -> Vec<u8> {
        with_header(
            &Track { id: 1, scale: 1, rate: 4, channels: 2, default_size: 0, default_duration: 0 },
            data,
        )
        .unwrap()
    }

    fn packet(id: u16, is_start: bool, content: &[u8]) -> Vec<u8> {
        let room = 184 - content.len();
        let mut out = vec![0x47, (id >> 8) as u8 | if is_start { 0x40 } else { 0 }, id as u8];
        out.push(if room > 0 { 0x30 } else { 0x10 });
        if room > 0 {
            out.push(room as u8 - 1);
            out.extend([0u8; 1].iter().chain(&[0xFF; 183]).take(room - 1));
        }
        out.extend(content);
        out
    }

    fn in_transport() -> Vec<u8> {
        let mut out = packet(0, true, &[0, 0, 0xB0, 13, 0, 1, 0xC1, 0, 0, 0, 1, 0xE1, 0, 9, 9, 9, 9]);
        let streams = [0x1B, 0xE1, 1, 0xF0, 0, 0x0F, 0xE1, 2, 0xF0, 0];
        let mut table = vec![0, 2, 0xB0, 23, 0, 1, 0xC1, 0, 0, 0xE1, 1, 0xF0, 0];
        table.extend(streams);
        table.extend([9; 4]);
        out.extend(packet(0x100, true, &table));
        let stamp = |time: u64| {
            [
                0x21 | (time >> 29) as u8 & 0x0E,
                (time >> 22) as u8,
                1 | (time >> 14) as u8,
                (time >> 7) as u8,
                1 | (time << 1) as u8,
            ]
        };
        let all: Vec<u8> = aac().iter().flat_map(|data| adts(data)).collect();
        // the second unit begins in the middle of a frame: its time is that of the next one
        let first = [&[0, 0, 1, 0xC0, 0, 0, 0x80, 0x80, 5][..], &stamp(TIME), &all[..170]].concat();
        let third = TIME + 2 * 1024 * 90_000 / 44100;
        let second = [&[0, 0, 1, 0xC0, 0, 0, 0x80, 0x80, 5][..], &stamp(third), &all[170..]].concat();
        for unit in [first, second] {
            for (i, part) in unit.chunks(184).enumerate() {
                out.extend(packet(0x102, i == 0, part));
            }
        }
        out
    }

    fn in_box(kind: &[u8; 4], content: &[u8]) -> Vec<u8> {
        [&(content.len() as u32 + 8).to_be_bytes()[..], kind, content].concat()
    }

    fn in_mp4() -> (Vec<u8>, Vec<u8>) {
        let numbers = |numbers: &[u32]| numbers.iter().flat_map(|n| n.to_be_bytes()).collect::<Vec<u8>>();
        let esds =
            [&[0, 0, 0, 0, 3, 25, 0, 1, 0, 4, 17][..], &[0x40; 13], &[5, 2, 0x12, 0x10, 6, 1, 2]].concat();
        let entry = in_box(b"mp4a", &[&[0; 28][..], &in_box(b"esds", &esds)].concat());
        let stsd = in_box(b"stsd", &[&numbers(&[0, 1])[..], &entry].concat());
        let minf = in_box(b"minf", &in_box(b"stbl", &stsd));
        let mdhd = in_box(b"mdhd", &numbers(&[0, 0, 0, 44100, 0, 0]));
        let mdia = in_box(b"mdia", &[mdhd, minf].concat());
        let trak = in_box(b"trak", &[in_box(b"tkhd", &numbers(&[0, 0, 0, 7, 0])), mdia].concat());
        let trex = in_box(b"mvex", &in_box(b"trex", &numbers(&[0, 7, 1, 1024, 0, 0])));
        let header = [in_box(b"ftyp", b"iso5"), in_box(b"moov", &[trak, trex].concat())].concat();

        let sizes: Vec<u32> = aac().iter().map(|data| data.len() as u32).collect();
        let moof = |offset: u32| {
            let trun = in_box(b"trun", &[numbers(&[0x201, 5, offset]), numbers(&sizes)].concat());
            let traf =
                [in_box(b"tfhd", &numbers(&[0x20000, 7])), in_box(b"tfdt", &numbers(&[0, 441_000])), trun];
            in_box(b"moof", &[in_box(b"mfhd", &numbers(&[0, 1])), in_box(b"traf", &traf.concat())].concat())
        };
        let length = moof(0).len() as u32;
        (header, [moof(length + 8), in_box(b"mdat", &aac().concat())].concat())
    }

    #[test]
    fn finds_the_sound() {
        let owner = [TIME_OWNER, &TIME.to_be_bytes()].concat();
        let size = owner.len() as u8;
        let tag = [&b"ID3\x04\0\0\0\0\0"[..], &[size + 10], b"PRIV\0\0\0", &[size, 0, 0], &owner].concat();
        let all: Vec<u8> = aac().iter().flat_map(|data| adts(data)).collect();
        let mut track = None;
        expect(&sound(&[&tag[..], &all].concat(), &mut track));
        expect(&sound(&in_transport(), &mut track));
        assert_eq!(track, None);
        let (header, part) = in_mp4();
        // without its header there is no way to play it
        assert_eq!(sound(&part, &mut track), []);
        assert_eq!(sound(&header, &mut track), []);
        expect(&sound(&part, &mut track));
        expect(&sound(&[header, part].concat(), &mut None));
        for nothing in [&b""[..], b"ID3", b"G", b"#EXTM3U", b"\0\0\0\x08moof"] {
            assert_eq!(sound(nothing, &mut track), []);
        }
    }

    #[test]
    fn random_changes() {
        let owner = [TIME_OWNER, &TIME.to_be_bytes()].concat();
        let size = owner.len() as u8;
        let tag = [&b"ID3\x04\0\0\0\0\0"[..], &[size + 10], b"PRIV\0\0\0", &[size, 0, 0], &owner].concat();
        let all: Vec<u8> = aac().iter().flat_map(|data| adts(data)).collect();
        let (header, part) = in_mp4();
        let good = [[tag, all].concat(), in_transport(), [&header[..], &part].concat(), header, part];
        let mut seed = 0x1234_5678_9ABC_DEF1u64;
        let mut random = move |below: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % below.max(1) as u64) as usize
        };
        let mut track = None;
        for _ in 0..60_000 {
            let mut data = good[random(good.len())].clone();
            for _ in 0..1 + random(6) {
                let at = random(data.len());
                match random(5) {
                    0 => data[at] = random(256) as u8,
                    1 => data[at] ^= 1 << random(8),
                    2 => data[at] = 0xFF,
                    3 => data.truncate(at + 1),
                    _ => data.insert(at, 0),
                }
            }
            for frame in sound(&data, &mut track) {
                assert!(frame.data.len() <= MAX_FRAME && frame.time >= 0);
            }
        }
    }
}
