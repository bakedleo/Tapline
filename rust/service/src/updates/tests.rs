use super::signature::tests::make_release;
use super::*;
use std::sync::atomic::AtomicI64;

const DAY_ONE: i64 = 1_000_000_000;

struct Bench {
    folder: PathBuf,
    shared: Arc<Shared>,
    now: Arc<AtomicI64>,
    busy: Arc<AtomicBool>,
    offline: Arc<AtomicBool>,
    settings: Arc<Mutex<Value>>,
    /// The addresses that were asked for.
    asked: Arc<Mutex<Vec<String>>>,
}

impl Drop for Bench {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

fn release(version: &str) -> Value {
    let asset = |name: &str| json!({ "name": name, "browser_download_url": format!("{SERVER}x/{name}") });
    json!({
        "tag_name": format!("v{version}"), "body": "notes", "prerelease": true, "html_url": format!("{SERVER}page"),
        "assets": [asset(&installer_name(version)), asset(SUMS), asset(SIGNATURE)],
    })
}

fn wanted(prereleases: bool, betas: bool) -> Wanted {
    Wanted { prereleases, betas }
}

/// A server with release 1.1.0, and Tapline 1.0.0.
fn bench(name: &str) -> Bench {
    let folder = std::env::temp_dir().join(format!("tapline-updates-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    let places = Places { folder: folder.join("updates"), secure: folder.join("secure") };
    std::fs::create_dir_all(&places.folder).unwrap();
    std::fs::create_dir_all(&places.secure).unwrap();
    let server = folder.join("server");
    let key = make_release(&server, "1.1.0");
    let (now, busy, offline) =
        (Arc::new(AtomicI64::new(DAY_ONE)), Arc::<AtomicBool>::default(), Arc::<AtomicBool>::default());
    let settings = Arc::new(Mutex::new(defaults()));
    let asked = Arc::<Mutex<Vec<String>>>::default();
    let world = World {
        places,
        version: "1.0.0".into(),
        key,
        now: Box::new({
            let now = now.clone();
            move || now.load(Relaxed)
        }),
        settings: Box::new({
            let settings = settings.clone();
            move || settings.lock().unwrap().clone()
        }),
        is_busy: Box::new({
            let busy = busy.clone();
            move || busy.load(Relaxed)
        }),
        get: Box::new({
            let (offline, asked) = (offline.clone(), asked.clone());
            move |url, sink| {
                asked.lock().unwrap().push(url.into());
                if offline.load(Relaxed) {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                if url == RELEASES_API {
                    return sink
                        .write_all(json!([release("1.0.0"), release("1.1.0")]).to_string().as_bytes());
                }
                sink.write_all(&std::fs::read(server.join(url.rsplit('/').next().unwrap()))?)
            }
        }),
        start_installer: Box::new(|| Ok(())),
        notify: Box::new(|_| {}),
    };
    Bench { folder, shared: Arc::new(Shared::new(world)), now, busy, offline, settings, asked }
}

impl Bench {
    fn phase(&self) -> Phase {
        self.shared.step();
        self.shared.state().phase
    }

    fn request(&self) -> Value {
        read_json(&self.shared.world.places.request())
    }

    fn requests(&self) -> usize {
        self.asked.lock().unwrap().len()
    }
}

#[test]
fn versions() {
    assert!(is_newer("0.1.10", "0.1.9") && is_newer("0.2", "0.1.27") && !is_newer("0.2.0", "0.2"));
    let order = ["0.3.1", "0.4.0-beta.1", "0.4.0-beta.2", "0.4.0-beta.10", "0.4.0", "0.4.1-beta.1", "0.4.1"];
    for (i, version) in order.iter().enumerate() {
        for (j, than) in order.iter().enumerate() {
            assert_eq!(is_newer(version, than), i > j, "{version} {than}");
        }
        assert_eq!(is_beta(version), version.contains("beta"));
    }
    assert!(
        is_newer("0.4.0", "0.4.0-test")
            && !is_newer("0.3.1", "0.4.0-test")
            && !is_newer("0.4.0-test", "0.3.1")
    );
    let bad =
        ["", "1.x", "1..2", "+1.2", "1.2.3.4.5", r"1.2\..", "-1", "1.2-beta", "1.2-beta.", "1.2-beta.+1"];
    for bad in bad.into_iter().chain([
        "1.2-beta.1.2",
        r"1.2-beta.1\..",
        "1.2-beta.4294967295",
        "1.2-rc.1",
        "-beta.1",
    ]) {
        assert_eq!(parse_version(bad), None, "{bad}");
    }
}

#[test]
fn picks_the_newest_signed_release() {
    let mut unsigned = release("1.3.0");
    unsigned["assets"].as_array_mut().unwrap().pop();
    let mut stable = release("1.0.5");
    stable["prerelease"] = false.into();
    let mut draft = release("1.4.0");
    draft["draft"] = true.into();
    let list = json!([release("1.1.0"), unsigned, release("1.2.0"), stable, draft, release("0.9.0"), 5, {}]);
    let pick = |current, skip, all| {
        pick_release(&list, current, skip, wanted(all, false)).map(|release| release.version)
    };
    assert_eq!(pick("1.0.0", "", true).as_deref(), Some("1.2.0"));
    assert_eq!(pick("1.0.0", "", false).as_deref(), Some("1.0.5"));
    assert_eq!(pick("1.0.0", "1.2.0", true), None);
    assert_eq!(pick("1.2.0", "", true), None);
    assert_eq!(pick_release(&json!({ "message": "no" }), "1.0.0", "", wanted(true, true)), None);
}

#[test]
fn reads_the_list_of_github() {
    // (as GitHub writes it, with what tools/github.ps1 uploads)
    let asset = |name: &str| {
        json!({
            "url": "https://api.github.com/repos/bakedleo/Tapline/releases/assets/1", "id": 1, "name": name, "label": "",
            "content_type": "application/octet-stream", "state": "uploaded", "size": 94, "digest": "sha256:00",
            "browser_download_url": format!("https://github.com/bakedleo/Tapline/releases/download/v1.1.0/{name}"),
        })
    };
    let list = json!([{
        "html_url": "https://github.com/bakedleo/Tapline/releases/tag/v1.1.0", "id": 1, "tag_name": "v1.1.0",
        "target_commitish": "main", "name": "Tapline 1.1.0", "draft": false, "immutable": false, "prerelease": false,
        "assets": [asset(SUMS), asset(SIGNATURE), asset("Tapline-1.1.0-x64-setup.exe")], "body": "notes",
    }]);
    let found = pick_release(&list, "1.0.0", "", wanted(false, false)).unwrap();
    assert_eq!((found.version.as_str(), found.notes.as_str()), ("1.1.0", "notes"));
    assert!(found.page.starts_with(SERVER));
    for name in [&installer_name("1.1.0"), SUMS, SIGNATURE] {
        assert!(found.assets[name].as_str().unwrap().starts_with(SERVER), "{name}");
    }
}

#[test]
fn a_page_without_releases_is_an_error() {
    let mut bench = bench("empty");
    let world = &mut Arc::get_mut(&mut bench.shared).unwrap().world;
    world.get = Box::new(|_, sink| sink.write_all(b"[]"));
    assert_eq!(bench.phase(), Phase::Error);
    assert_eq!(bench.shared.status()["text"], UNREACHABLE);
}

#[test]
fn installs_when_nothing_plays() {
    let bench = bench("install");
    bench.busy.store(true, Relaxed);
    assert_eq!(bench.phase(), Phase::Waiting);
    assert_eq!(bench.requests(), 4);
    assert_eq!(bench.phase(), Phase::Waiting);
    // (the check isn't due again)
    assert_eq!(bench.requests(), 4);
    assert!(bench.request().is_null());
    bench.busy.store(false, Relaxed);
    assert_eq!(bench.phase(), Phase::Installing);
    assert_eq!(bench.request(), json!({ "action": "install", "version": "1.1.0" }));
    let status = bench.shared.status();
    assert_eq!((&status["latest"], &status["verified"]), (&json!("1.1.0"), &json!(true)));

    // it never ends: then it isn't tried again by itself for a day
    bench.now.fetch_add(INSTALL_TIMEOUT + 1, Relaxed);
    assert_eq!(bench.phase(), Phase::Error);
    bench.now.fetch_add(RETRY_AFTER_ERROR, Relaxed);
    assert_eq!(bench.phase(), Phase::Ready);
    bench.shared.ask(|state| state.install_asked = true);
    assert_eq!(bench.phase(), Phase::Installing);
    bench.now.fetch_add(INSTALL_TIMEOUT + 1, Relaxed);
    assert_eq!(bench.phase(), Phase::Error);
    bench.now.fetch_add(DAY, Relaxed);
    assert_eq!(bench.phase(), Phase::Installing);
}

#[test]
fn checks_at_the_start_and_every_six_hours() {
    let bench = bench("times");
    assert_eq!(bench.shared.status()["text"], "Not checked yet.");
    // it was looked for a moment ago, by the service that ran before; "weekly" is from an older version
    bench.shared.state().last_check = DAY_ONE - 60;
    let settings = json!({ "check": "weekly", "mode": "ask", "channel": "stable", "betas": false });
    *bench.settings.lock().unwrap() = settings;
    let checks = || bench.asked.lock().unwrap().iter().filter(|url| *url == RELEASES_API).count();
    let step = |seconds: i64| {
        bench.now.fetch_add(seconds, Relaxed);
        bench.shared.step();
        checks()
    };
    assert_eq!((step(0), step(60), step(CHECK_EVERY - 60)), (1, 1, 1));
    assert_eq!((step(3600), step(60)), (2, 2));
    bench.settings.lock().unwrap()["check"] = "never".into();
    assert_eq!(step(DAY), 2);
}

#[test]
fn waits_for_a_click_after_check_now() {
    let check_now = |bench: &Bench| {
        bench.shared.ask(|state| state.check_asked = true);
        bench.phase()
    };
    let bench = bench("held");
    // downloaded, but not installed, though nothing plays
    assert_eq!(check_now(&bench), Phase::Ready);
    assert_eq!(bench.phase(), Phase::Ready);
    // also after a restart
    bench.shared.state().is_held = false;
    bench.shared.load();
    bench.now.fetch_add(CHECK_EVERY / 2, Relaxed);
    assert_eq!(bench.phase(), Phase::Ready);
    assert!(bench.request().is_null());
    // the next check by itself does as always
    bench.now.fetch_add(DAY, Relaxed);
    assert_eq!(bench.phase(), Phase::Installing);
}

#[test]
fn check_now_holds_what_was_found_before() {
    let bench = bench("held-before");
    bench.busy.store(true, Relaxed);
    assert_eq!(bench.phase(), Phase::Waiting);
    bench.shared.ask(|state| state.check_asked = true);
    assert_eq!(bench.phase(), Phase::Ready);
    bench.busy.store(false, Relaxed);
    assert_eq!(bench.phase(), Phase::Ready);
    // and a click installs it
    bench.shared.ask(|state| state.install_asked = true);
    assert_eq!(bench.phase(), Phase::Installing);
}

#[test]
fn a_check_now_that_failed_still_waits_for_a_click() {
    let bench = bench("held-error");
    bench.offline.store(true, Relaxed);
    bench.shared.ask(|state| state.check_asked = true);
    assert_eq!(bench.phase(), Phase::Error);
    bench.offline.store(false, Relaxed);
    bench.now.fetch_add(RETRY_AFTER_ERROR, Relaxed);
    assert_eq!(bench.phase(), Phase::Ready);
    assert_eq!(bench.phase(), Phase::Ready);
    assert!(bench.request().is_null());
}

#[test]
fn asks_first() {
    let bench = bench("ask");
    // (what older versions called "just tell me" is the same now)
    bench.settings.lock().unwrap()["mode"] = "notify".into();
    assert_eq!(bench.phase(), Phase::Ready);
    bench.settings.lock().unwrap()["mode"] = "ask".into();
    assert_eq!(bench.phase(), Phase::Ready);
    assert_eq!(bench.requests(), 4);
    assert_eq!(bench.shared.status()["text"], "Version 1.1.0 is downloaded and checked. You have 1.0.0.");
    // what is downloaded is still there after a restart
    bench.shared.load();
    assert_eq!(bench.shared.state().phase, Phase::Ready);
    bench.shared.ask(|state| state.install_asked = true);
    assert_eq!(bench.phase(), Phase::Installing);
}

#[test]
fn errors_are_tried_again_later() {
    let bench = bench("errors");
    bench.offline.store(true, Relaxed);
    assert_eq!(bench.phase(), Phase::Error);
    assert_eq!(bench.phase(), Phase::Error);
    assert_eq!(bench.requests(), 1);
    bench.offline.store(false, Relaxed);
    bench.settings.lock().unwrap()["check"] = "never".into();
    bench.now.fetch_add(RETRY_AFTER_ERROR, Relaxed);
    assert_eq!(bench.phase(), Phase::Error);
    // asked by the user
    std::fs::write(bench.folder.join("server").join(installer_name("1.1.0")), "changed").unwrap();
    bench.shared.ask(|state| state.check_asked = true);
    assert_eq!(bench.phase(), Phase::Failed);
    assert!(!bench.shared.world.places.pending().exists());
    assert_eq!(bench.shared.status()["error"], REJECTED);
    assert!(bench.request().is_null());
}

#[test]
fn goes_back() {
    let bench = bench("back");
    let previous = bench.shared.world.places.previous();
    std::fs::create_dir_all(&previous).unwrap();
    std::fs::write(previous.join(installer_name("0.9.0")), "").unwrap();
    assert_eq!(bench.shared.status()["previousVersion"], "0.9.0");
    bench.busy.store(true, Relaxed);
    bench.shared.ask(|state| state.rollback_asked = true);
    assert_eq!(bench.phase(), Phase::Waiting);
    bench.busy.store(false, Relaxed);
    assert_eq!(bench.phase(), Phase::Installing);
    assert_eq!(bench.request(), json!({ "action": "rollback", "version": "0.9.0" }));
}

#[test]
fn a_failed_version_waits_for_a_day() {
    let failed = json!({ "ok": false, "failedVersion": "0.2.0", "time": DAY_ONE });
    assert!(has_failed_lately(&failed, "0.2.0", DAY_ONE + 60));
    assert!(!has_failed_lately(&failed, "0.2.1", DAY_ONE + 60));
    assert!(!has_failed_lately(&failed, "0.2.0", DAY_ONE + DAY));
    assert!(!has_failed_lately(&Value::Null, "0.2.0", DAY_ONE));
    assert!(!has_failed_lately(&json!({ "ok": true, "time": DAY_ONE }), "0.2.0", DAY_ONE));
}

#[test]
fn betas_are_for_those_who_want_them() {
    let pick = |list: &Value, current, prereleases, betas| {
        pick_release(list, current, "", wanted(prereleases, betas)).map(|release| release.version)
    };
    let list = json!([release("0.4.0-beta.10"), release("0.4.0-beta.9"), release("0.3.1"), release("0.3.0")]);
    // (also with "stable" as the channel: who wants betas has said so)
    for prereleases in [true, false] {
        assert_eq!(pick(&list, "0.3.1", prereleases, true).as_deref(), Some("0.4.0-beta.10"));
        assert_eq!(pick(&list, "0.4.0-beta.9", prereleases, true).as_deref(), Some("0.4.0-beta.10"));
        assert_eq!(pick(&list, "0.4.0-beta.10", prereleases, true), None);
        assert_eq!(pick(&list, "0.3.1", prereleases, false), None);
        assert_eq!(pick(&list, "0.4.0-beta.9", prereleases, false), None);
    }
    assert_eq!(pick(&list, "0.3.0", true, false).as_deref(), Some("0.3.1"));

    // the final version is for everybody, and newer than its betas
    let mut last = release("0.4.0");
    last["prerelease"] = false.into();
    let list = json!([release("0.4.0-beta.10"), last, release("0.3.1")]);
    for (prereleases, betas) in [(true, true), (true, false), (false, true), (false, false)] {
        for current in ["0.3.1", "0.4.0-beta.9"] {
            assert_eq!(pick(&list, current, prereleases, betas).as_deref(), Some("0.4.0"));
        }
    }

    // without the files for updates nobody gets one, as with the first two
    let mut bare = release("0.4.0-beta.2");
    bare["assets"].as_array_mut().unwrap().truncate(1);
    assert_eq!(pick(&json!([bare, release("0.3.1")]), "0.3.1", true, true), None);
}

#[test]
fn nobody_has_betas_without_asking() {
    assert_eq!(defaults()["betas"], false);
    // settings saved by 0.3.1
    let old = json!({ "check": "daily", "mode": "install", "channel": "prerelease" });
    assert!(old["betas"] != true);
}

#[test]
fn a_beta_goes_when_the_setting_does() {
    let mut bench = bench("betas");
    let server = bench.folder.join("server");
    let key = make_release(&server, "1.2.0-beta.1");
    let asked = bench.asked.clone();
    let world = &mut Arc::get_mut(&mut bench.shared).unwrap().world;
    world.key = key;
    world.get = Box::new(move |url, sink| {
        asked.lock().unwrap().push(url.into());
        if url == RELEASES_API {
            return sink.write_all(json!([release("1.2.0-beta.1")]).to_string().as_bytes());
        }
        sink.write_all(&std::fs::read(server.join(url.rsplit('/').next().unwrap()))?)
    });
    assert_eq!((bench.phase(), bench.requests()), (Phase::Idle, 1));

    // switched on: it looks at once
    bench.busy.store(true, Relaxed);
    bench.settings.lock().unwrap()["betas"] = true.into();
    assert_eq!((bench.phase(), bench.requests()), (Phase::Waiting, 5));
    assert_eq!(bench.shared.status()["latest"], "1.2.0-beta.1");
    // switched off again before it was installed
    bench.settings.lock().unwrap()["betas"] = false.into();
    bench.busy.store(false, Relaxed);
    assert_eq!((bench.phase(), bench.requests()), (Phase::Idle, 6));
    assert!(bench.request().is_null() && bench.shared.status()["latest"] == "");

    // never by itself, also not for this
    bench.settings.lock().unwrap()["check"] = "never".into();
    bench.settings.lock().unwrap()["betas"] = true.into();
    assert_eq!((bench.phase(), bench.requests()), (Phase::Idle, 6));
    bench.shared.ask(|state| state.check_asked = true);
    assert_eq!(bench.phase(), Phase::Ready);
    bench.shared.ask(|state| state.install_asked = true);
    assert_eq!(bench.phase(), Phase::Installing);
    assert_eq!(bench.request(), json!({ "action": "install", "version": "1.2.0-beta.1" }));
}
