//! The pairing state machine of one connection: "transient" pair-setup (SRP with a fixed PIN), the full
//! (HomeKit) pair-setup and pair-verify. Only the controllers of an Apple Home are remembered.
//!
//! As in shairport-sync a completed transient pair-setup switches the control channel's encryption on:
//! senders run pair-verify (and a full pair-setup) on the plain connection before it. The controllers of
//! the home need no pair-setup any more: for them pair-verify does it.

use super::crypto::{self, Ed25519Key};
use super::home::{Home, Requester};
use super::srp::SrpServer;
use super::tlv8::{Tlv8, TlvError, TlvType};
use std::sync::Arc;

pub const SETUP_USER: &str = "Pair-Setup";
/// What senders use if no password is announced.
pub const SETUP_PIN: &str = "3939";
const FLAG_TRANSIENT: u8 = 0x10;

/// The request couldn't be understood at all (answered with 400).
#[derive(Debug, PartialEq, Eq)]
pub struct Malformed;

/// pair-verify between M2 and M3.
struct Verifying {
    shared: [u8; 32],
    our_key: [u8; 32],
    their_key: [u8; 32],
}

pub struct Pairing {
    identity: Ed25519Key,
    /// what we call ourselves
    our_id: String,
    /// None: it can't be added to one
    home: Option<Arc<Home>>,
    /// the controller of the home at the other end
    controller: Option<String>,
    /// it has added itself on this connection, without a pair-verify
    has_joined: bool,
    pin: String,
    /// a wrong PIN or password was tried
    failed: bool,
    srp: Option<SrpServer>,
    transient: bool,
    secret: Option<Vec<u8>>,
    enable_encryption: bool,
    /// SRP session key of a full pair-setup between M4 and M5
    setup_key: Option<[u8; 64]>,
    verifying: Option<Verifying>,
}

fn error_response(state: u8, error: TlvError) -> Vec<u8> {
    Tlv8::new().with_byte(TlvType::State, state).with_byte(TlvType::Error, error as u8).encode()
}

fn verify_key(shared: &[u8; 32]) -> [u8; 32] {
    crypto::hkdf_sha512(shared, "Pair-Verify-Encrypt-Salt", "Pair-Verify-Encrypt-Info")
}

impl Pairing {
    /// `password`: empty if there is none.
    pub fn new(identity: Ed25519Key, our_id: String, password: &str, home: Option<Arc<Home>>) -> Self {
        Self {
            identity,
            our_id,
            home,
            controller: None,
            has_joined: false,
            pin: if password.is_empty() { SETUP_PIN } else { password }.into(),
            failed: false,
            srp: None,
            transient: false,
            secret: None,
            enable_encryption: false,
            setup_key: None,
            verifying: None,
        }
    }

    /// Who is at the other end, for requests about the home.
    pub fn requester(&self) -> Requester<'_> {
        match &self.controller {
            Some(id) => Requester::Controller(id),
            None if self.secret.is_some() => Requester::Paired,
            None => Requester::Unknown,
        }
    }

    /// The other end has added itself to the home.
    pub fn set_joined(&mut self, id: String) {
        self.controller = Some(id);
        self.has_joined = true;
    }

    pub fn has_joined(&self) -> bool {
        self.has_joined
    }

    fn encrypt_with(&mut self, secret: &[u8]) {
        // the current response is still sent unencrypted, everything afterwards is encrypted
        self.secret = Some(secret.to_vec());
        self.enable_encryption = true;
    }

    /// The secret, once, if the control channel has to be encrypted after the current response.
    pub fn take_encryption_secret(&mut self) -> Option<Vec<u8>> {
        std::mem::take(&mut self.enable_encryption).then(|| self.secret.clone()).flatten()
    }

    /// The shared secret of the session, if paired.
    pub fn shared_secret(&self) -> Option<&[u8]> {
        self.secret.as_deref()
    }

    /// Whether a wrong password was tried since the last call.
    pub fn take_failure(&mut self) -> bool {
        std::mem::take(&mut self.failed)
    }

    /// The answer to a POST /pair-setup after too many wrong passwords.
    pub fn refuse_pair_setup(&mut self, data: &[u8]) -> Result<Vec<u8>, Malformed> {
        self.srp = None;
        let state = Tlv8::decode(data).and_then(|request| request.byte(TlvType::State)).ok_or(Malformed)?;
        Ok(error_response(state.saturating_add(1), TlvError::Backoff))
    }

    /// Handles the body of a POST /pair-setup and returns the response's body.
    pub fn handle_pair_setup(&mut self, data: &[u8]) -> Result<Vec<u8>, Malformed> {
        let request = Tlv8::decode(data).ok_or(Malformed)?;
        match request.byte(TlvType::State) {
            Some(1) => Ok(self.setup_m1(&request)),
            Some(3) => Ok(self.setup_m3(&request)),
            Some(5) => Ok(self.setup_m5(&request).unwrap_or_else(|reason| {
                log::warn!("AirPlay2: pair-setup M5: {reason}");
                error_response(6, TlvError::Authentication)
            })),
            _ => Err(Malformed),
        }
    }

    /// Handles the body of a POST /pair-verify and returns the response's body.
    pub fn handle_pair_verify(&mut self, data: &[u8]) -> Result<Vec<u8>, Malformed> {
        let request = Tlv8::decode(data).ok_or(Malformed)?;
        match request.byte(TlvType::State) {
            Some(1) => Ok(self.verify_m1(&request)),
            Some(3) => Ok(self.verify_m3(&request)),
            _ => Err(Malformed),
        }
    }

    fn setup_m1(&mut self, request: &Tlv8) -> Vec<u8> {
        let flags = request.byte(TlvType::Flags).unwrap_or(0);
        self.transient = flags & FLAG_TRANSIENT != 0;
        self.setup_key = None;
        if !self.transient {
            log::info!("AirPlay2: full pair-setup requested (flags {flags:#x})");
        }
        let srp = self.srp.insert(SrpServer::new(SETUP_USER, &self.pin));
        Tlv8::new()
            .with_byte(TlvType::State, 2)
            .with(TlvType::PublicKey, srp.public_key())
            .with(TlvType::Salt, srp.salt())
            .encode()
    }

    fn setup_m3(&mut self, request: &Tlv8) -> Vec<u8> {
        let (Some(srp), Some(a), Some(proof)) =
            (&self.srp, request.get(TlvType::PublicKey), request.get(TlvType::Proof))
        else {
            return error_response(4, TlvError::Authentication);
        };
        let session = srp.verify_client(a, proof);
        // one attempt per M1
        self.srp = None;
        let Some(session) = session else {
            log::warn!("AirPlay2: pair-setup with a wrong password");
            self.failed = true;
            return error_response(4, TlvError::Authentication);
        };
        if self.transient {
            self.controller = None;
            self.encrypt_with(&session.key);
            log::info!("AirPlay2: transient pair-setup completed");
        } else {
            // the full pair-setup continues with M5/M6 on the plain connection
            self.setup_key = Some(session.key);
        }
        Tlv8::new().with_byte(TlvType::State, 4).with(TlvType::Proof, session.server_proof).encode()
    }

    fn setup_m5(&mut self, request: &Tlv8) -> Result<Vec<u8>, &'static str> {
        let encrypted = request.get(TlvType::EncryptedData).ok_or("no data")?;
        let setup_key = self.setup_key.take().ok_or("unexpected")?;
        let key = crypto::hkdf_sha512(&setup_key, "Pair-Setup-Encrypt-Salt", "Pair-Setup-Encrypt-Info");
        let plain =
            crypto::open(&key, &crypto::label_nonce(b"PS-Msg05"), encrypted).ok_or("decryption failed")?;
        let sub = Tlv8::decode(&plain).ok_or("invalid content")?;

        let id = sub.get(TlvType::Identifier).ok_or("no controller identity")?;
        let public: &[u8; 32] =
            sub.get(TlvType::PublicKey).and_then(|k| k.try_into().ok()).ok_or("no controller key")?;
        let signature: &[u8; 64] =
            sub.get(TlvType::Signature).and_then(|s| s.try_into().ok()).ok_or("no controller signature")?;
        let controller_x = crypto::hkdf_sha512(
            &setup_key,
            "Pair-Setup-Controller-Sign-Salt",
            "Pair-Setup-Controller-Sign-Info",
        );
        if !Ed25519Key::verify(public, &[&controller_x[..], id, public].concat(), signature) {
            return Err("signature verification failed");
        }

        // M6: our long-term identity, signed and encrypted
        let accessory_x = crypto::hkdf_sha512(
            &setup_key,
            "Pair-Setup-Accessory-Sign-Salt",
            "Pair-Setup-Accessory-Sign-Info",
        );
        let our_id = self.our_id.as_bytes();
        let our_key = self.identity.public_key();
        let accessory = Tlv8::new()
            .with(TlvType::Identifier, our_id)
            .with(TlvType::PublicKey, our_key)
            .with(TlvType::Signature, self.identity.sign(&[&accessory_x[..], our_id, &our_key].concat()))
            .encode();
        // (only the first controller of a home is remembered)
        let is_first = self
            .home
            .as_ref()
            .zip(std::str::from_utf8(id).ok())
            .is_some_and(|(h, id)| h.add_first(id, *public));
        log::info!("AirPlay2: full pair-setup completed{}", if is_first { ", in an Apple Home" } else { "" });
        Ok(Tlv8::new()
            .with_byte(TlvType::State, 6)
            .with(TlvType::EncryptedData, crypto::seal(&key, &crypto::label_nonce(b"PS-Msg06"), &accessory))
            .encode())
    }

    fn verify_m1(&mut self, request: &Tlv8) -> Vec<u8> {
        self.verifying = None;
        let peer: Option<&[u8; 32]> = request.get(TlvType::PublicKey).and_then(|k| k.try_into().ok());
        let (private, public) = crypto::x25519_generate();
        // (no secret for a low order point)
        let Some((peer, shared)) = peer.and_then(|p| Some((p, crypto::x25519_shared(&private, p)?))) else {
            log::warn!("AirPlay2: pair-verify with an invalid public key");
            return error_response(2, TlvError::Authentication);
        };
        self.verifying = Some(Verifying { shared, our_key: public, their_key: *peer });

        let id = self.our_id.as_bytes();
        let sub = Tlv8::new()
            .with(TlvType::Identifier, id)
            .with(TlvType::Signature, self.identity.sign(&[&public[..], id, peer].concat()))
            .encode();
        Tlv8::new()
            .with_byte(TlvType::State, 2)
            .with(TlvType::PublicKey, public)
            .with(
                TlvType::EncryptedData,
                crypto::seal(&verify_key(&shared), &crypto::label_nonce(b"PV-Msg02"), &sub),
            )
            .encode()
    }

    fn verify_m3(&mut self, request: &Tlv8) -> Vec<u8> {
        let opened = self.verifying.take().and_then(|verifying| {
            let encrypted = request.get(TlvType::EncryptedData)?;
            let key = verify_key(&verifying.shared);
            Some((crypto::open(&key, &crypto::label_nonce(b"PV-Msg03"), encrypted)?, verifying))
        });
        let Some((plain, verifying)) = opened else {
            log::warn!("AirPlay2: pair-verify M3 failed");
            return error_response(4, TlvError::Authentication);
        };
        let sub = Tlv8::decode(&plain).unwrap_or_default();
        let id = sub.get(TlvType::Identifier).and_then(|id| std::str::from_utf8(id).ok()).unwrap_or("");
        if let Some(controller) = self.home.as_ref().and_then(|home| home.find(id)) {
            let signed = [&verifying.their_key[..], id.as_bytes(), &verifying.our_key].concat();
            let signature = sub.get(TlvType::Signature).and_then(|s| s.try_into().ok());
            if !signature.is_some_and(|signature| Ed25519Key::verify(&controller.key, &signed, signature)) {
                log::warn!("AirPlay2: pair-verify with a wrong signature for a device of the home");
                return error_response(4, TlvError::Authentication);
            }
            log::info!("AirPlay2: pair-verify completed by a device of the home");
            self.controller = Some(controller.id);
            self.encrypt_with(&verifying.shared);
        } else {
            // We don't know the controller, so its signature can't be checked against a long-term key. The
            // connection stays unencrypted, the transient pair-setup follows.
            log::info!("AirPlay2: pair-verify completed");
        }
        Tlv8::new().with_byte(TlvType::State, 4).encode()
    }
}

#[cfg(test)]
mod tests {
    use super::super::srp::SrpClient;
    use super::*;

    const DEVICE_ID: &str = "AA:BB:CC:DD:EE:FF";

    fn pairing() -> (Pairing, Ed25519Key) {
        let identity = Ed25519Key::generate();
        (Pairing::new(identity.clone(), DEVICE_ID.into(), "", None), identity)
    }

    /// Runs M1 to M4; the session key, or the error of M4.
    fn setup_m1_to_m4(pairing: &mut Pairing, flags: u8, pin: &str) -> Result<[u8; 64], u8> {
        let m1 = Tlv8::new()
            .with_byte(TlvType::Method, 0)
            .with_byte(TlvType::State, 1)
            .with_byte(TlvType::Flags, flags)
            .encode();
        let m2 = Tlv8::decode(&pairing.handle_pair_setup(&m1).unwrap()).unwrap();
        assert_eq!(m2.byte(TlvType::State), Some(2));
        let client = SrpClient::new(SETUP_USER, pin);
        let (proof, session) = client
            .process_challenge(m2.get(TlvType::Salt).unwrap(), m2.get(TlvType::PublicKey).unwrap())
            .unwrap();
        assert_eq!(pairing.take_encryption_secret(), None);
        let m3 = Tlv8::new()
            .with_byte(TlvType::State, 3)
            .with(TlvType::PublicKey, client.public_key())
            .with(TlvType::Proof, proof)
            .encode();
        let m4 = Tlv8::decode(&pairing.handle_pair_setup(&m3).unwrap()).unwrap();
        assert_eq!(m4.byte(TlvType::State), Some(4));
        if let Some(error) = m4.byte(TlvType::Error) {
            return Err(error);
        }
        assert_eq!(m4.get(TlvType::Proof), Some(&session.server_proof[..]));
        Ok(session.key)
    }

    #[test]
    fn transient_pair_setup() {
        let (mut pairing, _) = pairing();
        let key = setup_m1_to_m4(&mut pairing, FLAG_TRANSIENT, SETUP_PIN).unwrap();
        assert_eq!(pairing.take_encryption_secret(), Some(key.to_vec()));
        assert_eq!(pairing.take_encryption_secret(), None);
        assert_eq!(pairing.shared_secret(), Some(&key[..]));
    }

    #[test]
    fn wrong_pin_is_rejected() {
        let (mut pairing, _) = pairing();
        assert_eq!(setup_m1_to_m4(&mut pairing, FLAG_TRANSIENT, "0000"), Err(TlvError::Authentication as u8));
        assert_eq!(pairing.take_encryption_secret(), None);
    }

    #[test]
    fn a_password_takes_the_place_of_the_pin() {
        let mut pairing = Pairing::new(Ed25519Key::generate(), DEVICE_ID.into(), "Grüße 1", None);
        for wrong in [SETUP_PIN, "", "grüße 1"] {
            assert!(!pairing.take_failure());
            assert!(setup_m1_to_m4(&mut pairing, FLAG_TRANSIENT, wrong).is_err());
            assert!(pairing.take_failure() && pairing.shared_secret().is_none());
        }
        let key = setup_m1_to_m4(&mut pairing, FLAG_TRANSIENT, "Grüße 1").unwrap();
        assert_eq!(pairing.shared_secret(), Some(&key[..]));
        assert!(!pairing.take_failure());
    }

    #[test]
    fn full_pair_setup() {
        let (mut pairing, identity) = pairing();
        let controller = Ed25519Key::generate();
        let m5 = |setup_key: &[u8; 64], signed_key: &[u8; 32]| {
            let key = crypto::hkdf_sha512(setup_key, "Pair-Setup-Encrypt-Salt", "Pair-Setup-Encrypt-Info");
            let x = crypto::hkdf_sha512(
                setup_key,
                "Pair-Setup-Controller-Sign-Salt",
                "Pair-Setup-Controller-Sign-Info",
            );
            let sub = Tlv8::new()
                .with(TlvType::Identifier, *b"controller")
                .with(TlvType::PublicKey, controller.public_key())
                .with(TlvType::Signature, controller.sign(&[&x[..], b"controller", signed_key].concat()))
                .encode();
            Tlv8::new()
                .with_byte(TlvType::State, 5)
                .with(TlvType::EncryptedData, crypto::seal(&key, &crypto::label_nonce(b"PS-Msg05"), &sub))
                .encode()
        };
        let setup_key = setup_m1_to_m4(&mut pairing, 0, SETUP_PIN).unwrap();
        assert_eq!(pairing.take_encryption_secret(), None);
        let request = m5(&setup_key, &controller.public_key());
        let m6 = Tlv8::decode(&pairing.handle_pair_setup(&request).unwrap()).unwrap();
        assert_eq!(m6.byte(TlvType::State), Some(6));
        assert_eq!(m6.byte(TlvType::Error), None);

        let key = crypto::hkdf_sha512(&setup_key, "Pair-Setup-Encrypt-Salt", "Pair-Setup-Encrypt-Info");
        let plain =
            crypto::open(&key, &crypto::label_nonce(b"PS-Msg06"), m6.get(TlvType::EncryptedData).unwrap())
                .unwrap();
        let sub = Tlv8::decode(&plain).unwrap();
        assert_eq!(sub.get(TlvType::Identifier), Some(DEVICE_ID.as_bytes()));
        assert_eq!(sub.get(TlvType::PublicKey), Some(&identity.public_key()[..]));
        let x = crypto::hkdf_sha512(
            &setup_key,
            "Pair-Setup-Accessory-Sign-Salt",
            "Pair-Setup-Accessory-Sign-Info",
        );
        assert!(Ed25519Key::verify(
            &identity.public_key(),
            &[&x[..], DEVICE_ID.as_bytes(), &identity.public_key()].concat(),
            sub.get(TlvType::Signature).unwrap().try_into().unwrap(),
        ));
        assert_eq!(pairing.take_encryption_secret(), None);

        // M5 can't be repeated
        let again = Tlv8::decode(&pairing.handle_pair_setup(&request).unwrap()).unwrap();
        assert_eq!(again.byte(TlvType::Error), Some(TlvError::Authentication as u8));

        // the right session key, but a signature over another key
        let setup_key = setup_m1_to_m4(&mut pairing, 0, SETUP_PIN).unwrap();
        let request = m5(&setup_key, &Ed25519Key::generate().public_key());
        let m6 = Tlv8::decode(&pairing.handle_pair_setup(&request).unwrap()).unwrap();
        assert_eq!(m6.byte(TlvType::Error), Some(TlvError::Authentication as u8));
    }

    #[test]
    fn pair_verify() {
        let (mut pairing, identity) = pairing();
        let (private, public) = crypto::x25519_generate();
        let m1 = Tlv8::new().with_byte(TlvType::State, 1).with(TlvType::PublicKey, public).encode();
        let m2 = Tlv8::decode(&pairing.handle_pair_verify(&m1).unwrap()).unwrap();
        let server_public: [u8; 32] = m2.get(TlvType::PublicKey).unwrap().try_into().unwrap();
        let key = verify_key(&crypto::x25519_shared(&private, &server_public).unwrap());
        let plain =
            crypto::open(&key, &crypto::label_nonce(b"PV-Msg02"), m2.get(TlvType::EncryptedData).unwrap())
                .unwrap();
        let sub = Tlv8::decode(&plain).unwrap();
        assert_eq!(sub.get(TlvType::Identifier), Some(DEVICE_ID.as_bytes()));
        assert!(Ed25519Key::verify(
            &identity.public_key(),
            &[&server_public[..], DEVICE_ID.as_bytes(), &public].concat(),
            sub.get(TlvType::Signature).unwrap().try_into().unwrap(),
        ));

        let m3 = Tlv8::new()
            .with_byte(TlvType::State, 3)
            .with(TlvType::EncryptedData, crypto::seal(&key, &crypto::label_nonce(b"PV-Msg03"), b"\x01\x01c"))
            .encode();
        let m4 = Tlv8::decode(&pairing.handle_pair_verify(&m3).unwrap()).unwrap();
        assert_eq!(m4.byte(TlvType::State), Some(4));
        assert_eq!(m4.byte(TlvType::Error), None);

        // the encryption is only switched on by the transient pair-setup that follows
        assert_eq!(pairing.take_encryption_secret(), None);
        let key = setup_m1_to_m4(&mut pairing, FLAG_TRANSIENT, SETUP_PIN).unwrap();
        assert_eq!(pairing.take_encryption_secret(), Some(key.to_vec()));
    }

    #[test]
    fn devices_of_the_home_are_known() {
        let controller = Ed25519Key::generate();
        let home = Arc::new(Home::new(Vec::new()));
        assert!(home.add_first("phone", controller.public_key()));
        let verify = |id: &str, signer: &Ed25519Key| {
            let mut pairing =
                Pairing::new(Ed25519Key::generate(), "our-pi".into(), "secret", Some(home.clone()));
            let (private, public) = crypto::x25519_generate();
            let m1 = Tlv8::new().with_byte(TlvType::State, 1).with(TlvType::PublicKey, public).encode();
            let m2 = Tlv8::decode(&pairing.handle_pair_verify(&m1).unwrap()).unwrap();
            let server: [u8; 32] = m2.get(TlvType::PublicKey).unwrap().try_into().unwrap();
            let shared = crypto::x25519_shared(&private, &server).unwrap();
            let sub = Tlv8::new()
                .with(TlvType::Identifier, id.as_bytes())
                .with(TlvType::Signature, signer.sign(&[&public[..], id.as_bytes(), &server].concat()))
                .encode();
            let sealed = crypto::seal(&verify_key(&shared), &crypto::label_nonce(b"PV-Msg03"), &sub);
            let m3 = Tlv8::new().with_byte(TlvType::State, 3).with(TlvType::EncryptedData, sealed).encode();
            let m4 = Tlv8::decode(&pairing.handle_pair_verify(&m3).unwrap()).unwrap();
            // (not twice)
            let again = Tlv8::decode(&pairing.handle_pair_verify(&m3).unwrap()).unwrap();
            assert!(again.byte(TlvType::Error).is_some());
            (pairing, shared, m4.byte(TlvType::Error))
        };
        let (mut pairing, shared, error) = verify("phone", &controller);
        assert_eq!(error, None);
        assert_eq!(pairing.requester(), Requester::Controller("phone"));
        assert_eq!(pairing.take_encryption_secret(), Some(shared.to_vec()));

        let (mut pairing, _, error) = verify("phone", &Ed25519Key::generate());
        assert_eq!(error, Some(TlvError::Authentication as u8));
        assert_eq!(pairing.requester(), Requester::Unknown);
        assert_eq!(pairing.take_encryption_secret(), None);

        // others have to know the password
        let (mut pairing, _, error) = verify("other", &controller);
        assert_eq!(error, None);
        assert_eq!(pairing.requester(), Requester::Unknown);
        assert_eq!(pairing.take_encryption_secret(), None);
    }

    #[test]
    fn pair_verify_rejects_bad_requests() {
        let (mut pairing, _) = pairing();
        for key in [vec![0; 32], vec![1; 31]] {
            let m1 = Tlv8::new().with_byte(TlvType::State, 1).with(TlvType::PublicKey, key).encode();
            let m2 = Tlv8::decode(&pairing.handle_pair_verify(&m1).unwrap()).unwrap();
            assert_eq!(m2.byte(TlvType::Error), Some(TlvError::Authentication as u8));
        }
        // M3 without M1
        let m3 = Tlv8::new().with_byte(TlvType::State, 3).with(TlvType::EncryptedData, [0; 40]).encode();
        let m4 = Tlv8::decode(&pairing.handle_pair_verify(&m3).unwrap()).unwrap();
        assert_eq!(m4.byte(TlvType::Error), Some(TlvError::Authentication as u8));
        assert_eq!(pairing.handle_pair_verify(&[6]), Err(Malformed));
        assert_eq!(pairing.handle_pair_setup(&[]), Err(Malformed));
    }
}
