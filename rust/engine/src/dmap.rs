//! The track info of a sender: DMAP, fields of a four character code, a length and a value. Only the
//! containers and the texts which are shown are of interest.

/// Containers may be nested this deep (the depth is decided by the untrusted input).
const MAX_DEPTH: usize = 16;

const CONTAINERS: [&[u8; 4]; 28] = [
    b"abal", b"abar", b"abcp", b"abgn", b"abro", b"adbs", b"aeAD", b"aply", b"apso", b"arif", b"arsv",
    b"avdb", b"caci", b"casp", b"ceQR", b"cmgt", b"cmst", b"mbcl", b"mccr", b"mcon", b"mdcl", b"mlcl",
    b"mlit", b"mlog", b"msml", b"msrv", b"mudl", b"mupd",
];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrackInfo {
    pub title: String,
    pub artist: String,
    pub album: String,
}

impl TrackInfo {
    /// None if the data is damaged.
    pub fn parse(data: &[u8]) -> Option<Self> {
        let mut info = Self::default();
        info.read(data, 0)?;
        Some(info)
    }

    fn read(&mut self, mut data: &[u8], depth: usize) -> Option<()> {
        if depth > MAX_DEPTH {
            return None;
        }
        while !data.is_empty() {
            let (code, rest) = data.split_first_chunk::<4>()?;
            let (length, rest) = rest.split_first_chunk::<4>()?;
            let (value, rest) = rest.split_at_checked(u32::from_be_bytes(*length) as usize)?;
            data = rest;

            let text = || String::from_utf8_lossy(value).into_owned();
            match code {
                b"minm" => self.title = text(),
                b"asar" => self.artist = text(),
                b"asal" => self.album = text(),
                _ if CONTAINERS.contains(&code) => self.read(value, depth + 1)?,
                _ => {}
            }
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(code: &[u8; 4], value: &[u8]) -> Vec<u8> {
        [code.as_slice(), &(value.len() as u32).to_be_bytes(), value].concat()
    }

    fn nested(depth: usize) -> Vec<u8> {
        let inner = field(b"minm", b"abc");
        let mut data = Vec::new();
        for i in (0..depth).rev() {
            data.extend(b"mlit");
            data.extend(((8 * i + inner.len()) as u32).to_be_bytes());
        }
        data.extend(inner);
        data
    }

    #[test]
    fn reads_the_track() {
        let track = [
            field(b"mikd", &[2]),
            field(b"asal", "Größe".as_bytes()),
            field(b"asar", b"Artist"),
            field(b"zzzz", b"mlit\0\0\xff\xff"),
            field(b"minm", b"Title"),
        ]
        .concat();
        let info = TrackInfo::parse(&field(b"mlit", &track)).unwrap();
        assert_eq!((&*info.title, &*info.artist, &*info.album), ("Title", "Artist", "Größe"));
    }

    #[test]
    fn rejects_damaged_data() {
        assert_eq!(TrackInfo::parse(&nested(MAX_DEPTH)).unwrap().title, "abc");
        assert_eq!(TrackInfo::parse(&nested(MAX_DEPTH + 1)), None);
        assert_eq!(TrackInfo::parse(&nested(100_000)), None);
        assert_eq!(TrackInfo::parse(b"minm\xff\xff\xff\xf0abc"), None);
        assert_eq!(TrackInfo::parse(b"min"), None);
    }
}
