use super::*;
use serde_json::json;

fn devices() -> Value {
    json!([{ "id": "default", "name": "Windows default" }, { "id": "off", "name": "Off" }, { "id": "x", "name": "Desk" }])
}

#[test]
fn outputs_keep_a_speaker_that_is_away() {
    let here = outputs(&devices(), &json!({ "device": "x", "deviceName": "Desk" }));
    assert_eq!((here.list.len(), here.chosen), (3, 2));
    let speakers = json!({ "device": "y", "deviceName": "Kitchen" });
    let away = outputs(&devices(), &speakers);
    assert_eq!((away.list.len(), away.chosen), (4, 1));
    assert_eq!(away.list[1], ("y".into(), "Kitchen (not connected)".into()));
    assert_eq!(
        describe_speakers(&devices(), &speakers),
        "Kitchen isn't connected: playing on the Windows default"
    );
    assert_eq!(describe_speakers(&devices(), &json!({ "device": "x" })), "Desk");
    // before the service has told anything
    assert_eq!(outputs(&Value::Null, &Value::Null).chosen, 0);
}

#[test]
fn addresses_name_the_receiver() {
    let section = json!({ "http": { "enabled": true, "port": 8765 } });
    assert_eq!(share(&section, None).text_url, "http://127.0.0.1:8765/song.txt");
    assert_eq!(share(&section, Some("Büro 2")).json_url, "http://127.0.0.1:8765/song?receiver=B%C3%BCro%202");
}

#[test]
fn look_of_the_mini_player() {
    let dir = std::env::temp_dir();
    let mut settings = AppSettings::load(dir.join("tapline-no-such-file.json"), None);
    let (look_now, has_blur) = look(&settings, true);
    assert!(look_now.dark && has_blur && look_now.background.alpha() == 0);
    settings.set("miniBackgroundOpacity", 0);
    let (look_now, has_blur) = look(&settings, false);
    assert!(!look_now.dark && !has_blur && look_now.background.alpha() == 0);
    settings.set("miniBackground", "#102030");
    settings.set("miniBackgroundOpacity", 50);
    let (look_now, _) = look(&settings, false);
    assert_eq!(look_now.background, Color::from_argb_u8(127, 0x10, 0x20, 0x30));
    assert_eq!(look_now.corners, 8.0);
}
