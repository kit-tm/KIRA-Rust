//! Expiry and dislodgement (docs/dht-proto.md, Section 15), periodic: the collect deletes
//! expired and dislodged entries.

use std::collections::BTreeSet;

use super::Dht;

impl Dht {
    /// Removes expired entries (including tombstones), and the dislodged entries:
    /// those this node is no replica of and that a closer node confirmed to hold.
    pub(super) fn collect(&mut self) {
        let now = self.now;
        let expired = self.store.collect(now);
        self.reestablish(&BTreeSet::new());

        let dislodged = self.take_dislodged();
        for key in &dislodged {
            self.store.remove(key);
        }
        if expired + dislodged.len() > 0 {
            tracing::debug!(
                expired,
                dislodged = dislodged.len(),
                draining = self.draining_count(),
                stored = self.store.len(),
                "Collected entries"
            );
        }
    }
}
