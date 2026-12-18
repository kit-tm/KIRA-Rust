//! Units of an entry in transit between holders (docs/dht-proto.md, Section 12.1): carried
//! by a Sync, a Pulled or a Replicate, as a digest or with their values.

use std::{
    collections::{
        BTreeMap,
        BTreeSet,
    },
    time::Duration,
};

use crate::{
    entry::EntryType,
    token::Token,
};

/// Elements of an Array entry by index.
pub type Elements = BTreeMap<u32, Vec<u8>>;

/// Units of an entry selected for a sync.
///
/// Single and Array entries have one unit, which is always selected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Units {
    /// All units.
    All,
    /// The pairs of a Dictionary with these identifiers.
    Pairs(BTreeSet<String>),
}

impl Units {
    pub(crate) fn selects(&self, id: &str) -> bool {
        match self {
            Self::All => true,
            Self::Pairs(ids) => ids.contains(id),
        }
    }
}

/// What a sync carries of a unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Content<V> {
    /// A digest: The metadata only.
    Digest {
        /// False for a tombstone.
        exists: bool,
    },
    /// The value.
    ///
    /// [`None`] for a tombstone.
    Value(Option<V>),
}

/// State of a unit as carried by a sync.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncUnit<V> {
    /// Revision of the unit.
    pub revision: u64,
    /// Remaining lifetime at the sender.
    pub remaining: Duration,
    /// Token of the data owner.
    pub token: Token,
    /// The value, or a digest.
    pub content: Content<V>,
}

/// An entry as carried by a sync.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncEntry {
    /// A Single entry.
    Single(SyncUnit<Vec<u8>>),
    /// An Array.
    Array(SyncUnit<Elements>),
    /// Pairs of a Dictionary.
    Dictionary(BTreeMap<String, SyncUnit<Vec<u8>>>),
}

impl SyncEntry {
    /// Whether it carries digests instead of values.
    pub(crate) fn is_digest(&self) -> bool {
        let digest = |content: &Content<_>| matches!(content, Content::Digest { .. });
        match self {
            Self::Single(unit) => digest(&unit.content),
            Self::Array(unit) => matches!(unit.content, Content::Digest { .. }),
            Self::Dictionary(pairs) => pairs.values().any(|unit| digest(&unit.content)),
        }
    }

    /// All units it carries.
    pub(crate) fn units(&self) -> Units {
        match self {
            Self::Single(_) | Self::Array(_) => Units::All,
            Self::Dictionary(pairs) => Units::Pairs(pairs.keys().cloned().collect()),
        }
    }

    /// Type of the entry.
    pub fn entry_type(&self) -> EntryType {
        match self {
            Self::Single(_) => EntryType::Single,
            Self::Array(_) => EntryType::Array,
            Self::Dictionary(_) => EntryType::Dictionary,
        }
    }
}
