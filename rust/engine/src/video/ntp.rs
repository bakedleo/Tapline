//! The clock of old senders: the receiver asks for the time, every 3 seconds. The answers are only checked
//! here. (The format is the one in UxPlay's raop_ntp.c and RustPlay's ntp.rs.)

use super::log::Reporter;
use crate::net::{BoundPort, UdpEndpoint};
use std::io;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::*};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MESSAGE_LEN: usize = 32;
/// from 1900 to 1970
const EPOCH_SECONDS: u64 = 2_208_988_800;

/// Seconds since 1900 and a fraction of 32 bits.
fn now() -> u64 {
    let time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let fraction = (u64::from(time.subsec_nanos()) << 32) / 1_000_000_000;
    (time.as_secs() + EPOCH_SECONDS) << 32 | fraction
}

fn request(time: u64) -> [u8; MESSAGE_LEN] {
    let mut message = [0; MESSAGE_LEN];
    message[..4].copy_from_slice(&[0x80, 0xD2, 0, 7]);
    message[24..].copy_from_slice(&time.to_be_bytes());
    message
}

/// The way there and back in milliseconds.
pub fn parse_reply(data: &[u8], now: u64) -> Option<f64> {
    let message = data.first_chunk::<MESSAGE_LEN>()?;
    if message[0] >> 6 != 2 || message[1] & 0x7F != 0x53 {
        return None;
    }
    let time = |at: usize| u64::from_be_bytes(std::array::from_fn(|i| message[at + i]));
    let between = |from: u64, to: u64| to.wrapping_sub(from) as i64 as f64 / 4_294_967_296. * 1000.;
    Some(between(time(8), now) - between(time(16), time(24)))
}

pub struct NtpClient {
    endpoint: UdpEndpoint,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl NtpClient {
    pub fn start(client: IpAddr, timing_port: u16, reporter: Reporter) -> io::Result<Self> {
        let port = BoundPort::new(client)?;
        let sender = port.sender();
        let mut answers = 0u32;
        let endpoint = port.receive("video test clock", move |data| {
            if let Some(delay) = parse_reply(data, now()) {
                answers = answers.saturating_add(1);
                if answers == 1 {
                    reporter.say(format!("the sender's NTP clock answers (after {delay:.1} ms)"));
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
        Ok(Self { endpoint, stop, thread: Some(thread) })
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
    fn replies() {
        let (sent, second) = (now(), 1u64 << 32);
        let mut reply = request(sent + 1000 * second + second / 100);
        reply[1] = 0xD3;
        reply[8..16].copy_from_slice(&sent.to_be_bytes());
        reply[16..24].copy_from_slice(&(sent + 1000 * second).to_be_bytes());
        // 30 ms, 10 of them at the sender
        let delay = parse_reply(&reply, sent + second * 3 / 100).unwrap();
        assert!((delay - 20.).abs() < 0.01, "{delay}");
        assert_eq!(parse_reply(&request(0), 0), None);
        fuzz(2000, |random| {
            parse_reply(&random.damaged(&reply), random.next());
        });
    }
}
