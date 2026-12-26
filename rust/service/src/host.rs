//! What runs in the service process.

use crate::receivers::Receivers;
use crate::settings::Settings;
use crate::shared_memory::{FeedDirectory, Scope};
use crate::updates::{self, Updater};
use crate::{logging, paths};
use serde_json::{Value, json};
use std::io;
use std::sync::Arc;
use tapline_ipc::edition::{VERSION, back_up};
use tapline_ipc::{PIPE_NAME, RpcError, RpcServer};

pub struct Host {
    rpc: Arc<RpcServer>,
    receivers: Arc<Receivers>,
    updater: Option<Updater>,
}

/// The settings of the receivers have methods of their own, which keep the keys and passwords back. ("speakers" is
/// from a test version which could send: it isn't used, but there are keys in it.)
const PRIVATE_SECTIONS: [&str; 2] = ["receivers", "speakers"];

impl Host {
    pub fn start(console: bool) -> io::Result<Self> {
        log::info!("Tapline {VERSION} (Rust) starts, {}", if console { "console" } else { "service" });
        let rpc = Arc::new(RpcServer::new(PIPE_NAME)?);
        let settings = Arc::new(Settings::new(paths::settings_file()));
        settings.register_defaults("service", json!({ "debugLog": false }));
        settings.register_defaults("updates", updates::defaults());

        // (a program run by a user may not create global names; the plugin looks for both)
        let global = FeedDirectory::create(Scope::Global).map(|directory| (directory, Scope::Global));
        let created = global.or_else(|_| Ok((FeedDirectory::create(Scope::Local)?, Scope::Local)));
        let (directory, scope) = match created {
            Ok((directory, scope)) => (Some(Arc::new(directory)), scope),
            Err::<_, io::Error>(e) => {
                log::error!("obs feed: can't create the list of receivers: {e}");
                (None, Scope::Local)
            }
        };
        let has_feed = directory.is_some();
        let receivers = Receivers::new(settings.clone(), rpc.clone(), directory, scope, console);
        match back_up(&paths::settings_file()) {
            Ok(true) => log::info!("settings: copied as they were before the Rust version"),
            Ok(false) => {}
            Err(e) => log::warn!("settings: can't make a copy: {e}"),
        }
        settings.load();
        // (writes the defaults of a first start, and drops unknown values)
        settings.save();
        let apply_log = move |section: &str, value: &Value| {
            if section == "service" {
                logging::set_debug(console || value["debugLog"] == true);
            }
        };
        apply_log("service", &settings.get("service"));
        settings.subscribe(apply_log);

        let (section, playing) = (settings.clone(), Arc::downgrade(&receivers));
        let updater = Updater::start(
            &rpc,
            move || section.get("updates"),
            move || playing.upgrade().is_some_and(|receivers| receivers.is_busy()),
        );
        let updater = updater.inspect_err(|e| log::error!("no updates: {e}")).ok();
        register(&rpc, &settings, &receivers, updater.as_ref(), has_feed, console);
        // the app can connect, and see what's wrong, also if the receivers don't start
        rpc.start()?;
        if let Err(e) = receivers.start() {
            log::error!("the receivers don't start: {e}");
        }
        Ok(Self { rpc, receivers, updater })
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        log::info!("Tapline stops");
        self.updater = None;
        self.receivers.stop();
        self.rpc.stop();
        log::info!("Tapline has stopped");
    }
}

fn register(
    rpc: &Arc<RpcServer>,
    settings: &Arc<Settings>,
    receivers: &Arc<Receivers>,
    updater: Option<&Updater>,
    has_feed: bool,
    console: bool,
) {
    rpc.register("service.info", move |_| {
        Ok(json!({
            "version": VERSION,
            "pid": std::process::id(),
            "console": console,
            "modules": ["airplay", "update"],
            "dataDir": paths::data_dir().to_string_lossy(),
            "obsFeed": has_feed,
        }))
    });
    let this = Arc::downgrade(receivers);
    rpc.register("service.status", move |_| {
        Ok(json!({ "airplay": this.upgrade().map(|this| this.status()), "update": {} }))
    });
    let this = Arc::downgrade(receivers);
    let updates = updater.map(Updater::health);
    rpc.register("service.health", move |_| {
        let mut list = this.upgrade().map(|this| this.health()).unwrap_or_default();
        list.extend(updates.as_ref().map(|health| health()));
        let detail = if has_feed { "Shared memory ready" } else { "Shared memory could not be created" };
        list.push(json!({ "id": "obsfeed", "label": "OBS Feed", "ok": has_feed, "detail": detail }));
        Ok(list.into())
    });
    // "busy": something plays or OBS is live, not a good time to restart the service
    let this = Arc::downgrade(receivers);
    rpc.register("service.busy", move |_| {
        Ok(json!({ "busy": this.upgrade().is_some_and(|this| this.is_busy()) }))
    });
    let this = settings.clone();
    rpc.register("settings.get", move |params| {
        let mut all = this.get_all();
        PRIVATE_SECTIONS.iter().for_each(|section| drop(all.remove(*section)));
        match params["section"].as_str().unwrap_or("") {
            "" => Ok(all.into()),
            section => Ok(all.remove(section).unwrap_or_else(|| json!({}))),
        }
    });
    let this = settings.clone();
    let server = Arc::downgrade(rpc);
    rpc.register("settings.set", move |params| {
        let section = params["section"].as_str().unwrap_or("");
        let values = &params["values"];
        if section.is_empty() || PRIVATE_SECTIONS.contains(&section) || !values.is_object() {
            return Err(RpcError::invalid("settings.set needs a section and values"));
        }
        let Some(values) = this.patch(section, values) else {
            return Err(RpcError::invalid(format!("unknown settings section: {section}")));
        };
        if let Some(server) = server.upgrade() {
            server.broadcast("settings.changed", &json!({ "section": section, "values": values }));
        }
        Ok(values)
    });
}
