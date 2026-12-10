//! Ownership tokens.
//!
//! The data owner [derives](Secret::token) the [Token] of an entry from a
//! node-local [Secret] and the key ID: `SHAKE-256(secret ‖ key_id)`.
//! As a sponge, SHAKE-256 isn't prone to length extension, so keying it with the
//! fixed-length secret as prefix makes a MAC without the HMAC construction.
//! See [ADR-0005](../../docs/adr/0005-keyed-shake256-tokens.md).
//! The root only accepts changes of an entry that carry the token of its first
//! Store. Stat uses a [Fingerprint] to tell whether a node owns an entry without
//! exposing the token.
use std::fmt;

use digest::{
    ExtendableOutput as _,
    Update as _,
};
use shake::Shake256;

use crate::key::KeyId;

/// Size of a [Secret] and a [Token] in bytes.
pub const SIZE: usize = 32;

/// Node-local secret the tokens are derived from.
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
        Token(shake256(&[&self.0, &key.to_be_bytes()]))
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
        Fingerprint(shake256(&[&self.0]))
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // tokens are credentials, don't leak them into logs
        write!(f, "Token({:02x}{:02x}..)", self.0[0], self.0[1])
    }
}

/// SHAKE-256 of a [Token], see [Token::fingerprint].
///
/// A [Fingerprint] lets Stat tell a node whether it owns an entry without exposing
/// the token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fingerprint(pub [u8; SIZE]);

/// SHAKE-256 (FIPS 202) of the concatenated `parts`, squeezed to [SIZE] bytes.
fn shake256(parts: &[&[u8]]) -> [u8; SIZE] {
    let mut hasher = Shake256::default();
    for part in parts {
        hasher.update(part);
    }
    let mut output = [0; SIZE];
    hasher.finalize_xof_into(&mut output);
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn shake256_matches_fips_202() {
        // SHAKE-256("abc"), first 32 bytes
        assert_eq!(
            hex(&shake256(&[b"abc"])),
            "483366601360a8771c6863080cc4114d8db44530f8f1e1ee4f94ea37e78b5739"
        );
        // the parts are concatenated
        assert_eq!(shake256(&[b"a", b"bc"]), shake256(&[b"abc"]));
    }

    #[test]
    fn token_and_fingerprint_known_values() {
        // python3 -c 'import hashlib; t = hashlib.shake_256(bytes([1] * 32)
        //   + (1).to_bytes(14, "big")).digest(32); print(t.hex(),
        //   hashlib.shake_256(t).hexdigest(32))'
        let token = Secret::from([1; SIZE]).token(&KeyId::from(1));
        assert_eq!(
            hex(&token.0),
            "8a8110b7d1a3e9b0838638a0959277a18a6b7dbe6bf96da84d5000cb82b71409"
        );
        assert_eq!(
            hex(&token.fingerprint().0),
            "8f9281e55daf96001763b93314c614628f7144d460d628fc175ded7c6d8d674f"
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
