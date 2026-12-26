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
    let mut settings = AppSettings::load(dir.join("tapline-no-such-file.json"));
    let (look_now, has_blur) = look(&settings, &Appearance::new(&settings).colors(true));
    assert!(look_now.dark && has_blur && look_now.background.alpha() == 0);
    settings.set("miniBackgroundOpacity", 0);
    let (look_now, has_blur) = look(&settings, &Appearance::new(&settings).colors(false));
    assert!(!look_now.dark && !has_blur && look_now.background.alpha() == 0);
    settings.set("miniBackground", "#102030");
    settings.set("miniBackgroundOpacity", 50);
    let (look_now, _) = look(&settings, &Appearance::new(&settings).colors(false));
    assert_eq!(look_now.background, Color::from_argb_u8(127, 0x10, 0x20, 0x30));
    assert_eq!(look_now.corners, 8.0);
}

#[test]
fn updates_tell_what_happens() {
    let settings = json!({ "check": "weekly", "mode": "ask", "channel": "stable", "betas": true });
    let none = updates(&json!({ "supported": false }), &settings);
    assert!(!none.supported && none.title.contains("test version") && none.install.is_empty());
    let mut status = json!({
        "supported": true, "state": "ready", "text": "Tapline 0.3.0 is ready", "current": "0.2.4", "latest": "0.3.0",
        "page": "https://git.szehner.com/x", "error": "", "lastCheck": 1_700_000_000, "previousVersion": "0.2.3",
        "lastResult": { "ok": false, "error": "Windows Installer failed" },
    });
    let ready = updates(&status, &settings);
    assert_eq!(ready.title, "Tapline 0.3.0 is ready");
    assert_eq!(ready.detail, "You have 0.2.4 · signature verified · last install: Windows Installer failed");
    assert!(ready.can_install && ready.can_check && ready.can_go_back && ready.betas);
    // (settings saved by a version without it)
    assert!(!updates(&status, &json!({ "channel": "prerelease" })).betas);
    assert_eq!((ready.install.as_str(), ready.check.as_str()), ("Install Now", "weekly"));
    // (in the format of this PC's user)
    assert!(
        ready.last_check.starts_with("Last checked ") && ready.last_check.contains("23"),
        "{}",
        ready.last_check
    );
    status["state"] = "waiting".into();
    let waiting = updates(&status, &settings);
    assert!(!waiting.can_install && waiting.install.contains("Waiting"));
    status["state"] = "installing".into();
    let installing = updates(&status, &settings);
    assert!(installing.install.is_empty() && !installing.can_check && !installing.can_go_back);
}

#[test]
fn versions_have_to_match() {
    assert!(version_health(VERSION).ok);
    let other = version_health("0.1.27");
    assert!(!other.ok && other.detail.contains("running service is 0.1.27"));
}
