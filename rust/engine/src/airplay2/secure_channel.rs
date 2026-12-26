//! HAP style encrypted framing of the RTSP control channel and the event channel:
//! `[u16 LE length (<= 1024)] [ChaCha20-Poly1305 ciphertext] [16 byte tag]`,
//! with the length bytes as additional data and a little-endian frame counter as nonce.

use super::crypto::{self, TAG_LEN};

pub const MAX_FRAME_SIZE: usize = 0x400;

/// Which end of the connection we are.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Side {
    /// The receiver (us): reads with the controller's write key.
    Accessory,
    /// The sender.
    Controller,
}

/// The peer's data can't be trusted (any more): the connection has to be closed.
#[derive(Debug, PartialEq, Eq)]
pub struct ChannelBroken;

pub struct SecureChannel {
    read_key: [u8; 32],
    write_key: [u8; 32],
    read_counter: u64,
    write_counter: u64,
    pending: Vec<u8>,
    failed: bool,
}

impl SecureChannel {
    fn new(secret: &[u8], salt: &str, controller_write: &str, controller_read: &str, side: Side) -> Self {
        let write = crypto::hkdf_sha512(secret, salt, controller_write);
        let read = crypto::hkdf_sha512(secret, salt, controller_read);
        let (read_key, write_key) = match side {
            Side::Accessory => (write, read),
            Side::Controller => (read, write),
        };
        Self { read_key, write_key, read_counter: 0, write_counter: 0, pending: Vec::new(), failed: false }
    }

    pub fn for_control(secret: &[u8], side: Side) -> Self {
        Self::new(secret, "Control-Salt", "Control-Write-Encryption-Key", "Control-Read-Encryption-Key", side)
    }

    pub fn for_events(secret: &[u8], side: Side) -> Self {
        Self::new(secret, "Events-Salt", "Events-Write-Encryption-Key", "Events-Read-Encryption-Key", side)
    }

    /// Appends the data as one or more encrypted frames.
    pub fn encrypt(&mut self, data: &[u8], out: &mut Vec<u8>) {
        for chunk in data.chunks(MAX_FRAME_SIZE) {
            let length = (chunk.len() as u16).to_le_bytes();
            out.extend_from_slice(&length);
            let start = out.len();
            out.extend_from_slice(chunk);
            let nonce = crypto::counter_nonce(self.write_counter);
            self.write_counter += 1;
            let tag = crypto::chacha_encrypt(&self.write_key, &nonce, &length, &mut out[start..]);
            out.extend_from_slice(&tag);
        }
    }

    /// Takes raw bytes from the connection and appends what could be decrypted to `plain`.
    /// After a failure the frame counters are out of step, so every further call fails, too.
    pub fn decrypt(&mut self, data: &[u8], plain: &mut Vec<u8>) -> Result<(), ChannelBroken> {
        if self.failed {
            return Err(ChannelBroken);
        }
        self.pending.extend_from_slice(data);
        let mut pos = 0;
        while let Some((length, rest)) = self.pending[pos..].split_first_chunk::<2>() {
            let n = usize::from(u16::from_le_bytes(*length));
            if n > MAX_FRAME_SIZE {
                return Err(self.fail());
            }
            let Some((cipher, rest)) = rest.split_at_checked(n) else { break };
            let Some((tag, _)) = rest.split_first_chunk::<TAG_LEN>() else { break };
            let start = plain.len();
            plain.extend_from_slice(cipher);
            let nonce = crypto::counter_nonce(self.read_counter);
            if !crypto::chacha_decrypt(&self.read_key, &nonce, length, &mut plain[start..], tag) {
                plain.truncate(start);
                return Err(self.fail());
            }
            self.read_counter += 1;
            pos += 2 + n + TAG_LEN;
        }
        self.pending.drain(..pos);
        Ok(())
    }

    /// True if a part of a frame is waiting for the rest.
    pub fn has_partial_frame(&self) -> bool {
        !self.pending.is_empty()
    }

    fn fail(&mut self) -> ChannelBroken {
        self.failed = true;
        self.pending = Vec::new();
        ChannelBroken
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_directions_in_small_pieces() {
        let secret: [u8; 64] = crypto::random_bytes();
        let mut controller = SecureChannel::for_control(&secret, Side::Controller);
        let mut accessory = SecureChannel::for_control(&secret, Side::Accessory);

        let mut request = b"SETUP rtsp://1.2.3.4/123 RTSP/1.0\r\nCSeq: 3\r\n\r\n".to_vec();
        request.resize(request.len() + 3000, b'x');
        let mut wire = Vec::new();
        controller.encrypt(&request, &mut wire);
        assert_eq!(wire.len(), request.len() + 3 * (2 + 16));

        let mut plain = Vec::new();
        for piece in wire.chunks(7) {
            accessory.decrypt(piece, &mut plain).unwrap();
        }
        assert!(!accessory.has_partial_frame());
        assert_eq!(plain, request);

        let reply = b"RTSP/1.0 200 OK\r\nCSeq: 3\r\n\r\n";
        wire.clear();
        plain.clear();
        accessory.encrypt(reply, &mut wire);
        controller.decrypt(&wire, &mut plain).unwrap();
        assert_eq!(plain, reply);

        // tampering is detected
        wire.clear();
        accessory.encrypt(reply, &mut wire);
        wire[5] ^= 1;
        assert_eq!(controller.decrypt(&wire, &mut plain), Err(ChannelBroken));
    }

    #[test]
    fn failure_is_final() {
        let secret: [u8; 32] = crypto::random_bytes();
        let mut controller = SecureChannel::for_control(&secret, Side::Controller);
        let mut accessory = SecureChannel::for_control(&secret, Side::Accessory);
        let (mut first, mut second, mut plain) = (Vec::new(), Vec::new(), Vec::new());
        controller.encrypt(b"GET /info RTSP/1.0\r\n\r\n", &mut first);
        controller.encrypt(b"GET /info RTSP/1.0\r\n\r\n", &mut second);

        first[4] ^= 1;
        assert!(accessory.decrypt(&first, &mut plain).is_err());
        assert!(accessory.decrypt(&second, &mut plain).is_err());
        assert!(plain.is_empty());

        // a frame which is longer than allowed
        let mut accessory = SecureChannel::for_control(&secret, Side::Accessory);
        assert!(accessory.decrypt(&[0xff, 0xff], &mut plain).is_err());
        assert!(accessory.decrypt(&second, &mut plain).is_err());
    }
}
