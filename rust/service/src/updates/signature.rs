//! Is a downloaded installer a release of Tapline? `SHA256SUMS` is signed by the release key in the format of
//! minisign (<https://jedisct1.github.io/minisign/>); its signed comment names the version, and the installer's
//! checksum is in it.

use base64::prelude::{BASE64_STANDARD, Engine};
use blake2::Blake2b512;
use ed25519_dalek::{Signature, VerifyingKey};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::path::Path;

/// The public half (the private one stays on the PC where releases are made).
pub const RELEASE_KEY: &str = "RWQX8+DhczA46aUmHTbzqzsrS/Ebz0vhsaR+ghBFWtP+lCUQFjl9KhPs";

pub const SUMS: &str = "SHA256SUMS";
pub const SIGNATURE: &str = "SHA256SUMS.minisig";

pub fn installer_name(version: &str) -> String {
    format!("Tapline-{version}-x64-setup.exe")
}

fn decode<const N: usize>(text: &str) -> Option<[u8; N]> {
    BASE64_STANDARD.decode(text.trim()).ok()?.try_into().ok()
}

/// Returns the signed comment.
fn verify(key: &str, data: &[u8], signature: &str) -> Result<String, &'static str> {
    const DAMAGED: &str = "the signature is damaged";
    let key: [u8; 42] = decode(key).ok_or("the key is damaged")?;
    let (key_id, key) = key[2..].split_at(8);
    let key = key.try_into().ok().and_then(|key| VerifyingKey::from_bytes(key).ok());
    let key = key.ok_or("the key is damaged")?;

    let mut lines = signature.lines().skip(1);
    let mut line = || lines.next().ok_or("the signature file is not a minisign signature");
    let (first, comment, second) = (line()?, line()?, line()?);
    let comment =
        comment.strip_prefix("trusted comment: ").ok_or("the signature file is not a minisign signature")?;
    let first: [u8; 74] = decode(first).ok_or(DAMAGED)?;
    let second: [u8; 64] = decode(second).ok_or(DAMAGED)?;
    let (algorithm, signed) = first.split_at(2);
    let (id, signed) = signed.split_at(8);
    if id != key_id {
        return Err("signed with another key");
    }
    // ("Ed", the older kind, signs the data itself; no release has it)
    if algorithm != b"ED" {
        return Err("unknown signature algorithm");
    }
    let signed_data = Signature::from_slice(signed).map_err(|_| DAMAGED)?;
    key.verify_strict(&Blake2b512::digest(data), &signed_data)
        .map_err(|_| "the signature does not match the file")?;
    let with_comment = [signed, comment.as_bytes()].concat();
    key.verify_strict(&with_comment, &Signature::from_bytes(&second))
        .map_err(|_| "the signed comment was changed")?;
    Ok(comment.into())
}

fn sha256(file: &Path) -> std::io::Result<String> {
    let mut hash = Sha256::new();
    std::io::copy(&mut File::open(file)?, &mut HashWriter(&mut hash))?;
    Ok(hash.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

struct HashWriter<'a>(&'a mut Sha256);

impl std::io::Write for HashWriter<'_> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.0.update(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Checks the installer of this version in a folder, with the two files that were published with it.
pub fn verify_release(key: &str, folder: &Path, version: &str) -> Result<(), String> {
    let read = |name| std::fs::read(folder.join(name)).map_err(|_| format!("{name} is missing"));
    let sums = read(SUMS)?;
    let comment = verify(key, &sums, &String::from_utf8_lossy(&read(SIGNATURE)?))?;
    // an earlier release can't be passed off as this one
    if !comment.split_whitespace().any(|word| word.strip_prefix("version:") == Some(version)) {
        return Err("the signature is for another version".into());
    }
    let name = installer_name(version);
    let sums = String::from_utf8_lossy(&sums);
    // "<hex>  <name>", or "<hex> *<name>"
    let listed = sums.lines().find_map(|line| {
        let (hash, file) = line.split_once(' ')?;
        (file.trim_start_matches([' ', '*']) == name).then_some(hash)
    });
    let listed = listed.ok_or("the installer is not listed in SHA256SUMS")?;
    let hash = sha256(&folder.join(&name)).map_err(|e| format!("the installer can't be read: {e}"))?;
    if hash.eq_ignore_ascii_case(listed) {
        Ok(())
    } else {
        Err("the installer's checksum does not match".into())
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    // made by tests/data/make-test-signature.mjs, like tools/sign-release.mjs does it, with a key for tests
    const TEST_KEY: &str = "RWQBAgMEBQYHCOpKbGPinFIKvvVQexMuxfmVR3auvr57kkIe6mkURtIs";
    const TEST_SUMS: &[u8] = include_bytes!("../../../../tests/data/SHA256SUMS");
    const TEST_SIGNATURE: &str = include_str!("../../../../tests/data/SHA256SUMS.minisig");

    /// Puts a signed release into a folder; returns the public key.
    pub fn make_release(folder: &Path, version: &str) -> String {
        let key = SigningKey::from_bytes(&[7; 32]);
        std::fs::create_dir_all(folder).unwrap();
        std::fs::write(folder.join(installer_name(version)), format!("installer of {version}")).unwrap();
        let hash = sha256(&folder.join(installer_name(version))).unwrap();
        let sums = format!("{hash}  {}\n", installer_name(version));
        let signed = key.sign(&Blake2b512::digest(sums.as_bytes())).to_bytes();
        let comment = format!("timestamp:1\tfile:SHA256SUMS\tversion:{version}");
        let second = key.sign(&[&signed, comment.as_bytes()].concat()).to_bytes();
        let first = BASE64_STANDARD.encode([b"ED12345678".as_slice(), &signed].concat());
        let second = BASE64_STANDARD.encode(second);
        std::fs::write(folder.join(SUMS), sums).unwrap();
        let text = format!("untrusted comment: test\n{first}\ntrusted comment: {comment}\n{second}\n");
        std::fs::write(folder.join(SIGNATURE), text).unwrap();
        BASE64_STANDARD.encode([b"Ed12345678".as_slice(), key.verifying_key().as_bytes()].concat())
    }

    #[test]
    fn signatures() {
        let comment = verify(TEST_KEY, TEST_SUMS, TEST_SIGNATURE).unwrap();
        assert!(comment.contains("version:9.9.9"));
        assert!(verify(TEST_KEY, b"other", TEST_SIGNATURE).unwrap_err().contains("does not match"));
        let forged = TEST_SIGNATURE.replace("version:9.9.9", "version:9.9.8");
        assert!(verify(TEST_KEY, TEST_SUMS, &forged).unwrap_err().contains("comment"));
        assert_eq!(verify(RELEASE_KEY, TEST_SUMS, TEST_SIGNATURE), Err("signed with another key"));
        for broken in ["", "a\nb\nc\nd", "a\nb\ntrusted comment: c\nd"] {
            assert!(verify(TEST_KEY, TEST_SUMS, broken).is_err());
        }
    }

    #[test]
    fn releases() {
        let folder = std::env::temp_dir().join(format!("tapline-release-{}", std::process::id()));
        let key = make_release(&folder, "1.2.3");
        verify_release(&key, &folder, "1.2.3").unwrap();
        // the files of one version under the name of another
        std::fs::copy(folder.join(installer_name("1.2.3")), folder.join(installer_name("1.2.4"))).unwrap();
        assert!(verify_release(&key, &folder, "1.2.4").unwrap_err().contains("another version"));
        assert!(verify_release(&key, &folder, "1.2").is_err());
        assert!(verify_release(RELEASE_KEY, &folder, "1.2.3").is_err());
        std::fs::write(folder.join(installer_name("1.2.3")), "changed").unwrap();
        assert!(verify_release(&key, &folder, "1.2.3").unwrap_err().contains("checksum"));
        std::fs::remove_file(folder.join(SIGNATURE)).unwrap();
        assert!(verify_release(&key, &folder, "1.2.3").unwrap_err().contains("missing"));
        std::fs::remove_dir_all(folder).unwrap();
    }
}
