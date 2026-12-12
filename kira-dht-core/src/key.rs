//! Mapping of application keys to key IDs ([ADR-0004](../../docs/adr/0004-key-to-id-mapping.md)).

use kira_r2kad::domain::NodeId;

/// NodeID-sized identifier of an entry.
///
/// Entries are stored at the nodes whose NodeIDs are closest to the key ID.
pub type KeyId = NodeId;

/// Maps an application key to its key ID: SHAKE-256, squeezed to the NodeID width.
///
/// This is the hash function of the PathIDs and of the names kirad registers for DNS
/// ([NodeId::from_shake256]).
pub fn key_id(key: &str) -> KeyId {
    NodeId::from_shake256(key.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shake256_squeezed_to_node_id_width() {
        // python3 -c 'import hashlib; print(hashlib.shake_256(b"hello").hexdigest(14))'
        assert_eq!(key_id("hello").to_string(), "1234075ae4a1e77316cf2d800097");
        assert_ne!(key_id("hello"), key_id("hello "));
    }
}
