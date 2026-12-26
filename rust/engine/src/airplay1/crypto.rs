//! The cryptography of AirPlay 1: the RSA key of the AirPort Express, AES-128-CBC for the audio and
//! the digest authentication for the password.

use super::key::AIRPORT_KEY;
use crate::airplay2::crypto::constant_time_eq;
use aes::cipher::{BlockModeDecrypt, KeyIvInit, block_padding::NoPadding};
use base64::Engine;
use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use md5::{Digest, Md5};
use std::ptr;
use windows::Win32::Security::Cryptography::*;
use windows::core::PCWSTR;

/// Senders leave the padding out.
const BASE64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new()
        .with_encode_padding(false)
        .with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

pub fn base64_encode(data: &[u8]) -> String {
    BASE64.encode(data)
}

/// Line breaks and spaces are ignored.
pub fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let text: String = text.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    BASE64.decode(text).ok()
}

/// The key every AirPlay 1 receiver proves to have.
pub struct AirportKey {
    algorithm: BCRYPT_ALG_HANDLE,
    key: BCRYPT_KEY_HANDLE,
}

// SAFETY: BCrypt handles may be used by any thread; this type never changes the key's properties,
// and signing and decrypting with one key from several threads is supported by CNG
unsafe impl Send for AirportKey {}
// SAFETY: as above
unsafe impl Sync for AirportKey {}

impl AirportKey {
    pub fn new() -> std::io::Result<Self> {
        let blob = base64_decode(AIRPORT_KEY).ok_or(std::io::ErrorKind::InvalidData)?;
        let mut this = Self { algorithm: BCRYPT_ALG_HANDLE::default(), key: BCRYPT_KEY_HANDLE::default() };
        // SAFETY: the out pointers are valid for the calls, the blob is passed with its length;
        // the drop closes what has been opened
        unsafe {
            BCryptOpenAlgorithmProvider(
                &mut this.algorithm,
                BCRYPT_RSA_ALGORITHM,
                PCWSTR::null(),
                BCRYPT_OPEN_ALGORITHM_PROVIDER_FLAGS(0),
            )
            .ok()?;
            BCryptImportKeyPair(this.algorithm, None, BCRYPT_RSAFULLPRIVATE_BLOB, &mut this.key, &blob, 0)
                .ok()?;
        }
        Ok(this)
    }

    /// PKCS#1 signature of the raw data (at most 245 bytes), as the answer to an Apple-Challenge.
    pub fn sign(&self, data: &[u8]) -> Option<Vec<u8>> {
        // (no hash id: the data itself is padded and signed)
        let padding = BCRYPT_PKCS1_PADDING_INFO { pszAlgId: PCWSTR::null() };
        let mut signature = vec![0; 256];
        let mut size = 0;
        // SAFETY: the padding info outlives the call, the buffers are passed with their lengths
        unsafe {
            BCryptSignHash(
                self.key,
                Some(ptr::from_ref(&padding).cast()),
                data,
                Some(&mut signature),
                &mut size,
                BCRYPT_PAD_PKCS1,
            )
        }
        .ok()
        .ok()?;
        signature.truncate(size as usize);
        Some(signature)
    }

    /// Decrypts the AES key of an ANNOUNCE (OAEP).
    pub fn decrypt(&self, data: &[u8]) -> Option<Vec<u8>> {
        let padding = BCRYPT_OAEP_PADDING_INFO {
            pszAlgId: BCRYPT_SHA1_ALGORITHM,
            pbLabel: ptr::null_mut(),
            cbLabel: 0,
        };
        let mut plain = vec![0; 256];
        let mut size = 0;
        // SAFETY: the padding info outlives the call, the buffers are passed with their lengths
        unsafe {
            BCryptDecrypt(
                self.key,
                Some(data),
                Some(ptr::from_ref(&padding).cast()),
                None,
                Some(&mut plain),
                &mut size,
                BCRYPT_PAD_OAEP,
            )
        }
        .ok()
        .ok()?;
        plain.truncate(size as usize);
        Some(plain)
    }
}

impl Drop for AirportKey {
    fn drop(&mut self) {
        // SAFETY: the handles are ours and not used any more
        unsafe {
            if !self.key.is_invalid() {
                let _ = BCryptDestroyKey(self.key);
            }
            if !self.algorithm.is_invalid() {
                let _ = BCryptCloseAlgorithmProvider(self.algorithm, 0);
            }
        }
    }
}

/// The key of an encrypted audio stream.
#[derive(Clone, Copy)]
pub struct AudioKey {
    pub key: [u8; 16],
    pub iv: [u8; 16],
}

impl AudioKey {
    /// Every packet starts with the same IV; the rest after the last whole block isn't encrypted.
    pub fn decrypt(&self, packet: &mut [u8]) {
        let whole = packet.len() / 16 * 16;
        let cipher = cbc::Decryptor::<aes::Aes128>::new(&self.key.into(), &self.iv.into());
        // (whole blocks without padding can't fail)
        let _ = cipher.decrypt_padded::<NoPadding>(&mut packet[..whole]);
    }
}

fn md5_hex(text: &str) -> String {
    Md5::digest(text.as_bytes()).iter().map(|b| format!("{b:02X}")).collect()
}

#[derive(Debug, PartialEq, Eq)]
pub enum DigestResult {
    Ok,
    Wrong,
    /// The right password, but for another nonce: the sender may retry without asking the user.
    Stale,
}

/// `key="value"` pairs, separated by commas.
fn quoted_value<'a>(header: &'a str, key: &str) -> Option<&'a str> {
    let mut rest = header;
    while let Some((name, after)) = rest.split_once('=') {
        let (value, next) = after.trim_start().strip_prefix('"')?.split_once('"')?;
        if name.trim_matches([' ', '\t', ',']).eq_ignore_ascii_case(key) {
            return Some(value);
        }
        rest = next;
    }
    None
}

/// Checks an Authorization header as RAOP senders make it (RFC 2617 without qop; the inner hashes
/// are in uppercase). The realm and the nonce are the ones issued on this connection.
pub fn check_digest(
    authorization: &str,
    method: &str,
    target: &str,
    password: &str,
    realm: &str,
    nonce: &str,
) -> DigestResult {
    let fields = match authorization.split_at_checked(7) {
        Some((scheme, fields)) if scheme.eq_ignore_ascii_case("digest ") => fields,
        _ => return DigestResult::Wrong,
    };
    let field = |key| quoted_value(fields, key).unwrap_or("");
    let response = field("response").to_ascii_uppercase();
    if nonce.is_empty() || field("realm") != realm || field("uri") != target || response.is_empty() {
        return DigestResult::Wrong;
    }
    let secret = md5_hex(&format!("{}:{realm}:{password}", field("username")));
    let request = md5_hex(&format!("{method}:{target}"));
    let matches = |nonce: &str| {
        constant_time_eq(md5_hex(&format!("{secret}:{nonce}:{request}")).as_bytes(), response.as_bytes())
    };
    let theirs = field("nonce");
    if matches(nonce) {
        DigestResult::Ok
    } else if !theirs.is_empty() && theirs != nonce && matches(theirs) {
        DigestResult::Stale
    } else {
        DigestResult::Wrong
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// What a sender does with a password.
    pub fn authorization(method: &str, target: &str, password: &str, realm: &str, nonce: &str) -> String {
        let secret = md5_hex(&format!("iTunes:{realm}:{password}"));
        let request = md5_hex(&format!("{method}:{target}"));
        let response = md5_hex(&format!("{secret}:{nonce}:{request}"));
        format!(
            "Digest username=\"iTunes\", realm=\"{realm}\", nonce=\"{nonce}\", uri=\"{target}\", response=\"{response}\""
        )
    }

    #[test]
    fn checks_passwords() {
        let check = |auth: &str, target: &str| check_digest(auth, "ANNOUNCE", target, "secret", "Büro", "N1");
        let auth = authorization("ANNOUNCE", "rtsp://a/1", "secret", "Büro", "N1");
        assert_eq!(check(&auth, "rtsp://a/1"), DigestResult::Ok);
        assert_eq!(check(&auth.replace("Digest", "digest"), "rtsp://a/1"), DigestResult::Ok);
        assert_eq!(check(&auth, "rtsp://a/2"), DigestResult::Wrong);
        let auth = authorization("ANNOUNCE", "rtsp://a/1", "secret", "Büro", "N2");
        assert_eq!(check(&auth, "rtsp://a/1"), DigestResult::Stale);
        for (password, realm) in [("other", "Büro"), ("secret", "other")] {
            let auth = authorization("ANNOUNCE", "rtsp://a/1", password, realm, "N1");
            assert_eq!(check(&auth, "rtsp://a/1"), DigestResult::Wrong);
        }
        for garbage in ["", "Basic abcdefg", "Digest ", "Digest =", "Digest a=\"", "ääääääää", "Digest realm"]
        {
            assert_eq!(check(garbage, "rtsp://a/1"), DigestResult::Wrong);
        }
        assert_eq!(md5_hex("abc"), "900150983CD24FB0D6963F7D28E17F72");
    }

    #[test]
    fn uses_the_airport_key() {
        let rsa = AirportKey::new().unwrap();
        assert_eq!(rsa.sign(&[1; 32]).unwrap().len(), 256);
        assert!(rsa.sign(&[1; 1000]).is_none());
        assert!(rsa.decrypt(&[0x42; 256]).is_none());
        assert!(rsa.decrypt(&[0x42; 1000]).is_none());
        assert!(rsa.decrypt(&[]).is_none());
    }

    /// The sender's side: the public half of the key.
    pub fn encrypt_for_receiver(rsa: &AirportKey, data: &[u8]) -> Vec<u8> {
        let padding = BCRYPT_OAEP_PADDING_INFO {
            pszAlgId: BCRYPT_SHA1_ALGORITHM,
            pbLabel: ptr::null_mut(),
            cbLabel: 0,
        };
        let mut out = vec![0; 256];
        let mut size = 0;
        // SAFETY: as in `decrypt`
        unsafe {
            BCryptEncrypt(
                rsa.key,
                Some(data),
                Some(ptr::from_ref(&padding).cast()),
                None,
                Some(&mut out),
                &mut size,
                BCRYPT_PAD_OAEP,
            )
        }
        .ok()
        .unwrap();
        out
    }

    #[test]
    fn decrypts_the_audio_key() {
        let rsa = AirportKey::new().unwrap();
        let sealed = encrypt_for_receiver(&rsa, &[7; 16]);
        assert_eq!(rsa.decrypt(&sealed).unwrap(), [7; 16]);
    }

    #[test]
    fn decrypts_whole_blocks_only() {
        // NIST SP 800-38A F.2.2 (first block)
        let hex = |s: &str| -> Vec<u8> {
            (0..s.len() / 2).map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap()).collect()
        };
        let key = AudioKey {
            key: hex("2b7e151628aed2a6abf7158809cf4f3c").try_into().unwrap(),
            iv: hex("000102030405060708090a0b0c0d0e0f").try_into().unwrap(),
        };
        let mut data = hex("7649abac8119b246cee98e9b12e9197d010203");
        key.decrypt(&mut data);
        assert_eq!(data, hex("6bc1bee22e409f96e93d7e117393172a010203"));
        key.decrypt(&mut []);
    }

    #[test]
    fn base64_with_and_without_padding() {
        assert_eq!(base64_encode(b"f"), "Zg");
        assert_eq!(base64_decode("Zg==").unwrap(), b"f");
        assert_eq!(base64_decode("Zg").unwrap(), b"f");
        assert_eq!(base64_decode("Zm9v\r\nZm8").unwrap(), b"foofo");
        assert!(base64_decode("*").is_none());
    }
}
