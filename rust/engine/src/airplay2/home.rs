//! The Apple Home a receiver belongs to: the devices ("controllers") which manage it.
//!
//! The Home app adds a speaker with /pair-add on a connection with a transient pairing, or with a full
//! pair-setup. The first controller is an administrator; from then on only administrators, whose
//! signature pair-verify has checked, can change the list. Who may play doesn't depend on it.
//!
//! Without a password every device in the network can do a transient pairing, so the first home which asks
//! gets the receiver, as with other makers' speakers. With one it has to know the password.

use super::tlv8::{Tlv8, TlvError, TlvType};
use std::sync::atomic::{AtomicBool, Ordering::*};
use std::sync::{Mutex, MutexGuard, PoisonError};

const MAX_CONTROLLERS: usize = 32;
const MAX_ID: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Controller {
    pub id: String,
    /// its long-term Ed25519 key
    pub key: [u8; 32],
    pub admin: bool,
}

#[derive(Default)]
pub struct Home {
    controllers: Mutex<Vec<Controller>>,
    changed: AtomicBool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    Add,
    Remove,
    List,
}

/// Who asks to see or change the list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Requester<'a> {
    /// pair-verify has checked its signature
    Controller(&'a str),
    /// a transient pairing: it only knows the password, if there is one
    Paired,
    Unknown,
}

fn read_controller(request: &Tlv8) -> Option<Controller> {
    let id = read_id(request)?;
    let key = request.get(TlvType::PublicKey)?.try_into().ok()?;
    Some(Controller { id, key, admin: request.byte(TlvType::Permissions).unwrap_or(0) & 1 != 0 })
}

fn read_id(request: &Tlv8) -> Option<String> {
    let id = request.get(TlvType::Identifier)?;
    let id = std::str::from_utf8(id).ok()?;
    (!id.is_empty() && id.len() <= MAX_ID).then(|| id.to_owned())
}

impl Home {
    pub fn new(controllers: Vec<Controller>) -> Self {
        Self { controllers: Mutex::new(controllers), ..Self::default() }
    }

    fn lock(&self) -> MutexGuard<'_, Vec<Controller>> {
        self.controllers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn controllers(&self) -> Vec<Controller> {
        self.lock().clone()
    }

    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    pub fn find(&self, id: &str) -> Option<Controller> {
        self.lock().iter().find(|controller| controller.id == id).cloned()
    }

    /// Whether the list has changed since the last call.
    pub fn take_changed(&self) -> bool {
        self.changed.swap(false, AcqRel)
    }

    /// The first controller, an administrator. False if there is one already.
    pub fn add_first(&self, id: &str, key: [u8; 32]) -> bool {
        let mut list = self.lock();
        let is_first = list.is_empty() && !id.is_empty() && id.len() <= MAX_ID;
        if is_first {
            list.push(Controller { id: id.to_owned(), key, admin: true });
            self.changed.store(true, Release);
        }
        is_first
    }

    pub fn clear(&self) {
        let mut list = self.lock();
        if !list.is_empty() {
            list.clear();
            self.changed.store(true, Release);
            log::info!("AirPlay2: removed from the Apple Home");
        }
    }

    pub fn is_admin(&self, requester: Requester) -> bool {
        matches!(requester, Requester::Controller(id) if self.find(id).is_some_and(|c| c.admin))
    }

    /// The answer to a request about the list, and the administrator who is at the other end from now on:
    /// who has added itself goes on with other requests (the list, for example) on the same connection.
    pub fn handle(&self, request: Request, body: &Tlv8, requester: Requester) -> (Vec<u8>, Option<String>) {
        let answer = Tlv8::new().with_byte(TlvType::State, 2);
        let is_admin = self.is_admin(requester);
        let result = match request {
            Request::Add => self.add(body, requester, is_admin),
            _ if !is_admin => Err(TlvError::Authentication),
            Request::Remove => self.remove(body),
            Request::List => {
                log::info!("AirPlay2: Apple Home: the list of its devices was asked for");
                return (self.list(answer).encode(), None);
            }
        };
        match result {
            Ok(()) => {
                let has_joined = request == Request::Add && requester == Requester::Paired;
                (answer.encode(), read_id(body).filter(|_| has_joined))
            }
            Err(error) => {
                log::warn!("AirPlay2: Apple Home: {request:?} refused ({error:?})");
                (answer.with_byte(TlvType::Error, error as u8).encode(), None)
            }
        }
    }

    fn add(&self, body: &Tlv8, requester: Requester, is_admin: bool) -> Result<(), TlvError> {
        let new = read_controller(body).ok_or(TlvError::Unknown)?;
        let mut list = self.lock();
        let known = list.iter_mut().find(|controller| controller.id == new.id);
        if !is_admin {
            // (asked again because our answer got lost, or the home gave up halfway: it changes nothing)
            if requester != Requester::Unknown && known.is_some_and(|c| c.admin && c.key == new.key) {
                return Ok(());
            }
            if requester != Requester::Paired || !list.is_empty() {
                return Err(TlvError::Authentication);
            }
            list.push(Controller { admin: true, ..new });
            log::info!("AirPlay2: added to an Apple Home");
        } else if let Some(known) = known {
            if known.key != new.key {
                return Err(TlvError::Unknown);
            }
            known.admin = new.admin;
        } else if list.len() >= MAX_CONTROLLERS {
            return Err(TlvError::MaxPeers);
        } else {
            list.push(new);
        }
        self.remove_without_admin(&mut list);
        Ok(())
    }

    fn remove(&self, body: &Tlv8) -> Result<(), TlvError> {
        let id = read_id(body).ok_or(TlvError::Unknown)?;
        let mut list = self.lock();
        list.retain(|controller| controller.id != id);
        self.remove_without_admin(&mut list);
        Ok(())
    }

    /// Without an administrator nobody could remove the others: the receiver isn't in a home any more.
    fn remove_without_admin(&self, list: &mut Vec<Controller>) {
        if !list.iter().any(|controller| controller.admin) {
            list.clear();
            log::info!("AirPlay2: removed from the Apple Home");
        }
        self.changed.store(true, Release);
    }

    fn list(&self, mut answer: Tlv8) -> Tlv8 {
        for (i, controller) in self.lock().iter().enumerate() {
            if i > 0 {
                answer = answer.with(TlvType::Separator, Vec::new());
            }
            answer = answer
                .with(TlvType::Identifier, controller.id.as_bytes())
                .with(TlvType::PublicKey, controller.key)
                .with_byte(TlvType::Permissions, controller.admin.into());
        }
        answer
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(id: &str, key: u8, admin: bool) -> Tlv8 {
        Tlv8::new()
            .with(TlvType::Identifier, id.as_bytes())
            .with(TlvType::PublicKey, [key; 32])
            .with_byte(TlvType::Permissions, admin.into())
    }

    fn ask(home: &Home, request: Request, body: &Tlv8, requester: Requester) -> Option<u8> {
        let answer = Tlv8::decode(&home.handle(request, body, requester).0).unwrap();
        assert_eq!(answer.byte(TlvType::State), Some(2));
        answer.byte(TlvType::Error)
    }

    #[test]
    fn only_administrators_change_a_home() {
        use {Request::*, Requester::*};
        let refused = Some(TlvError::Authentication as u8);
        let home = Home::default();
        assert_eq!(ask(&home, Add, &body("a", 1, false), Unknown), refused);
        assert_eq!(ask(&home, List, &Tlv8::new(), Paired), refused);
        assert!(!home.take_changed());
        // the first one is an administrator, whatever it says
        assert_eq!(ask(&home, Add, &body("a", 1, false), Paired), None);
        assert!(home.take_changed() && !home.take_changed());
        assert!(home.is_admin(Controller("a")));
        // from now on nobody else can add one
        assert_eq!(ask(&home, Add, &body("b", 2, true), Paired), refused);
        assert_eq!(ask(&home, Add, &body("a", 1, true), Paired), None);
        assert_eq!(ask(&home, Add, &body("a", 2, true), Paired), refused);
        assert!(!home.take_changed());
        assert_eq!(ask(&home, Add, &body("b", 2, false), Controller("a")), None);
        assert_eq!(ask(&home, Add, &body("c", 3, false), Controller("b")), refused);
        assert_eq!(ask(&home, Remove, &body("a", 1, false), Controller("b")), refused);
        // another key for a known one
        assert_eq!(ask(&home, Add, &body("b", 3, false), Controller("a")), Some(TlvError::Unknown as u8));
        assert_eq!(home.controllers().len(), 2);
        assert!(!home.add_first("d", [4; 32]));

        let (list, _) = home.handle(List, &Tlv8::new(), Controller("a"));
        let expected = [
            b"\x06\x01\x02".as_slice(),
            b"\x01\x01a\x03\x20",
            &[1; 32],
            b"\x0b\x01\x01\xff\x00\x01\x01b\x03\x20",
            &[2; 32],
            b"\x0b\x01\x00",
        ];
        assert_eq!(list, expected.concat());

        // without an administrator the others go, too
        assert_eq!(ask(&home, Remove, &body("a", 1, false), Controller("a")), None);
        assert!(home.is_empty() && home.take_changed());
        assert_eq!(ask(&home, List, &Tlv8::new(), Controller("a")), refused);
    }

    /// The Home app adds itself and asks for the list on the same connection, without a pair-verify.
    #[test]
    fn who_adds_itself_is_known_from_then_on() {
        use {Request::*, Requester::*};
        let home = Home::default();
        let joined = |request, id, key, requester| home.handle(request, &body(id, key, true), requester).1;
        assert_eq!(joined(Add, "a", 1, Paired).as_deref(), Some("a"));
        // it lost our answer and tries again
        assert_eq!(joined(Add, "a", 1, Paired).as_deref(), Some("a"));
        // others don't get in that way
        assert_eq!(joined(Add, "a", 2, Paired), None);
        assert_eq!(joined(Add, "b", 2, Paired), None);
        assert_eq!(joined(Add, "a", 1, Unknown), None);
        assert_eq!(joined(List, "a", 1, Paired), None);
        // the administrator adds somebody else, and stays who it is
        assert_eq!(joined(Add, "b", 2, Controller("a")), None);
    }

    #[test]
    fn a_home_has_a_limit() {
        let home = Home::default();
        assert!(home.add_first("a", [1; 32]));
        for i in 1..MAX_CONTROLLERS {
            let new = body(&format!("c{i}"), 1, false);
            assert_eq!(ask(&home, Request::Add, &new, Requester::Controller("a")), None);
        }
        let full = ask(&home, Request::Add, &body("x", 1, false), Requester::Controller("a"));
        assert_eq!(full, Some(TlvError::MaxPeers as u8));
    }
}
