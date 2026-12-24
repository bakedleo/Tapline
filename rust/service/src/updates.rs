//! Updates of Tapline. This edition has none (see [`tapline_ipc::edition`]): it only answers the app.

use serde_json::{Value, json};
use tapline_ipc::edition::{UPDATES, VERSION};
use tapline_ipc::{FAILED, RpcError, RpcServer};

const RELEASES: &str = "https://git.szehner.com/claude/tapline/releases";
const TEXT: &str =
    "This test version doesn't update itself. The old installer brings the earlier version back";

// A build which should update itself needs the updater first.
const _: () = assert!(!UPDATES);

fn status() -> Value {
    json!({
        "state": "idle",
        "text": TEXT,
        "current": VERSION,
        "latest": "",
        "notes": "",
        "page": RELEASES,
        "error": "",
        "lastCheck": 0,
        "verified": false,
        "previousVersion": "",
        "lastResult": {},
        "supported": UPDATES,
    })
}

pub fn register(rpc: &RpcServer) {
    rpc.register("update.status", |_| Ok(status()));
    for method in ["update.check", "update.install", "update.rollback"] {
        rpc.register(method, |_| Err(RpcError::new(FAILED, TEXT)));
    }
}

pub fn health() -> Value {
    json!({ "id": "updates", "label": "Updates", "ok": true, "detail": TEXT })
}
