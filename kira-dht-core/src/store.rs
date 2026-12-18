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
    /// All pairs of a Dictionary, or of its requester for a Delete or Refresh.
    AllPairs,
}

impl Target {
    /// The target of `selector` in an entry of `entry_type`.
    ///
    /// A Single entry takes no selector ([Rejected::Invalid]).
    /// An index on a Dictionary or an identifier on an Array is [Rejected::Unsupported].
    pub fn new(entry_type: EntryType, selector: Option<Selector>) -> Result<Self, Rejected> {
        match (entry_type, selector) {
            (EntryType::Single, None) => Ok(Self::Single),
            (EntryType::Array, None) => Ok(Self::WholeArray),
            (EntryType::Array, Some(Selector::Index(index))) => Ok(Self::Index(index)),
            (EntryType::Dictionary, None) => Ok(Self::AllPairs),
            (EntryType::Dictionary, Some(Selector::Identifier(id))) => Ok(Self::Pair(id)),
            (EntryType::Single, Some(_)) => Err(Rejected::Invalid),
            (EntryType::Array, Some(Selector::Identifier(_)))
            | (EntryType::Dictionary, Some(Selector::Index(_))) => Err(Rejected::Unsupported),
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
pub enum PublishMode {
    /// Writes the value.
    Write(Vec<u8>),
    /// Replaces the value with a tombstone.
    Delete,
    /// Extends the lifetime only.
    Refresh,
}

/// A Store, Delete or Refresh at the root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Publication {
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
    pub mode: PublishMode,
}

/// Successful Store (`StoreRsp`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Accepted {
    /// Created a new entry, pair or index, with the granted lifetime.
    Created(Duration),
    /// Updated an existing one, with the granted lifetime.
    Updated(Duration),
}

impl Accepted {
    /// The granted lifetime.
    pub fn lifetime(self) -> Duration {
        match self {
            Self::Created(lifetime) | Self::Updated(lifetime) => lifetime,
        }
    }
}

/// Rejection of a Store or of a read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rejected {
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

/// What merging a received entry did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MergeOutcome {
    /// The units of a digest this node would take but lacks the values of: to be pulled.
    pub needed: Option<Units>,
    /// The units this node took with their values: newer than what it held.
    pub taken: Option<Units>,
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
    /// Whether it carries digests instead of values.
    fn is_digest(&self) -> bool {
        let digest = |content: &Content<_>| matches!(content, Content::Digest { .. });
        match self {
            Self::Single(unit) => digest(&unit.content),
            Self::Array(unit) => matches!(unit.content, Content::Digest { .. }),
            Self::Dictionary(pairs) => pairs.values().any(|unit| digest(&unit.content)),
        }
    }

    /// All units it carries.
    fn units(&self) -> Units {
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
    pub fn accept(
        &mut self,
        request: Publication,
        max_lifetime: Duration,
        now: Instant,
    ) -> Result<Accepted, Rejected> {
        let lifetime = request.lifetime.min(max_lifetime);
        if let PublishMode::Write(value) = &request.mode {
            // whole-entry writes only exist for Single entries
            if matches!(request.target, Target::WholeArray | Target::AllPairs) {
                return Err(Rejected::Invalid);
            }
            if value.len() > self.max_value_size {
                return Err(Rejected::TooLarge);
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
            let (entry, accepted) = change.create()?;
            self.entries.insert(request.key, entry);
            return Ok(accepted);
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
            _ => Err(Rejected::Unsupported),
        };
        self.entries.insert(request.key, entry);
        result
    }

    /// Applies a Write or Delete replicated directly by the root as an authoritative
    /// store: regardless of token and revision, with the lifetime the root granted
    /// instead of the lifetime policy. The token of the request replaces the stored
    /// one; another type replaces the entry.
    ///
    /// Refreshes are replicated as digest syncs instead.
    pub fn apply_replicate(&mut self, request: Publication, now: Instant) -> Result<(), Rejected> {
        let Publication {
            key,
            target,
            revision,
            lifetime,
            token,
            mode,
        } = request;
        let value = match mode {
            PublishMode::Refresh => return Err(Rejected::Invalid),
            PublishMode::Write(value) if value.len() > self.max_value_size => {
                return Err(Rejected::TooLarge);
            }
            PublishMode::Write(value) => Some(value),
            PublishMode::Delete => None,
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
        let result = apply_replicate(&mut entry, target, value, meta, self.max_value_size);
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
    ) -> Result<Entry, Rejected> {
        let entry = self.get(key, now).ok_or(Rejected::NotFound)?;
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
            return Err(Rejected::NotFound);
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
    ) -> Result<EntryStat, Rejected> {
        let entry = self.get(key, now).ok_or(Rejected::NotFound)?;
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
        if let (StoredEntry::Array(unit), Target::Index(index)) = (entry, &target) {
            let holds = unit
                .value
                .as_ref()
                .is_some_and(|elements| elements.contains_key(index));
            if !holds {
                return Err(Rejected::NotFound);
            }
            stat.element = Some(UnitStat {
                exists: true,
                revision: unit.meta.revision,
                lifetime: unit.meta.remaining(now),
            });
        }
        if let (StoredEntry::Dictionary(pairs), Target::Pair(id)) = (entry, &target) {
            let unit = pairs
                .get(id)
                .filter(|unit| unit.meta.is_live(now))
                .ok_or(Rejected::NotFound)?;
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

    /// Merges an entry received from `sender`: returns the units whose values are needed,
    /// digests of units this node would take but lacks the value of, and the units it took
    /// with their values.
    ///
    /// From an [authoritative](Sender::Authoritative) sender, the units are taken
    /// regardless of token and revision, including their lifetime; an entry of another
    /// type is replaced once the values arrive, not by a digest. From a
    /// [peer](Sender::Peer), a unit is only taken from the same owner with a higher
    /// revision, and an existing deadline is never extended.
    pub fn merge(
        &mut self,
        key: KeyId,
        received: SyncEntry,
        sender: Sender,
        now: Instant,
    ) -> MergeOutcome {
        let max_value_size = self.max_value_size;
        let mut entry = self.take_live(&key, now);
        if let Some(current) = entry.take_if(|entry| entry.entry_type() != received.entry_type())
            && (sender == Sender::Peer || received.is_digest())
        {
            self.entries.insert(key, current);
            return MergeOutcome {
                needed: (sender == Sender::Authoritative).then(|| received.units()),
                taken: None,
            };
        }

        let whole = |merged: Merged, wanted: Merged| (merged == wanted).then_some(Units::All);
        let (entry, outcome) = match received {
            SyncEntry::Single(received) => {
                let mut unit = match entry {
                    Some(StoredEntry::Single(unit)) => Some(unit),
                    _ => None,
                };
                let fits = |value: &Vec<u8>| value.len() <= max_value_size;
                let merged = merge(&mut unit, received, sender, now, &fits);
                let outcome = MergeOutcome {
                    needed: whole(merged, Merged::NeedsValue),
                    taken: whole(merged, Merged::Taken),
                };
                (unit.map(StoredEntry::Single), outcome)
            }
            SyncEntry::Array(received) => {
                let mut unit = match entry {
                    Some(StoredEntry::Array(unit)) => Some(unit),
                    _ => None,
                };
                let fits = |value: &Elements| elements_size(value) <= max_value_size;
                let merged = merge(&mut unit, received, sender, now, &fits);
                let outcome = MergeOutcome {
                    needed: whole(merged, Merged::NeedsValue),
                    taken: whole(merged, Merged::Taken),
                };
                (unit.map(StoredEntry::Array), outcome)
            }
            SyncEntry::Dictionary(received) => {
                let mut pairs = match entry {
                    Some(StoredEntry::Dictionary(pairs)) => pairs,
                    _ => BTreeMap::new(),
                };
                let fits = |value: &Vec<u8>| value.len() <= max_value_size;
                let (mut needed, mut taken) = (BTreeSet::new(), BTreeSet::new());
                for (id, received) in received {
                    let mut unit = pairs.remove(&id);
                    match merge(&mut unit, received, sender, now, &fits) {
                        Merged::NeedsValue => {
                            needed.insert(id.clone());
                        }
                        Merged::Taken => {
                            taken.insert(id.clone());
                        }
                        Merged::Current | Merged::Rejected => {}
                    }
                    if let Some(unit) = unit {
                        pairs.insert(id, unit);
                    }
                }
                let some = |ids: BTreeSet<String>| (!ids.is_empty()).then_some(Units::Pairs(ids));
                let outcome = MergeOutcome {
                    needed: some(needed),
                    taken: some(taken),
                };
                (
                    (!pairs.is_empty()).then_some(StoredEntry::Dictionary(pairs)),
                    outcome,
                )
            }
        };
        if let Some(entry) = entry {
            self.entries.insert(key, entry);
        }
        outcome
    }

    /// Whether the live entry `key` has a unit for `selector`, a value or a tombstone: a
    /// replica that holds it answers a Fetch, one that doesn't forwards it.
    ///
    /// A selector that doesn't fit the type counts as held: it is answered with the error.
    pub fn holds(&self, key: &KeyId, selector: Option<&Selector>, now: Instant) -> bool {
        match (self.get(key, now), selector) {
            (None, _) => false,
            (Some(_), None) => true,
            (Some(StoredEntry::Array(unit)), Some(Selector::Index(index))) => unit
                .value
                .as_ref()
                .is_none_or(|elements| elements.contains_key(index)),
            (Some(StoredEntry::Dictionary(pairs)), Some(Selector::Identifier(id))) => {
                pairs.get(id).is_some_and(|unit| unit.meta.is_live(now))
            }
            (Some(_), Some(_)) => true,
        }
    }

    /// The units a Replicate of `request` carries, as a sync with values, for merging it
    /// from a sender that isn't authoritative.
    ///
    /// [`None`] for a Refresh, which is replicated as a digest, and for an element of an
    /// Array, which is only part of its unit: syncs bring the whole Array.
    pub fn replicated_entry(&self, request: &Publication, now: Instant) -> Option<SyncEntry> {
        let value = match &request.mode {
            PublishMode::Write(value) => Some(value.clone()),
            PublishMode::Delete => None,
            PublishMode::Refresh => return None,
        };
        match &request.target {
            Target::Single => Some(SyncEntry::Single(replicated_unit(request, value))),
            Target::Pair(id) => Some(SyncEntry::Dictionary(BTreeMap::from([(
                id.clone(),
                replicated_unit(request, value),
            )]))),
            Target::WholeArray if value.is_none() => {
                Some(SyncEntry::Array(replicated_unit(request, None)))
            }
            Target::AllPairs if value.is_none() => {
                let Some(StoredEntry::Dictionary(pairs)) = self.get(&request.key, now) else {
                    return None;
                };
                let owned = pairs
                    .iter()
                    .filter(|(_, unit)| unit.meta.token == request.token)
                    .map(|(id, _)| (id.clone(), replicated_unit(request, None)))
                    .collect();
                Some(SyncEntry::Dictionary(owned))
            }
            Target::Index(_) | Target::WholeArray | Target::AllPairs => None,
        }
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
) -> Result<Target, Rejected> {
    if entry_type.is_some_and(|entry_type| entry_type != entry.entry_type()) {
        return Err(Rejected::Unsupported);
    }
    Target::new(entry.entry_type(), selector.cloned())
}

/// A Store, Delete or Refresh at the root, applied to live units.
struct Change<'a> {
    request: &'a Publication,
    /// The granted lifetime.
    lifetime: Duration,
    max_value_size: usize,
    now: Instant,
}

impl Change<'_> {
    fn deadline(&self) -> Instant {
        self.now + self.lifetime
    }

    /// A new unit of the request with `value`, a tombstone for [`None`].
    fn unit<V>(&self, value: Option<V>) -> Unit<V> {
        Unit {
            meta: Metadata {
                revision: self.request.revision,
                token: self.request.token,
                deadline: self.deadline(),
                last_sync: None,
            },
            value,
        }
    }

    /// The value of a new unit: a write creates a value and a delete a tombstone, which
    /// keeps the element deleted and reserved for its owner; a refresh fails.
    fn new_value(&self) -> Result<Option<Vec<u8>>, Rejected> {
        match &self.request.mode {
            PublishMode::Write(value) => Ok(Some(value.clone())),
            PublishMode::Delete => Ok(None),
            PublishMode::Refresh => Err(Rejected::NotFound),
        }
    }

    /// How a new unit with `value` was accepted: the element was created by a write.
    fn created<V>(&self, value: &Option<V>) -> Accepted {
        if value.is_some() {
            Accepted::Created(self.lifetime)
        } else {
            Accepted::Updated(self.lifetime)
        }
    }

    /// The entry created by a write or delete to a free key.
    ///
    /// A delete of an Array element or of the pairs of a Dictionary has nothing to keep
    /// deleted.
    fn create(&self) -> Result<(StoredEntry, Accepted), Rejected> {
        let value = self.new_value()?;
        let accepted = self.created(&value);
        let entry = match (&self.request.target, value) {
            (Target::Single, value) => StoredEntry::Single(self.unit(value)),
            (Target::Index(index), Some(value)) => {
                StoredEntry::Array(self.unit(Some(Elements::from([(*index, value)]))))
            }
            (Target::WholeArray, None) => StoredEntry::Array(self.unit(None)),
            (Target::Pair(id), value) => {
                StoredEntry::Dictionary(BTreeMap::from([(id.clone(), self.unit(value))]))
            }
            (Target::Index(_) | Target::AllPairs, None) => return Err(Rejected::NotFound),
            (Target::WholeArray | Target::AllPairs, Some(_)) => return Err(Rejected::Invalid),
        };
        Ok((entry, accepted))
    }

    /// Creates the pair `id`, which `pairs` lacks: a value, or a tombstone for a delete.
    fn create_pair(
        &self,
        pairs: &mut BTreeMap<String, Unit<Vec<u8>>>,
        id: &str,
    ) -> Result<Accepted, Rejected> {
        let value = self.new_value()?;
        let accepted = self.created(&value);
        pairs.insert(id.to_string(), self.unit(value));
        Ok(accepted)
    }

    /// Checks the token and the revision against `unit`.
    ///
    /// `current` is the value a write would replace.
    fn check<V>(&self, unit: &Unit<V>, current: Option<&Vec<u8>>) -> Result<(), Rejected> {
        let request = self.request;
        // 2. the token differs
        if unit.meta.token != request.token {
            return Err(Rejected::Token);
        }
        let revision = unit.meta.revision;
        let outdated = match &request.mode {
            // 3. and 4. lower revision, or the same revision with another value
            PublishMode::Write(value) => {
                request.revision < revision
                    || (request.revision == revision && current != Some(value))
            }
            // 3. lower or equal revision
            PublishMode::Delete => request.revision <= revision,
            // 3. lower revision
            PublishMode::Refresh => request.revision < revision,
        };
        if outdated {
            Err(Rejected::Outdated { revision })
        } else {
            Ok(())
        }
    }

    /// Applies the request to a Single entry or a pair.
    fn bytes(&self, unit: &mut Unit<Vec<u8>>) -> Result<Accepted, Rejected> {
        self.check(unit, unit.value.as_ref())?;
        match &self.request.mode {
            PublishMode::Write(value) => {
                let created = !unit.exists();
                unit.value = Some(value.clone());
                Ok(self.written(&mut unit.meta, created))
            }
            PublishMode::Delete => Ok(self.deleted(unit)),
            PublishMode::Refresh => Ok(self.refreshed(&mut unit.meta)),
        }
    }

    /// Applies the request to the element `index` of an Array, or to the whole Array.
    fn array(&self, unit: &mut Unit<Elements>, index: Option<u32>) -> Result<Accepted, Rejected> {
        let current = unit
            .value
            .as_ref()
            .zip(index)
            .and_then(|(elements, index)| elements.get(&index));
        self.check(unit, current)?;
        let created = current.is_none();
        match (&self.request.mode, index) {
            (PublishMode::Write(value), Some(index)) => {
                // the size limit holds for the whole array
                let others = unit
                    .value
                    .as_ref()
                    .map_or(0, |elements| size_without(elements, index));
                if others + value.len() > self.max_value_size {
                    return Err(Rejected::TooLarge);
                }
                unit.value
                    .get_or_insert_default()
                    .insert(index, value.clone());
                Ok(self.written(&mut unit.meta, created))
            }
            (PublishMode::Write(_), None) => Err(Rejected::Invalid),
            (PublishMode::Delete, Some(index)) => {
                // deleting an index keeps the array
                let elements = unit.value.as_mut();
                if !elements.is_some_and(|elements| elements.remove(&index).is_some()) {
                    return Err(Rejected::NotFound);
                }
                remove_if_empty(unit);
                unit.meta.revision = self.request.revision;
                unit.meta.last_sync = None;
                Ok(Accepted::Updated(unit.meta.remaining(self.now)))
            }
            (PublishMode::Delete, None) => Ok(self.deleted(unit)),
            (PublishMode::Refresh, _) => Ok(self.refreshed(&mut unit.meta)),
        }
    }

    /// Applies a Delete or Refresh without selector to all pairs of a
    /// Dictionary owned by the requester.
    ///
    /// Pairs of other owners are left alone.
    fn all_pairs(&self, pairs: &mut BTreeMap<String, Unit<Vec<u8>>>) -> Result<Accepted, Rejected> {
        let owned: Vec<&mut Unit<Vec<u8>>> = pairs
            .values_mut()
            .filter(|unit| unit.meta.token == self.request.token)
            .collect();
        // the entry is live, so other owners hold its pairs
        if owned.is_empty() {
            return Err(Rejected::Token);
        }
        // check all pairs before changing any
        for unit in &owned {
            self.check(&**unit, None)?;
        }
        let mut remaining = Duration::ZERO;
        for unit in owned {
            let stored = match self.request.mode {
                PublishMode::Delete => self.deleted(unit),
                _ => self.refreshed(&mut unit.meta),
            };
            remaining = remaining.max(stored.lifetime());
        }
        Ok(Accepted::Updated(remaining))
    }

    /// Records a write of the request in `meta`.
    fn written(&self, meta: &mut Metadata, created: bool) -> Accepted {
        meta.revision = self.request.revision;
        meta.deadline = self.deadline();
        meta.last_sync = None;
        if created {
            Accepted::Created(self.lifetime)
        } else {
            Accepted::Updated(self.lifetime)
        }
    }

    /// Replaces the value of `unit` with a tombstone.
    fn deleted<V>(&self, unit: &mut Unit<V>) -> Accepted {
        // the tombstone keeps the token and expires with the entry
        unit.value = None;
        unit.meta.revision = self.request.revision;
        unit.meta.last_sync = None;
        Accepted::Updated(unit.meta.remaining(self.now))
    }

    /// Extends the lifetime only.
    fn refreshed(&self, meta: &mut Metadata) -> Accepted {
        // must not touch any other state
        meta.deadline = self.deadline();
        Accepted::Updated(self.lifetime)
    }
}

/// Applies an authoritative Write (`value`) or Delete (`None`) to `entry`, which is live
/// and of the type of `target` if present; leaves `None` if no unit is left.
fn apply_replicate(
    entry: &mut Option<StoredEntry>,
    target: Target,
    value: Option<Vec<u8>>,
    meta: Metadata,
    max_value_size: usize,
) -> Result<(), Rejected> {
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
                    return Err(Rejected::NotFound);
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
                        return Err(Rejected::TooLarge);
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
                    remove_if_empty(unit);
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
        (Target::WholeArray | Target::AllPairs, Some(_)) => return Err(Rejected::Invalid),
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

/// The unit a Replicate of `request` carries with `value`, [`None`] for a tombstone.
fn replicated_unit<V>(request: &Publication, value: Option<V>) -> SyncUnit<V> {
    SyncUnit {
        revision: request.revision,
        remaining: request.lifetime,
        token: request.token,
        content: Content::Value(value),
    }
}

/// Makes an Array without elements a tombstone: deleting its last element deletes it.
fn remove_if_empty(unit: &mut Unit<Elements>) {
    if unit.value.as_ref().is_some_and(Elements::is_empty) {
        unit.value = None;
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

        fn request(&self, target: Target, revision: u64, mode: PublishMode) -> Publication {
            Publication {
                key: KEY,
                target,
                revision,
                lifetime: Duration::from_secs(100),
                token: self.token,
                mode,
            }
        }

        fn write(&self, target: Target, revision: u64, value: &[u8]) -> Publication {
            self.request(target, revision, PublishMode::Write(value.to_vec()))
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

        let stored = store.accept(owner.write(Target::Single, 1, b"a"), MAX, now);
        assert_eq!(stored, Ok(Accepted::Created(Duration::from_secs(100))));
        let stored = store.accept(owner.write(Target::Single, 2, b"b"), MAX, now);
        assert_eq!(stored, Ok(Accepted::Updated(Duration::from_secs(100))));

        let entry = store.fetch(&KEY, None, None, now).unwrap();
        assert_eq!(entry.entry_type, EntryType::Single);
        assert_eq!(values(entry), vec![(None, b"b".to_vec())]);
        assert_eq!(
            store.fetch(&KEY, Some(EntryType::Array), None, now),
            Err(Rejected::Unsupported)
        );
        assert_eq!(
            store.fetch(&KeyId::from(1), None, None, now),
            Err(Rejected::NotFound)
        );
    }

    #[test]
    fn validation_order_of_store() {
        let mut store = Store::new(100);
        let owner = Owner::new();
        let other = Owner::new();
        let now = Instant::now();
        store
            .accept(owner.write(Target::Single, 5, b"a"), MAX, now)
            .unwrap();

        // 1. type differs (checked before the token)
        assert_eq!(
            store.accept(other.write(Target::Index(0), 9, b"x"), MAX, now),
            Err(Rejected::Unsupported)
        );
        // 2. token differs
        assert_eq!(
            store.accept(other.write(Target::Single, 9, b"x"), MAX, now),
            Err(Rejected::Token)
        );
        // 3. lower revision
        assert_eq!(
            store.accept(owner.write(Target::Single, 4, b"x"), MAX, now),
            Err(Rejected::Outdated { revision: 5 })
        );
        // 4. same revision, other value
        assert_eq!(
            store.accept(owner.write(Target::Single, 5, b"x"), MAX, now),
            Err(Rejected::Outdated { revision: 5 })
        );
        // same revision and value: a retransmission
        assert_eq!(
            store.accept(owner.write(Target::Single, 5, b"a"), MAX, now),
            Ok(Accepted::Updated(Duration::from_secs(100)))
        );
    }

    #[test]
    fn lifetime_policy_and_expiry() {
        let mut store = Store::new(100);
        let owner = Owner::new();
        let now = Instant::now();
        let mut request = owner.write(Target::Single, 1, b"a");
        request.lifetime = HOUR;

        let granted = store.accept(request, Duration::from_secs(10), now).unwrap();
        assert_eq!(granted.lifetime(), Duration::from_secs(10));

        let later = now + Duration::from_secs(4);
        let entry = store.fetch(&KEY, None, None, later).unwrap();
        assert_eq!(entry.elements[0].lifetime, Duration::from_secs(6));
        // reads don't extend the lifetime
        assert_eq!(
            store.fetch(&KEY, None, None, later).unwrap().elements[0].lifetime,
            Duration::from_secs(6)
        );

        // no stale answers before cleanup
        let expired = now + Duration::from_secs(10);
        assert_eq!(
            store.fetch(&KEY, None, None, expired),
            Err(Rejected::NotFound)
        );
        assert_eq!(store.len(), 1);
        assert_eq!(store.collect(expired), 1);
        assert!(store.is_empty());

        // others can create the key once it expired
        let other = Owner::new();
        assert!(matches!(
            store.accept(other.write(Target::Index(1), 1, b"x"), MAX, expired),
            Ok(Accepted::Created(_))
        ));
    }

    #[test]
    fn refresh_only_extends_the_lifetime() {
        let mut store = Store::new(100);
        let owner = Owner::new();
        let now = Instant::now();
        store
            .accept(owner.write(Target::Single, 3, b"a"), MAX, now)
            .unwrap();

        let later = now + Duration::from_secs(50);
        let refresh = owner.request(Target::Single, 3, PublishMode::Refresh);
        assert_eq!(
            store.accept(refresh.clone(), MAX, later),
            Ok(Accepted::Updated(Duration::from_secs(100)))
        );
        let entry = store.fetch(&KEY, None, None, later).unwrap();
        assert_eq!(entry.elements[0].lifetime, Duration::from_secs(100));
        assert_eq!(entry.elements[0].value, b"a");

        let outdated = owner.request(Target::Single, 2, PublishMode::Refresh);
        assert_eq!(
            store.accept(outdated, MAX, later),
            Err(Rejected::Outdated { revision: 3 })
        );
        let missing = Publication {
            key: KeyId::from(7),
            ..refresh
        };
        assert_eq!(store.accept(missing, MAX, later), Err(Rejected::NotFound));
    }

    #[test]
    fn delete_leaves_a_tombstone() {
        let mut store = Store::new(100);
        let owner = Owner::new();
        let other = Owner::new();
        let now = Instant::now();
        store
            .accept(owner.write(Target::Single, 1, b"a"), MAX, now)
            .unwrap();

        // the revision must be higher
        let delete = |revision| owner.request(Target::Single, revision, PublishMode::Delete);
        assert_eq!(
            store.accept(delete(1), MAX, now),
            Err(Rejected::Outdated { revision: 1 })
        );
        let later = now + Duration::from_secs(30);
        assert_eq!(
            store.accept(delete(2), MAX, later),
            Ok(Accepted::Updated(Duration::from_secs(70)))
        );
        assert_eq!(
            store.fetch(&KEY, None, None, later),
            Err(Rejected::NotFound)
        );

        // the tombstone keeps the key for its owner
        let stat = store
            .stat(&KEY, None, None, &owner.token.fingerprint(), later)
            .unwrap();
        assert!(!stat.exists && stat.owned);
        assert_eq!(stat.revision, 2);
        assert_eq!(stat.lifetime, Duration::from_secs(70));
        assert_eq!(
            store.accept(other.write(Target::Single, 9, b"x"), MAX, later),
            Err(Rejected::Token)
        );
        assert_eq!(
            store.accept(owner.write(Target::Single, 3, b"b"), MAX, later),
            Ok(Accepted::Created(Duration::from_secs(100)))
        );
    }

    #[test]
    fn array_elements_share_metadata() {
        let mut store = Store::new(100);
        let owner = Owner::new();
        let now = Instant::now();

        assert!(matches!(
            store.accept(owner.write(Target::Index(3), 1, b"c"), MAX, now),
            Ok(Accepted::Created(_))
        ));
        assert!(matches!(
            store.accept(owner.write(Target::Index(1), 2, b"a"), MAX, now),
            Ok(Accepted::Created(_))
        ));
        assert!(matches!(
            store.accept(owner.write(Target::Index(1), 3, b"b"), MAX, now),
            Ok(Accepted::Updated(_))
        ));
        // a write needs an index
        assert_eq!(
            store.accept(owner.write(Target::WholeArray, 4, b"x"), MAX, now),
            Err(Rejected::Invalid)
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
            Err(Rejected::NotFound)
        );
        assert_eq!(
            store.fetch(&KEY, None, id("a").as_ref(), now),
            Err(Rejected::Unsupported)
        );

        // deleting an index keeps the array
        let delete = owner.request(Target::Index(1), 4, PublishMode::Delete);
        store.accept(delete, MAX, now).unwrap();
        let entry = store.fetch(&KEY, None, None, now).unwrap();
        assert_eq!(values(entry), vec![(index(3), b"c".to_vec())]);
        let delete = owner.request(Target::Index(1), 5, PublishMode::Delete);
        assert_eq!(store.accept(delete, MAX, now), Err(Rejected::NotFound));

        // the size limit holds for the whole array
        assert_eq!(
            store.accept(owner.write(Target::Index(2), 6, &[0; 100]), MAX, now),
            Err(Rejected::TooLarge)
        );
        assert_eq!(
            store.accept(owner.write(Target::Index(2), 6, &[0; 101]), MAX, now),
            Err(Rejected::TooLarge)
        );

        // deleting the whole array
        let delete = owner.request(Target::WholeArray, 7, PublishMode::Delete);
        store.accept(delete, MAX, now).unwrap();
        assert_eq!(store.fetch(&KEY, None, None, now), Err(Rejected::NotFound));
        let local = store.local_elements(&KEY, now);
        assert_eq!(local.len(), 1);
        assert!(!local[0].exists);
    }

    #[test]
    fn a_delete_of_a_missing_unit_creates_a_tombstone() {
        let owner = Owner::new();
        let squatter = Owner::new();
        let now = Instant::now();
        for target in [Target::Single, pair("a"), Target::WholeArray] {
            let mut store = Store::new(100);
            let delete = owner.request(target.clone(), 1, PublishMode::Delete);
            assert_eq!(
                store.accept(delete, MAX, now),
                Ok(Accepted::Updated(Duration::from_secs(100)))
            );
            let selector = match &target {
                Target::Pair(id) => Some(Selector::Identifier(id.clone())),
                _ => None,
            };
            assert_eq!(
                store.fetch(&KEY, None, selector.as_ref(), now),
                Err(Rejected::NotFound)
            );
            // the element is reserved for its owner
            assert_eq!(
                store
                    .accept(squatter.write(target.clone(), 2, b"x"), MAX, now)
                    .map(|_| ()),
                match target {
                    Target::WholeArray => Err(Rejected::Invalid),
                    _ => Err(Rejected::Token),
                }
            );
            // a refresh extends the tombstone, a delete and a write with a higher revision
            // replace it
            let refresh = owner.request(target.clone(), 1, PublishMode::Refresh);
            assert!(store.accept(refresh, MAX, now).is_ok());
            let delete = owner.request(target.clone(), 2, PublishMode::Delete);
            assert!(store.accept(delete, MAX, now).is_ok());
            if target != Target::WholeArray {
                assert!(store.accept(owner.write(target, 3, b"v"), MAX, now).is_ok());
            }
        }

        // nothing to keep deleted
        let mut store = Store::new(100);
        for target in [Target::Index(0), Target::AllPairs] {
            let delete = owner.request(target, 1, PublishMode::Delete);
            assert_eq!(store.accept(delete, MAX, now), Err(Rejected::NotFound));
        }
        let refresh = owner.request(Target::Single, 1, PublishMode::Refresh);
        assert_eq!(store.accept(refresh, MAX, now), Err(Rejected::NotFound));
        assert!(store.is_empty());
    }

    #[test]
    fn deleting_the_last_array_element_leaves_a_tombstone() {
        let mut store = Store::new(100);
        let owner = Owner::new();
        let now = Instant::now();
        store
            .accept(owner.write(Target::Index(1), 1, b"a"), MAX, now)
            .unwrap();
        let delete = owner.request(Target::Index(1), 2, PublishMode::Delete);
        store.accept(delete, MAX, now).unwrap();
        assert_eq!(store.fetch(&KEY, None, None, now), Err(Rejected::NotFound));
        let local = store.local_elements(&KEY, now);
        assert_eq!(local.len(), 1);
        assert!(!local[0].exists);
    }

    #[test]
    fn stat_of_an_array_index_describes_that_element() {
        let mut store = Store::new(100);
        let owner = Owner::new();
        let now = Instant::now();
        store
            .accept(owner.write(Target::Index(3), 1, b"c"), MAX, now)
            .unwrap();
        let fingerprint = owner.token.fingerprint();
        let stat = store
            .stat(&KEY, None, index(3).as_ref(), &fingerprint, now)
            .unwrap();
        assert!(stat.owned);
        assert_eq!(stat.element.map(|element| element.exists), Some(true));
        assert_eq!(
            store.stat(&KEY, None, index(2).as_ref(), &fingerprint, now),
            Err(Rejected::NotFound)
        );
    }

    #[test]
    fn dictionary_pairs_have_their_own_owner() {
        let mut store = Store::new(100);
        let alice = Owner::new();
        let bob = Owner::new();
        let now = Instant::now();

        store
            .accept(alice.write(pair("a"), 1, b"1"), MAX, now)
            .unwrap();
        store
            .accept(alice.write(pair("b"), 2, b"2"), MAX, now)
            .unwrap();
        store
            .accept(bob.write(pair("c"), 1, b"3"), MAX, now)
            .unwrap();
        assert_eq!(
            store.accept(bob.write(pair("a"), 9, b"x"), MAX, now),
            Err(Rejected::Token)
        );
        // pairs need an identifier
        assert_eq!(
            store.accept(alice.write(Target::AllPairs, 3, b"x"), MAX, now),
            Err(Rejected::Invalid)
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
        let delete = alice.request(Target::AllPairs, 2, PublishMode::Delete);
        assert_eq!(
            store.accept(delete, MAX, now),
            Err(Rejected::Outdated { revision: 2 })
        );
        let delete = alice.request(Target::AllPairs, 3, PublishMode::Delete);
        store.accept(delete, MAX, now).unwrap();
        let entry = store.fetch(&KEY, None, None, now).unwrap();
        assert_eq!(values(entry), vec![(id("c"), b"3".to_vec())]);

        let carol = Owner::new();
        let delete = carol.request(Target::AllPairs, 1, PublishMode::Delete);
        assert_eq!(store.accept(delete, MAX, now), Err(Rejected::Token));
    }

    #[test]
    fn selectors_must_fit_the_type() {
        assert_eq!(
            Target::new(EntryType::Single, id("a")),
            Err(Rejected::Invalid)
        );
        assert_eq!(
            Target::new(EntryType::Array, id("a")),
            Err(Rejected::Unsupported)
        );
        assert_eq!(
            Target::new(EntryType::Dictionary, index(0)),
            Err(Rejected::Unsupported)
        );
        assert_eq!(Target::new(EntryType::Dictionary, id("a")), Ok(pair("a")));
        assert_eq!(Target::new(EntryType::Array, None), Ok(Target::WholeArray));

        let mut store = Store::new(100);
        let owner = Owner::new();
        let now = Instant::now();
        store
            .accept(owner.write(Target::Single, 1, b"x"), MAX, now)
            .unwrap();
        assert_eq!(
            store.fetch(&KEY, None, index(0).as_ref(), now),
            Err(Rejected::Invalid)
        );
    }

    #[test]
    fn authoritative_store_ignores_token_and_revision() {
        let owner = Owner::new();
        let squatter = Owner::new();
        let now = Instant::now();
        let mut replica = Store::new(100);
        replica
            .accept(squatter.write(Target::Single, 9, b"old"), MAX, now)
            .unwrap();

        // a lower revision with another token, and a lifetime above the policy
        let mut write = owner.write(Target::Single, 1, b"new");
        write.lifetime = HOUR;
        replica.apply_replicate(write, now).unwrap();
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
        let delete = owner.request(Target::Single, 2, PublishMode::Delete);
        replica.apply_replicate(delete, later).unwrap();
        let stat = replica
            .stat(&KEY, None, None, &owner.token.fingerprint(), later)
            .unwrap();
        assert!(!stat.exists);
        assert_eq!(stat.lifetime, HOUR - Duration::from_secs(10));

        // refreshes are replicated as digests
        let refresh = owner.request(Target::Single, 2, PublishMode::Refresh);
        assert_eq!(
            replica.apply_replicate(refresh, later),
            Err(Rejected::Invalid)
        );
    }

    #[test]
    fn authoritative_store_of_elements() {
        let alice = Owner::new();
        let bob = Owner::new();
        let now = Instant::now();
        let mut replica = Store::new(100);

        // a missing tombstone is created with the root's remaining lifetime
        let mut delete = alice.request(pair("a"), 3, PublishMode::Delete);
        delete.lifetime = Duration::from_secs(50);
        replica.apply_replicate(delete, now).unwrap();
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
            .apply_replicate(alice.write(pair("b"), 4, b"1"), now)
            .unwrap();
        replica
            .apply_replicate(bob.write(pair("c"), 1, b"2"), now)
            .unwrap();
        let delete = alice.request(Target::AllPairs, 5, PublishMode::Delete);
        replica.apply_replicate(delete, now).unwrap();
        assert_eq!(
            values(replica.fetch(&KEY, None, None, now).unwrap()),
            vec![(id("c"), b"2".to_vec())]
        );

        // another type replaces the entry; arrays need the rest from syncs
        replica
            .apply_replicate(alice.write(Target::Index(2), 6, b"x"), now)
            .unwrap();
        assert_eq!(
            values(replica.fetch(&KEY, None, None, now).unwrap()),
            vec![(index(2), b"x".to_vec())]
        );
        let delete = alice.request(Target::Index(7), 7, PublishMode::Delete);
        replica.apply_replicate(delete, now).unwrap();
        assert_eq!(
            replica.apply_replicate(alice.write(Target::Index(3), 8, &[0; 100]), now),
            Err(Rejected::TooLarge)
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
        root.accept(owner.write(Target::Single, 1, b"a"), MAX, now)
            .unwrap();

        // a digest of an unknown entry asks for the value
        let digest = digest_of(root.sync_entry(&KEY, &Units::All, now).unwrap());
        assert!(matches!(
            single(digest.clone()).content,
            Content::Digest { exists: true }
        ));
        assert_eq!(
            replica.merge(KEY, digest.clone(), Sender::Peer, now).needed,
            Some(Units::All)
        );
        assert!(replica.is_empty());

        let full = root.sync_entry(&KEY, &Units::All, now).unwrap();
        let outcome = replica.merge(KEY, full.clone(), Sender::Peer, now);
        assert_eq!(outcome.needed, None);
        assert_eq!(outcome.taken, Some(Units::All));
        assert_eq!(
            values(replica.fetch(&KEY, None, None, now).unwrap()),
            vec![(None, b"a".to_vec())]
        );
        // the current revision: nothing needed or taken
        assert_eq!(
            replica.merge(KEY, digest, Sender::Peer, now),
            MergeOutcome::default()
        );

        // a newer revision is needed and taken
        root.accept(owner.write(Target::Single, 2, b"b"), MAX, now)
            .unwrap();
        let newer = digest_of(root.sync_entry(&KEY, &Units::All, now).unwrap());
        assert_eq!(
            replica.merge(KEY, newer, Sender::Peer, now).needed,
            Some(Units::All)
        );
        let newer = root.sync_entry(&KEY, &Units::All, now).unwrap();
        replica.merge(KEY, newer, Sender::Peer, now);
        assert_eq!(
            values(replica.fetch(&KEY, None, None, now).unwrap()),
            vec![(None, b"b".to_vec())]
        );

        // an older revision is ignored
        assert_eq!(
            replica.merge(KEY, full, Sender::Peer, now),
            MergeOutcome::default()
        );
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
        root.accept(owner.write(Target::Single, 1, b"a"), MAX, now)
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

        // an authoritative sender prevails
        replica.merge(KEY, longer, Sender::Authoritative, now);
        assert_eq!(lifetime(&replica), HOUR);
        replica.merge(KEY, foreign, Sender::Authoritative, now);
        assert_eq!(
            values(replica.fetch(&KEY, None, None, now).unwrap()),
            vec![(None, b"x".to_vec())]
        );
    }

    #[test]
    fn authoritative_digest_of_another_type_keeps_the_entry_until_its_values() {
        let owner = Owner::new();
        let now = Instant::now();
        let mut root = Store::new(100);
        let mut replica = Store::new(100);
        replica
            .accept(owner.write(Target::Single, 1, b"old"), MAX, now)
            .unwrap();
        root.accept(owner.write(pair("a"), 1, b"new"), MAX, now)
            .unwrap();

        let full = root.sync_entry(&KEY, &Units::All, now).unwrap();
        let outcome = replica.merge(KEY, digest_of(full.clone()), Sender::Authoritative, now);
        assert_eq!(
            outcome.needed,
            Some(Units::Pairs(BTreeSet::from(["a".to_string()])))
        );
        assert_eq!(
            values(replica.fetch(&KEY, None, None, now).unwrap()),
            vec![(None, b"old".to_vec())]
        );

        replica.merge(KEY, full, Sender::Authoritative, now);
        assert_eq!(
            values(replica.fetch(&KEY, None, None, now).unwrap()),
            vec![(id("a"), b"new".to_vec())]
        );
    }

    #[test]
    fn replicates_of_peers_are_merged() {
        let owner = Owner::new();
        let now = Instant::now();
        let mut replica = Store::new(100);
        let write = owner.write(Target::Single, 1, b"a");
        let entry = replica.replicated_entry(&write, now).unwrap();
        assert_eq!(
            replica.merge(KEY, entry, Sender::Peer, now).taken,
            Some(Units::All)
        );

        // a repeated update doesn't extend the lifetime at a peer
        let repeated = Publication {
            lifetime: HOUR,
            ..owner.write(Target::Single, 1, b"a")
        };
        let entry = replica.replicated_entry(&repeated, now).unwrap();
        assert_eq!(
            replica.merge(KEY, entry, Sender::Peer, now),
            MergeOutcome::default()
        );
        let lifetime = replica.fetch(&KEY, None, None, now).unwrap().elements[0].lifetime;
        assert_eq!(lifetime, Duration::from_secs(100));

        // an element of an Array is only part of its unit
        let element = owner.write(Target::Index(0), 2, b"x");
        assert_eq!(replica.replicated_entry(&element, now), None);
    }

    #[test]
    fn dictionaries_merge_per_pair() {
        let alice = Owner::new();
        let now = Instant::now();
        let mut root = Store::new(100);
        let mut replica = Store::new(100);
        root.accept(alice.write(pair("a"), 1, b"1"), MAX, now)
            .unwrap();
        root.accept(alice.write(pair("b"), 2, b"2"), MAX, now)
            .unwrap();
        let full = root.sync_entry(&KEY, &Units::All, now).unwrap();
        replica.merge(KEY, full, Sender::Peer, now);

        root.accept(alice.write(pair("b"), 3, b"3"), MAX, now)
            .unwrap();
        let digest = digest_of(root.sync_entry(&KEY, &Units::All, now).unwrap());
        let needed = replica
            .merge(KEY, digest, Sender::Peer, now)
            .needed
            .unwrap();
        assert_eq!(needed, Units::Pairs(BTreeSet::from(["b".to_string()])));

        let full = root.sync_entry(&KEY, &needed, now).unwrap();
        let SyncEntry::Dictionary(pairs) = &full else {
            panic!("not a Dictionary: {full:?}");
        };
        assert_eq!(pairs.len(), 1);
        assert_eq!(replica.merge(KEY, full, Sender::Peer, now).needed, None);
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
            .accept(owner.write(Target::Single, 1, b"a"), MAX, now)
            .unwrap();
        let interval = Duration::from_secs(10);
        assert!(!store.synced_within(&KEY, interval, now));
        store.mark_synced(&KEY, now);
        assert!(store.synced_within(&KEY, interval, now + Duration::from_secs(9)));
        assert!(!store.synced_within(&KEY, interval, now + Duration::from_secs(10)));
        // a new revision needs a sync
        store
            .accept(owner.write(Target::Single, 2, b"b"), MAX, now)
            .unwrap();
        assert!(!store.synced_within(&KEY, interval, now));
    }
}
