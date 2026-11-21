//! Ownership tokens.
//!
//! The data owner derives the token of an entry from a node-local secret and the key ID:
//! `HMAC-SHA256(secret, key_id)`.
//!
//! The secret is sent with every Store and recorded by the root on the
//! initial store and only accepts further changes carrying the same token.
//!
//! With a persistent secret ([Secret::load_or_create]) the owner keeps its entries across
//! restarts. A random secret ([Secret::random]) is the fallback: entries stored before a
//! restart can't be changed until they expire.

use std::{
    fmt,
    fs,
    io::{
        self,
        Read as _,
        Write as _,
    },
    os::unix::fs::OpenOptionsExt as _,
    path::Path,
};

use hmac::{
    Hmac,
    KeyInit,
    digest::{
        Digest as _,
        Mac as _,
    },
};
use rand::RngExt as _;
use sha2::Sha256;

use crate::key::KeyId;

/// Size of a [Secret] and a [Token] in bytes.
pub const SIZE: usize = 32;

/// Node-local secret the tokens are derived from.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret([u8; SIZE]);

impl Secret {
    /// A random secret.
    pub fn random() -> Self {
        Self(rand::rng().random())
    }

    /// Reads the secret from `path`, or creates the file with a random secret.
    ///
    /// A new file is only readable by its owner.
    pub fn load_or_create(path: &Path) -> io::Result<Self> {
        match fs::File::open(path) {
            Ok(mut file) => {
                let mut secret = [0; SIZE];
                file.read_exact(&mut secret).map_err(|e| {
                    io::Error::new(
                        e.kind(),
                        format!("{} must hold a {SIZE} byte secret: {e}", path.display()),
                    )
                })?;
                Ok(Self(secret))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let secret = Self::random();
                let mut file = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(path)?;
                file.write_all(&secret.0)?;
                file.sync_all()?;
                Ok(secret)
            }
            Err(e) => Err(e),
        }
    }

    /// The token of the entry `key` owned by this node.
    pub fn token(&self, key: &KeyId) -> Token {
        Token(hmac_sha256(&self.0, &key.to_be_bytes()))
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Prohibit exposing secret in debug logs.
        f.write_str("Secret(..)")
    }
}

/// Opaque ownership credential of an entry.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Token(pub [u8; SIZE]);

impl Token {
    /// Identifies the token without revealing it.
    ///
    /// Lets a requester learn whether it owns an entry although Stat never
    /// exposes tokens.
    pub fn fingerprint(&self) -> Fingerprint {
        Fingerprint(Sha256::digest(self.0).into())
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // tokens are credentials, don't leak them into logs
        write!(f, "Token({:02x}{:02x}..)", self.0[0], self.0[1])
    }
}

/// SHA-256 of a [Token], see [Token::fingerprint].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fingerprint(pub [u8; SIZE]);

/// HMAC-SHA256 (RFC 2104).
pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    type HmacSha256 = Hmac<Sha256>;

    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC can take key of any size");
    mac.update(message);
    mac.finalize().into_bytes().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_matches_rfc_4231() {
        // test case 1: key 0x0b * 20, data "Hi There"
        let mut key = [0; SIZE];
        key[..20].fill(0x0b);
        let mac: String = hmac_sha256(&key, b"Hi There")
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(
            mac,
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
    }

    #[test]
    fn tokens_depend_on_secret_and_key() {
        let secret = Secret::random();
        let a = KeyId::from(1);
        let b = KeyId::from(2);
        assert_eq!(secret.token(&a), secret.token(&a));
        assert_ne!(secret.token(&a), secret.token(&b));
        assert_ne!(secret.token(&a), Secret::random().token(&a));
        assert_ne!(secret.token(&a).fingerprint().0, secret.token(&a).0);
    }

    #[test]
    fn secret_file_survives_restarts() {
        let path = std::env::temp_dir().join(format!("kira-dht-secret-{}", std::process::id()));
        let _ = fs::remove_file(&path);

        let created = Secret::load_or_create(&path).unwrap();
        let loaded = Secret::load_or_create(&path).unwrap();
        assert_eq!(created, loaded);
        let mode = fs::metadata(&path).unwrap().permissions();
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777,
            0o600
        );

        fs::write(&path, b"short").unwrap();
        assert!(Secret::load_or_create(&path).is_err());
        fs::remove_file(&path).unwrap();
    }
}
