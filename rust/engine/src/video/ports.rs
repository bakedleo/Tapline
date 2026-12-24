//! A TCP port which the sender connects to, served by a thread of its own; and a UDP port which counts.

use super::log::Reporter;
use crate::net::{BoundPort, UdpEndpoint, any_address, is_same_peer};
use std::io::{self, Read};
use std::net::{IpAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::*};
use std::thread::JoinHandle;
use std::time::Duration;

const POLL_INTERVAL: Duration = Duration::from_millis(50);
const READ_INTERVAL: Duration = Duration::from_millis(200);

pub struct TcpPort {
    port: u16,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl TcpPort {
    /// `serve` gets one connection of the sender at a time, and has to return when the flag is set.
    pub fn open(
        client: IpAddr,
        name: &str,
        mut serve: impl FnMut(TcpStream, &AtomicBool) + Send + 'static,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind((any_address(client), 0))?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let stop = Arc::new(AtomicBool::new(false));
        let thread = std::thread::Builder::new().name(name.into()).spawn({
            let stop = stop.clone();
            move || {
                while !stop.load(Acquire) {
                    match listener.accept() {
                        Ok((stream, from)) if is_same_peer(client, from.ip()) => {
                            let ready = stream.set_nonblocking(false);
                            if ready.and_then(|()| stream.set_read_timeout(Some(READ_INTERVAL))).is_ok() {
                                serve(stream, &stop);
                            }
                        }
                        // (anybody else)
                        Ok(_) => {}
                        Err(_) => std::thread::park_timeout(POLL_INTERVAL),
                    }
                }
            }
        })?;
        Ok(Self { port, stop, thread: Some(thread) })
    }

    /// Takes a connection and whatever comes on it.
    pub fn sink(client: IpAddr, reporter: Reporter) -> io::Result<Self> {
        Self::open(client, "video test events", move |mut stream, stop| {
            reporter.say("the sender has connected to the event port");
            let mut data = [0; 1024];
            let mut size = 0u64;
            while let Ok(n @ 1..) = read_some(&mut stream, &mut data, stop) {
                size += n as u64;
            }
            reporter.say(format!("the event connection is over, {size} bytes came on it"));
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for TcpPort {
    fn drop(&mut self) {
        self.stop.store(true, Release);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

/// Waits for data. 0: the end of the connection, or it has to stop.
pub fn read_some(stream: &mut TcpStream, data: &mut [u8], stop: &AtomicBool) -> io::Result<usize> {
    loop {
        if stop.load(Acquire) {
            return Ok(0);
        }
        match stream.read(data) {
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            result => return result,
        }
    }
}

/// Appends `size` bytes. The memory grows with what comes, not with what was promised.
pub fn read_exactly(
    stream: &mut TcpStream,
    out: &mut Vec<u8>,
    size: usize,
    stop: &AtomicBool,
) -> io::Result<()> {
    let mut data = [0; 16 * 1024];
    let mut left = size;
    while left > 0 {
        let part = left.min(data.len());
        match read_some(stream, &mut data[..part], stop)? {
            0 => return Err(io::ErrorKind::UnexpectedEof.into()),
            n => {
                out.extend_from_slice(&data[..n]);
                left -= n;
            }
        }
    }
    Ok(())
}

/// Counts the packets, and tells at the end how many there were.
pub struct CountingPort(UdpEndpoint);

impl CountingPort {
    pub fn open(client: IpAddr, reporter: Reporter, name: &'static str) -> io::Result<Self> {
        struct Count {
            reporter: Reporter,
            name: &'static str,
            packets: u64,
            bytes: u64,
        }
        impl Drop for Count {
            fn drop(&mut self) {
                self.reporter
                    .say(format!("{}: {} packets, {} bytes in all", self.name, self.packets, self.bytes));
            }
        }
        let mut count = Count { reporter, name, packets: 0, bytes: 0 };
        let endpoint = BoundPort::new(client)?.receive("video test audio", move |data| {
            // (the byte which wakes the thread at the end isn't one)
            if data.len() < 4 {
                return;
            }
            count.packets += 1;
            count.bytes += data.len() as u64;
            if count.packets == 1 {
                let kind = data[1] & 0x7F;
                count
                    .reporter
                    .say(format!("{name}: the first packet, {} bytes, RTP type {kind}", data.len()));
            }
        })?;
        Ok(Self(endpoint))
    }

    pub fn port(&self) -> u16 {
        self.0.port()
    }
}
