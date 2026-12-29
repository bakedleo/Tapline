use super::*;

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
    const NOW: i64 = 1_700_000_000;
    let settings = json!({ "check": "weekly", "mode": "notify", "channel": "stable", "betas": true });
    let none = updates(&json!({ "supported": false }), &settings, NOW);
    assert!(!none.supported && none.title.contains("test version") && !none.is_found);
    let mut status = json!({
        "supported": true, "state": "ready", "text": "Version 9.3.0 is downloaded and checked. You have 9.2.4.",
        "current": "9.2.4", "latest": "9.3.0", "notes": "**New**\n- The `first`\n## More\n", "error": "",
        "lastCheck": NOW - 60, "previousVersion": "9.2.3", "lastResult": {},
    });
    let ready = updates(&status, &settings, NOW);
    assert_eq!(ready.title, "An Update Is Available");
    assert_eq!(ready.status, "Version 9.3.0 is downloaded and checked. You have 9.2.4.");
    assert_eq!(ready.notes, "New\n• The first\nMore");
    assert!(ready.can_install && ready.can_check && ready.can_go_back && ready.betas);
    // (settings saved by a version without it)
    assert!(!updates(&status, &json!({ "channel": "prerelease" }), NOW).betas);
    status["state"] = "waiting".into();
    let waiting = updates(&status, &settings, NOW);
    assert!(!waiting.can_install && waiting.is_found);
    status["state"] = "installing".into();
    let installing = updates(&status, &settings, NOW);
    assert!(!installing.can_install && !installing.can_check && !installing.can_go_back);

    // nothing new
    status["state"] = "idle".into();
    status["latest"] = "".into();
    let idle = updates(&status, &settings, NOW);
    assert_eq!(idle.title, format!("Tapline {VERSION}"));
    assert!(idle.status.starts_with("Up to date (checked ") && idle.notes.is_empty(), "{}", idle.status);
    status["lastCheck"] = 0.into();
    status["text"] = "Not checked yet.".into();
    assert_eq!(updates(&status, &settings, NOW).status, "Not checked yet.");
}

#[test]
fn update_choices() {
    let when = |settings: Value| updates(&json!({ "supported": true }), &settings, 0).when;
    for index in 0..3 {
        assert_eq!(when(update_choice(index)), index as i32);
    }
    // those of older versions
    assert_eq!(when(json!({ "check": "weekly", "mode": "install" })), 0);
    assert_eq!(when(json!({ "check": "daily", "mode": "notify" })), 1);
    assert_eq!(when(json!({ "check": "never", "mode": "ask" })), 2);
}

#[test]
fn results_of_updates() {
    const NOW: i64 = 1_700_000_000;
    let status = |result: Value| json!({ "supported": true, "state": "ready", "latest": "9.0.0", "lastResult": result });
    let title = |result: Value| update_result(&status(result), NOW).map(|(title, _)| title);
    let done = json!({ "time": NOW - 60, "action": "install", "version": VERSION, "ok": true });
    assert_eq!(title(done.clone()), Some("Tapline Updated"));
    let mut old = done;
    old["time"] = (NOW - 90_000).into();
    assert_eq!(title(old), None);
    assert_eq!(title(json!({ "time": NOW, "action": "rollback", "version": VERSION, "ok": true })), None);
    assert_eq!(update_result(&json!({}), NOW), None);
    let mut failed =
        json!({ "time": NOW, "action": "install", "version": "9.0.0", "failedVersion": "9.0.0", "ok": false });
    assert_eq!(title(failed.clone()), Some("Update Failed"));
    failed["didNotStart"] = true.into();
    let shown = updates(&status(failed), &json!({}), NOW).status;
    assert_eq!(shown, format!("Version 9.0.0 did not start, so Tapline kept {VERSION}."));
}

#[test]
fn versions_have_to_match() {
    assert!(version_health(VERSION).ok);
    let other = version_health("0.1.27");
    assert!(!other.ok && other.detail.contains("running service is 0.1.27"));
}
