use super::*;
use tapline_ipc::RpcClient;

struct Service {
    receivers: Arc<Receivers>,
    settings: Arc<Settings>,
    client: RpcClient,
    rpc: Arc<RpcServer>,
    path: std::path::PathBuf,
}

/// Without the worker: nothing is announced in the network.
fn start(name: &str, stored: Value) -> Service {
    let path = std::env::temp_dir().join(format!("tapline-{name}-{}.json", std::process::id()));
    let pipe = format!("TaplineTest-{name}-{}", std::process::id());
    let settings = Arc::new(Settings::new(path.clone()));
    let rpc = Arc::new(RpcServer::new(&pipe).unwrap());
    let receivers = Receivers::new(settings.clone(), rpc.clone(), None, Scope::Local, true);
    settings.set("receivers", stored);
    for entry in load_entries(&settings.get("receivers")) {
        let receiver = Receiver::new(entry, Scope::Local, Arc::default()).unwrap();
        lock(&receivers.list).push(Arc::new(receiver));
    }
    receivers.save();
    rpc.start().unwrap();
    let client = RpcClient::connect(&pipe, Duration::from_secs(5), |_, _| {}).unwrap();
    Service { receivers, settings, client, rpc, path }
}

impl Service {
    fn call(&self, method: &str, params: Value) -> RpcResult {
        self.client.call(method, params)
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.rpc.stop();
        let _ = std::fs::remove_file(&self.path);
    }
}

#[test]
fn entries() {
    let stored = json!({ "list": [
        { "id": "abc", "name": " Desk ", "appearAs": "imac", "identity": "x", "speakers": { "device": 5 } },
        { "id": "abc", "name": "Desk" },
        { "id": "../x", "name": "" },
        7,
    ] });
    let entries = load_entries(&stored);
    assert_eq!(entries.len(), 3);
    assert_eq!((&entries[0]["id"], &entries[0]["name"]), (&json!("abc"), &json!("Desk")));
    assert_eq!(entries[0]["appearAs"], "speaker");
    assert_eq!(entries[0]["identity"], "x");
    assert_eq!(entries[0]["speakers"]["device"], "default");
    assert_eq!(entries[1]["name"], "Desk 2");
    assert!(entries[1..].iter().all(|entry| entry["id"].as_str().unwrap().len() == 8));
    assert_eq!(load_entries(&Value::Null).len(), 1);
    assert_eq!(load_entries(&json!({ "list": vec![json!({}); 20] })).len(), 10);
}

#[test]
fn list_over_the_pipe() {
    let stored =
        json!({ "list": [{ "id": "one", "name": "One", "password": "secret", "identity": "keys" }] });
    let service = start("list", stored);
    let list = service.call("receivers.list", json!({})).unwrap();
    assert_eq!((list[0]["name"].as_str(), list[0]["hasPassword"].as_bool()), (Some("One"), Some(true)));
    let text = list.to_string();
    assert!(!text.contains("secret") && !text.contains("keys") && !text.contains("identity"));

    let added = service.call("receivers.add", json!({ "name": "One" })).unwrap();
    assert_eq!(added["name"], "One 2");
    let id = &added["id"];
    let error = service.call("receivers.set", json!({ "receiver": id, "values": { "name": "One" } }));
    assert_eq!(error.unwrap_err().message, "Another receiver is already called \"One\"");

    // the password stays if it isn't changed, the identity always
    let values = json!({ "password": "", "keepPassword": true, "identity": "other", "id": "x",
        "obs": { "gainDb": -3 } });
    let changed = service.call("receivers.set", json!({ "receiver": "one", "values": values })).unwrap();
    assert_eq!((&changed["obs"]["gainDb"], &changed["hasPassword"]), (&json!(-3), &json!(true)));
    let saved = &service.settings.get("receivers")["list"][0];
    assert_eq!((&saved["password"], &saved["identity"]), (&json!("secret"), &json!("keys")));

    service.call("receivers.remove", json!({ "receiver": "one" })).unwrap();
    assert!(service.call("receivers.remove", json!({})).is_err());
    assert!(service.call("airplay.status", json!({ "receiver": "one" })).is_err());
}

#[test]
fn song_and_status() {
    let service =
        start("song", json!({ "list": [{ "id": "a", "name": "Büro" }, { "id": "b", "name": "B" }] }));
    let song = service.call("share.song", json!({})).unwrap();
    assert_eq!(song["text"], "Nothing is playing right now.");
    let track = json!({ "receiver": "b", "title": "Go", "artist": "M83", "album": "Junk", "cover": true });
    let song = service.call("airplay.testTrack", track).unwrap();
    assert_eq!((&song["text"], &song["lookup"]), (&json!("Now playing: Go by M83"), &json!("off")));

    let status = service.call("airplay.status", json!({ "receiver": "b" })).unwrap();
    assert_eq!((&status["track"], &status["hasArtwork"]), (&json!("Go"), &json!(true)));
    assert_eq!((&status["canControl"], &status["positionMs"]), (&json!(false), &json!(-1)));
    assert_eq!(service.call("airplay.artwork", json!({ "receiver": "b" })).unwrap()["data"], "dGVzdA==");

    // the song API: the one with a song, by name, unknown
    let title = |receiver: &str| service.receivers.song_for(receiver).map(|song| song["title"].clone());
    assert_eq!(title(""), Some("Go".into()));
    assert_eq!(title("BÜRO"), Some("".into()));
    assert_eq!(title("x"), None);

    let volume = |params| service.call("airplay.setVolume", params).unwrap()["volumeDb"].as_f64();
    assert_eq!(volume(json!({ "db": -12.3456 })), Some(-12.346));
    assert_eq!(volume(json!({ "db": -40 })), Some(-144.));
    assert_eq!(volume(json!({ "db": 5, "sync": true })), Some(0.));
    assert_eq!(
        service.call("airplay.remote", json!({ "command": "format c:" })).unwrap_err().message,
        "unknown command"
    );
    assert_eq!(service.call("airplay.remote", json!({ "command": "play" })).unwrap()["ok"], false);
    assert_eq!(service.call("audio.devices", json!({})).unwrap()[0]["id"], "default");
}

#[test]
fn apple_home_is_switched_on_once() {
    use crate::receiver::conform_entry;
    // new, from 0.1.x, and from 0.2.0 to 0.2.3
    for old in [json!({}), json!({ "name": "Office" }), json!({ "name": "Office", "appleHome": false })] {
        assert_eq!(conform_entry(&old, "a")["appleHome"], true);
    }
    // somebody's choice stays
    let mut entry = conform_entry(&json!({ "appleHome": false }), "a");
    entry["appleHome"] = false.into();
    assert_eq!(conform_entry(&entry, "a")["appleHome"], false);
}
