use super::*;
use serde_json::json;

fn status(receiver: &str, receiving: bool, track: &str, artist: &str, position: i64) -> Value {
    json!({
        "receiver": receiver, "name": receiver, "running": true, "receiving": receiving, "track": track,
        "artist": artist, "positionMs": position, "durationMs": 200_000, "senderVolumeDb": -15.0,
        "hasArtwork": !track.is_empty(), "artworkVersion": 1,
    })
}

#[test]
fn stays_with_the_receiver_that_plays() {
    let now = Instant::now();
    let mut playing = NowPlaying::default();
    assert!(playing.on_status(&status("b", false, "", "", -1), false, Some("a"), now).is_none());
    assert!(playing.on_status(&status("a", false, "", "", -1), false, Some("a"), now).is_some());
    assert!(playing.on_status(&status("b", true, "Song", "", 0), false, Some("a"), now).is_some());
    assert_eq!(playing.receiver.as_deref(), Some("b"));
    assert!(playing.on_status(&status("a", true, "Other", "", 0), false, Some("a"), now).is_none());

    let list = |a, b| [("a".to_owned(), a), ("b".to_owned(), b)];
    assert_eq!(playing.pick(&list(true, true), Some("a")).as_deref(), Some("b"));
    assert_eq!(playing.pick(&list(true, false), Some("a")).as_deref(), Some("a"));
    // paused
    assert_eq!(playing.pick(&list(false, false), Some("a")).as_deref(), Some("b"));
    playing.clear();
    assert_eq!(playing.pick(&list(false, false), Some("a")).as_deref(), Some("a"));
}

#[test]
fn tells_a_song_once() {
    let now = Instant::now();
    let mut playing = NowPlaying::default();
    let mut news = |receiving, track, artist| {
        playing.on_status(&status("a", receiving, track, artist, 0), true, None, now).unwrap()
    };
    assert_eq!(news(true, "One", ""), News { art: true, song: true });
    assert_eq!(news(true, "One", "Artist"), News::default());
    assert_eq!(news(false, "One", "Artist"), News::default());
    assert_eq!(news(true, "One", "Somebody else"), News { art: false, song: true });
    assert_eq!(news(false, "Two", "Artist"), News::default());
    assert_eq!(news(true, "Two", "Artist"), News { art: false, song: true });
}

#[test]
fn position_goes_on_while_it_plays() {
    let start = Instant::now();
    let after = |ms| start + Duration::from_millis(ms);
    let mut playing = NowPlaying::default();
    playing.on_status(&status("a", true, "One", "", 10_000), true, None, start);
    assert_eq!(playing.position_ms(after(3000)), Some(13_000));
    // nearly the same: no jump
    playing.on_status(&status("a", true, "One", "", 12_500), true, None, after(3000));
    assert_eq!(playing.position_ms(after(3000)), Some(13_000));
    playing.on_status(&status("a", true, "One", "", 60_000), true, None, after(3000));
    assert_eq!(playing.position_ms(after(4000)), Some(61_000));
    // a pause keeps it where it is, and playing goes on from there
    playing.on_status(&status("a", false, "One", "", 61_000), true, None, after(4000));
    assert_eq!(playing.position_ms(after(90_000)), Some(61_000));
    playing.on_status(&status("a", true, "One", "", 61_000), true, None, after(90_000));
    assert_eq!(playing.position_ms(after(91_000)), Some(62_000));
    assert_eq!(playing.position_ms(after(900_000)), Some(200_000));
}

#[test]
fn volume() {
    assert_eq!(limit_volume(-30.5), MUTE);
    assert_eq!(limit_volume(3.0), 0.0);
    assert_eq!(step_volume(MUTE, true), -30.0);
    assert_eq!(step_volume(-1.0, true), 0.0);
    assert_eq!(step_volume(-29.0, false), MUTE);
    assert_eq!(step_volume(MUTE, false), MUTE);
    assert_eq!((percent(-15.0), percent(MUTE), percent(0.0)), (50.0, 0.0, 100.0));
    assert_eq!(
        (format_db(-6.2), format_db(0.4), format_db(3.0)),
        ("−6 dB".into(), "0 dB".into(), "+3 dB".into())
    );
    assert_eq!(format_time(61_999), "1:01");
    assert_eq!(level(1.0), 1.0);
    assert_eq!(level(0.0), 0.0);
}
