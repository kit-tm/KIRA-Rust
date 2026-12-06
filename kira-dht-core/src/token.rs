//! Ownership tokens.
//!
//! The data owner [derives](Secret::token) the [Token] of an entry from a
//! node-local [Secret] and the key ID: `HMAC-SHA256(secret, key_id)`.
//! The root only accepts changes of an entry that carry the token of its first
//! Store. Stat uses a [Fingerprint] to tell whether a node owns an entry without
//! exposing the token.
use std::fmt;

use hmac::{
    Hmac,
    KeyInit,
    digest::{
        Digest as _,
        Mac as _,
    },
};
use sha2::Sha256;

use crate::key::KeyId;

/// Size of a [Secret] and a [Token] in bytes.
pub const SIZE: usize = 32;

/// Node-local secret the [Token]s are derived from.
///
/// Never leaves the node.
///
/// # Persistency
///
/// Reading it from a file or drawing it at random is up to the caller.
/// With a persistent secret the owner keeps its entries across restarts.
/// With a random one, entries stored before a restart can't be changed until
/// they expire.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret([u8; SIZE]);

impl Secret {
    /// Size in bytes.
    pub const SIZE: usize = SIZE;

    /// The token of the entry `key` owned by this node.
    pub fn token(&self, key: &KeyId) -> Token {
        Token(hmac_sha256(&self.0, &key.to_be_bytes()))
    }
}

impl From<[u8; SIZE]> for Secret {
    fn from(secret: [u8; SIZE]) -> Self {
        Self(secret)
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Prohibit exposing secret in debug logs.
        f.write_str("Secret(..)")
    }
}

/// Opaque ownership credential of an entry.
///
/// Sent with every Store. The root records it on the initial store and only accepts
/// further changes carrying the same token. As it's bound to its key, a leaked token
/// gives away neither the secret nor other entries.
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
///
/// A [Fingerprint] lets Stat tell a node whether it owns an entry without exposing
/// the token.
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
        let secret = Secret::from([1; SIZE]);
        let a = KeyId::from(1);
        let b = KeyId::from(2);
        assert_eq!(secret.token(&a), secret.token(&a));
        assert_ne!(secret.token(&a), secret.token(&b));
        assert_ne!(secret.token(&a), Secret::from([2; SIZE]).token(&a));
        assert_ne!(secret.token(&a).fingerprint().0, secret.token(&a).0);
    }
}
