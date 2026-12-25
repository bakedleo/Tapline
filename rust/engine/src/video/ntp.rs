//! The clock of old senders: the receiver asks for the time, every 3 seconds, and knows from the
//! answers which local time belongs to one of the sender. (The format is the one in UxPlay's raop_ntp.c and RustPlay's ntp.rs.)

use super::log::Reporter;
use crate::clock::{NS_PER_SECOND, local_time_ns};
use crate::net::{BoundPort, UdpEndpoint};
use std::collections::VecDeque;
use std::io;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering::*};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MESSAGE_LEN: usize = 32;
/// from 1900 to 1970
const EPOCH_SECONDS: u64 = 2_208_988_800;

/// A time further away than this isn't meant.
const MAX_DISTANCE: i64 = 3600 << 32;
/// The best of so many answers counts.
const MAX_ANSWERS: usize = 8;

/// Seconds and a fraction of 32 bits.
fn from_ns(ns: u128) -> u64 {
    let second = NS_PER_SECOND as u128;
    ((ns / second) as u64) << 32 | (((ns % second) << 32) / second) as u64
}

fn to_ns(time: i64) -> i64 {
    ((i128::from(time) * i128::from(NS_PER_SECOND)) >> 32) as i64
}

/// Seconds since 1900. It goes on with the clock of the engine, also when somebody sets that of the PC.
fn now() -> u64 {
    static START: OnceLock<(u128, i64)> = OnceLock::new();
    let (start, local) = *START.get_or_init(|| {
        let time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        (time.as_nanos(), local_time_ns())
    });
    let ns = start + (local_time_ns() - local).max(0) as u128;
    from_ns(ns).wrapping_add(EPOCH_SECONDS << 32)
}

/// What the answers tell about the clock of the sender.
#[derive(Default)]
pub struct SenderTime {
    /// (the way there and back, what the sender's clock is ahead)
    answers: Mutex<VecDeque<(i64, i64)>>,
}

impl SenderTime {
    fn lock(&self) -> MutexGuard<'_, VecDeque<(i64, i64)>> {
        self.answers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn add(&self, reply: Reply) {
        let mut answers = self.lock();
        if answers.len() >= MAX_ANSWERS {
            answers.pop_front();
        }
        answers.push_back((reply.delay, reply.ahead));
    }

    pub fn is_known(&self) -> bool {
        !self.lock().is_empty()
    }

    /// The local time (see [`local_time_ns`]) of one of the sender. iPhones count from 1900 or from 1970,
    /// depending on the packet.
    pub fn to_local(&self, time: u64) -> Option<i64> {
        let (_, ahead) = self.lock().iter().min().copied()?;
        let (now, local) = (now(), local_time_ns());
        let distances = [0, EPOCH_SECONDS << 32]
            .map(|epoch: u64| time.wrapping_add(epoch).wrapping_sub(ahead as u64).wrapping_sub(now) as i64);
        let nearest = distances.into_iter().min_by_key(|distance| distance.unsigned_abs())?;
        (nearest.unsigned_abs() < MAX_DISTANCE as u64).then(|| local + to_ns(nearest))
    }
}

#[cfg(test)]
impl SenderTime {
    /// The clock of a sender with the time of this PC.
    pub fn of_this_pc() -> Self {
        let time = Self::default();
        time.add(Reply { delay: 1, ahead: 0 });
        time
    }

    /// What such a sender calls this local time.
    pub fn name_of(local_ns: i64) -> u64 {
        let distance = i128::from(local_ns - local_time_ns()) << 32;
        now().wrapping_add((distance / i128::from(NS_PER_SECOND)) as u64)
    }
}

fn request(time: u64) -> [u8; MESSAGE_LEN] {
    let mut message = [0; MESSAGE_LEN];
    message[..4].copy_from_slice(&[0x80, 0xD2, 0, 7]);
    message[24..].copy_from_slice(&time.to_be_bytes());
    message
}

/// In seconds with a fraction of 32 bits.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Reply {
    /// the way there and back
    delay: i64,
    /// the clock of the sender
    ahead: i64,
}

pub fn parse_reply(data: &[u8], now: u64) -> Option<Reply> {
    let message = data.first_chunk::<MESSAGE_LEN>()?;
    if message[0] >> 6 != 2 || message[1] & 0x7F != 0x53 {
        return None;
    }
    let time = |at: usize| u64::from_be_bytes(std::array::from_fn(|i| message[at + i]));
    let between = |from: u64, to: u64| to.wrapping_sub(from) as i64;
    let (there, back) = (between(time(8), time(16)), between(now, time(24)));
    // (the way there takes as long as the one back)
    Some(Reply {
        delay: between(time(8), now).wrapping_sub(between(time(16), time(24))),
        ahead: there.wrapping_add(back.wrapping_sub(there) / 2),
    })
}

pub struct NtpClient {
    endpoint: UdpEndpoint,
    time: Arc<SenderTime>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl NtpClient {
    pub fn start(client: IpAddr, timing_port: u16, reporter: Reporter) -> io::Result<Self> {
        let port = BoundPort::new(client)?;
        let sender = port.sender();
        let time = Arc::new(SenderTime::default());
        let endpoint = port.receive("video test clock", {
            let time = time.clone();
            move |data| {
                if let Some(reply) = parse_reply(data, now()).filter(|reply| reply.delay >= 0) {
                    if !time.is_known() {
                        let delay = to_ns(reply.delay) as f64 / 1e6;
                        reporter.say(format!("the sender's NTP clock answers (after {delay:.1} ms)"));
                    }
                    time.add(reply);
                }
            }
        })?;
        let stop = Arc::new(AtomicBool::new(false));
        let thread = std::thread::Builder::new().name("video test clock".into()).spawn({
            let stop = stop.clone();
            move || {
                let mut sent = 0;
                while !stop.load(Acquire) {
                    sender.send(&request(now()), timing_port);
                    sent += 1;
                    std::thread::park_timeout(Duration::from_millis(if sent < 8 { 250 } else { 3000 }));
                }
            }
        })?;
        Ok(Self { endpoint, time, stop, thread: Some(thread) })
    }

    pub fn time(&self) -> Arc<SenderTime> {
        self.time.clone()
    }

    pub fn port(&self) -> u16 {
        self.endpoint.port()
    }
}

impl Drop for NtpClient {
    fn drop(&mut self) {
        self.stop.store(true, Release);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fuzz::fuzz;

    #[test]
    fn finds_the_local_time() {
        let time = SenderTime::default();
        assert_eq!(time.to_local(now()), None);
        // the time since its start, as an iPhone has it
        let ahead = (5000u64 << 32).wrapping_sub(now()) as i64;
        time.add(Reply { delay: 900, ahead: ahead + 777_777_777 });
        time.add(Reply { delay: 5, ahead });
        for epoch in [0, EPOCH_SECONDS << 32] {
            let phone = now().wrapping_add(ahead as u64).wrapping_sub(epoch);
            let distance = time.to_local(phone + (2 << 32)).unwrap() - local_time_ns();
            assert!((1_900_000_000..=2_000_000_000).contains(&distance), "{distance}");
        }
        assert_eq!(time.to_local(now().wrapping_add(1 << 60)), None);
    }

    #[test]
    fn replies() {
        let (sent, second) = (now(), 1u64 << 32);
        let mut reply = request(sent + 1000 * second + second / 100);
        reply[1] = 0xD3;
        reply[8..16].copy_from_slice(&sent.to_be_bytes());
        reply[16..24].copy_from_slice(&(sent + 1000 * second).to_be_bytes());
        // 30 ms, 10 of them at the sender
        let answer = parse_reply(&reply, sent + second * 3 / 100).unwrap();
        assert!((to_ns(answer.delay) - 20_000_000).abs() < 10, "{answer:?}");
        let ahead = to_ns(answer.ahead);
        assert!((ahead - 999_990_000_000).abs() < 10, "{ahead}");
        assert_eq!(parse_reply(&request(0), 0), None);
        fuzz(2000, |random| {
            let time = SenderTime::default();
            time.add(Reply { delay: random.next() as i64, ahead: random.next() as i64 });
            if let Some(reply) = parse_reply(&random.damaged(&reply), random.next()) {
                time.add(reply);
            }
            time.to_local(random.next());
        });
    }
}
