//! The connection to the service: one thread, which connects again by itself. Answers and
//! notifications come on the thread of the user interface.

use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};
use tapline_ipc::{PIPE_NAME, RpcClient};

pub enum Event {
    Connected(bool),
    Notification(String, Value),
}

type Answer = Result<Value, String>;

struct Call {
    id: u64,
    method: String,
    params: Value,
}

pub struct Client {
    calls: Sender<Call>,
    next: RefCell<u64>,
}

thread_local! {
    /// What the callers wait for; only on the thread of the user interface.
    static WAITING: RefCell<HashMap<u64, Box<dyn FnOnce(Answer)>>> = RefCell::default();
}

const NOT_RUNNING: &str = "The Tapline service is not running.";
const RETRY: Duration = Duration::from_millis(1500);

fn answer(id: u64, result: Answer) {
    // (the event loop may be gone, when the app ends)
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(done) = WAITING.with_borrow_mut(|waiting| waiting.remove(&id)) {
            done(result);
        }
    });
}

fn run(calls: &Receiver<Call>, on_event: Arc<dyn Fn(Event) + Send + Sync>) {
    loop {
        let events = on_event.clone();
        let client = RpcClient::connect(PIPE_NAME, Duration::ZERO, move |method, params| {
            events(Event::Notification(method.into(), params));
        });
        if let Ok(client) = client
            && client.call("events.subscribe", json!({ "on": true })).is_ok()
        {
            on_event(Event::Connected(true));
            while client.is_connected() {
                match calls.recv_timeout(Duration::from_millis(250)) {
                    Ok(call) => {
                        answer(call.id, client.call(&call.method, call.params).map_err(|e| e.message))
                    }
                    Err(e) if e == std::sync::mpsc::RecvTimeoutError::Disconnected => return,
                    Err(_) => {}
                }
            }
            on_event(Event::Connected(false));
        }
        let again = Instant::now() + RETRY;
        while let Some(rest) = again.checked_duration_since(Instant::now()) {
            match calls.recv_timeout(rest) {
                Ok(call) => answer(call.id, Err(NOT_RUNNING.into())),
                Err(e) if e == std::sync::mpsc::RecvTimeoutError::Disconnected => return,
                Err(_) => {}
            }
        }
    }
}

impl Client {
    /// `on_event` is called on the thread of the user interface.
    pub fn start(on_event: impl Fn(Event) + Send + Sync + Copy + 'static) -> Self {
        let (calls, receiver) = channel();
        std::thread::spawn(move || {
            run(
                &receiver,
                Arc::new(move |event| {
                    let _ = slint::invoke_from_event_loop(move || on_event(event));
                }),
            );
        });
        Self { calls, next: RefCell::new(0) }
    }

    /// The calls are made one after the other.
    pub fn call(&self, method: &str, params: Value, done: impl FnOnce(Answer) + 'static) {
        let id = {
            let mut next = self.next.borrow_mut();
            *next += 1;
            *next
        };
        WAITING.with_borrow_mut(|waiting| waiting.insert(id, Box::new(done)));
        let _ = self.calls.send(Call { id, method: method.into(), params });
    }
}
