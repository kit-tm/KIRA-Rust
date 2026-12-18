//! Re-replication (docs/dht-proto.md, Section 12.4), periodic: replicas exchange digests
//! of their entries, and each round repeats the handover of draining entries (fallback,
//! Section 13.3).

use std::net::Ipv6Addr;

use super::Dht;
use crate::{
    key::KeyId,
    units::Units,
};

impl Dht {
    /// Syncs every entry this node is a replica of at the other *k*−1 replicas with a
    /// digest, unless a sync with the current revision was sent or received within the
    /// restore interval.
    ///
    /// The handover of each draining entry is sent again regardless (fallback), to the
    /// then closest contact, which confirms once it holds the entry.
    pub(super) fn re_replicate(&mut self) {
        let fallbacks = self.draining_keys();
        for key in &fallbacks {
            self.handover(*key);
        }

        let now = self.now;
        let interval = self.config.restore_interval;
        let k = self.config.redundancy;
        let syncs: Vec<(KeyId, Vec<Ipv6Addr>)> = {
            let Some(overlay) = self.overlay.as_ref() else {
                return;
            };
            let store = &self.store;
            store
                .entries(now)
                .filter(|(key, _)| !fallbacks.contains(key))
                .filter(|(key, _)| !store.synced_within(key, interval, now))
                .map(|(key, _)| {
                    let replicas = overlay
                        .other_replicas(key, k)
                        .into_iter()
                        .map(|contact| contact.address)
                        .collect();
                    (*key, replicas)
                })
                .filter(|(_, replicas): &(KeyId, Vec<_>)| !replicas.is_empty())
                .collect()
        };
        for (key, replicas) in syncs {
            self.store.mark_synced(&key, now);
            for replica in replicas {
                self.sync_one_way(replica, key, &Units::All);
            }
        }
    }
}
