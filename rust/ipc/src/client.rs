//! The app's side.

use crate::pipe::{Lines, Pipe};
use crate::{FAILED, RpcError};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering::*};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const CALL_TIMEOUT: Duration = Duration::from_secs(30);

type Answers = HashMap<i64, Sender<Result<Value, RpcError>>>;

struct Shared {
    pipe: Pipe,
    waiting: Mutex<Answers>,
    connected: AtomicBool,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn disconnected() -> RpcError {
    RpcError::new(FAILED, "the Tapline service closed the connection")
}

impl Shared {
    fn on_line(&self, line: &[u8], on_event: &dyn Fn(&str, Value)) {
        let Ok(mut message) = serde_json::from_slice::<Value>(line) else { return };
        if let Some(method) = message["method"].as_str().map(str::to_owned) {
            on_event(&method, message["params"].take());
            return;
        }
        let Some(answer) = message["id"].as_i64().and_then(|id| lock(&self.waiting).remove(&id)) else {
            return;
        };
        let result = match message.get("error") {
            Some(error) => Err(RpcError::new(
                error["code"].as_i64().and_then(|code| code.try_into().ok()).unwrap_or(FAILED),
                error["message"].as_str().unwrap_or("error"),
            )),
            None => Ok(message["result"].take()),
        };
        // (the caller may have given up)
        let _ = answer.send(result);
    }
}

/// A connection to the service. Calls may come from several threads.
pub struct RpcClient {
    shared: Arc<Shared>,
    write: Mutex<()>,
    next_id: AtomicI64,
    reader: Option<JoinHandle<()>>,
}

impl RpcClient {
    /// Waits up to `timeout` for the service to be there. `on_event` gets the notifications (see
    /// "events.subscribe") on the reading thread: it must not call the service from there.
    pub fn connect(
        name: &str,
        timeout: Duration,
        on_event: impl Fn(&str, Value) + Send + 'static,
    ) -> io::Result<Self> {
        let deadline = Instant::now() + timeout;
        let pipe = loop {
            match Pipe::connect(name) {
                Ok(pipe) => break pipe,
                // not there yet, or all instances are taken for a moment
                Err(e) if Instant::now() >= deadline => return Err(e),
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        };
        let shared = Arc::new(Shared { pipe, waiting: Mutex::default(), connected: AtomicBool::new(true) });
        let reader = std::thread::Builder::new().name("rpc reader".into()).spawn({
            let shared = shared.clone();
            move || {
                let mut lines = Lines::default();
                let mut data = vec![0; 64 * 1024];
                while let Ok(n @ 1..) = shared.pipe.read(&mut data) {
                    lines.push(&data[..n]);
                    while let Some(line) = lines.next() {
                        shared.on_line(&line, &on_event);
                    }
                    if lines.is_too_long() {
                        break;
                    }
                }
                let mut waiting = lock(&shared.waiting);
                shared.connected.store(false, Release);
                // (the callers notice that their channels are gone)
                waiting.clear();
            }
        })?;
        Ok(Self { shared, write: Mutex::default(), next_id: AtomicI64::new(1), reader: Some(reader) })
    }

    pub fn is_connected(&self) -> bool {
        self.shared.connected.load(Acquire)
    }

    pub fn call(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        let id = self.next_id.fetch_add(1, Relaxed);
        let (tx, rx) = channel();
        {
            let mut waiting = lock(&self.shared.waiting);
            if !self.is_connected() {
                return Err(disconnected());
            }
            waiting.insert(id, tx);
        }
        let mut line = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }).to_string();
        line.push('\n');
        {
            let _one_at_a_time = lock(&self.write);
            self.shared.pipe.write_all(line.as_bytes()).map_err(|_| disconnected())?;
        }
        rx.recv_timeout(CALL_TIMEOUT).unwrap_or_else(|e| {
            lock(&self.shared.waiting).remove(&id);
            Err(match e {
                RecvTimeoutError::Timeout => RpcError::new(FAILED, "the Tapline service doesn't answer"),
                RecvTimeoutError::Disconnected => disconnected(),
            })
        })
    }
}

impl Drop for RpcClient {
    fn drop(&mut self) {
        self.shared.pipe.close();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}
