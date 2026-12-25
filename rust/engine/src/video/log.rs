//! The log of what senders do with screens and videos: one line for each thing that happened, for people. What it is given has to
//! be free of names, ids and keys already, see [`super::describe`].

use std::io::Write;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

/// Gets who and what.
pub type Writer = Box<dyn Fn(&str, &str) + Send + Sync>;

/// A sender which goes wild doesn't fill the disk.
const MAX_SIZE: usize = 20 * 1024 * 1024;
const MAX_LINE: usize = 4000;

struct State {
    out: Box<dyn Write + Send>,
    size: usize,
}

enum Place {
    /// a file of its own, with the time since the start
    File(Instant, Mutex<State>),
    /// to somebody who does something with who and what
    Other(Writer),
}

pub struct TestLog(Place);

impl TestLog {
    pub fn new(out: Box<dyn Write + Send>) -> Arc<Self> {
        Arc::new(Self(Place::File(Instant::now(), Mutex::new(State { out, size: 0 }))))
    }

    pub fn to(other: Writer) -> Arc<Self> {
        Arc::new(Self(Place::Other(other)))
    }

    /// Into the log of the program.
    pub fn with_others() -> Arc<Self> {
        Self::to(Box::new(|who, text| {
            if text.contains("PROBLEM") { log::warn!("{who}: {text}") } else { log::info!("{who}: {text}") }
        }))
    }

    pub fn line(&self, who: &str, text: &str) {
        let mut text: String =
            text.chars().take(MAX_LINE + 1).map(|c| if c.is_control() { ' ' } else { c }).collect();
        if text.chars().count() > MAX_LINE {
            text.pop();
            text.push('…');
        }
        let (start, state) = match &self.0 {
            Place::File(start, state) => (start, state),
            Place::Other(other) => return other(who, &text),
        };
        let time = start.elapsed().as_secs_f64();
        let line = format!("{time:9.3}  {who:<20}  {text}\r\n");
        let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.size > MAX_SIZE {
            return;
        }
        state.size += line.len();
        let end = if state.size > MAX_SIZE { "The log is full: it ends here.\r\n" } else { "" };
        // (there is no place to report an error)
        let _ = state.out.write_all(line.as_bytes());
        let _ = state.out.write_all(end.as_bytes());
        let _ = state.out.flush();
    }
}

/// Writes for one connection of a receiver.
#[derive(Clone)]
pub struct Reporter {
    log: Arc<TestLog>,
    who: String,
}

impl Reporter {
    pub fn new(log: Arc<TestLog>, receiver: &str, connection: u64) -> Self {
        Self { log, who: format!("{receiver} #{connection}") }
    }

    pub fn say(&self, text: impl AsRef<str>) {
        self.log.line(&self.who, text.as_ref());
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// What was written, for tests.
    #[derive(Clone, Default)]
    pub struct Written(Arc<Mutex<Vec<u8>>>);

    impl Written {
        pub fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    impl Write for Written {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    pub fn test_log() -> (Arc<TestLog>, Written) {
        let written = Written::default();
        (TestLog::new(Box::new(written.clone())), written)
    }

    #[test]
    fn one_line_each_and_an_end() {
        let (log, written) = test_log();
        let reporter = Reporter::new(log, "Test", 3);
        reporter.say("a\r\nb");
        assert!(written.text().ends_with("Test #3               a  b\r\n"), "{}", written.text());
        for _ in 0..6000 {
            reporter.say("x".repeat(5000));
        }
        let text = written.text();
        assert!(text.len() < MAX_SIZE + 2 * MAX_LINE && text.ends_with("ends here.\r\n"));
    }
}
