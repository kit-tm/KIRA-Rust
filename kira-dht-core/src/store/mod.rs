//! Entries stored locally on this node and the rules for changing them.
//!
//! Single and Array entries carry one set of [Metadata] for the whole entry.
//! Each pair of a Dictionary carries its own.
//! A set of metadata together with its value is a [Unit]:
//! The whole entry for Single and Array entries, a pair for Dictionaries.
//! Ownership, revisions, tombstones and lifetimes are per unit.
//!
//! [StoredEntry] has a variant per entry type, so a value always fits its entry.
//! Requests name their [Target], which is checked against the entry type once when it is built.
//!
//! The rules follow the spec section by section: `unit` (Section 4.2), `accept` (Section
//! 10.1), `read` (Section 9) and `merge` (Sections 11 and 14); this module holds the
//! entries and what syncs and the collect need of them (Sections 12.4 and 15).

use std::{
    collections::{
        BTreeMap,
        BTreeSet,
    },
    time::{
        Duration,
        Instant,
    },
};

use crate::{
    entry::{
        Element,
        ElementStat,
        Entry,
        EntryType,
        LocalElement,
        Selector,
    },
    key::KeyId,
    rpc::RpcError,
    token::{
        Fingerprint,
        Token,
    },
};

mod accept;
mod merge;
mod read;
#[cfg(test)]
mod tests;
mod unit;

pub use self::{
    accept::*,
    merge::*,
    read::*,
    unit::*,
};
use crate::units::{
    Content,
    Elements,
    SyncEntry,
    SyncUnit,
    Units,
};

/// The entries stored on this node.
#[derive(Debug, Default)]
pub struct Store {
    entries: BTreeMap<KeyId, StoredEntry>,
    max_value_size: usize,
}

impl Store {
    /// An empty store accepting units of up to `max_value_size` bytes.
    pub fn new(max_value_size: usize) -> Self {
        Self {
            entries: BTreeMap::new(),
            max_value_size,
        }
    }

    /// The entry `key` if it has a live unit.
    pub fn get(&self, key: &KeyId, now: Instant) -> Option<&StoredEntry> {
        self.entries.get(key).filter(|entry| entry.is_live(now))
    }

    /// All entries with a live unit.
    pub fn entries(&self, now: Instant) -> impl Iterator<Item = (&KeyId, &StoredEntry)> {
        self.entries
            .iter()
            .filter(move |(_, entry)| entry.is_live(now))
    }

    /// Removes the entry `key`.
    pub fn remove(&mut self, key: &KeyId) -> Option<StoredEntry> {
        self.entries.remove(key)
    }

    /// Number of entries, including dead ones not collected yet.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no entries are stored.
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Takes the entry `key` out of the store if it has a live unit, without its dead units.
    fn take_live(&mut self, key: &KeyId, now: Instant) -> Option<StoredEntry> {
        self.entries
            .remove(key)
            .and_then(|mut entry| entry.retain_live(now).then_some(entry))
    }

    /// Removes dead units and entries, including tombstones.
    ///
    /// Returns the number of removed entries.
    pub fn collect(&mut self, now: Instant) -> usize {
        let before = self.entries.len();
        self.entries.retain(|_, entry| entry.retain_live(now));
        before - self.entries.len()
    }

    /// The `units` of the live entry `key` with their values, for a sync.
    pub fn sync_entry(&self, key: &KeyId, units: &Units, now: Instant) -> Option<SyncEntry> {
        Some(match self.get(key, now)? {
            StoredEntry::Single(unit) => SyncEntry::Single(unit.sync_unit(now)),
            StoredEntry::Array(unit) => SyncEntry::Array(unit.sync_unit(now)),
            StoredEntry::Dictionary(pairs) => SyncEntry::Dictionary(
                pairs
                    .iter()
                    .filter(|(id, unit)| unit.meta.is_live(now) && units.selects(id))
                    .map(|(id, unit)| (id.clone(), unit.sync_unit(now)))
                    .collect(),
            ),
        })
    }

    /// Records that a sync with the current revisions of `key` was sent or received.
    ///
    /// Suppresses re-replication.
    pub fn mark_synced(&mut self, key: &KeyId, now: Instant) {
        if let Some(entry) = self.entries.get_mut(key) {
            for meta in entry.metadata_mut() {
                meta.last_sync = Some(now);
            }
        }
    }

    /// Whether a sync of `key` was sent or received within `interval`.
    pub fn synced_within(&self, key: &KeyId, interval: Duration, now: Instant) -> bool {
        self.get(key, now).is_some_and(|entry| {
            entry.live(now).all(|unit| {
                unit.meta
                    .last_sync
                    .is_some_and(|last| now.saturating_duration_since(last) < interval)
            })
        })
    }

    /// Elements of the live entries for diagnostics.
    pub fn local_elements(&self, key: &KeyId, now: Instant) -> Vec<LocalElement> {
        let Some(entry) = self.get(key, now) else {
            return Vec::new();
        };
        entry
            .live(now)
            .map(|unit| LocalElement {
                selector: unit.id.map(|id| Selector::Identifier(id.to_string())),
                revision: unit.meta.revision,
                exists: unit.exists,
                lifetime: unit.meta.remaining(now),
                size: unit.size,
            })
            .collect()
    }
}
