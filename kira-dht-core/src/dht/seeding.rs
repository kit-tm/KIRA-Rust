//! Seeding (docs/dht-proto.md, Section 12.2), reactive: the root gives an entry to a
//! contact that appeared among the replicas, also to a closer one, the new root.

use std::{
    collections::BTreeSet,
    net::Ipv6Addr,
    time::Duration,
};

use super::{
    Dht,
    Scheduled,
    acked_sync::SyncReason,
};
use crate::{
    key::KeyId,
    overlay::Contact,
};

impl Dht {
    /// A valid contact appeared: for every entry this node was root of before
    /// (`was_root`), it seeds the entry at the contact if the contact is among the *k*
    /// closest contacts to the key.
    ///
    /// Nodes that weren't root don't push entries to appearing contacts. If the contact is
    /// closer, it is the new root and is seeded alike: this node keeps the entry as long as
    /// it is a replica, so re-replication repairs a failed seeding.
    pub(super) fn seed(&mut self, contact: &Contact, was_root: &BTreeSet<KeyId>) {
        let k = self.config.redundancy;
        let keys: Vec<KeyId> = {
            let Some(overlay) = self.overlay.as_ref() else {
                return;
            };
            // the contact is already among the contacts; this node doesn't count
            was_root
                .iter()
                .filter(|key| overlay.closer_than(key, &contact.id) < k)
                .copied()
                .collect()
        };
        if !keys.is_empty() {
            tracing::debug!(contact = %contact.id, entries = keys.len(), "Seeding a new contact");
        }
        for key in keys {
            let task = Scheduled::Seed {
                to: contact.address,
                key,
            };
            self.schedule(Duration::ZERO, task);
        }
    }

    /// Runs a scheduled seeding of `key` at `to`.
    pub(super) fn run_seed(&mut self, to: Ipv6Addr, key: KeyId) {
        self.sync_acknowledged(to, key, SyncReason::Seeding);
    }
}
