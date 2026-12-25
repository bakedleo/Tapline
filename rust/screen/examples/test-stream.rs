//! Makes a stream like those of video apps, for tests/sender.mjs: `test-stream FOLDER [SECONDS]`.
//! Several sizes of H.264, two languages in renditions of their own, and an entry nobody here can play. The
//! media playlists have their addresses in YouTube's short form, with HOST for the server.

use std::fmt::Write;
use std::path::Path;
use tapline_screen::Libraries;
use tapline_screen::test_media::*;

const SEGMENT: u32 = 5;
/// 90 kHz; it doesn't begin with zero in real ones
const FIRST_TIME: u64 = 900_000;

fn playlist(kind: &str, durations: &[f64]) -> String {
    let mut text = format!(
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-TARGETDURATION:{}\n#YT-EXT-CONDENSED-URL:BASE-URI=\"HOST/videoplayback\",PARAMS=\"id,itag,sq\",PREFIX=\"s/\"\n",
        SEGMENT + 1
    );
    for (i, duration) in durations.iter().enumerate() {
        let _ = write!(text, "#EXTINF:{duration:.6},\ns/test/{kind}/{i}\n");
    }
    text + "#EXT-X-ENDLIST\n"
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut arguments = std::env::args().skip(1);
    let folder = arguments.next().ok_or("where to?")?;
    let seconds: u32 = arguments.next().map_or(Ok(60), |text| text.parse())?;
    let folder = Path::new(&folder);
    std::fs::create_dir_all(folder)?;
    let _libraries = Libraries::start()?;

    let mut master = String::from("#EXTM3U\n#EXT-X-INDEPENDENT-SEGMENTS\n");
    for (kind, name, language, is_default, pitch) in
        [("234", "English", "en", "YES", 880.), ("235", "Deutsch", "de", "NO", 440.)]
    {
        let _ = writeln!(
            master,
            "#EXT-X-MEDIA:URI=\"mlhls://localhost/itag/{kind}/index.m3u8\",TYPE=AUDIO,GROUP-ID=\"234\",NAME=\"{name}\",DEFAULT={is_default},AUTOSELECT=YES,LANGUAGE=\"{language}\""
        );
        let frames = sound(&tones(seconds, pitch))?;
        let per_segment = (SEGMENT * SOUND_RATE) as usize / AAC_FRAME;
        let mut durations = Vec::new();
        for (i, part) in frames.chunks(per_segment).enumerate() {
            let samples = (i * per_segment * AAC_FRAME) as u64;
            let time = FIRST_TIME + samples * 90_000 / u64::from(SOUND_RATE);
            std::fs::write(folder.join(format!("{kind}-{i}")), packed_sound(part, time))?;
            durations.push((part.len() * AAC_FRAME) as f64 / f64::from(SOUND_RATE));
        }
        std::fs::write(folder.join(format!("{kind}.m3u8")), playlist(kind, &durations))?;
        if kind == "234" {
            // the same without anything around it, for the sound of a screen
            let packed: Vec<u8> =
                frames.iter().flat_map(|f| [&(f.len() as u32).to_be_bytes()[..], f].concat()).collect();
            std::fs::write(folder.join("frames.aac"), packed)?;
        }
    }
    for (kind, width, height, bitrate) in [
        ("229", 426, 240, 300_000),
        ("230", 640, 360, 600_000),
        ("231", 854, 480, 1_100_000),
        ("232", 1280, 720, 2_300_000),
        ("270", 1920, 1080, 4_300_000),
    ] {
        let frames = video(width, height, seconds * FPS, bitrate)?;
        let mut durations = Vec::new();
        for (i, part) in frames.chunks((SEGMENT * FPS) as usize).enumerate() {
            let mut stream = Transport::default();
            stream.begin();
            for (j, frame) in part.iter().enumerate() {
                let index = i as u64 * u64::from(SEGMENT * FPS) + j as u64;
                stream.frame(frame, FIRST_TIME + index * 90_000 / u64::from(FPS));
            }
            // (bars are easier than a real picture: with empty packets it's as large as that)
            let mut data = stream.take();
            let size = part.len() * bitrate as usize / 8 / FPS as usize;
            let mut empty = [0xFF; 188];
            empty[..4].copy_from_slice(&[0x47, 0x1F, 0xFF, 0x10]);
            while data.len() < size {
                data.extend_from_slice(&empty);
            }
            std::fs::write(folder.join(format!("{kind}-{i}")), data)?;
            durations.push(part.len() as f64 / f64::from(FPS));
        }
        std::fs::write(folder.join(format!("{kind}.m3u8")), playlist(kind, &durations))?;
        for (codec, kind) in [("avc1.4D4028", kind.to_owned()), ("vp09.00.40.08", format!("6{kind}"))] {
            let _ = write!(
                master,
                "#EXT-X-STREAM-INF:BANDWIDTH={},CODECS=\"{codec},mp4a.40.2\",RESOLUTION={width}x{height},FRAME-RATE={FPS},VIDEO-RANGE=SDR,AUDIO=\"234\",CLOSED-CAPTIONS=NONE\nmlhls://localhost/itag/{kind}/index.m3u8\n",
                bitrate + 150_000
            );
        }
        println!("{width} x {height}: {} pictures", frames.len());
    }
    std::fs::write(folder.join("master.m3u8"), master)?;
    Ok(())
}
