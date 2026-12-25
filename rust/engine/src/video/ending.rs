//! Somebody at the PC has had enough of a mirrored screen, or of a video that was begun out of one. If only
//! the picture ended, the phone would go on mirroring, with its sound at the speakers. So its whole connection
//! ends from our side, as if the receiver had been switched off: that is what a phone takes for the end.

use super::log::Reporter;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering::*};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

/// A phone which is back within this time has probably come by itself.
const SOON: Duration = Duration::from_secs(5);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How it was ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum By {
    Window,
    /// there was no window, and OBS doesn't take the pictures any more
    Obs,
    /// "Stop video" in the popup of the tray icon
    App,
}

impl By {
    fn text(self) -> &'static str {
        match self {
            Self::Window => "the window was closed",
            Self::Obs => "there was no window, and OBS doesn't take it any more",
            Self::App => "\"Stop video\" in the app",
        }
    }
}

/// The connections of a receiver whose phones mirror their screens.
#[derive(Default)]
pub struct Mirrors {
    endings: Mutex<Vec<Weak<Ending>>>,
    /// whose mirroring was ended here last, and when
    last: Mutex<Option<(IpAddr, Instant)>>,
}

#[derive(Default)]
struct State {
    client: Option<IpAddr>,
    is_mirroring: bool,
    by: Option<By>,
}

/// The end of one connection.
#[derive(Default)]
pub struct Ending {
    /// the connection ends soon after this is set, when the current request is answered
    closing: Arc<AtomicBool>,
    state: Mutex<State>,
    mirrors: Arc<Mirrors>,
}

impl Ending {
    pub fn new(mirrors: Arc<Mirrors>) -> Arc<Self> {
        Arc::new(Self { mirrors, ..Self::default() })
    }

    pub fn closing(&self) -> Arc<AtomicBool> {
        self.closing.clone()
    }

    pub fn is_mirroring(&self) -> bool {
        lock(&self.state).is_mirroring
    }

    /// The phone begins a session, with its screen or without.
    pub fn begin(self: &Arc<Self>, client: IpAddr, is_mirroring: bool, reporter: &Reporter) {
        {
            let mut state = lock(&self.state);
            (state.client, state.is_mirroring) = (Some(client), is_mirroring);
        }
        let mut endings = lock(&self.mirrors.endings);
        endings.retain(|other| other.upgrade().is_some_and(|other| !Arc::ptr_eq(&other, self)));
        if is_mirroring {
            endings.push(Arc::downgrade(self));
        }
        drop(endings);
        let last = lock(&self.mirrors.last).take_if(|(other, _)| *other == client);
        if let Some((_, at)) = last.filter(|(_, at)| at.elapsed() < SOON) {
            reporter.tell(format!(
                "MIRRORING: the same phone is back {} ms after its mirroring was ended here, {}",
                at.elapsed().as_millis(),
                if is_mirroring { "and mirrors again" } else { "without its screen" }
            ));
        }
    }

    /// The phone doesn't mirror any more.
    pub fn mirroring_is_over(&self) {
        lock(&self.state).is_mirroring = false;
    }

    /// Its screen isn't wanted any more.
    pub fn end_screen(&self, by: By) {
        let client = {
            let mut state = lock(&self.state);
            state.by.get_or_insert(by);
            state.client
        };
        *lock(&self.mirrors.last) = client.map(|client| (client, Instant::now()));
        self.closing.store(true, Release);
    }

    /// Where the same phone mirrors (a video may have a connection of its own).
    fn others(&self) -> Vec<Arc<Self>> {
        let client = lock(&self.state).client;
        let mut others: Vec<_> = lock(&self.mirrors.endings).iter().filter_map(Weak::upgrade).collect();
        others.retain(|other| {
            let state = lock(&other.state);
            state.is_mirroring && client.is_some() && state.client == client
        });
        others
    }

    /// The phone mirrors, here or on another connection.
    pub fn has_mirroring(&self) -> bool {
        self.is_mirroring() || !self.others().is_empty()
    }

    /// A video of an app isn't wanted any more. A phone which mirrors would go back to its screen, and that would
    /// open the window again: this ends as well. Without mirroring the connection stays.
    pub fn end_video(&self, by: By) {
        if self.is_mirroring() {
            return self.end_screen(by);
        }
        for other in self.others() {
            other.end_screen(by);
        }
    }

    /// Somebody at the PC has ended it.
    pub fn by(&self) -> Option<By> {
        lock(&self.state).by
    }

    /// One line for the log, when everything is closed.
    pub fn tell(&self, closed: &[&str], reporter: &Reporter) {
        if let Some(by) = self.by() {
            reporter.tell(format!("MIRRORING: ended here: {}. Closed: {}", by.text(), closed.join(", ")));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::log::tests::test_log;
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn ends_the_mirroring_of_a_phone() {
        let (log, written) = test_log();
        let reporter = Reporter::new(log, "test", 1);
        let mirrors = Arc::<Mirrors>::default();
        let [phone, other] = [1, 2].map(|n| IpAddr::V4(Ipv4Addr::new(10, 0, 0, n)));
        let connection = |client, is_mirroring| {
            let ending = Ending::new(mirrors.clone());
            ending.begin(client, is_mirroring, &reporter);
            ending
        };
        let is_closing = |ending: &Ending| ending.closing().load(Acquire);
        let (screen, music) = (connection(phone, true), connection(phone, false));
        let (video, stranger) = (connection(phone, false), connection(other, true));
        // a video on a connection of its own, of a phone that mirrors
        assert!(screen.has_mirroring() && video.has_mirroring());
        video.end_video(By::App);
        assert_eq!(
            [&screen, &music, &video, &stranger].map(|one| is_closing(one)),
            [true, false, false, false]
        );
        assert_eq!((screen.by(), video.by()), (Some(By::App), None));
        // (who was first counts)
        screen.end_screen(By::Window);
        assert_eq!(screen.by(), Some(By::App));
        screen.tell(&["picture", "sound"], &reporter);
        assert!(
            written.text().contains("\"Stop video\" in the app. Closed: picture, sound"),
            "{}",
            written.text()
        );
        // somebody else doesn't count as being back, and it's told once
        drop(screen);
        connection(other, true);
        assert!(!written.text().contains("is back"));
        let again = connection(phone, true);
        connection(phone, true);
        assert_eq!(written.text().matches("is back").count(), 1);
        assert!(!is_closing(&again));
        // the video of a phone that doesn't mirror (any more)
        again.mirroring_is_over();
        again.end_video(By::Window);
        assert!(!again.has_mirroring() && stranger.has_mirroring());
        assert!(!is_closing(&again) && !is_closing(&stranger));
        stranger.end_video(By::Obs);
        assert!(is_closing(&stranger));
    }
}
