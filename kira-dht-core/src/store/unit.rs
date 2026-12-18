//! Units of the entries stored on this node (docs/dht-proto.md, Section 4.2): the
//! metadata and value of the whole entry for Single and Array entries, of a pair for
//! Dictionaries.

use super::*;

/// Metadata of a [Unit].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Metadata {
    /// Revision set by the data owner.
    pub revision: u64,
    /// Ownership credential.
    pub token: Token,
    /// Monotonic expiry time.
    pub deadline: Instant,
    /// Last sync sent or received with the current revision.
    pub last_sync: Option<Instant>,
}

impl Metadata {
    /// Whether the unit is still alive at `now`
    ///
    /// Dead units are treated as absent.
    pub fn is_live(&self, now: Instant) -> bool {
        self.deadline > now
    }

    /// Remaining lifetime at `now`.
    pub fn remaining(&self, now: Instant) -> Duration {
        self.deadline.saturating_duration_since(now)
    }
}

/// A set of metadata and its value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unit<V> {
    /// The metadata.
    pub meta: Metadata,
    /// The value.
    ///
    /// [`None`] is a tombstone for a deleted value.
    pub value: Option<V>,
}

impl<V> Unit<V> {
    /// False for a tombstone.
    pub fn exists(&self) -> bool {
        self.value.is_some()
    }
}

/// A locally stored entry.
///
/// A entry may contain dead units until the next [Store::collect].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoredEntry {
    /// One value.
    Single(Unit<Vec<u8>>),
    /// Elements by index, sharing one set of metadata.
    Array(Unit<Elements>),
    /// Pairs by identifier, each with its own metadata.
    Dictionary(BTreeMap<String, Unit<Vec<u8>>>),
}

/// A unit of a [StoredEntry], whatever the type of its value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnitRef<'a> {
    /// Identifier of a pair.
    ///
    /// [`None`] for Single and Array entries.
    pub id: Option<&'a str>,
    /// The metadata.
    pub meta: &'a Metadata,
    /// False for a tombstone.
    pub exists: bool,
    /// Size of the value in bytes.
    pub size: usize,
}

impl<'a> UnitRef<'a> {
    fn new<V>(id: Option<&'a str>, unit: &'a Unit<V>, size: impl Fn(&V) -> usize) -> Self {
        Self {
            id,
            meta: &unit.meta,
            exists: unit.exists(),
            size: unit.value.as_ref().map_or(0, size),
        }
    }
}

impl StoredEntry {
    /// Type of the entry.
    pub fn entry_type(&self) -> EntryType {
        match self {
            Self::Single(_) => EntryType::Single,
            Self::Array(_) => EntryType::Array,
            Self::Dictionary(_) => EntryType::Dictionary,
        }
    }

    /// All units, including dead ones.
    pub fn units(&self) -> impl Iterator<Item = UnitRef<'_>> {
        let (unit, pairs) = match self {
            Self::Single(unit) => (Some(UnitRef::new(None, unit, Vec::len)), None),
            Self::Array(unit) => (Some(UnitRef::new(None, unit, elements_size)), None),
            Self::Dictionary(pairs) => (
                None,
                Some(
                    pairs
                        .iter()
                        .map(|(id, unit)| UnitRef::new(Some(id), unit, Vec::len)),
                ),
            ),
        };
        unit.into_iter().chain(pairs.into_iter().flatten())
    }

    /// The live units at `now`.
    pub fn live(&self, now: Instant) -> impl Iterator<Item = UnitRef<'_>> {
        self.units().filter(move |unit| unit.meta.is_live(now))
    }

    pub(super) fn is_live(&self, now: Instant) -> bool {
        self.live(now).next().is_some()
    }

    /// Removes the dead pairs of a Dictionary.
    ///
    /// Returns whether a live unit is left.
    pub(super) fn retain_live(&mut self, now: Instant) -> bool {
        match self {
            Self::Single(unit) => unit.meta.is_live(now),
            Self::Array(unit) => unit.meta.is_live(now),
            Self::Dictionary(pairs) => {
                pairs.retain(|_, unit| unit.meta.is_live(now));
                !pairs.is_empty()
            }
        }
    }

    /// Metadata of all units.
    pub(super) fn metadata_mut(&mut self) -> impl Iterator<Item = &mut Metadata> {
        let (unit, pairs) = match self {
            Self::Single(unit) => (Some(&mut unit.meta), None),
            Self::Array(unit) => (Some(&mut unit.meta), None),
            Self::Dictionary(pairs) => (None, Some(pairs.values_mut().map(|unit| &mut unit.meta))),
        };
        unit.into_iter().chain(pairs.into_iter().flatten())
    }
}

/// Makes an Array without elements a tombstone: deleting its last element deletes it.
pub(super) fn remove_if_empty(unit: &mut Unit<Elements>) {
    if unit.value.as_ref().is_some_and(Elements::is_empty) {
        unit.value = None;
    }
}

/// Size of the Array `elements` in bytes.
pub(super) fn elements_size(elements: &Elements) -> usize {
    elements.values().map(Vec::len).sum()
}

/// Size of the Array `elements` without the element `index`.
pub(super) fn size_without(elements: &Elements, index: u32) -> usize {
    elements
        .iter()
        .filter(|(i, _)| **i != index)
        .map(|(_, value)| value.len())
        .sum()
}

impl<V: Clone> Unit<V> {
    /// The state of `unit` with its value.
    pub(crate) fn sync_unit(&self, now: Instant) -> SyncUnit<V> {
        SyncUnit {
            revision: self.meta.revision,
            remaining: self.meta.remaining(now),
            token: self.meta.token,
            content: Content::Value(self.value.clone()),
        }
    }
}
