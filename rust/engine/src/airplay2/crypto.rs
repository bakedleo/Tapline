//! The cryptographic primitives of AirPlay 2.

use chacha20poly1305::aead::AeadInOut;
use chacha20poly1305::{ChaCha20Poly1305, Key, KeyInit, Nonce, Tag};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use hkdf::Hkdf;
use sha2::{Digest, Sha512};

pub const TAG_LEN: usize = 16;

/// Random bytes from the operating system. Without them nothing here is safe, so a failure panics.
pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes).expect("the system's random number generator failed");
    bytes
}

/// SHA-512 over the concatenated parts.
pub fn sha512(parts: &[&[u8]]) -> [u8; 64] {
    let mut hash = Sha512::new();
    for part in parts {
        hash.update(part);
    }
    hash.finalize().into()
}

/// HKDF with SHA-512, 32 bytes of output.
pub fn hkdf_sha512(ikm: &[u8], salt: &str, info: &str) -> [u8; 32] {
    let mut out = [0u8; 32];
    Hkdf::<Sha512>::new(Some(salt.as_bytes()), ikm)
        .expand(info.as_bytes(), &mut out)
        .expect("32 bytes is a valid HKDF length");
    out
}

/// Encrypts in place and returns the tag (IETF ChaCha20-Poly1305).
pub fn chacha_encrypt(key: &[u8; 32], nonce: &[u8; 12], aad: &[u8], data: &mut [u8]) -> [u8; TAG_LEN] {
    ChaCha20Poly1305::new(&Key::from(*key))
        .encrypt_inout_detached(&Nonce::from(*nonce), aad, data.into())
        .expect("the message is far below the cipher's limit")
        .into()
}

/// Checks the tag and decrypts in place. The data is only changed if the tag is right.
#[must_use]
pub fn chacha_decrypt(key: &[u8; 32], nonce: &[u8; 12], aad: &[u8], data: &mut [u8], tag: &[u8; TAG_LEN]) -> bool {
    ChaCha20Poly1305::new(&Key::from(*key))
        .decrypt_inout_detached(&Nonce::from(*nonce), aad, data.into(), &Tag::from(*tag))
        .is_ok()
}

/// Encrypts a message without additional data: ciphertext followed by the tag.
pub fn seal(key: &[u8; 32], nonce: &[u8; 12], plain: &[u8]) -> Vec<u8> {
    let mut out = plain.to_vec();
    let tag = chacha_encrypt(key, nonce, &[], &mut out);
    out.extend_from_slice(&tag);
    out
}

/// The reverse of [`seal`]; `None` if the message is too short or was tampered with.
pub fn open(key: &[u8; 32], nonce: &[u8; 12], sealed: &[u8]) -> Option<Vec<u8>> {
    let (cipher, tag) = sealed.split_last_chunk::<TAG_LEN>()?;
    let mut out = cipher.to_vec();
    chacha_decrypt(key, nonce, &[], &mut out, tag).then_some(out)
}

/// 4 zero bytes followed by a little-endian 64-bit counter.
pub fn counter_nonce(counter: u64) -> [u8; 12] {
    label_nonce(&counter.to_le_bytes())
}

/// 4 zero bytes followed by an 8 character label, e.g. "PV-Msg02".
pub fn label_nonce(label: &[u8; 8]) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[4..].copy_from_slice(label);
    nonce
}

/// Compares without revealing by the time it takes where the difference is.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && std::hint::black_box(a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y))) == 0
}

/// The receiver's long-term identity.
#[derive(Clone)]
pub struct Ed25519Key(SigningKey);

impl Ed25519Key {
    pub fn generate() -> Self {
        Self::from_private(&random_bytes())
    }

    pub fn from_private(private: &[u8; 32]) -> Self {
        Self(SigningKey::from_bytes(private))
    }

    pub fn private_key(&self) -> [u8; 32] {
        self.0.to_bytes()
    }

    pub fn public_key(&self) -> [u8; 32] {
        self.0.verifying_key().to_bytes()
    }

    pub fn sign(&self, message: &[u8]) -> [u8; 64] {
        self.0.sign(message).to_bytes()
    }

    pub fn verify(public_key: &[u8; 32], message: &[u8], signature: &[u8; 64]) -> bool {
        VerifyingKey::from_bytes(public_key)
            .is_ok_and(|key| key.verify_strict(message, &Signature::from_bytes(signature)).is_ok())
    }
}

/// A new X25519 key pair: (private, public).
pub fn x25519_generate() -> ([u8; 32], [u8; 32]) {
    let private = random_bytes();
    (private, x25519_dalek::x25519(private, x25519_dalek::X25519_BASEPOINT_BYTES))
}

/// The shared secret; `None` for a low order peer key (the secret would be all zero).
pub fn x25519_shared(private: &[u8; 32], peer_public: &[u8; 32]) -> Option<[u8; 32]> {
    let shared = x25519_dalek::x25519(*private, *peer_public);
    (!constant_time_eq(&shared, &[0; 32])).then_some(shared)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex<const N: usize>(s: &str) -> [u8; N] {
        std::array::from_fn(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).unwrap())
    }

    #[test]
    fn sha512_known_answer() {
        assert_eq!(
            sha512(&[b"a", b"bc"])[..8],
            hex::<8>("ddaf35a193617aba"),
        );
    }

    #[test]
    fn x25519_exchange() {
        let a = random_bytes();
        let (b, b_pub) = x25519_generate();
        let a_pub = x25519_dalek::x25519(a, x25519_dalek::X25519_BASEPOINT_BYTES);
        assert_eq!(x25519_shared(&a, &b_pub), x25519_shared(&b, &a_pub));
        assert_eq!(x25519_shared(&a, &[0; 32]), None);
    }

    #[test]
    fn seal_and_open() {
        let key = random_bytes();
        let nonce = label_nonce(b"PV-Msg02");
        let mut sealed = seal(&key, &nonce, b"hello");
        assert_eq!(open(&key, &nonce, &sealed).as_deref(), Some(&b"hello"[..]));
        sealed[0] ^= 1;
        assert_eq!(open(&key, &nonce, &sealed), None);
        assert_eq!(open(&key, &nonce, &[0; 15]), None);
    }
}
