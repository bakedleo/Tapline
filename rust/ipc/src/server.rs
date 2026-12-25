//! The service's side.

pub use crate::pipe::Peer;
use crate::pipe::{Event, Lines, Pipe};
use crate::security::SecurityDescriptor;
use crate::{METHOD_NOT_FOUND, PARSE_ERROR, RpcError};
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering::*};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, RwLock};
use std::thread::JoinHandle;
use std::time::Duration;

const MAX_REQUEST: usize = 1024 * 1024;
/// What may wait for a client that doesn't read (a hung app); then it's disconnected.
const MAX_QUEUED_MESSAGES: usize = 4096;
const MAX_QUEUED_BYTES: usize = 32 * 1024 * 1024;

/// SYSTEM, administrators, interactive users, and the account of the service itself, which has to open the
/// pipe again for every further client; nobody else, no network logons.
const SDDL: &str = "D:P(D;;GA;;;NU)(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;OW)(A;;GRGW;;;IU)";

pub type RpcResult = Result<Value, RpcError>;
type Handler = Arc<dyn Fn(&Value, &Caller) -> RpcResult + Send + Sync>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Default)]
struct Queue {
    messages: VecDeque<Arc<str>>,
    bytes: usize,
    closed: bool,
}

/// Who made a request. It can be kept, to tell this client something later.
#[derive(Clone)]
pub struct Caller(Arc<Client>);

impl Caller {
    /// Asks Windows. Only while one of its requests is handled, on that thread.
    pub fn peer(&self) -> io::Result<Peer> {
        self.0.pipe.client()
    }

    pub fn is_connected(&self) -> bool {
        !lock(&self.0.queue).closed
    }

    /// A notification for this client only.
    pub fn notify(&self, method: &str, params: &Value) {
        self.0.send(to_line(&json!({ "jsonrpc": "2.0", "method": method, "params": params })));
    }

    pub fn is_same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

struct Client {
    pipe: Pipe,
    subscribed: AtomicBool,
    queue: Mutex<Queue>,
    wake: Condvar,
}

impl Client {
    /// Only queues the message: the caller never waits for the client.
    fn send(&self, line: Arc<str>) {
        let mut queue = lock(&self.queue);
        if queue.closed {
            return;
        }
        let too_much = !queue.messages.is_empty() && queue.bytes + line.len() > MAX_QUEUED_BYTES;
        if too_much || queue.messages.len() >= MAX_QUEUED_MESSAGES {
            drop(queue);
            log::warn!("rpc: a client stopped reading: disconnected");
            self.close();
            return;
        }
        queue.bytes += line.len();
        queue.messages.push_back(line);
        self.wake.notify_one();
    }

    fn write_loop(&self) {
        loop {
            let mut queue = self
                .wake
                .wait_while(lock(&self.queue), |queue| !queue.closed && queue.messages.is_empty())
                .unwrap_or_else(PoisonError::into_inner);
            if queue.closed {
                return;
            }
            let Some(line) = queue.messages.pop_front() else { continue };
            queue.bytes -= line.len();
            drop(queue);
            if self.pipe.write_all(line.as_bytes()).is_err() {
                self.close();
                return;
            }
        }
    }

    fn close(&self) {
        *lock(&self.queue) = Queue { closed: true, ..Default::default() };
        self.wake.notify_all();
        self.pipe.close();
    }
}

fn to_line(message: &Value) -> Arc<str> {
    let mut line = message.to_string();
    line.push('\n');
    line.into()
}

fn error_message(id: &Value, error: &RpcError) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": error.code, "message": error.message } })
}

#[derive(Default)]
struct Shared {
    handlers: RwLock<BTreeMap<String, Handler>>,
    clients: Mutex<Vec<Arc<Client>>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl Shared {
    fn dispatch(&self, request: &Value, client: &Arc<Client>) -> Option<Value> {
        let id = &request["id"];
        let method = request["method"].as_str().unwrap_or("");
        let empty = json!({});
        let params = request.get("params").unwrap_or(&empty);

        let result = if method == "events.subscribe" {
            let on = params["on"].as_bool().unwrap_or(true);
            client.subscribed.store(on, Relaxed);
            Ok(json!({ "subscribed": on }))
        } else {
            let handler = self.handlers.read().unwrap_or_else(PoisonError::into_inner).get(method).cloned();
            match handler {
                Some(handler) => handler(params, &Caller(client.clone())),
                None => Err(RpcError::new(METHOD_NOT_FOUND, format!("method not found: {method}"))),
            }
        };
        match result {
            // (a notification gets no answer)
            Ok(_) if id.is_null() => None,
            Ok(result) => Some(json!({ "jsonrpc": "2.0", "id": id, "result": result })),
            Err(e) => {
                log::debug!("rpc: {method} failed: {e}");
                Some(error_message(id, &e))
            }
        }
    }

    fn read_loop(&self, client: &Arc<Client>) {
        let mut lines = Lines::default();
        let mut data = vec![0; 64 * 1024];
        while let Ok(n @ 1..) = client.pipe.read(&mut data) {
            lines.push(&data[..n]);
            while let Some(line) = lines.next() {
                if line.trim_ascii().is_empty() {
                    continue;
                }
                let answer = match serde_json::from_slice(&line) {
                    Ok(request) => self.dispatch(&request, client),
                    Err(_) => Some(error_message(&Value::Null, &RpcError::new(PARSE_ERROR, "parse error"))),
                };
                if let Some(answer) = answer {
                    client.send(to_line(&answer));
                }
            }
            if lines.pending() > MAX_REQUEST {
                log::warn!("rpc: a client sent an oversized message: disconnected");
                break;
            }
        }
    }

    fn serve(self: &Arc<Self>, client: Arc<Client>) -> io::Result<()> {
        lock(&self.clients).push(client.clone());
        let shared = self.clone();
        let thread = std::thread::Builder::new().name("rpc client".into()).spawn(move || {
            /// The client is gone, even if a handler panics.
            struct Leave<'a>(&'a Shared, &'a Arc<Client>);
            impl Drop for Leave<'_> {
                fn drop(&mut self) {
                    self.1.close();
                    lock(&self.0.clients).retain(|client| !Arc::ptr_eq(client, self.1));
                }
            }
            std::thread::scope(|scope| {
                scope.spawn(|| client.write_loop());
                let _leave = Leave(&shared, &client);
                shared.read_loop(&client);
            });
        })?;
        let mut threads = lock(&self.threads);
        threads.retain(|thread| !thread.is_finished());
        threads.push(thread);
        Ok(())
    }
}

pub struct RpcServer {
    name: String,
    shared: Arc<Shared>,
    stop: Arc<Event>,
    listener: Mutex<Option<JoinHandle<()>>>,
}

impl RpcServer {
    pub fn new(name: &str) -> io::Result<Self> {
        let this = Self {
            name: name.into(),
            shared: Arc::default(),
            stop: Arc::new(Event::new()?),
            listener: Mutex::default(),
        };
        this.register("rpc.ping", |_| Ok(json!({ "pong": true })));
        let shared = Arc::downgrade(&this.shared);
        this.register("rpc.methods", move |_| {
            let Some(shared) = shared.upgrade() else { return Ok(json!([])) };
            let handlers = shared.handlers.read().unwrap_or_else(PoisonError::into_inner);
            Ok(handlers.keys().cloned().collect())
        });
        Ok(this)
    }

    /// Handlers run on the thread of the client's connection, several at once.
    pub fn register(&self, method: &str, handler: impl Fn(&Value) -> RpcResult + Send + Sync + 'static) {
        self.register_for(method, move |params, _| handler(params));
    }

    /// The handler gets to know who asks.
    pub fn register_for(
        &self,
        method: &str,
        handler: impl Fn(&Value, &Caller) -> RpcResult + Send + Sync + 'static,
    ) {
        let mut handlers = self.shared.handlers.write().unwrap_or_else(PoisonError::into_inner);
        handlers.insert(method.into(), Arc::new(handler));
    }

    /// Sends a notification to the clients which have subscribed.
    pub fn broadcast(&self, method: &str, params: &Value) {
        let clients: Vec<_> = lock(&self.shared.clients)
            .iter()
            .filter(|client| client.subscribed.load(Relaxed))
            .cloned()
            .collect();
        if clients.is_empty() {
            return;
        }
        let line = to_line(&json!({ "jsonrpc": "2.0", "method": method, "params": params }));
        for client in clients {
            client.send(line.clone());
        }
    }

    pub fn has_subscribers(&self) -> bool {
        lock(&self.shared.clients).iter().any(|client| client.subscribed.load(Relaxed))
    }

    pub fn start(&self) -> io::Result<()> {
        let security = SecurityDescriptor::from_sddl(SDDL)?;
        let (name, shared, stop) = (self.name.clone(), self.shared.clone(), self.stop.clone());
        let thread = std::thread::Builder::new().name("rpc listener".into()).spawn(move || {
            let mut failed = false;
            while !stop.wait(Duration::ZERO) {
                let result = Pipe::serve(&name, &security).and_then(|pipe| {
                    if pipe.accept(&stop).is_err() {
                        // stopped, or the client is gone already
                        return Ok(());
                    }
                    shared.serve(Arc::new(Client {
                        pipe,
                        subscribed: AtomicBool::new(false),
                        queue: Mutex::default(),
                        wake: Condvar::new(),
                    }))
                });
                let failed_before = std::mem::replace(&mut failed, result.is_err());
                if let Err(e) = result {
                    // (once: it's tried every second)
                    if !failed_before {
                        log::error!("rpc: can't open the pipe: {e}");
                    }
                    stop.wait(Duration::from_secs(1));
                }
            }
        })?;
        *lock(&self.listener) = Some(thread);
        Ok(())
    }

    pub fn stop(&self) {
        self.stop.set();
        if let Some(listener) = lock(&self.listener).take() {
            let _ = listener.join();
        }
        for client in lock(&self.shared.clients).iter() {
            client.close();
        }
        let threads = std::mem::take(&mut *lock(&self.shared.threads));
        for thread in threads {
            let _ = thread.join();
        }
    }
}

impl Drop for RpcServer {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{INVALID_PARAMS, RpcClient};
    use std::sync::mpsc;
    use std::time::Instant;

    fn start(name: &str) -> (RpcServer, String) {
        let name = format!("TaplineTest-{name}-{}", std::process::id());
        let server = RpcServer::new(&name).unwrap();
        server.register("add", |p| Ok(json!(p["a"].as_i64().unwrap_or(0) + p["b"].as_i64().unwrap_or(0))));
        server.register("fail", |_| Err(RpcError::invalid("nope")));
        server.start().unwrap();
        (server, name)
    }

    fn connect(name: &str) -> RpcClient {
        RpcClient::connect(name, Duration::from_secs(5), |_, _| {}).unwrap()
    }

    /// A connection without the client's logic, as soon as the server is there.
    fn connect_raw(name: &str) -> Pipe {
        let start = Instant::now();
        loop {
            match Pipe::connect(name) {
                Ok(pipe) => return pipe,
                Err(e) if start.elapsed() > Duration::from_secs(5) => panic!("{e}"),
                Err(_) => std::thread::sleep(Duration::from_millis(5)),
            }
        }
    }

    #[test]
    fn calls_and_errors() {
        let (server, name) = start("calls");
        let client = connect(&name);
        assert_eq!(client.call("add", json!({ "a": 2, "b": 3 })).unwrap(), 5);
        assert_eq!(client.call("rpc.ping", json!({})).unwrap()["pong"], true);
        assert_eq!(client.call("fail", json!({})), Err(RpcError::new(INVALID_PARAMS, "nope")));
        assert_eq!(client.call("missing", json!({})).unwrap_err().code, METHOD_NOT_FOUND);
        assert!(client.call("rpc.methods", json!({})).unwrap().as_array().unwrap().contains(&json!("add")));
        server.stop();
        assert!(client.call("rpc.ping", json!({})).is_err());
        assert!(!client.is_connected());
    }

    #[test]
    fn notifies_subscribers() {
        let (server, name) = start("events");
        let (tx, rx) = mpsc::channel();
        let client = RpcClient::connect(&name, Duration::from_secs(5), move |method, params| {
            let _ = tx.send((method.to_owned(), params));
        })
        .unwrap();
        server.broadcast("early", &json!(1));
        client.call("events.subscribe", json!({})).unwrap();
        assert!(server.has_subscribers());
        server.broadcast("meters", &json!({ "a": 1 }));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), ("meters".into(), json!({ "a": 1 })));
        client.call("events.subscribe", json!({ "on": false })).unwrap();
        assert!(!server.has_subscribers());
    }

    #[test]
    fn knows_who_asks() {
        let (server, name) = start("caller");
        let (tx, rx) = mpsc::channel();
        let callers = Arc::new(Mutex::new(Vec::new()));
        server.register_for("who", {
            let callers = callers.clone();
            move |_, caller| {
                let peer = caller.peer()?;
                lock(&callers).push(caller.clone());
                Ok(json!({ "sid": peer.sid, "process": peer.process }))
            }
        });
        let client = RpcClient::connect(&name, Duration::from_secs(5), move |method, params| {
            let _ = tx.send((method.to_owned(), params));
        })
        .unwrap();
        let who = client.call("who", json!({})).unwrap();
        assert_eq!(who["process"], std::process::id());
        assert!(who["sid"].as_str().unwrap().starts_with("S-1-5-"));
        // (it hasn't subscribed)
        let caller = lock(&callers)[0].clone();
        caller.notify("you", &json!(1));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), ("you".into(), json!(1)));
        assert!(caller.is_connected() && caller.is_same(&caller.clone()));
        drop(client);
        let end = Instant::now() + Duration::from_secs(5);
        while caller.is_connected() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!caller.is_connected());
    }

    #[test]
    fn a_client_that_stops_reading_blocks_nobody() {
        let (server, name) = start("slow");
        let hung = connect_raw(&name);
        hung.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"events.subscribe\"}\n").unwrap();
        while !server.has_subscribers() {
            std::thread::sleep(Duration::from_millis(5));
        }
        let start = Instant::now();
        let big = json!({ "text": "x".repeat(20000) });
        for _ in 0..6000 {
            server.broadcast("meters", &big);
        }
        assert!(start.elapsed() < Duration::from_secs(5));
        assert_eq!(connect(&name).call("rpc.ping", json!({})).unwrap()["pong"], true);
        server.stop();
    }

    #[test]
    fn survives_garbage() {
        let (server, name) = start("garbage");
        let pipe = connect_raw(&name);
        pipe.write_all(b"\r\n{nonsense\n[1,2]\n5\n{\"id\":null,\"method\":\"rpc.ping\"}\n").unwrap();
        let mut lines = Lines::default();
        let mut answers = Vec::new();
        while answers.len() < 3 {
            let mut data = [0; 1000];
            let n = pipe.read(&mut data).unwrap();
            lines.push(&data[..n]);
            answers.extend(std::iter::from_fn(|| lines.next()));
        }
        let codes: Vec<_> = answers
            .iter()
            .map(|line| {
                serde_json::from_slice::<Value>(line).unwrap()["error"]["code"].as_i64().unwrap() as i32
            })
            .collect();
        assert_eq!(codes, [PARSE_ERROR, METHOD_NOT_FOUND, METHOD_NOT_FOUND]);
        // a line without an end
        let result = (0..40).try_for_each(|_| pipe.write_all(&vec![b'x'; 64 * 1024]));
        assert!(result.is_err() || matches!(pipe.read(&mut [0; 10]), Ok(0) | Err(_)));
        drop(server);
    }
}
