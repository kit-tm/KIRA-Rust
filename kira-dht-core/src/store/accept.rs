//! Acceptance of a Publish at the root and of a Replicate from an authoritative sender
//! (docs/dht-proto.md, Sections 10.1 and 11).

use super::*;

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

impl Store {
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
}
