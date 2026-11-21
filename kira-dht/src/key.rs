//! Mapping of application keys to key IDs ([ADR-0004](../../docs/adr/0004-key-to-id-mapping.md)).

use kira_r2kad::domain::NodeId;
use sha2::{
    Digest,
    Sha256,
};

/// NodeID-sized identifier of an entry (DHT-STATE-1).
///
/// Entries are stored at the nodes whose NodeIDs are closest to the key ID.
pub type KeyId = NodeId;

/// Maps an application key to its key ID: SHA-256, truncated to the NodeID width.
///
/// This is the mapping of the existing DHT module, so keys keep their IDs.
pub fn key_id(key: &str) -> KeyId {
    let hash = Sha256::digest(key.as_bytes());
    let mut id = [0u8; NodeId::SIZE];
    id.copy_from_slice(&hash[..NodeId::SIZE]);
    NodeId::from(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_truncated() {
        // sha256("hello") = 2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824
        assert_eq!(key_id("hello").to_string(), "2cf24dba5fb0a30e26e83b2ac5b9");
        assert_ne!(key_id("hello"), key_id("hello "));
    }
}
