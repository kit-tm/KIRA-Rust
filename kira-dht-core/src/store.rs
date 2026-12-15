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
    token::{
        Fingerprint,
        Token,
    },
};

/// Elements of an Array entry by index.
pub type Elements = BTreeMap<u32, Vec<u8>>;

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

    fn is_live(&self, now: Instant) -> bool {
        self.live(now).next().is_some()
    }

    /// Removes the dead pairs of a Dictionary.
    ///
    /// Returns whether a live unit is left.
    fn retain_live(&mut self, now: Instant) -> bool {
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
    fn metadata_mut(&mut self) -> impl Iterator<Item = &mut Metadata> {
        let (unit, pairs) = match self {
            Self::Single(unit) => (Some(&mut unit.meta), None),
            Self::Array(unit) => (Some(&mut unit.meta), None),
            Self::Dictionary(pairs) => (None, Some(pairs.values_mut().map(|unit| &mut unit.meta))),
        };
        unit.into_iter().chain(pairs.into_iter().flatten())
    }
}

/// What a request applies to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A Single entry.
    Single,
    /// An element of an Array.
    Index(u32),
    /// A whole Array.
    WholeArray,
    /// A pair of a Dictionary.
    Pair(String),
    /// All pairs of a Dictionary, or of its requester for a Delete or Refresh (APP-1).
    AllPairs,
}

impl Target {
    /// The target of `selector` in an entry of `entry_type`.
    ///
    /// A Single entry takes no selector ([StoreError::Invalid]).
    /// An index on a Dictionary or an identifier on an Array is [StoreError::Unsupported].
    pub fn new(entry_type: EntryType, selector: Option<Selector>) -> Result<Self, StoreError> {
        match (entry_type, selector) {
            (EntryType::Single, None) => Ok(Self::Single),
            (EntryType::Array, None) => Ok(Self::WholeArray),
            (EntryType::Array, Some(Selector::Index(index))) => Ok(Self::Index(index)),
            (EntryType::Dictionary, None) => Ok(Self::AllPairs),
            (EntryType::Dictionary, Some(Selector::Identifier(id))) => Ok(Self::Pair(id)),
            (EntryType::Single, Some(_)) => Err(StoreError::Invalid),
            (EntryType::Array, Some(Selector::Identifier(_)))
            | (EntryType::Dictionary, Some(Selector::Index(_))) => Err(StoreError::Unsupported),
        }
    }

    /// Type of the targeted entry.
    pub fn entry_type(&self) -> EntryType {
        match self {
            Self::Single => EntryType::Single,
            Self::Index(_) | Self::WholeArray => EntryType::Array,
            Self::Pair(_) | Self::AllPairs => EntryType::Dictionary,
        }
    }
}

/// Mode of a Store RPC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreMode {
    /// Writes the value.
    Write(Vec<u8>),
    /// Replaces the value with a tombstone.
    Delete,
    /// Extends the lifetime only.
    Refresh,
}

/// A Store, Delete or Refresh at the root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreRequest {
    /// The entry.
    pub key: KeyId,
    /// What the request applies to.
    pub target: Target,
    /// Revision of the data owner.
    pub revision: u64,
    /// Requested lifetime.
    pub lifetime: Duration,
    /// Token of the data owner.
    pub token: Token,
    /// What to do.
    pub mode: StoreMode,
}

/// Successful Store (`StoreRsp`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stored {
    /// Created a new entry, pair or index, with the granted lifetime.
    Created(Duration),
    /// Updated an existing one, with the granted lifetime.
    Updated(Duration),
}

impl Stored {
    /// The granted lifetime.
    pub fn lifetime(self) -> Duration {
        match self {
            Self::Created(lifetime) | Self::Updated(lifetime) => lifetime,
        }
    }
}

/// Rejection of a Store or of a read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    /// The entry has another type, or the selector doesn't fit the type.
    Unsupported,
    /// The token differs from the stored one.
    Token,
    /// The revision is outdated.
    Outdated {
        /// The stored revision.
        revision: u64,
    },
    /// No live entry, pair or index to delete, refresh or read.
    NotFound,
    /// The value exceeds the size limit of this node.
    TooLarge,
    /// The request is malformed, e.g. a write without a selector on an Array.
    Invalid,
}

/// Metadata of an entry. Never contains a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryStat {
    /// Type of the entry.
    pub entry_type: EntryType,
    /// False if all units are tombstones.
    pub exists: bool,
    /// Highest revision of the units.
    pub revision: u64,
    /// Highest remaining lifetime of the units.
    pub lifetime: Duration,
    /// Whether the requester owns the entry: the selected pair, or any unit.
    pub owned: bool,
    /// Metadata of the selected pair of a Dictionary.
    pub element: Option<UnitStat>,
}

/// Metadata of a pair of a Dictionary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnitStat {
    /// False for a tombstone.
    pub exists: bool,
    /// Revision of the pair.
    pub revision: u64,
    /// Remaining lifetime.
    pub lifetime: Duration,
}

impl From<UnitStat> for ElementStat {
    fn from(stat: UnitStat) -> Self {
        Self {
            exists: stat.exists,
            lifetime: stat.lifetime,
        }
    }
}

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
    fn selects(&self, id: &str) -> bool {
        match self {
            Self::All => true,
            Self::Pairs(ids) => ids.contains(id),
        }
    }
}

/// Who sent a unit to merge, from this node's view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sender {
    /// The root of the key: neither this node nor any valid contact is closer to the key
    /// than the sender. Its state prevails.
    Authoritative,
    /// Any other node.
    Peer,
}

/// What merging a unit did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Merged {
    /// Took the unit: it was newer, or the sender is authoritative.
    Taken,
    /// Holds the revision already; only the lifetime may have changed.
    Current,
    /// Kept the own unit: another owner's or an older one from a peer, or one that
    /// expired or doesn't fit.
    Rejected,
    /// Would take the unit of a digest, but lacks its value.
    NeedsValue,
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

impl<V: Clone> SyncUnit<V> {
    /// The state of `unit` with its value.
    fn new(unit: &Unit<V>, now: Instant) -> Self {
        Self {
            revision: unit.meta.revision,
            remaining: unit.meta.remaining(now),
            token: unit.meta.token,
            content: Content::Value(unit.value.clone()),
        }
    }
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
    /// Type of the entry.
    pub fn entry_type(&self) -> EntryType {
        match self {
            Self::Single(_) => EntryType::Single,
            Self::Array(_) => EntryType::Array,
            Self::Dictionary(_) => EntryType::Dictionary,
        }
    }
}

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

    /// Validates and applies a Store, Delete or Refresh at the root.
    ///
    /// The granted lifetime is `min(requested, max_lifetime)`.
    pub fn store(
        &mut self,
        request: StoreRequest,
        max_lifetime: Duration,
        now: Instant,
    ) -> Result<Stored, StoreError> {
        let lifetime = request.lifetime.min(max_lifetime);
        if let StoreMode::Write(value) = &request.mode {
            // whole-entry writes only exist for Single entries
            if matches!(request.target, Target::WholeArray | Target::AllPairs) {
                return Err(StoreError::Invalid);
            }
            if value.len() > self.max_value_size {
                return Err(StoreError::TooLarge);
            }
        }

        let change = Change {
            request: &request,
            lifetime,
            max_value_size: self.max_value_size,
            now,
        };
        let Some(mut entry) = self.take_live(&request.key, now) else {
            // a free key, also for another type; a rejected request leaves no entry behind
            let entry = change.create()?;
            self.entries.insert(request.key, entry);
            return Ok(Stored::Created(lifetime));
        };
        let result = match (&mut entry, &request.target) {
            (StoredEntry::Single(unit), Target::Single) => change.bytes(unit),
            (StoredEntry::Array(unit), Target::Index(index)) => change.array(unit, Some(*index)),
            (StoredEntry::Array(unit), Target::WholeArray) => change.array(unit, None),
            (StoredEntry::Dictionary(pairs), Target::Pair(id)) => match pairs.get_mut(id) {
                Some(unit) => change.bytes(unit),
                None => change.create_pair(pairs, id),
            },
            (StoredEntry::Dictionary(pairs), Target::AllPairs) => change.all_pairs(pairs),
            // 1. the entry exists and its type differs
            _ => Err(StoreError::Unsupported),
        };
        self.entries.insert(request.key, entry);
        result
    }

    /// Applies a Write or Delete replicated directly by the root (DHT-11) as an authoritative
    /// store (DHT-2): regardless of token and revision, with the lifetime the root granted
    /// instead of the lifetime policy (DHT-4). The token of the request replaces the stored
    /// one; another type replaces the entry.
    ///
    /// Refreshes are replicated as digest syncs instead.
    pub fn store_authoritative(
        &mut self,
        request: StoreRequest,
        now: Instant,
    ) -> Result<(), StoreError> {
        let StoreRequest {
            key,
            target,
            revision,
            lifetime,
            token,
            mode,
        } = request;
        let value = match mode {
            StoreMode::Refresh => return Err(StoreError::Invalid),
            StoreMode::Write(value) if value.len() > self.max_value_size => {
                return Err(StoreError::TooLarge);
            }
            StoreMode::Write(value) => Some(value),
            StoreMode::Delete => None,
        };
        let meta = Metadata {
            revision,
            token,
            deadline: now + lifetime,
            last_sync: Some(now),
        };
        let mut entry = self
            .take_live(&key, now)
            .filter(|entry| entry.entry_type() == target.entry_type());
        let result = store_authoritative(&mut entry, target, value, meta, self.max_value_size);
        if let Some(entry) = entry {
            self.entries.insert(key, entry);
        }
        result
    }

    /// Values of a live entry (Fetch).
    ///
    /// Doesn't change the entry.
    /// Without a selector, returns all elements of an Array or Dictionary.
    pub fn fetch(
        &self,
        key: &KeyId,
        entry_type: Option<EntryType>,
        selector: Option<&Selector>,
        now: Instant,
    ) -> Result<Entry, StoreError> {
        let entry = self.get(key, now).ok_or(StoreError::NotFound)?;
        let target = check_read(entry, entry_type, selector)?;

        let element = |selector, value: &Vec<u8>, meta: &Metadata| Element {
            selector,
            value: value.clone(),
            lifetime: meta.remaining(now),
        };
        let elements: Vec<Element> = match entry {
            StoredEntry::Single(unit) => unit
                .value
                .iter()
                .map(|value| element(None, value, &unit.meta))
                .collect(),
            StoredEntry::Array(unit) => unit
                .value
                .iter()
                .flatten()
                .filter(
                    |&(index, _)| !matches!(target, Target::Index(selected) if selected != *index),
                )
                .map(|(index, value)| element(Some(Selector::Index(*index)), value, &unit.meta))
                .collect(),
            StoredEntry::Dictionary(pairs) => pairs
                .iter()
                .filter(|&(id, unit)| {
                    unit.meta.is_live(now)
                        && !matches!(&target, Target::Pair(selected) if selected != id)
                })
                .filter_map(|(id, unit)| {
                    let value = unit.value.as_ref()?;
                    Some(element(
                        Some(Selector::Identifier(id.clone())),
                        value,
                        &unit.meta,
                    ))
                })
                .collect(),
        };
        // a selected element must exist; a whole Array or Dictionary may be empty
        let all_tombstones = !entry.live(now).any(|unit| unit.exists);
        if (selector.is_some() && elements.is_empty()) || all_tombstones {
            return Err(StoreError::NotFound);
        }
        Ok(Entry {
            entry_type: entry.entry_type(),
            elements,
        })
    }

    /// Metadata of a live entry, including tombstones.
    ///
    /// Doesn't change the entry.
    /// `owner` is the [Fingerprint] of the requester's token.
    pub fn stat(
        &self,
        key: &KeyId,
        entry_type: Option<EntryType>,
        selector: Option<&Selector>,
        owner: &Fingerprint,
        now: Instant,
    ) -> Result<EntryStat, StoreError> {
        let entry = self.get(key, now).ok_or(StoreError::NotFound)?;
        let target = check_read(entry, entry_type, selector)?;

        let owns = |meta: &Metadata| meta.token.fingerprint() == *owner;
        let mut stat = EntryStat {
            entry_type: entry.entry_type(),
            exists: false,
            revision: 0,
            lifetime: Duration::ZERO,
            owned: false,
            element: None,
        };
        for unit in entry.live(now) {
            stat.exists |= unit.exists;
            stat.revision = stat.revision.max(unit.meta.revision);
            stat.lifetime = stat.lifetime.max(unit.meta.remaining(now));
            stat.owned |= owns(unit.meta);
        }
        if let (StoredEntry::Dictionary(pairs), Target::Pair(id)) = (entry, &target) {
            let unit = pairs
                .get(id)
                .filter(|unit| unit.meta.is_live(now))
                .ok_or(StoreError::NotFound)?;
            stat.owned = owns(&unit.meta);
            stat.element = Some(UnitStat {
                exists: unit.exists(),
                revision: unit.meta.revision,
                lifetime: unit.meta.remaining(now),
            });
        }
        Ok(stat)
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
            StoredEntry::Single(unit) => SyncEntry::Single(SyncUnit::new(unit, now)),
            StoredEntry::Array(unit) => SyncEntry::Array(SyncUnit::new(unit, now)),
            StoredEntry::Dictionary(pairs) => SyncEntry::Dictionary(
                pairs
                    .iter()
                    .filter(|(id, unit)| unit.meta.is_live(now) && units.selects(id))
                    .map(|(id, unit)| (id.clone(), SyncUnit::new(unit, now)))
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

    /// Whether a sync of `key` was sent or received within `interval` (DHT-14).
    pub fn synced_within(&self, key: &KeyId, interval: Duration, now: Instant) -> bool {
        self.get(key, now).is_some_and(|entry| {
            entry.live(now).all(|unit| {
                unit.meta
                    .last_sync
                    .is_some_and(|last| now.saturating_duration_since(last) < interval)
            })
        })
    }

    /// Merges an entry received from `sender` and returns the units whose values are
    /// needed: digests of units this node would take but lacks the value of.
    ///
    /// From an [authoritative](Sender::Authoritative) sender, the units are taken
    /// regardless of token and revision, including their lifetime. From a
    /// [peer](Sender::Peer), a unit is only taken from the same owner with a higher
    /// revision, and an existing deadline is never extended.
    pub fn merge(
        &mut self,
        key: KeyId,
        received: SyncEntry,
        sender: Sender,
        now: Instant,
    ) -> Option<Units> {
        let max_value_size = self.max_value_size;
        let mut entry = self.take_live(&key, now);
        if let Some(current) = entry.take_if(|entry| entry.entry_type() != received.entry_type())
            && sender == Sender::Peer
        {
            self.entries.insert(key, current);
            return None;
        }

        let (entry, needed) = match received {
            SyncEntry::Single(received) => {
                let mut unit = match entry {
                    Some(StoredEntry::Single(unit)) => Some(unit),
                    _ => None,
                };
                let fits = |value: &Vec<u8>| value.len() <= max_value_size;
                let needed = merge(&mut unit, received, sender, now, &fits) == Merged::NeedsValue;
                (unit.map(StoredEntry::Single), needed.then_some(Units::All))
            }
            SyncEntry::Array(received) => {
                let mut unit = match entry {
                    Some(StoredEntry::Array(unit)) => Some(unit),
                    _ => None,
                };
                let fits = |value: &Elements| elements_size(value) <= max_value_size;
                let needed = merge(&mut unit, received, sender, now, &fits) == Merged::NeedsValue;
                (unit.map(StoredEntry::Array), needed.then_some(Units::All))
            }
            SyncEntry::Dictionary(received) => {
                let mut pairs = match entry {
                    Some(StoredEntry::Dictionary(pairs)) => pairs,
                    _ => BTreeMap::new(),
                };
                let fits = |value: &Vec<u8>| value.len() <= max_value_size;
                let mut needed = BTreeSet::new();
                for (id, received) in received {
                    let mut unit = pairs.remove(&id);
                    if merge(&mut unit, received, sender, now, &fits) == Merged::NeedsValue {
                        needed.insert(id.clone());
                    }
                    if let Some(unit) = unit {
                        pairs.insert(id, unit);
                    }
                }
                (
                    (!pairs.is_empty()).then_some(StoredEntry::Dictionary(pairs)),
                    (!needed.is_empty()).then_some(Units::Pairs(needed)),
                )
            }
        };
        if let Some(entry) = entry {
            self.entries.insert(key, entry);
        }
        needed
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

/// Checks the expected type and the selector of a read.
fn check_read(
    entry: &StoredEntry,
    entry_type: Option<EntryType>,
    selector: Option<&Selector>,
) -> Result<Target, StoreError> {
    if entry_type.is_some_and(|entry_type| entry_type != entry.entry_type()) {
        return Err(StoreError::Unsupported);
    }
    Target::new(entry.entry_type(), selector.cloned())
}

/// A Store, Delete or Refresh at the root, applied to live units.
struct Change<'a> {
    request: &'a StoreRequest,
    /// The granted lifetime.
    lifetime: Duration,
    max_value_size: usize,
    now: Instant,
}

impl Change<'_> {
    fn deadline(&self) -> Instant {
        self.now + self.lifetime
    }

    /// A new unit written by the request.
    fn unit<V>(&self, value: V) -> Unit<V> {
        Unit {
            meta: Metadata {
                revision: self.request.revision,
                token: self.request.token,
                deadline: self.deadline(),
                last_sync: None,
            },
            value: Some(value),
        }
    }

    /// The entry created by a write to a free key.
    fn create(&self) -> Result<StoredEntry, StoreError> {
        let StoreMode::Write(value) = &self.request.mode else {
            return Err(StoreError::NotFound);
        };
        let value = value.clone();
        match &self.request.target {
            Target::Single => Ok(StoredEntry::Single(self.unit(value))),
            Target::Index(index) => Ok(StoredEntry::Array(
                self.unit(Elements::from([(*index, value)])),
            )),
            Target::Pair(id) => Ok(StoredEntry::Dictionary(BTreeMap::from([(
                id.clone(),
                self.unit(value),
            )]))),
            Target::WholeArray | Target::AllPairs => Err(StoreError::Invalid),
        }
    }

    /// Creates the pair `id`, which `pairs` lacks.
    fn create_pair(
        &self,
        pairs: &mut BTreeMap<String, Unit<Vec<u8>>>,
        id: &str,
    ) -> Result<Stored, StoreError> {
        let StoreMode::Write(value) = &self.request.mode else {
            return Err(StoreError::NotFound);
        };
        pairs.insert(id.to_string(), self.unit(value.clone()));
        Ok(Stored::Created(self.lifetime))
    }

    /// Checks the token and the revision against `unit`.
    ///
    /// `current` is the value a write would replace.
    fn check<V>(&self, unit: &Unit<V>, current: Option<&Vec<u8>>) -> Result<(), StoreError> {
        let request = self.request;
        // 2. the token differs
        if unit.meta.token != request.token {
            return Err(StoreError::Token);
        }
        let revision = unit.meta.revision;
        let outdated = match &request.mode {
            // 3. and 4. lower revision, or the same revision with another value
            StoreMode::Write(value) => {
                request.revision < revision
                    || (request.revision == revision && current != Some(value))
            }
            // 3. lower or equal revision
            StoreMode::Delete => request.revision <= revision,
            // 3. lower revision
            StoreMode::Refresh => request.revision < revision,
        };
        if outdated {
            Err(StoreError::Outdated { revision })
        } else {
            Ok(())
        }
    }

    /// Applies the request to a Single entry or a pair.
    fn bytes(&self, unit: &mut Unit<Vec<u8>>) -> Result<Stored, StoreError> {
        self.check(unit, unit.value.as_ref())?;
        match &self.request.mode {
            StoreMode::Write(value) => {
                let created = !unit.exists();
                unit.value = Some(value.clone());
                Ok(self.written(&mut unit.meta, created))
            }
            StoreMode::Delete => Ok(self.deleted(unit)),
            StoreMode::Refresh => Ok(self.refreshed(&mut unit.meta)),
        }
    }

    /// Applies the request to the element `index` of an Array, or to the whole Array.
    fn array(&self, unit: &mut Unit<Elements>, index: Option<u32>) -> Result<Stored, StoreError> {
        let current = unit
            .value
            .as_ref()
            .zip(index)
            .and_then(|(elements, index)| elements.get(&index));
        self.check(unit, current)?;
        let created = current.is_none();
        match (&self.request.mode, index) {
            (StoreMode::Write(value), Some(index)) => {
                // the size limit holds for the whole array
                let others = unit
                    .value
                    .as_ref()
                    .map_or(0, |elements| size_without(elements, index));
                if others + value.len() > self.max_value_size {
                    return Err(StoreError::TooLarge);
                }
                unit.value
                    .get_or_insert_default()
                    .insert(index, value.clone());
                Ok(self.written(&mut unit.meta, created))
            }
            (StoreMode::Write(_), None) => Err(StoreError::Invalid),
            (StoreMode::Delete, Some(index)) => {
                // deleting an index keeps the array
                let elements = unit.value.as_mut();
                if !elements.is_some_and(|elements| elements.remove(&index).is_some()) {
                    return Err(StoreError::NotFound);
                }
                unit.meta.revision = self.request.revision;
                unit.meta.last_sync = None;
                Ok(Stored::Updated(unit.meta.remaining(self.now)))
            }
            (StoreMode::Delete, None) => Ok(self.deleted(unit)),
            (StoreMode::Refresh, _) => Ok(self.refreshed(&mut unit.meta)),
        }
    }

    /// Applies a Delete or Refresh without selector to all pairs of a
    /// Dictionary owned by the requester.
    ///
    /// Pairs of other owners are left alone.
    fn all_pairs(&self, pairs: &mut BTreeMap<String, Unit<Vec<u8>>>) -> Result<Stored, StoreError> {
        let owned: Vec<&mut Unit<Vec<u8>>> = pairs
            .values_mut()
            .filter(|unit| unit.meta.token == self.request.token)
            .collect();
        // the entry is live, so other owners hold its pairs
        if owned.is_empty() {
            return Err(StoreError::Token);
        }
        // check all pairs before changing any
        for unit in &owned {
            self.check(&**unit, None)?;
        }
        let mut remaining = Duration::ZERO;
        for unit in owned {
            let stored = match self.request.mode {
                StoreMode::Delete => self.deleted(unit),
                _ => self.refreshed(&mut unit.meta),
            };
            remaining = remaining.max(stored.lifetime());
        }
        Ok(Stored::Updated(remaining))
    }

    /// Records a write of the request in `meta`.
    fn written(&self, meta: &mut Metadata, created: bool) -> Stored {
        meta.revision = self.request.revision;
        meta.deadline = self.deadline();
        meta.last_sync = None;
        if created {
            Stored::Created(self.lifetime)
        } else {
            Stored::Updated(self.lifetime)
        }
    }

    /// Replaces the value of `unit` with a tombstone.
    fn deleted<V>(&self, unit: &mut Unit<V>) -> Stored {
        // the tombstone keeps the token and expires with the entry
        unit.value = None;
        unit.meta.revision = self.request.revision;
        unit.meta.last_sync = None;
        Stored::Updated(unit.meta.remaining(self.now))
    }

    /// Extends the lifetime only.
    fn refreshed(&self, meta: &mut Metadata) -> Stored {
        // must not touch any other state
        meta.deadline = self.deadline();
        Stored::Updated(self.lifetime)
    }
}

/// Applies an authoritative Write (`value`) or Delete (`None`) to `entry`, which is live
/// and of the type of `target` if present; leaves `None` if no unit is left.
fn store_authoritative(
    entry: &mut Option<StoredEntry>,
    target: Target,
    value: Option<Vec<u8>>,
    meta: Metadata,
    max_value_size: usize,
) -> Result<(), StoreError> {
    match (target, value) {
        (Target::Single, value) => {
            let current = match entry.take() {
                Some(StoredEntry::Single(unit)) => Some(unit),
                _ => None,
            };
            *entry = Some(StoredEntry::Single(replaced(current, meta, value)));
        }
        (Target::WholeArray, None) => {
            let current = match entry.take() {
                Some(StoredEntry::Array(unit)) => Some(unit),
                _ => None,
            };
            *entry = Some(StoredEntry::Array(replaced(current, meta, None)));
        }
        (Target::Index(index), value) => {
            let Some(StoredEntry::Array(unit)) = entry else {
                let Some(value) = value else {
                    // the root holds the rest of the array; syncs bring it
                    return Err(StoreError::NotFound);
                };
                *entry = Some(StoredEntry::Array(Unit {
                    meta,
                    value: Some(Elements::from([(index, value)])),
                }));
                return Ok(());
            };
            match value {
                Some(value) => {
                    // the whole array must fit, checked before changing anything
                    let others = unit
                        .value
                        .as_ref()
                        .map_or(0, |elements| size_without(elements, index));
                    if others + value.len() > max_value_size {
                        return Err(StoreError::TooLarge);
                    }
                    let mut elements = unit.value.take().unwrap_or_default();
                    elements.insert(index, value);
                    *unit = Unit {
                        meta,
                        value: Some(elements),
                    };
                }
                None => {
                    if let Some(elements) = &mut unit.value {
                        elements.remove(&index);
                    }
                    unit.meta = Metadata {
                        deadline: unit.meta.deadline,
                        ..meta
                    };
                }
            }
        }
        (Target::Pair(id), value) => {
            let mut pairs = match entry.take() {
                Some(StoredEntry::Dictionary(pairs)) => pairs,
                _ => BTreeMap::new(),
            };
            let unit = replaced(pairs.remove(&id), meta, value);
            pairs.insert(id, unit);
            *entry = Some(StoredEntry::Dictionary(pairs));
        }
        // all pairs of the owner
        (Target::AllPairs, None) => {
            if let Some(StoredEntry::Dictionary(pairs)) = entry {
                for unit in pairs
                    .values_mut()
                    .filter(|unit| unit.meta.token == meta.token)
                {
                    unit.value = None;
                    unit.meta.revision = meta.revision;
                    unit.meta.last_sync = meta.last_sync;
                }
            }
        }
        (Target::WholeArray | Target::AllPairs, Some(_)) => return Err(StoreError::Invalid),
    }
    Ok(())
}

/// The unit replacing `current` in an authoritative store.
fn replaced<V>(current: Option<Unit<V>>, mut meta: Metadata, value: Option<V>) -> Unit<V> {
    // a tombstone expires with the unit; a missing one with the root's
    if value.is_none()
        && let Some(current) = current
    {
        meta.deadline = current.meta.deadline;
    }
    Unit { meta, value }
}

/// Merges a `received` unit from `sender` into `unit`.
///
/// See [Store::merge]. Values that don't `fit` the size limit are rejected.
fn merge<V>(
    unit: &mut Option<Unit<V>>,
    received: SyncUnit<V>,
    sender: Sender,
    now: Instant,
    fits: &dyn Fn(&V) -> bool,
) -> Merged {
    if received.remaining.is_zero() {
        return Merged::Rejected;
    }
    if let Content::Value(Some(value)) = &received.content
        && !fits(value)
    {
        return Merged::Rejected;
    }
    let meta = Metadata {
        revision: received.revision,
        token: received.token,
        deadline: now + received.remaining,
        last_sync: Some(now),
    };
    if let Some(current) = unit {
        let same_owner = current.meta.token == meta.token;
        if same_owner && current.meta.revision == meta.revision {
            // the current revision: only the root extends the lifetime
            current.meta.deadline = match sender {
                Sender::Authoritative => meta.deadline,
                Sender::Peer => current.meta.deadline.min(meta.deadline),
            };
            current.meta.last_sync = Some(now);
            return Merged::Current;
        }
        let newer = same_owner && meta.revision > current.meta.revision;
        if sender == Sender::Peer && !newer {
            return Merged::Rejected;
        }
    }
    match received.content {
        Content::Value(value) => {
            *unit = Some(Unit { meta, value });
            Merged::Taken
        }
        Content::Digest { .. } => Merged::NeedsValue,
    }
}

/// Size of the Array `elements` in bytes.
fn elements_size(elements: &Elements) -> usize {
    elements.values().map(Vec::len).sum()
}

/// Size of the Array `elements` without the element `index`.
fn size_without(elements: &Elements, index: u32) -> usize {
    elements
        .iter()
        .filter(|(i, _)| **i != index)
        .map(|(_, value)| value.len())
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::token::Secret;

    const MAX: Duration = Duration::from_secs(1000);
    const HOUR: Duration = Duration::from_secs(3600);

    struct Owner {
        token: Token,
    }

    impl Owner {
        fn new() -> Self {
            Self {
                token: Secret::from(rand::random::<[u8; crate::token::SIZE]>()).token(&KEY),
            }
        }

        fn request(&self, target: Target, revision: u64, mode: StoreMode) -> StoreRequest {
            StoreRequest {
                key: KEY,
                target,
                revision,
                lifetime: Duration::from_secs(100),
                token: self.token,
                mode,
            }
        }

        fn write(&self, target: Target, revision: u64, value: &[u8]) -> StoreRequest {
            self.request(target, revision, StoreMode::Write(value.to_vec()))
        }
    }

    const KEY: KeyId = KeyId::from_const(42);

    fn id(id: &str) -> Option<Selector> {
        Some(Selector::Identifier(id.to_string()))
    }

    fn pair(id: &str) -> Target {
        Target::Pair(id.to_string())
    }

    fn index(index: u32) -> Option<Selector> {
        Some(Selector::Index(index))
    }

    fn values(entry: Entry) -> Vec<(Option<Selector>, Vec<u8>)> {
        entry
            .elements
            .into_iter()
            .map(|element| (element.selector, element.value))
            .collect()
    }

    #[test]
    fn single_write_update_and_read() {
        let mut store = Store::new(100);
        let owner = Owner::new();
        let now = Instant::now();

        let stored = store.store(owner.write(Target::Single, 1, b"a"), MAX, now);
        assert_eq!(stored, Ok(Stored::Created(Duration::from_secs(100))));
        let stored = store.store(owner.write(Target::Single, 2, b"b"), MAX, now);
        assert_eq!(stored, Ok(Stored::Updated(Duration::from_secs(100))));

        let entry = store.fetch(&KEY, None, None, now).unwrap();
        assert_eq!(entry.entry_type, EntryType::Single);
        assert_eq!(values(entry), vec![(None, b"b".to_vec())]);
        assert_eq!(
            store.fetch(&KEY, Some(EntryType::Array), None, now),
            Err(StoreError::Unsupported)
        );
        assert_eq!(
            store.fetch(&KeyId::from(1), None, None, now),
            Err(StoreError::NotFound)
        );
    }

    #[test]
    fn validation_order_of_store() {
        let mut store = Store::new(100);
        let owner = Owner::new();
        let other = Owner::new();
        let now = Instant::now();
        store
            .store(owner.write(Target::Single, 5, b"a"), MAX, now)
            .unwrap();

        // 1. type differs (checked before the token)
        assert_eq!(
            store.store(other.write(Target::Index(0), 9, b"x"), MAX, now),
            Err(StoreError::Unsupported)
        );
        // 2. token differs
        assert_eq!(
            store.store(other.write(Target::Single, 9, b"x"), MAX, now),
            Err(StoreError::Token)
        );
        // 3. lower revision
        assert_eq!(
            store.store(owner.write(Target::Single, 4, b"x"), MAX, now),
            Err(StoreError::Outdated { revision: 5 })
        );
        // 4. same revision, other value
        assert_eq!(
            store.store(owner.write(Target::Single, 5, b"x"), MAX, now),
            Err(StoreError::Outdated { revision: 5 })
        );
        // same revision and value: a retransmission
        assert_eq!(
            store.store(owner.write(Target::Single, 5, b"a"), MAX, now),
            Ok(Stored::Updated(Duration::from_secs(100)))
        );
    }

    #[test]
    fn lifetime_policy_and_expiry() {
        let mut store = Store::new(100);
        let owner = Owner::new();
        let now = Instant::now();
        let mut request = owner.write(Target::Single, 1, b"a");
        request.lifetime = HOUR;

        let granted = store.store(request, Duration::from_secs(10), now).unwrap();
        assert_eq!(granted.lifetime(), Duration::from_secs(10));

        let later = now + Duration::from_secs(4);
        let entry = store.fetch(&KEY, None, None, later).unwrap();
        assert_eq!(entry.elements[0].lifetime, Duration::from_secs(6));
        // reads don't extend the lifetime (DHT-9)
        assert_eq!(
            store.fetch(&KEY, None, None, later).unwrap().elements[0].lifetime,
            Duration::from_secs(6)
        );

        // no stale answers before cleanup (DHT-8)
        let expired = now + Duration::from_secs(10);
        assert_eq!(
            store.fetch(&KEY, None, None, expired),
            Err(StoreError::NotFound)
        );
        assert_eq!(store.len(), 1);
        assert_eq!(store.collect(expired), 1);
        assert!(store.is_empty());

        // others can create the key once it expired
        let other = Owner::new();
        assert!(matches!(
            store.store(other.write(Target::Index(1), 1, b"x"), MAX, expired),
            Ok(Stored::Created(_))
        ));
    }

    #[test]
    fn refresh_only_extends_the_lifetime() {
        let mut store = Store::new(100);
        let owner = Owner::new();
        let now = Instant::now();
        store
            .store(owner.write(Target::Single, 3, b"a"), MAX, now)
            .unwrap();

        let later = now + Duration::from_secs(50);
        let refresh = owner.request(Target::Single, 3, StoreMode::Refresh);
        assert_eq!(
            store.store(refresh.clone(), MAX, later),
            Ok(Stored::Updated(Duration::from_secs(100)))
        );
        let entry = store.fetch(&KEY, None, None, later).unwrap();
        assert_eq!(entry.elements[0].lifetime, Duration::from_secs(100));
        assert_eq!(entry.elements[0].value, b"a");

        let outdated = owner.request(Target::Single, 2, StoreMode::Refresh);
        assert_eq!(
            store.store(outdated, MAX, later),
            Err(StoreError::Outdated { revision: 3 })
        );
        let missing = StoreRequest {
            key: KeyId::from(7),
            ..refresh
        };
        assert_eq!(store.store(missing, MAX, later), Err(StoreError::NotFound));
    }

    #[test]
    fn delete_leaves_a_tombstone() {
        let mut store = Store::new(100);
        let owner = Owner::new();
        let other = Owner::new();
        let now = Instant::now();
        store
            .store(owner.write(Target::Single, 1, b"a"), MAX, now)
            .unwrap();

        // the revision must be higher
        let delete = |revision| owner.request(Target::Single, revision, StoreMode::Delete);
        assert_eq!(
            store.store(delete(1), MAX, now),
            Err(StoreError::Outdated { revision: 1 })
        );
        let later = now + Duration::from_secs(30);
        assert_eq!(
            store.store(delete(2), MAX, later),
            Ok(Stored::Updated(Duration::from_secs(70)))
        );
        assert_eq!(
            store.fetch(&KEY, None, None, later),
            Err(StoreError::NotFound)
        );

        // the tombstone keeps the key for its owner (APP-5)
        let stat = store
            .stat(&KEY, None, None, &owner.token.fingerprint(), later)
            .unwrap();
        assert!(!stat.exists && stat.owned);
        assert_eq!(stat.revision, 2);
        assert_eq!(stat.lifetime, Duration::from_secs(70));
        assert_eq!(
            store.store(other.write(Target::Single, 9, b"x"), MAX, later),
            Err(StoreError::Token)
        );
        assert_eq!(
            store.store(owner.write(Target::Single, 3, b"b"), MAX, later),
            Ok(Stored::Created(Duration::from_secs(100)))
        );
    }

    #[test]
    fn array_elements_share_metadata() {
        let mut store = Store::new(100);
        let owner = Owner::new();
        let now = Instant::now();

        assert!(matches!(
            store.store(owner.write(Target::Index(3), 1, b"c"), MAX, now),
            Ok(Stored::Created(_))
        ));
        assert!(matches!(
            store.store(owner.write(Target::Index(1), 2, b"a"), MAX, now),
            Ok(Stored::Created(_))
        ));
        assert!(matches!(
            store.store(owner.write(Target::Index(1), 3, b"b"), MAX, now),
            Ok(Stored::Updated(_))
        ));
        // a write needs an index
        assert_eq!(
            store.store(owner.write(Target::WholeArray, 4, b"x"), MAX, now),
            Err(StoreError::Invalid)
        );

        let entry = store.fetch(&KEY, None, None, now).unwrap();
        assert_eq!(
            values(entry),
            vec![(index(1), b"b".to_vec()), (index(3), b"c".to_vec())]
        );
        let entry = store.fetch(&KEY, None, index(3).as_ref(), now).unwrap();
        assert_eq!(values(entry), vec![(index(3), b"c".to_vec())]);
        assert_eq!(
            store.fetch(&KEY, None, index(2).as_ref(), now),
            Err(StoreError::NotFound)
        );
        assert_eq!(
            store.fetch(&KEY, None, id("a").as_ref(), now),
            Err(StoreError::Unsupported)
        );

        // deleting an index keeps the array
        let delete = owner.request(Target::Index(1), 4, StoreMode::Delete);
        store.store(delete, MAX, now).unwrap();
        let entry = store.fetch(&KEY, None, None, now).unwrap();
        assert_eq!(values(entry), vec![(index(3), b"c".to_vec())]);
        let delete = owner.request(Target::Index(1), 5, StoreMode::Delete);
        assert_eq!(store.store(delete, MAX, now), Err(StoreError::NotFound));

        // the size limit holds for the whole array
        assert_eq!(
            store.store(owner.write(Target::Index(2), 6, &[0; 100]), MAX, now),
            Err(StoreError::TooLarge)
        );
        assert_eq!(
            store.store(owner.write(Target::Index(2), 6, &[0; 101]), MAX, now),
            Err(StoreError::TooLarge)
        );

        // deleting the whole array
        let delete = owner.request(Target::WholeArray, 7, StoreMode::Delete);
        store.store(delete, MAX, now).unwrap();
        assert_eq!(
            store.fetch(&KEY, None, None, now),
            Err(StoreError::NotFound)
        );
        let local = store.local_elements(&KEY, now);
        assert_eq!(local.len(), 1);
        assert!(!local[0].exists);
    }

    #[test]
    fn dictionary_pairs_have_their_own_owner() {
        let mut store = Store::new(100);
        let alice = Owner::new();
        let bob = Owner::new();
        let now = Instant::now();

        store
            .store(alice.write(pair("a"), 1, b"1"), MAX, now)
            .unwrap();
        store
            .store(alice.write(pair("b"), 2, b"2"), MAX, now)
            .unwrap();
        store
            .store(bob.write(pair("c"), 1, b"3"), MAX, now)
            .unwrap();
        assert_eq!(
            store.store(bob.write(pair("a"), 9, b"x"), MAX, now),
            Err(StoreError::Token)
        );
        // pairs need an identifier
        assert_eq!(
            store.store(alice.write(Target::AllPairs, 3, b"x"), MAX, now),
            Err(StoreError::Invalid)
        );

        let entry = store
            .fetch(&KEY, Some(EntryType::Dictionary), None, now)
            .unwrap();
        assert_eq!(values(entry).len(), 3);

        let stat = store
            .stat(
                &KEY,
                None,
                id("c").as_ref(),
                &alice.token.fingerprint(),
                now,
            )
            .unwrap();
        assert!(!stat.owned);
        assert_eq!(stat.element.unwrap().revision, 1);
        let stat = store
            .stat(&KEY, None, None, &alice.token.fingerprint(), now)
            .unwrap();
        assert!(stat.owned && stat.exists);
        assert_eq!(stat.revision, 2);

        // deleting the whole dictionary only deletes the own pairs
        let delete = alice.request(Target::AllPairs, 2, StoreMode::Delete);
        assert_eq!(
            store.store(delete, MAX, now),
            Err(StoreError::Outdated { revision: 2 })
        );
        let delete = alice.request(Target::AllPairs, 3, StoreMode::Delete);
        store.store(delete, MAX, now).unwrap();
        let entry = store.fetch(&KEY, None, None, now).unwrap();
        assert_eq!(values(entry), vec![(id("c"), b"3".to_vec())]);

        let carol = Owner::new();
        let delete = carol.request(Target::AllPairs, 1, StoreMode::Delete);
        assert_eq!(store.store(delete, MAX, now), Err(StoreError::Token));
    }

    #[test]
    fn selectors_must_fit_the_type() {
        assert_eq!(
            Target::new(EntryType::Single, id("a")),
            Err(StoreError::Invalid)
        );
        assert_eq!(
            Target::new(EntryType::Array, id("a")),
            Err(StoreError::Unsupported)
        );
        assert_eq!(
            Target::new(EntryType::Dictionary, index(0)),
            Err(StoreError::Unsupported)
        );
        assert_eq!(Target::new(EntryType::Dictionary, id("a")), Ok(pair("a")));
        assert_eq!(Target::new(EntryType::Array, None), Ok(Target::WholeArray));

        let mut store = Store::new(100);
        let owner = Owner::new();
        let now = Instant::now();
        store
            .store(owner.write(Target::Single, 1, b"x"), MAX, now)
            .unwrap();
        assert_eq!(
            store.fetch(&KEY, None, index(0).as_ref(), now),
            Err(StoreError::Invalid)
        );
    }

    #[test]
    fn authoritative_store_ignores_token_and_revision() {
        let owner = Owner::new();
        let squatter = Owner::new();
        let now = Instant::now();
        let mut replica = Store::new(100);
        replica
            .store(squatter.write(Target::Single, 9, b"old"), MAX, now)
            .unwrap();

        // a lower revision with another token, and a lifetime above the policy
        let mut write = owner.write(Target::Single, 1, b"new");
        write.lifetime = HOUR;
        replica.store_authoritative(write, now).unwrap();
        let entry = replica.fetch(&KEY, None, None, now).unwrap();
        assert_eq!(entry.elements[0].value, b"new");
        assert_eq!(entry.elements[0].lifetime, HOUR);
        let stat = replica
            .stat(&KEY, None, None, &owner.token.fingerprint(), now)
            .unwrap();
        assert!(stat.owned);
        assert_eq!(stat.revision, 1);
        // the replica is in sync: no re-replication needed right away
        assert!(replica.synced_within(&KEY, Duration::from_secs(1), now));

        // deleting keeps the deadline of the entry
        let later = now + Duration::from_secs(10);
        let delete = owner.request(Target::Single, 2, StoreMode::Delete);
        replica.store_authoritative(delete, later).unwrap();
        let stat = replica
            .stat(&KEY, None, None, &owner.token.fingerprint(), later)
            .unwrap();
        assert!(!stat.exists);
        assert_eq!(stat.lifetime, HOUR - Duration::from_secs(10));

        // refreshes are replicated as digests
        let refresh = owner.request(Target::Single, 2, StoreMode::Refresh);
        assert_eq!(
            replica.store_authoritative(refresh, later),
            Err(StoreError::Invalid)
        );
    }

    #[test]
    fn authoritative_store_of_elements() {
        let alice = Owner::new();
        let bob = Owner::new();
        let now = Instant::now();
        let mut replica = Store::new(100);

        // a missing tombstone is created with the root's remaining lifetime
        let mut delete = alice.request(pair("a"), 3, StoreMode::Delete);
        delete.lifetime = Duration::from_secs(50);
        replica.store_authoritative(delete, now).unwrap();
        let stat = replica
            .stat(
                &KEY,
                None,
                id("a").as_ref(),
                &alice.token.fingerprint(),
                now,
            )
            .unwrap();
        assert_eq!(
            stat.element,
            Some(UnitStat {
                exists: false,
                revision: 3,
                lifetime: Duration::from_secs(50),
            })
        );

        replica
            .store_authoritative(alice.write(pair("b"), 4, b"1"), now)
            .unwrap();
        replica
            .store_authoritative(bob.write(pair("c"), 1, b"2"), now)
            .unwrap();
        let delete = alice.request(Target::AllPairs, 5, StoreMode::Delete);
        replica.store_authoritative(delete, now).unwrap();
        assert_eq!(
            values(replica.fetch(&KEY, None, None, now).unwrap()),
            vec![(id("c"), b"2".to_vec())]
        );

        // another type replaces the entry; arrays need the rest from syncs
        replica
            .store_authoritative(alice.write(Target::Index(2), 6, b"x"), now)
            .unwrap();
        assert_eq!(
            values(replica.fetch(&KEY, None, None, now).unwrap()),
            vec![(index(2), b"x".to_vec())]
        );
        let delete = alice.request(Target::Index(7), 7, StoreMode::Delete);
        replica.store_authoritative(delete, now).unwrap();
        assert_eq!(
            replica.store_authoritative(alice.write(Target::Index(3), 8, &[0; 100]), now),
            Err(StoreError::TooLarge)
        );
        assert_eq!(
            values(replica.fetch(&KEY, None, None, now).unwrap()),
            vec![(index(2), b"x".to_vec())]
        );
    }

    /// The digest of `entry`: its units without values.
    fn digest_of(entry: SyncEntry) -> SyncEntry {
        fn unit<V>(unit: SyncUnit<V>) -> SyncUnit<V> {
            let exists = match &unit.content {
                Content::Value(value) => value.is_some(),
                Content::Digest { exists } => *exists,
            };
            SyncUnit {
                content: Content::Digest { exists },
                ..unit
            }
        }
        match entry {
            SyncEntry::Single(u) => SyncEntry::Single(unit(u)),
            SyncEntry::Array(u) => SyncEntry::Array(unit(u)),
            SyncEntry::Dictionary(pairs) => {
                SyncEntry::Dictionary(pairs.into_iter().map(|(id, u)| (id, unit(u))).collect())
            }
        }
    }

    /// The unit of a Single entry.
    fn single(entry: SyncEntry) -> SyncUnit<Vec<u8>> {
        match entry {
            SyncEntry::Single(unit) => unit,
            other => panic!("not a Single entry: {other:?}"),
        }
    }

    #[test]
    fn merge_by_revision() {
        let owner = Owner::new();
        let now = Instant::now();
        let mut root = Store::new(100);
        let mut replica = Store::new(100);
        root.store(owner.write(Target::Single, 1, b"a"), MAX, now)
            .unwrap();

        // a digest of an unknown entry asks for the value
        let digest = digest_of(root.sync_entry(&KEY, &Units::All, now).unwrap());
        assert!(matches!(
            single(digest.clone()).content,
            Content::Digest { exists: true }
        ));
        assert_eq!(
            replica.merge(KEY, digest.clone(), Sender::Peer, now),
            Some(Units::All)
        );
        assert!(replica.is_empty());

        let full = root.sync_entry(&KEY, &Units::All, now).unwrap();
        assert_eq!(replica.merge(KEY, full.clone(), Sender::Peer, now), None);
        assert_eq!(
            values(replica.fetch(&KEY, None, None, now).unwrap()),
            vec![(None, b"a".to_vec())]
        );
        // the current revision: nothing needed
        assert_eq!(replica.merge(KEY, digest, Sender::Peer, now), None);

        // a newer revision is needed and taken
        root.store(owner.write(Target::Single, 2, b"b"), MAX, now)
            .unwrap();
        let newer = digest_of(root.sync_entry(&KEY, &Units::All, now).unwrap());
        assert_eq!(
            replica.merge(KEY, newer, Sender::Peer, now),
            Some(Units::All)
        );
        let newer = root.sync_entry(&KEY, &Units::All, now).unwrap();
        replica.merge(KEY, newer, Sender::Peer, now);
        assert_eq!(
            values(replica.fetch(&KEY, None, None, now).unwrap()),
            vec![(None, b"b".to_vec())]
        );

        // an older revision is ignored
        assert_eq!(replica.merge(KEY, full, Sender::Peer, now), None);
        assert_eq!(
            values(replica.fetch(&KEY, None, None, now).unwrap()),
            vec![(None, b"b".to_vec())]
        );
    }

    #[test]
    fn peers_never_extend_lifetimes_or_change_owners() {
        let owner = Owner::new();
        let squatter = Owner::new();
        let now = Instant::now();
        let mut root = Store::new(100);
        let mut replica = Store::new(100);
        root.store(owner.write(Target::Single, 1, b"a"), MAX, now)
            .unwrap();
        let unit = single(root.sync_entry(&KEY, &Units::All, now).unwrap());
        replica.merge(KEY, SyncEntry::Single(unit.clone()), Sender::Peer, now);

        // same revision with a longer lifetime
        let longer = SyncEntry::Single(SyncUnit {
            remaining: HOUR,
            ..unit.clone()
        });
        replica.merge(KEY, longer.clone(), Sender::Peer, now);
        let lifetime =
            |store: &Store| store.fetch(&KEY, None, None, now).unwrap().elements[0].lifetime;
        assert_eq!(lifetime(&replica), Duration::from_secs(100));

        // another owner with a higher revision
        let foreign = SyncEntry::Single(SyncUnit {
            token: squatter.token,
            revision: 9,
            content: Content::Value(Some(b"x".to_vec())),
            ..unit
        });
        replica.merge(KEY, foreign.clone(), Sender::Peer, now);
        assert_eq!(
            values(replica.fetch(&KEY, None, None, now).unwrap()),
            vec![(None, b"a".to_vec())]
        );
        // another type
        replica.merge(
            KEY,
            SyncEntry::Dictionary(BTreeMap::new()),
            Sender::Peer,
            now,
        );
        assert_eq!(
            replica.fetch(&KEY, None, None, now).unwrap().entry_type,
            EntryType::Single
        );

        // an authoritative sender prevails (DHT-2)
        replica.merge(KEY, longer, Sender::Authoritative, now);
        assert_eq!(lifetime(&replica), HOUR);
        replica.merge(KEY, foreign, Sender::Authoritative, now);
        assert_eq!(
            values(replica.fetch(&KEY, None, None, now).unwrap()),
            vec![(None, b"x".to_vec())]
        );
    }

    #[test]
    fn dictionaries_merge_per_pair() {
        let alice = Owner::new();
        let now = Instant::now();
        let mut root = Store::new(100);
        let mut replica = Store::new(100);
        root.store(alice.write(pair("a"), 1, b"1"), MAX, now)
            .unwrap();
        root.store(alice.write(pair("b"), 2, b"2"), MAX, now)
            .unwrap();
        let full = root.sync_entry(&KEY, &Units::All, now).unwrap();
        replica.merge(KEY, full, Sender::Peer, now);

        root.store(alice.write(pair("b"), 3, b"3"), MAX, now)
            .unwrap();
        let digest = digest_of(root.sync_entry(&KEY, &Units::All, now).unwrap());
        let needed = replica.merge(KEY, digest, Sender::Peer, now).unwrap();
        assert_eq!(needed, Units::Pairs(BTreeSet::from(["b".to_string()])));

        let full = root.sync_entry(&KEY, &needed, now).unwrap();
        let SyncEntry::Dictionary(pairs) = &full else {
            panic!("not a Dictionary: {full:?}");
        };
        assert_eq!(pairs.len(), 1);
        assert_eq!(replica.merge(KEY, full, Sender::Peer, now), None);
        assert_eq!(
            values(replica.fetch(&KEY, None, None, now).unwrap()),
            vec![(id("a"), b"1".to_vec()), (id("b"), b"3".to_vec())]
        );
    }

    #[test]
    fn syncs_suppress_re_replication() {
        let owner = Owner::new();
        let now = Instant::now();
        let mut store = Store::new(100);
        store
            .store(owner.write(Target::Single, 1, b"a"), MAX, now)
            .unwrap();
        let interval = Duration::from_secs(10);
        assert!(!store.synced_within(&KEY, interval, now));
        store.mark_synced(&KEY, now);
        assert!(store.synced_within(&KEY, interval, now + Duration::from_secs(9)));
        assert!(!store.synced_within(&KEY, interval, now + Duration::from_secs(10)));
        // a new revision needs a sync
        store
            .store(owner.write(Target::Single, 2, b"b"), MAX, now)
            .unwrap();
        assert!(!store.synced_within(&KEY, interval, now));
    }
}
