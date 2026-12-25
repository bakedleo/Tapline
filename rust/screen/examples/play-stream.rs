//! Plays what test-stream has made, without a phone and without a network: `play-stream FOLDER [SECONDS]`.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tapline_screen::player::{Player, Source, Start};
use tapline_screen::sound::{Sink, Sound};
use tapline_screen::stage::Stage;

struct Folder(PathBuf);

const BASE: &str = "http://tapline.invalid/";

impl Source for Folder {
    fn sound_list(&self, address: &str) -> Option<usize> {
        address.contains("/234-").then_some(1)
    }

    fn first(&self) -> Result<(String, Vec<u8>), String> {
        let text = std::fs::read_to_string(self.0.join("master.m3u8")).unwrap();
        let mut out = String::new();
        let mut lines = text.lines();
        while let Some(line) = lines.next() {
            if line.contains("vp09") {
                lines.next();
            } else if !line.contains("Deutsch")
                && !(std::env::var_os("SILENT").is_some() && line.contains("TYPE=AUDIO"))
            {
                let line = if std::env::var_os("SILENT").is_some() {
                    line.replace(",AUDIO=\"234\"", "").replace(",mp4a.40.2", "")
                } else {
                    line.to_owned()
                };
                let line = line.replace("mlhls://localhost/itag/", BASE).replace("/index.m3u8", ".m3u8");
                out += &(line + "\n");
            }
        }
        Ok((format!("{BASE}master.m3u8"), out.into_bytes()))
    }

    fn get(&self, address: &str) -> Option<Vec<u8>> {
        println!("wanted: {address}");
        let name = address.strip_prefix(BASE)?;
        let data = std::fs::read(self.0.join(name)).ok()?;
        if !name.ends_with(".m3u8") {
            return Some(data);
        }
        let text = String::from_utf8(data).ok()?;
        let lines: Vec<String> = text
            .lines()
            .filter(|line| !line.starts_with("#YT"))
            .map(|line| {
                line.strip_prefix("s/test/")
                    .map_or(line.into(), |rest| format!("{BASE}{}", rest.replace('/', "-")))
            })
            .collect();
        Some((lines.join("\n") + "\n").into_bytes())
    }

    fn end(&self) {}
}

fn main() {
    let mut arguments = std::env::args().skip(1);
    let folder = arguments.next().expect("where from?");
    let seconds = arguments.next().map_or(15, |text| text.parse().unwrap());
    let begin = Instant::now();
    let log: tapline_screen::Log =
        Arc::new(move |text| println!("{:.3} {text}", begin.elapsed().as_secs_f64()));
    let stage =
        Stage::new("Tapline test".into(), Arc::new(tapline_screen::place::Look::default), log.clone())
            .unwrap();
    // when each tone of the copy begins
    let sink: Sink = Arc::new({
        let (log, state) = (log.clone(), Mutex::new((0, None)));
        move |sound| {
            let mut state = state.lock().unwrap();
            let Sound::Samples { due, rate, samples } = sound else {
                *state = (0, None);
                return log("flush".into());
            };
            let gap = state.1.map_or(0., |next: Instant| {
                due.saturating_duration_since(next).as_secs_f64()
                    - next.saturating_duration_since(due).as_secs_f64()
            });
            if gap.abs() > 0.002 {
                log(format!("a gap of {:.1} ms", gap * 1000.));
            }
            let length = |n: usize| Duration::from_secs_f64(n as f64 / 2. / f64::from(rate));
            for (i, frame) in samples.chunks(2).enumerate() {
                if frame[0].abs() > 0.02 {
                    if state.0 > rate / 4 {
                        let at = (due + length(i * 2)).duration_since(begin).as_secs_f64();
                        let ahead = (due + length(i * 2)).saturating_duration_since(Instant::now());
                        log(format!("tone at {at:.4}, told {} ms before", ahead.as_millis()));
                    }
                    state.0 = 0;
                } else {
                    state.0 += 1;
                }
            }
            state.1 = Some(due + length(samples.len()));
        }
    });
    let speed = std::env::var("SPEED").map_or(1., |text| text.parse().unwrap());
    let start = Start {
        position: 0.,
        rate: speed,
        volume: 0.5,
        name: "A test".into(),
        device: String::new(),
        receiver: String::new(),
        session: 0,
        sink: Some(sink),
    };
    let player = Player::open(&stage, Arc::new(Folder(folder.into())), &start, log.clone()).unwrap();
    for i in 0..seconds * 2 {
        std::thread::sleep(Duration::from_millis(500));
        log(format!("{:?}", player.status()));
        if i == seconds {
            player.seek(40.);
        }
    }
    drop(player);
}
