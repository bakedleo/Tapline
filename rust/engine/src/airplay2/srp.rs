//! SRP-6a with the RFC 5054 3072-bit group and SHA-512, as used by the HomeKit and AirPlay 2 pairing.

use std::sync::LazyLock;

use num_bigint::BigUint;

use super::crypto::{constant_time_eq, random_bytes, sha512};

/// The group's prime (identical to the RFC 3526 MODP prime), the generator is 5.
const PRIME_HEX: &str = include_str!("group3072.hex");
const GROUP_LEN: usize = 384;

struct Group {
    n: BigUint,
    g: BigUint,
    /// k = H(N | PAD(g))
    k: BigUint,
}

static GROUP: LazyLock<Group> = LazyLock::new(|| {
    let n = BigUint::parse_bytes(PRIME_HEX.trim().as_bytes(), 16).expect("the built-in prime is valid");
    let g = BigUint::from(5u32);
    let k = BigUint::from_bytes_be(&sha512(&[&n.to_bytes_be(), &pad(&g.to_bytes_be())]));
    Group { n, g, k }
});

fn pad(value: &[u8]) -> Vec<u8> {
    let mut out = vec![0; GROUP_LEN.saturating_sub(value.len())];
    out.extend_from_slice(value);
    out
}

/// x = H(s | H(I | ":" | P))
fn compute_x(user: &str, password: &str, salt: &[u8]) -> BigUint {
    let inner = sha512(&[user.as_bytes(), b":", password.as_bytes()]);
    BigUint::from_bytes_be(&sha512(&[salt, &inner]))
}

/// u = H(PAD(A) | PAD(B))
fn compute_u(a: &[u8], b: &[u8]) -> BigUint {
    BigUint::from_bytes_be(&sha512(&[&pad(a), &pad(b)]))
}

/// M = H(H(N) xor H(g) | H(I) | s | A | B | K)
fn compute_m(user: &str, salt: &[u8], a: &[u8], b: &[u8], k: &[u8]) -> [u8; 64] {
    let mut hn = sha512(&[&GROUP.n.to_bytes_be()]);
    let hg = sha512(&[&GROUP.g.to_bytes_be()]);
    for (x, y) in hn.iter_mut().zip(hg) {
        *x ^= y;
    }
    sha512(&[&hn, &sha512(&[user.as_bytes()]), salt, a, b, k])
}

fn is_zero(n: &BigUint) -> bool {
    n.bits() == 0
}

/// Our side of the pairing.
pub struct SrpServer {
    username: String,
    salt: [u8; 16],
    b: BigUint,
    v: BigUint,
    public_key: Vec<u8>,
}

/// What a successful exchange results in.
#[derive(Debug, PartialEq, Eq)]
pub struct SrpSession {
    pub server_proof: [u8; 64],
    pub key: [u8; 64],
}

impl SrpServer {
    pub fn new(username: &str, password: &str) -> Self {
        let group = &*GROUP;
        let salt = random_bytes();
        let v = group.g.modpow(&compute_x(username, password, &salt), &group.n);
        let b = BigUint::from_bytes_be(&random_bytes::<32>());
        // B = (k*v + g^b) % N
        let public_key = ((&group.k * &v + group.g.modpow(&b, &group.n)) % &group.n).to_bytes_be();
        Self { username: username.to_owned(), salt, b, v, public_key }
    }

    pub fn salt(&self) -> &[u8] {
        &self.salt
    }

    pub fn public_key(&self) -> &[u8] {
        &self.public_key
    }

    /// Checks the client's public key A and its proof M1.
    pub fn verify_client(&self, a_bytes: &[u8], proof: &[u8]) -> Option<SrpSession> {
        let group = &*GROUP;
        // A is a number modulo N (sent without padding)
        if a_bytes.is_empty() || a_bytes.len() > GROUP_LEN {
            return None;
        }
        let a = BigUint::from_bytes_be(a_bytes);
        let u = compute_u(a_bytes, &self.public_key);
        // safeguard: the session key would be predictable
        if is_zero(&(&a % &group.n)) || is_zero(&u) {
            return None;
        }
        // S = (A * v^u) ^ b % N
        let s = (a * self.v.modpow(&u, &group.n) % &group.n).modpow(&self.b, &group.n);
        let key = sha512(&[&s.to_bytes_be()]);
        let expected = compute_m(&self.username, &self.salt, a_bytes, &self.public_key, &key);
        constant_time_eq(&expected, proof)
            .then(|| SrpSession { server_proof: sha512(&[a_bytes, &expected, &key]), key })
    }
}

/// The sender's side (for the tests and the simulated sender).
pub struct SrpClient {
    username: String,
    password: String,
    a: BigUint,
    public_key: Vec<u8>,
}

impl SrpClient {
    pub fn new(username: &str, password: &str) -> Self {
        let a = BigUint::from_bytes_be(&random_bytes::<32>());
        let public_key = GROUP.g.modpow(&a, &GROUP.n).to_bytes_be();
        Self { username: username.to_owned(), password: password.to_owned(), a, public_key }
    }

    pub fn public_key(&self) -> &[u8] {
        &self.public_key
    }

    /// Returns the client's proof M1 and the session (with the proof expected from the server).
    pub fn process_challenge(&self, salt: &[u8], b_bytes: &[u8]) -> Option<([u8; 64], SrpSession)> {
        let group = &*GROUP;
        let b = BigUint::from_bytes_be(b_bytes) % &group.n;
        if is_zero(&b) {
            return None;
        }
        let u = compute_u(&self.public_key, b_bytes);
        let x = compute_x(&self.username, &self.password, salt);
        // S = (B - k * g^x) ^ (a + u * x) % N
        let kgx = &group.k * group.g.modpow(&x, &group.n) % &group.n;
        let base = (b + &group.n - kgx) % &group.n;
        let s = base.modpow(&(&self.a + u * x), &group.n);
        let key = sha512(&[&s.to_bytes_be()]);
        let proof = compute_m(&self.username, salt, &self.public_key, b_bytes, &key);
        let server_proof = sha512(&[&self.public_key, &proof, &key]);
        Some((proof, SrpSession { server_proof, key }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exchange() {
        assert_eq!(GROUP.n.bits(), 3072);
        let server = SrpServer::new("Pair-Setup", "3939");
        let client = SrpClient::new("Pair-Setup", "3939");
        let (proof, session) = client.process_challenge(server.salt(), server.public_key()).unwrap();
        assert_eq!(server.verify_client(client.public_key(), &proof), Some(session));

        let wrong = SrpClient::new("Pair-Setup", "1234");
        let (proof, _) = wrong.process_challenge(server.salt(), server.public_key()).unwrap();
        assert_eq!(server.verify_client(wrong.public_key(), &proof), None);
    }

    #[test]
    fn rejects_invalid_values() {
        let server = SrpServer::new("Pair-Setup", "3939");
        let client = SrpClient::new("Pair-Setup", "3939");
        let (proof, _) = client.process_challenge(server.salt(), server.public_key()).unwrap();
        assert_eq!(server.verify_client(&[0; 384], &proof), None);
        assert_eq!(server.verify_client(&GROUP.n.to_bytes_be(), &proof), None);
        assert_eq!(server.verify_client(&[], &proof), None);
        let mut large = [0; 385];
        large[0] = 1;
        assert_eq!(server.verify_client(&large, &proof), None);
        assert_eq!(server.verify_client(client.public_key(), &proof[..63]), None);
        // the valid values are still accepted
        assert!(server.verify_client(client.public_key(), &proof).is_some());
    }
}
