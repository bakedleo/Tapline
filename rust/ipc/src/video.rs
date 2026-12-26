//! Between the service and the video process of the signed-in user (`Tapline.exe --video`), which shows
//! what a phone or a server in the internet has sent. A pipe of its own, for this user only, see
//! docs/VIDEO.md. Neither side trusts the other one: everything has a limit, and what isn't exactly a
//! message ends the connection.
//!
//! A message: the length of the rest (4 bytes), its kind (1 byte), its fields. Numbers have the lowest byte first.

/// Both sides are of the same version, except for a moment during an update: then there is no video.
pub const PROTOCOL: u32 = 5;

pub const MAX_FRAME: usize = 16 * 1024 * 1024;
pub const MAX_PLAYLIST: usize = 4 * 1024 * 1024;
pub const MAX_FORMAT: usize = 64 * 1024;
pub const MAX_ADDRESS: usize = 4096;
pub const MAX_LINE: usize = 2000;
const MAX_LANGUAGES: usize = 8;
const MAX_LANGUAGE: usize = 35;
const MAX_DEVICE: usize = 400;
/// The id of a receiver.
const MAX_RECEIVER: usize = 64;
/// In bytes: 60 letters of any kind.
pub const MAX_NAME: usize = 240;
/// Numbers of a piece of sound, for two channels.
pub const MAX_SOUND: usize = 8192;
/// So much the other fields of a message take at most.
const FIELDS: usize = 64;
/// kind and length
const HEAD: usize = 5;
/// Times are seconds up to this.
pub const MAX_TIME: f64 = 1e7;

/// Not a message. There is no way to go on after it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Broken;

impl std::fmt::Display for Broken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("not a message")
    }
}

impl std::error::Error for Broken {}

impl From<Broken> for std::io::Error {
    fn from(e: Broken) -> Self {
        Self::new(std::io::ErrorKind::InvalidData, e)
    }
}

/// What the service says. `id`: a stream or a playback, the service gives the numbers.
#[derive(Clone, Debug, PartialEq)]
pub enum ToVideo {
    /// the screen of a phone begins; `receiver`: its id, for OBS; `name`: of the phone, for people, or empty;
    /// `session`: the same for what belongs together for the sender
    Screen {
        id: u32,
        session: u32,
        receiver: String,
        name: String,
    },
    /// its parameter sets. `part`: left, top, width and height of the picture in it, as the sender says; or zeros
    Format {
        id: u32,
        part: [u32; 4],
        data: Vec<u8>,
    },
    /// `arrived`: the performance counter of the PC, in nanoseconds; `due`: when its sound is heard, or 0
    Frame {
        id: u32,
        arrived: i64,
        due: i64,
        data: Vec<u8>,
    },
    /// a video of an app; `name`: of the app, for people, or empty
    Open {
        id: u32,
        session: u32,
        location: String,
        position: f64,
        rate: f64,
        volume: f64,
        device: String,
        receiver: String,
        name: String,
    },
    Rate {
        id: u32,
        rate: f64,
    },
    Seek {
        id: u32,
        position: f64,
    },
    Volume {
        id: u32,
        volume: f64,
    },
    /// the answer to [`FromVideo::Want`]; None: the phone gave none
    Playlist {
        id: u32,
        question: u32,
        languages: Vec<String>,
        data: Option<Vec<u8>>,
    },
    /// of a screen or a video
    Close {
        id: u32,
    },
    /// The window should be there, though somebody has closed it, or the settings want none.
    Show,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Opening,
    Ready,
    Ended,
    Failed,
    Closed,
}

/// What the video process says.
#[derive(Clone, Debug, PartialEq)]
pub enum FromVideo {
    /// the first message
    Hello {
        protocol: u32,
    },
    Status {
        id: u32,
        phase: Phase,
        position: f64,
        duration: Option<f64>,
        is_waiting: bool,
    },
    /// It needs a playlist which only the phone has.
    Want {
        id: u32,
        question: u32,
        location: String,
    },
    /// The screen isn't shown any more: the window was closed, or shows something else. For a screen as for a
    /// video: if somebody at the PC has closed it, there is this one and a status with [`Phase::Closed`].
    Gone {
        id: u32,
    },
    /// for the log; `is_detail`: only if it's to have everything
    Log {
        is_detail: bool,
        text: String,
    },
    /// What somebody at the window has made of the sound of a screen, 0 to 1. The service plays it.
    Gain {
        id: u32,
        gain: f64,
    },
    /// The sound of a video for OBS: the player plays the video by itself, this is a copy. `due`: when the
    /// first sample is heard, on the clock of the PC in nanoseconds; two channels, from -4 to 4.
    Sound {
        id: u32,
        due: i64,
        rate: u32,
        samples: Vec<f32>,
    },
    /// What isn't due yet isn't heard any more.
    Flush {
        id: u32,
    },
    /// whether there is no window for what is shown
    Hidden {
        is_hidden: bool,
    },
    /// What was played of a video in one size: the `number`th one, as it is now.
    Played {
        id: u32,
        number: u32,
        played: Played,
    },
}

/// The address is that of the phone for the playlist of this size. Times are seconds, speeds bits per second.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Played {
    pub location: String,
    pub size: (u32, u32),
    pub bandwidth: u32,
    pub bytes: u64,
    pub parts: u32,
    pub late: u32,
    pub loaded: f64,
    pub watched: f64,
    pub start: f64,
    pub startup: f64,
    pub speed: f64,
    pub stalls: u32,
    pub dropped: u32,
}

pub trait Message: Sized {
    /// The length of the longest message of this kind without its head; None: there is no such kind.
    fn limit(kind: u8) -> Option<usize>;
    fn write(&self, out: &mut Writer);
    fn read(kind: u8, fields: &mut Reader) -> Result<Self, Broken>;

    fn to_bytes(&self) -> Vec<u8> {
        let mut out = Writer(vec![0; HEAD]);
        self.write(&mut out);
        let length = (out.0.len() - 4) as u32;
        out.0[..4].copy_from_slice(&length.to_le_bytes());
        out.0
    }
}

pub struct Writer(Vec<u8>);

impl Writer {
    fn kind(&mut self, kind: u8) -> &mut Self {
        self.0[4] = kind;
        self
    }

    fn u8(&mut self, value: u8) -> &mut Self {
        self.0.push(value);
        self
    }

    fn u32(&mut self, value: u32) -> &mut Self {
        self.0.extend(value.to_le_bytes());
        self
    }

    fn i64(&mut self, value: i64) -> &mut Self {
        self.0.extend(value.to_le_bytes());
        self
    }

    fn f64(&mut self, value: f64) -> &mut Self {
        self.0.extend(value.to_le_bytes());
        self
    }

    fn data(&mut self, data: &[u8]) -> &mut Self {
        self.0.reserve(4 + data.len());
        self.u32(data.len() as u32).0.extend_from_slice(data);
        self
    }
}

/// The fields of a message, one after the other.
pub struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, length: usize) -> Result<&'a [u8], Broken> {
        let (taken, rest) = self.0.split_at_checked(length).ok_or(Broken)?;
        self.0 = rest;
        Ok(taken)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], Broken> {
        self.take(N)?.try_into().map_err(|_| Broken)
    }

    fn u8(&mut self) -> Result<u8, Broken> {
        Ok(self.array::<1>()?[0])
    }

    fn u32(&mut self) -> Result<u32, Broken> {
        self.array().map(u32::from_le_bytes)
    }

    fn i64(&mut self) -> Result<i64, Broken> {
        self.array().map(i64::from_le_bytes)
    }

    fn bool(&mut self) -> Result<bool, Broken> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(Broken),
        }
    }

    /// A number from 0 to `max`.
    fn number(&mut self, max: f64) -> Result<f64, Broken> {
        let value = self.array().map(f64::from_le_bytes)?;
        (0. ..=max).contains(&value).then_some(value).ok_or(Broken)
    }

    fn data(&mut self, max: usize) -> Result<&'a [u8], Broken> {
        let length = self.u32()? as usize;
        if length > max { Err(Broken) } else { self.take(length) }
    }

    fn text(&mut self, max: usize) -> Result<String, Broken> {
        std::str::from_utf8(self.data(max)?).map(str::to_owned).map_err(|_| Broken)
    }
}

const MAX_RATE: f64 = 16.;
/// Bits per second.
const MAX_SPEED: f64 = 1e12;
/// Of sound, per second.
const RATES: std::ops::RangeInclusive<u32> = 7000..=192_000;

impl Message for ToVideo {
    fn limit(kind: u8) -> Option<usize> {
        let data = match kind {
            1 => MAX_RECEIVER + MAX_NAME,
            // (10 and 11 are taken by what sends the sound and the screen of the PC)
            5..=7 | 9 | 12 => 0,
            2 => MAX_FORMAT,
            3 => MAX_FRAME,
            4 => MAX_ADDRESS + MAX_DEVICE + MAX_RECEIVER + MAX_NAME,
            8 => MAX_PLAYLIST + MAX_LANGUAGES * (4 + MAX_LANGUAGE),
            _ => return None,
        };
        Some(FIELDS + data)
    }

    fn write(&self, out: &mut Writer) {
        match self {
            Self::Screen { id, session, receiver, name } => {
                out.kind(1).u32(*id).u32(*session).data(receiver.as_bytes()).data(name.as_bytes())
            }
            Self::Format { id, part, data } => {
                part.iter().fold(out.kind(2).u32(*id), |out, side| out.u32(*side)).data(data)
            }
            Self::Frame { id, arrived, due, data } => out.kind(3).u32(*id).i64(*arrived).i64(*due).data(data),
            Self::Open { id, session, location, position, rate, volume, device, receiver, name } => out
                .kind(4)
                .u32(*id)
                .u32(*session)
                .data(location.as_bytes())
                .f64(*position)
                .f64(*rate)
                .f64(*volume)
                .data(device.as_bytes())
                .data(receiver.as_bytes())
                .data(name.as_bytes()),
            Self::Rate { id, rate } => out.kind(5).u32(*id).f64(*rate),
            Self::Seek { id, position } => out.kind(6).u32(*id).f64(*position),
            Self::Volume { id, volume } => out.kind(7).u32(*id).f64(*volume),
            Self::Playlist { id, question, languages, data } => {
                let languages = &languages[..languages.len().min(MAX_LANGUAGES)];
                out.kind(8).u32(*id).u32(*question).u8(languages.len() as u8);
                for language in languages {
                    out.data(language.as_bytes());
                }
                out.u8(data.is_some().into()).data(data.as_deref().unwrap_or_default())
            }
            Self::Close { id } => out.kind(9).u32(*id),
            Self::Show => out.kind(12).u32(0),
        };
    }

    fn read(kind: u8, fields: &mut Reader) -> Result<Self, Broken> {
        let id = fields.u32()?;
        Ok(match kind {
            1 => Self::Screen {
                id,
                session: fields.u32()?,
                receiver: fields.text(MAX_RECEIVER)?,
                name: fields.text(MAX_NAME)?,
            },
            2 => {
                let part = [fields.u32()?, fields.u32()?, fields.u32()?, fields.u32()?];
                Self::Format { id, part, data: fields.data(MAX_FORMAT)?.to_vec() }
            }
            3 => Self::Frame {
                id,
                arrived: fields.i64()?,
                due: fields.i64()?,
                data: fields.data(MAX_FRAME)?.to_vec(),
            },
            4 => Self::Open {
                id,
                session: fields.u32()?,
                location: fields.text(MAX_ADDRESS)?,
                position: fields.number(MAX_TIME)?,
                rate: fields.number(MAX_RATE)?,
                volume: fields.number(1.)?,
                device: fields.text(MAX_DEVICE)?,
                receiver: fields.text(MAX_RECEIVER)?,
                name: fields.text(MAX_NAME)?,
            },
            5 => Self::Rate { id, rate: fields.number(MAX_RATE)? },
            6 => Self::Seek { id, position: fields.number(MAX_TIME)? },
            7 => Self::Volume { id, volume: fields.number(1.)? },
            8 => {
                let question = fields.u32()?;
                let count = usize::from(fields.u8()?);
                if count > MAX_LANGUAGES {
                    return Err(Broken);
                }
                let languages = (0..count).map(|_| fields.text(MAX_LANGUAGE)).collect::<Result<_, _>>()?;
                let has_data = fields.bool()?;
                let data = fields.data(MAX_PLAYLIST)?;
                Self::Playlist { id, question, languages, data: has_data.then(|| data.to_vec()) }
            }
            9 => Self::Close { id },
            12 => Self::Show,
            _ => return Err(Broken),
        })
    }
}

impl Message for FromVideo {
    fn limit(kind: u8) -> Option<usize> {
        let data = match kind {
            // (9 and 10: see above)
            1 | 2 | 4 | 6 | 8 | 11 => 0,
            3 => MAX_ADDRESS,
            12 => FIELDS + MAX_ADDRESS,
            5 => MAX_LINE,
            7 => 4 * MAX_SOUND,
            _ => return None,
        };
        Some(FIELDS + data)
    }

    fn write(&self, out: &mut Writer) {
        match self {
            Self::Hello { protocol } => out.kind(1).u32(*protocol),
            Self::Status { id, phase, position, duration, is_waiting } => {
                let phase = match phase {
                    Phase::Opening => 0,
                    Phase::Ready => 1,
                    Phase::Ended => 2,
                    Phase::Failed => 3,
                    Phase::Closed => 4,
                };
                out.kind(2).u32(*id).u8(phase).f64(*position);
                out.u8(duration.is_some().into()).f64(duration.unwrap_or(0.)).u8((*is_waiting).into())
            }
            Self::Want { id, question, location } => {
                out.kind(3).u32(*id).u32(*question).data(location.as_bytes())
            }
            Self::Gone { id } => out.kind(4).u32(*id),
            Self::Log { is_detail, text } => {
                let end = (0..=text.len().min(MAX_LINE)).rev().find(|at| text.is_char_boundary(*at));
                out.kind(5).u8((*is_detail).into()).data(&text.as_bytes()[..end.unwrap_or(0)])
            }
            Self::Gain { id, gain } => out.kind(6).u32(*id).f64(*gain),
            Self::Sound { id, due, rate, samples } => {
                let samples = &samples[..samples.len().min(MAX_SOUND)];
                let data: Vec<u8> = samples.iter().flat_map(|value| value.to_le_bytes()).collect();
                out.kind(7).u32(*id).i64(*due).u32(*rate).data(&data)
            }
            Self::Flush { id } => out.kind(8).u32(*id),
            Self::Hidden { is_hidden } => out.kind(11).u8((*is_hidden).into()),
            Self::Played { id, number, played } => {
                out.kind(12).u32(*id).u32(*number).data(played.location.as_bytes());
                for value in [
                    played.size.0,
                    played.size.1,
                    played.bandwidth,
                    played.parts,
                    played.late,
                    played.stalls,
                    played.dropped,
                ] {
                    out.u32(value);
                }
                out.i64(played.bytes as i64);
                for value in [played.loaded, played.watched, played.start, played.startup, played.speed] {
                    out.f64(value);
                }
                out
            }
        };
    }

    fn read(kind: u8, fields: &mut Reader) -> Result<Self, Broken> {
        Ok(match kind {
            1 => Self::Hello { protocol: fields.u32()? },
            2 => {
                let id = fields.u32()?;
                let phase = match fields.u8()? {
                    0 => Phase::Opening,
                    1 => Phase::Ready,
                    2 => Phase::Ended,
                    3 => Phase::Failed,
                    4 => Phase::Closed,
                    _ => return Err(Broken),
                };
                let position = fields.number(MAX_TIME)?;
                let (has_duration, duration) = (fields.bool()?, fields.number(MAX_TIME)?);
                let duration = has_duration.then_some(duration);
                Self::Status { id, phase, position, duration, is_waiting: fields.bool()? }
            }
            3 => {
                Self::Want { id: fields.u32()?, question: fields.u32()?, location: fields.text(MAX_ADDRESS)? }
            }
            4 => Self::Gone { id: fields.u32()? },
            5 => Self::Log { is_detail: fields.bool()?, text: fields.text(MAX_LINE)? },
            6 => Self::Gain { id: fields.u32()?, gain: fields.number(1.)? },
            7 => {
                let (id, due, rate) = (fields.u32()?, fields.i64()?, fields.u32()?);
                let (values, rest) = fields.data(4 * MAX_SOUND)?.as_chunks();
                let samples: Vec<f32> = values.iter().map(|value| f32::from_le_bytes(*value)).collect();
                // (what isn't a number is out of every range)
                let is_fine = samples.iter().all(|value| (-4. ..=4.).contains(value));
                if !is_fine || !rest.is_empty() || values.len() % 2 != 0 || !RATES.contains(&rate) {
                    return Err(Broken);
                }
                Self::Sound { id, due, rate, samples }
            }
            8 => Self::Flush { id: fields.u32()? },
            11 => Self::Hidden { is_hidden: fields.bool()? },
            12 => Self::Played {
                id: fields.u32()?,
                number: fields.u32()?,
                played: Played {
                    location: fields.text(MAX_ADDRESS)?,
                    size: (fields.u32()?, fields.u32()?),
                    bandwidth: fields.u32()?,
                    parts: fields.u32()?,
                    late: fields.u32()?,
                    stalls: fields.u32()?,
                    dropped: fields.u32()?,
                    bytes: u64::try_from(fields.i64()?).map_err(|_| Broken)?,
                    loaded: fields.number(MAX_TIME)?,
                    watched: fields.number(MAX_TIME)?,
                    start: fields.number(MAX_TIME)?,
                    startup: fields.number(MAX_TIME)?,
                    speed: fields.number(MAX_SPEED)?,
                },
            },
            _ => return Err(Broken),
        })
    }
}

/// Puts what arrives together to messages. It never keeps more than one of them and a bit.
#[derive(Default)]
pub struct Messages {
    data: Vec<u8>,
    /// so much of it was given out already
    done: usize,
}

impl Messages {
    pub fn push(&mut self, data: &[u8]) {
        if self.done > 0 {
            self.data.drain(..self.done);
            self.done = 0;
        }
        self.data.extend_from_slice(data);
    }

    /// The next one that is complete.
    pub fn pop<M: Message>(&mut self) -> Result<Option<M>, Broken> {
        let data = &self.data[self.done..];
        let Some((head, rest)) = data.split_first_chunk::<HEAD>() else { return Ok(None) };
        let [a, b, c, d, kind] = *head;
        let length = (u32::from_le_bytes([a, b, c, d]) as usize).checked_sub(1).ok_or(Broken)?;
        // (before anything is kept for it)
        if M::limit(kind).is_none_or(|limit| length > limit) {
            return Err(Broken);
        }
        let Some(fields) = rest.get(..length) else { return Ok(None) };
        let mut fields = Reader(fields);
        let message = M::read(kind, &mut fields)?;
        if !fields.0.is_empty() {
            return Err(Broken);
        }
        self.done += HEAD + length;
        Ok(Some(message))
    }

    #[cfg(test)]
    fn kept(&self) -> usize {
        self.data.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to_video() -> Vec<ToVideo> {
        vec![
            ToVideo::Screen { id: 1, session: 4, receiver: "abc".into(), name: "A phone".into() },
            ToVideo::Format { id: 1, part: [656, 0, 608, 1080], data: vec![1, 2, 3] },
            ToVideo::Frame { id: 1, arrived: -5, due: 7, data: vec![7; 100_000] },
            ToVideo::Open {
                id: 2,
                session: 5,
                location: "mlhls://localhost/ü".into(),
                position: 12.5,
                rate: 1.,
                volume: 0.25,
                device: "{0.0.0.00000000}.{x}".into(),
                receiver: "abc".into(),
                name: "YouTube".into(),
            },
            ToVideo::Rate { id: 2, rate: 0. },
            ToVideo::Seek { id: 2, position: MAX_TIME },
            ToVideo::Volume { id: 2, volume: 1. },
            ToVideo::Playlist {
                id: 2,
                question: 9,
                languages: vec!["de".into(), "en-US".into()],
                data: Some(Vec::new()),
            },
            ToVideo::Playlist { id: 2, question: 10, languages: Vec::new(), data: None },
            ToVideo::Close { id: 2 },
            ToVideo::Show,
        ]
    }

    fn played(watched: f64) -> Played {
        Played {
            location: "mlhls://localhost/ü".into(),
            size: (1920, 1080),
            bandwidth: 4_450_000,
            bytes: 1 << 40,
            parts: 1,
            late: 2,
            loaded: 60.5,
            watched,
            start: 3.,
            startup: 0.4,
            speed: 5e7,
            stalls: 3,
            dropped: 4,
        }
    }

    fn from_video() -> Vec<FromVideo> {
        let status = |phase, duration| FromVideo::Status {
            id: 3,
            phase,
            position: 1.5,
            duration,
            is_waiting: duration.is_none(),
        };
        vec![
            FromVideo::Hello { protocol: PROTOCOL },
            status(Phase::Opening, None),
            status(Phase::Ready, Some(9.)),
            status(Phase::Ended, Some(0.)),
            status(Phase::Failed, None),
            status(Phase::Closed, None),
            FromVideo::Want { id: 3, question: 1, location: "mlhls://localhost/a".into() },
            FromVideo::Gone { id: 3 },
            FromVideo::Log { is_detail: true, text: "a line".into() },
            FromVideo::Gain { id: 3, gain: 0.5 },
            FromVideo::Sound { id: 3, due: -7, rate: 44100, samples: vec![0.5, -1.] },
            FromVideo::Flush { id: 3 },
            FromVideo::Hidden { is_hidden: true },
            FromVideo::Played { id: 3, number: 2, played: played(1.5) },
        ]
    }

    fn all_come<M: Message + PartialEq + std::fmt::Debug>(messages: &[M], piece: usize) {
        let bytes: Vec<u8> = messages.iter().flat_map(Message::to_bytes).collect();
        let (mut arrived, mut found) = (Messages::default(), Vec::new());
        for piece in bytes.chunks(piece) {
            arrived.push(piece);
            while let Some(message) = arrived.pop::<M>().unwrap() {
                found.push(message);
            }
        }
        assert_eq!(found, messages);
    }

    #[test]
    fn messages_arrive_as_they_were() {
        for piece in [1, 7, 64 * 1024, 1 << 20] {
            all_come(&to_video(), piece);
            all_come(&from_video(), piece);
        }
    }

    fn first<M: Message>(bytes: &[u8]) -> Result<Option<M>, Broken> {
        let mut messages = Messages::default();
        messages.push(bytes);
        messages.pop()
    }

    #[test]
    fn has_limits() {
        // announced lengths, before anything of it has come
        let head = |length: u32, kind: u8| [length.to_le_bytes().as_slice(), &[kind]].concat();
        assert_eq!(first::<ToVideo>(&head(MAX_FRAME as u32, 3)), Ok(None));
        for (length, kind) in [(u32::MAX, 3), (100, 5), (0, 1), (10, 0), (10, 10), (MAX_FRAME as u32, 2)] {
            assert_eq!(first::<ToVideo>(&head(length, kind)), Err(Broken), "{length} {kind}");
        }
        for (length, kind) in [(MAX_FRAME as u32, 5), (10_000, 3), (0, 1), (40_000, 7), (100, 6), (10, 9)] {
            assert_eq!(first::<FromVideo>(&head(length, kind)), Err(Broken), "{length} {kind}");
        }
        // numbers which aren't any, or too large
        for rate in [f64::NAN, f64::INFINITY, -1., 17.] {
            assert_eq!(first::<ToVideo>(&ToVideo::Rate { id: 1, rate }.to_bytes()), Err(Broken));
        }
        let status = |position, duration| {
            let phase = Phase::Ready;
            FromVideo::Status { id: 1, phase, position, duration, is_waiting: false }.to_bytes()
        };
        for bytes in [status(f64::NAN, None), status(0., Some(f64::NEG_INFINITY)), status(1e9, None)] {
            assert_eq!(first::<FromVideo>(&bytes), Err(Broken));
        }
        for watched in [f64::NAN, -1., 1e9] {
            let bytes = FromVideo::Played { id: 1, number: 0, played: played(watched) }.to_bytes();
            assert_eq!(first::<FromVideo>(&bytes), Err(Broken));
        }
        for gain in [f64::NAN, -0.1, 1.1] {
            assert_eq!(first::<FromVideo>(&FromVideo::Gain { id: 1, gain }.to_bytes()), Err(Broken));
        }
        let sound = |rate, samples| FromVideo::Sound { id: 1, due: 0, rate, samples }.to_bytes();
        for bytes in [
            sound(0, vec![0.; 2]),
            sound(48000, vec![0.; 3]),
            sound(48000, vec![f32::NAN, 0.]),
            sound(48000, vec![0., 5.]),
        ] {
            assert_eq!(first::<FromVideo>(&bytes), Err(Broken));
        }
        let long =
            ToVideo::Screen { id: 1, session: 1, receiver: String::new(), name: "x".repeat(MAX_NAME + 1) };
        assert_eq!(first::<ToVideo>(&long.to_bytes()), Err(Broken));
        let long = FromVideo::Want { id: 1, question: 1, location: "x".repeat(MAX_ADDRESS + 1) };
        assert_eq!(first::<FromVideo>(&long.to_bytes()), Err(Broken));
        // something after the last field
        let mut more = ToVideo::Close { id: 1 }.to_bytes();
        more[0] += 1;
        more.push(0);
        assert_eq!(first::<ToVideo>(&more), Err(Broken));
        // a long line is cut, between two letters
        let line = FromVideo::Log { is_detail: false, text: "ü".repeat(MAX_LINE) };
        let Ok(Some(FromVideo::Log { text, .. })) = first(&line.to_bytes()) else { panic!() };
        assert_eq!(text.len(), MAX_LINE);
    }

    /// The same numbers at each run.
    struct Random(u64);

    impl Random {
        fn next(&mut self, below: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % below.max(1) as u64) as usize
        }
    }

    /// Whatever comes: a message, or the end. It neither panics nor keeps much.
    fn survives<M: Message>(random: &mut Random, bytes: &[u8]) {
        let mut messages = Messages::default();
        let mut rest = bytes;
        while !rest.is_empty() {
            let (piece, later) = rest.split_at(1 + random.next(rest.len()));
            rest = later;
            messages.push(piece);
            loop {
                match messages.pop::<M>() {
                    Ok(Some(message)) => {
                        // (what was taken can be sent again)
                        assert!(first::<M>(&message.to_bytes()).is_ok_and(|message| message.is_some()));
                    }
                    Ok(None) => break,
                    Err(Broken) => return,
                }
            }
            assert!(messages.kept() <= bytes.len());
        }
    }

    #[test]
    fn random_bytes() {
        let mut random = Random(0x1234_5678_9ABC_DEF1);
        let mut good: Vec<Vec<u8>> = to_video().iter().map(Message::to_bytes).collect();
        good.extend(from_video().iter().map(Message::to_bytes));
        for round in 0..40_000 {
            let mut bytes = if round % 4 == 0 {
                // a small length and a known kind, the rest is noise
                let length = random.next(80);
                let mut bytes = (length as u32).to_le_bytes().to_vec();
                bytes.push(random.next(12) as u8);
                bytes.extend((0..length + 20).map(|_| random.next(256) as u8));
                bytes
            } else {
                let mut bytes = Vec::new();
                for _ in 0..1 + random.next(3) {
                    let message = &good[random.next(good.len())];
                    bytes.extend(&message[..message.len().min(300)]);
                }
                bytes
            };
            for _ in 0..random.next(5) {
                let at = random.next(bytes.len());
                match random.next(4) {
                    0 => bytes[at] = random.next(256) as u8,
                    1 => bytes[at] ^= 1 << random.next(8),
                    2 => bytes.truncate(at),
                    _ => bytes.insert(at, 0xFF),
                }
                if bytes.is_empty() {
                    bytes.push(0);
                }
            }
            survives::<ToVideo>(&mut random, &bytes);
            survives::<FromVideo>(&mut random, &bytes);
        }
    }
}
