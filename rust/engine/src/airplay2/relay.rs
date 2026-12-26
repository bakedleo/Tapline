//! Other Apple devices see what plays and control it, as they do with an AirPort Express.
//!
//! Such a device ("controller") opens a connection for remote control only. Its MediaRemote messages come
//! as POST /command on that connection, and go on to the sender that plays, on the sender's event channel.
//! The answers and news of the sender come as POST /command on its own connection, with the number of the
//! stream we gave the controller, and go on to the controller's event channel. What the messages say
//! doesn't matter here: the sender knows the song, and does what the controller asks for.

use super::events::{CurrentChannel, current};
use super::handler::create_uuid;
use super::plist::Plist;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::*};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Streams of all controllers together.
const MAX_ROUTES: usize = 16;
/// What may wait for a device that takes it slowly.
const MAX_WAITING_MESSAGES: usize = 256;
const MAX_WAITING_BYTES: usize = 32 * 1024 * 1024;
/// The kind of session an AirPort Express asks a sender for.
const SESSION_TYPE: &str = "1910A70F-DBC0-4242-AF95-115DB30604E1";

struct Message {
    /// 0: for none
    stream: u32,
    command: Plist,
    size: usize,
}

/// Sends messages on an event channel, one after the other. The thread that hands them over never waits:
/// the requests of the sender that plays must not depend on another device.
#[derive(Clone)]
struct Outbox {
    queue: SyncSender<Message>,
    waiting: Arc<AtomicUsize>,
}

impl Outbox {
    /// `on_failure`: a message wasn't taken. Ends when the last copy is dropped.
    fn new(channel: CurrentChannel, on_failure: impl Fn() + Send + 'static) -> io::Result<Self> {
        let (queue, messages) = sync_channel::<Message>(MAX_WAITING_MESSAGES);
        let waiting = Arc::new(AtomicUsize::new(0));
        let still_waiting = waiting.clone();
        std::thread::Builder::new().name("airplay2 relay".into()).spawn(move || {
            for message in messages {
                let sent = current(&channel).is_some_and(|c| c.post_to(message.stream, &message.command));
                still_waiting.fetch_sub(message.size, AcqRel);
                if !sent {
                    on_failure();
                }
            }
        })?;
        Ok(Self { queue, waiting })
    }

    /// False: too much is waiting already.
    fn send(&self, stream: u32, command: Plist, size: usize) -> bool {
        if self.waiting.fetch_add(size, AcqRel) + size <= MAX_WAITING_BYTES
            && self.queue.try_send(Message { stream, command, size }).is_ok()
        {
            return true;
        }
        self.waiting.fetch_sub(size, AcqRel);
        false
    }
}

/// The side of a connection that is there for remote control only.
pub struct Controller {
    outbox: Outbox,
    streams: u32,
    closing: Arc<AtomicBool>,
}

impl Controller {
    /// `closing` is set when the connection should end: the controller doesn't answer, or the sender it
    /// has talked to is gone. It comes back when something plays.
    pub fn new(channel: CurrentChannel, closing: Arc<AtomicBool>) -> io::Result<Self> {
        let failed = closing.clone();
        let outbox = Outbox::new(channel, move || {
            if !failed.swap(true, AcqRel) {
                log::debug!("AirPlay2: a controller doesn't take a message any more");
            }
        })?;
        Ok(Self { outbox, streams: 0, closing })
    }

    /// The number of another stream of the controller.
    pub fn add_stream(&mut self) -> u32 {
        self.streams += 1;
        self.streams
    }
}

struct Route {
    /// the connection of the controller, and its number of the stream
    connection: u64,
    stream: u32,
    /// the number of the stream on the connection of the sender
    sender_stream: u32,
    outbox: Outbox,
    closing: Arc<AtomicBool>,
}

struct Sender {
    connection: u64,
    outbox: Outbox,
}

#[derive(Default)]
struct State {
    sender: Option<Sender>,
    routes: Vec<Route>,
    last_stream: u32,
}

#[derive(Default)]
pub struct Relay {
    state: Mutex<State>,
}

impl Relay {
    /// `last_stream`: the numbers up to it are used by others on the connection of the sender.
    pub fn after(last_stream: u32) -> Self {
        Self { state: Mutex::new(State { last_stream, ..State::default() }) }
    }
}

/// The messages in a /command request.
fn messages(body: &[u8]) -> Option<Vec<u8>> {
    let body = Plist::from_binary(body)?;
    Some(body.get("params").get("data").as_data().to_vec()).filter(|data| !data.is_empty())
}

fn command(messages: Vec<u8>) -> Plist {
    Plist::dict([("params", Plist::dict([("data", messages.into())]))])
}

impl State {
    fn close_controllers(&mut self) {
        for route in self.routes.drain(..) {
            route.closing.store(true, Release);
        }
    }
}

impl Relay {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The sender that plays, if it takes part. The sessions of the controllers are with the one before.
    pub fn set_sender(&self, sender: Option<(u64, CurrentChannel)>) {
        let mut state = self.lock();
        if state.sender.as_ref().map(|s| s.connection) == sender.as_ref().map(|(id, _)| *id) {
            return;
        }
        state.close_controllers();
        state.sender = sender.and_then(|(connection, channel)| {
            // (a sender that refuses a message goes on playing)
            let outbox =
                Outbox::new(channel, || log::debug!("AirPlay2: the sender refused a relayed message"));
            Some(Sender { connection, outbox: outbox.ok()? })
        });
    }

    pub fn has_sender(&self) -> bool {
        self.lock().sender.is_some()
    }

    pub fn is_sender(&self, connection: u64) -> bool {
        self.lock().sender.as_ref().is_some_and(|sender| sender.connection == connection)
    }

    /// A request of a controller, on one of its streams.
    pub fn from_controller(&self, connection: u64, controller: &Controller, stream: u32, body: &[u8]) {
        // (without a body it only shows that it's still there)
        let Some(messages) = messages(body) else { return };
        let mut state = self.lock();
        let State { sender, routes, last_stream } = &mut *state;
        let Some(sender) = sender else {
            controller.closing.store(true, Release);
            return;
        };
        let known = routes.iter().find(|route| route.connection == connection && route.stream == stream);
        let sender_stream = if let Some(route) = known {
            route.sender_stream
        } else {
            if routes.len() >= MAX_ROUTES {
                log::warn!("AirPlay2: too many devices want to control the sender");
                controller.closing.store(true, Release);
                return;
            }
            *last_stream += 1;
            // (the typo is Apple's)
            let create = Plist::dict([
                ("type", "remoteConrolSessionCreate".into()),
                ("streamID", u64::from(*last_stream).into()),
                ("clientTypeUUID", SESSION_TYPE.into()),
                ("clientUUID", create_uuid().into()),
            ]);
            log::info!("AirPlay2: another device sees and controls what plays (stream {last_stream})");
            sender.outbox.send(0, create, 0);
            routes.push(Route {
                connection,
                stream,
                sender_stream: *last_stream,
                outbox: controller.outbox.clone(),
                closing: controller.closing.clone(),
            });
            *last_stream
        };
        let size = messages.len();
        if !sender.outbox.send(sender_stream, command(messages), size) {
            controller.closing.store(true, Release);
        }
    }

    /// A request of the sender with the number of a stream.
    pub fn from_sender(&self, sender_stream: u32, body: &[u8]) {
        let Some(messages) = messages(body) else { return };
        let mut state = self.lock();
        let Some(at) = state.routes.iter().position(|route| route.sender_stream == sender_stream) else {
            return;
        };
        let route = &state.routes[at];
        let size = messages.len();
        if !route.outbox.send(route.stream, command(messages), size) {
            route.closing.store(true, Release);
            state.routes.swap_remove(at);
        }
    }

    /// A stream of a controller has ended; None: all of them.
    pub fn end_stream(&self, connection: u64, stream: Option<u32>) {
        self.lock()
            .routes
            .retain(|route| route.connection != connection || stream.is_some_and(|s| s != route.stream));
    }
}
