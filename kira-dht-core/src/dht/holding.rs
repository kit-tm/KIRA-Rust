//! The holding state of the entries this node holds (docs/dht-proto.md, Section 5.2).
//!
//! ROOT and REPLICA follow from the overlay view and are never stored. DRAINING and
//! DISLODGED depend on what closer nodes confirmed, so they are kept here. Two invariants
//! hold after every input:
//!
//! * H1: every held entry is ROOT, REPLICA, DRAINING or DISLODGED ([Dht::reconcile_holding]).
//! * H2: an entry becomes DISLODGED only by a [Confirmation] of its draining, which only
//!   [Draining::confirm] creates.

use std::net::Ipv6Addr;

use super::{
    Dht,
    Scheduled,
    maintenance::FORWARD_DELAY,
};
use crate::{
    api::Role,
    key::KeyId,
    util::jitter,
};

/// The stored holding state of an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Holding {
    /// Kept until a closer node confirms that it holds the entry.
    Draining(Draining),
    /// This node is no replica, and a closer node holds the entry: deleted by the next
    /// collect.
    Dislodged(Confirmation),
}

/// Why an entry drains.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Draining {
    /// This node was root and transfers the entry to `target`, a closer contact that
    /// appeared: the new root.
    Transfer {
        /// The new root.
        target: Ipv6Addr,
        /// How the transfer is confirmed.
        phase: Phase,
    },
    /// This node is neither root nor replica of the key: the closest contact of each
    /// fallback sync confirms.
    Dislodge,
}

/// How a transfer is confirmed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    /// By the target, acknowledging the sync with the values.
    Direct,
    /// All attempts of the direct sync failed: by the closest contact of a re-replication
    /// round.
    Fallback,
}

/// A closer node confirmed that it holds a draining entry.
///
/// The only way to make an entry DISLODGED (H2); only [Draining::confirm] creates it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Confirmation(());

impl Draining {
    /// Whether an acknowledgement from `from` confirms the draining: only the target of a
    /// direct transfer does, so that a late acknowledgement of an earlier target doesn't
    /// confirm a newer transfer; with fallback, the closest contact of the sync does.
    fn confirm(self, from: Ipv6Addr) -> Option<Confirmation> {
        let confirms = match self {
            Self::Transfer {
                target,
                phase: Phase::Direct,
            } => target == from,
            Self::Transfer {
                phase: Phase::Fallback,
                ..
            }
            | Self::Dislodge => true,
        };
        confirms.then_some(Confirmation(()))
    }

    /// Whether re-replication syncs the entry to get it confirmed.
    pub(super) fn falls_back(self) -> bool {
        !matches!(
            self,
            Self::Transfer {
                phase: Phase::Direct,
                ..
            }
        )
    }
}

impl Dht {
    /// The draining state of `key`, if it drains.
    pub(super) fn draining(&self, key: &KeyId) -> Option<Draining> {
        match self.holding.get(key) {
            Some(Holding::Draining(draining)) => Some(*draining),
            _ => None,
        }
    }

    /// The draining entries whose confirmation falls back to re-replication.
    pub(super) fn draining_fallbacks(&self) -> Vec<KeyId> {
        self.holding
            .iter()
            .filter(|(_, holding)| {
                matches!(holding, Holding::Draining(draining) if draining.falls_back())
            })
            .map(|(key, _)| *key)
            .collect()
    }

    /// ROOT → DRAINING: this node transfers `key` to `target`, a closer contact that
    /// appeared.
    pub(super) fn start_transfer(&mut self, key: KeyId, target: Ipv6Addr) {
        let draining = Draining::Transfer {
            target,
            phase: Phase::Direct,
        };
        self.holding.insert(key, Holding::Draining(draining));
    }

    /// All attempts of the direct sync of the transfer of `key` to `target` failed: the
    /// confirmation falls back to re-replication.
    pub(super) fn transfer_failed(&mut self, key: KeyId, target: Ipv6Addr) {
        if let Some(Holding::Draining(Draining::Transfer {
            target: current,
            phase,
        })) = self.holding.get_mut(&key)
            && *current == target
        {
            *phase = Phase::Fallback;
        }
    }

    /// `from` acknowledged that it holds the entry `key`: DRAINING → REPLICA if this node
    /// is a replica, DRAINING → DISLODGED otherwise.
    pub(super) fn confirmed(&mut self, key: KeyId, from: Ipv6Addr) {
        let Some(confirmation) = self.draining(&key).and_then(|d| d.confirm(from)) else {
            return;
        };
        tracing::debug!(%key, %from, "Transferred an entry");
        if self.is_replica(&key) {
            self.holding.remove(&key);
        } else {
            self.holding.insert(key, Holding::Dislodged(confirmation));
        }
    }

    /// This node obtained values of `key`: they may be newer than what a closer node
    /// confirmed, so a DISLODGED entry drains again.
    pub(super) fn obtained_values(&mut self, key: KeyId) {
        if matches!(self.holding.get(&key), Some(Holding::Dislodged(_))) {
            self.holding.remove(&key);
        }
    }

    /// Removes the DISLODGED entries from the holding state and returns their keys, for
    /// the collect to delete them.
    pub(super) fn take_dislodged(&mut self) -> Vec<KeyId> {
        let dislodged: Vec<KeyId> = self
            .holding
            .iter()
            .filter(|(_, holding)| matches!(holding, Holding::Dislodged(_)))
            .map(|(key, _)| *key)
            .collect();
        for key in &dislodged {
            self.holding.remove(key);
        }
        dislodged
    }

    /// Number of draining entries.
    pub(super) fn draining_count(&self) -> usize {
        self.holding
            .values()
            .filter(|holding| matches!(holding, Holding::Draining(_)))
            .count()
    }

    /// Drops the holding state that doesn't apply anymore:
    ///
    /// * of entries this node doesn't hold anymore, e.g. as they expired;
    /// * DRAINING → ROOT: no valid contact is closer to the key anymore;
    /// * DRAINING (dislodge) → REPLICA and DISLODGED → REPLICA: this node is a replica
    ///   again. A transfer keeps draining while this node is a replica, until confirmed.
    pub(super) fn settle_holding(&mut self) {
        let (store, overlay, now) = (&self.store, self.overlay.as_ref(), self.now);
        let k = self.config.redundancy;
        self.holding.retain(|key, holding| {
            let Some(overlay) = overlay else {
                return false;
            };
            let held = store.get(key, now).is_some();
            let replica = overlay.is_replica(key, k);
            held && !overlay.is_root(key)
                && match holding {
                    Holding::Draining(Draining::Transfer { .. }) => true,
                    Holding::Draining(Draining::Dislodge) | Holding::Dislodged(_) => !replica,
                }
        });
    }

    /// Establishes H1 after an input: settles the holding state, and every entry this node
    /// is neither root nor replica of starts draining unless a closer node confirmed it,
    /// whatever its state was before, also an entry it just received.
    pub(super) fn reconcile_holding(&mut self) {
        self.settle_holding();
        let undrained: Vec<KeyId> = self
            .store
            .entries(self.now)
            .map(|(key, _)| *key)
            .filter(|key| !self.holding.contains_key(key) && self.is_dislodged(key))
            .collect();
        for key in undrained {
            self.start_draining(key);
        }
    }

    /// REPLICA → DRAINING (dislodge), or a received entry of no replica: keeps `key` until
    /// the closest contact confirms that it holds it.
    ///
    /// The first acknowledged sync goes out after `jitter(FORWARD_DELAY)` plus the churn
    /// delay, like a forward; the elements of the entry received meanwhile join it.
    fn start_draining(&mut self, key: KeyId) {
        self.holding
            .insert(key, Holding::Draining(Draining::Dislodge));
        let delay = jitter(&mut self.rng, FORWARD_DELAY);
        self.schedule(delay, Scheduled::Dislodge { key });
    }

    /// Whether this node is neither root nor replica of `key`; never without kirad.
    fn is_dislodged(&self, key: &KeyId) -> bool {
        self.overlay.as_ref().is_some_and(|overlay| {
            !overlay.is_root(key) && !overlay.is_replica(key, self.config.redundancy)
        })
    }

    /// Whether this node is a replica of `key`; always without kirad.
    pub(super) fn is_replica(&self, key: &KeyId) -> bool {
        self.overlay
            .as_ref()
            .is_none_or(|overlay| overlay.is_replica(key, self.config.redundancy))
    }

    /// H1: every entry this node is neither root nor replica of drains or was confirmed.
    pub(super) fn holding_consistent(&self) -> bool {
        self.store
            .entries(self.now)
            .all(|(key, _)| !self.is_dislodged(key) || self.holding.contains_key(key))
    }

    /// The holding state of the held entry `key`, for diagnostics.
    pub(super) fn role(&self, key: &KeyId) -> Role {
        match (&self.overlay, self.holding.get(key)) {
            // without kirad, this node is the root of every key (DHT-21)
            (None, _) => Role::Root,
            (Some(overlay), _) if overlay.is_root(key) => Role::Root,
            (_, Some(Holding::Draining(_))) => Role::Draining,
            (_, Some(Holding::Dislodged(_))) => Role::Dislodged,
            _ if self.is_replica(key) => Role::Replica,
            // H1 is established after every input
            _ => Role::Draining,
        }
    }
}
