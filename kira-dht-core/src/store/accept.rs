//! Acceptance of a Publish at the root (docs/dht-proto.md, Section 10.1).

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
    /// The identifier of a pair.
    pub fn pair(&self) -> Option<&str> {
        match self {
            Self::Pair(id) => Some(id),
            _ => None,
        }
    }

    /// The target of `selector` in an entry of `entry_type`.
    ///
    /// A Single entry takes no selector ([RpcError::Invalid]).
    /// An index on a Dictionary or an identifier on an Array is [RpcError::Unsupported].
    pub fn new(entry_type: EntryType, selector: Option<Selector>) -> Result<Self, RpcError> {
        match (entry_type, selector) {
            (EntryType::Single, None) => Ok(Self::Single),
            (EntryType::Array, None) => Ok(Self::WholeArray),
            (EntryType::Array, Some(Selector::Index(index))) => Ok(Self::Index(index)),
            (EntryType::Dictionary, None) => Ok(Self::AllPairs),
            (EntryType::Dictionary, Some(Selector::Identifier(id))) => Ok(Self::Pair(id)),
            (EntryType::Single, Some(_)) => Err(RpcError::Invalid),
            (EntryType::Array, Some(Selector::Identifier(_)))
            | (EntryType::Dictionary, Some(Selector::Index(_))) => Err(RpcError::Unsupported),
        }
    }
}

/// Mode of a Publish.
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
    fn new_value(&self) -> Result<Option<Vec<u8>>, RpcError> {
        match &self.request.mode {
            PublishMode::Write(value) => Ok(Some(value.clone())),
            PublishMode::Delete => Ok(None),
            PublishMode::Refresh => Err(RpcError::NotFound),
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
    fn create(&self) -> Result<(StoredEntry, Accepted), RpcError> {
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
            (Target::Index(_) | Target::AllPairs, None) => return Err(RpcError::NotFound),
            (Target::WholeArray | Target::AllPairs, Some(_)) => return Err(RpcError::Invalid),
        };
        Ok((entry, accepted))
    }

    /// Creates the pair `id`, which `pairs` lacks: a value, or a tombstone for a delete.
    fn create_pair(
        &self,
        pairs: &mut BTreeMap<String, Unit<Vec<u8>>>,
        id: &str,
    ) -> Result<Accepted, RpcError> {
        let value = self.new_value()?;
        let accepted = self.created(&value);
        pairs.insert(id.to_string(), self.unit(value));
        Ok(accepted)
    }

    /// Checks the token and the revision against `unit`.
    ///
    /// `current` is the value a write would replace.
    fn check<V>(&self, unit: &Unit<V>, current: Option<&Vec<u8>>) -> Result<(), RpcError> {
        let request = self.request;
        // 2. the token differs
        if unit.meta.token != request.token {
            return Err(RpcError::Token);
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
            Err(RpcError::Outdated { revision })
        } else {
            Ok(())
        }
    }

    /// Applies the request to a Single entry or a pair.
    fn bytes(&self, unit: &mut Unit<Vec<u8>>) -> Result<Accepted, RpcError> {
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
    fn array(&self, unit: &mut Unit<Elements>, index: Option<u32>) -> Result<Accepted, RpcError> {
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
                    return Err(RpcError::TooLarge);
                }
                unit.value
                    .get_or_insert_default()
                    .insert(index, value.clone());
                Ok(self.written(&mut unit.meta, created))
            }
            (PublishMode::Write(_), None) => Err(RpcError::Invalid),
            (PublishMode::Delete, Some(index)) => {
                // deleting an index keeps the array
                let elements = unit.value.as_mut();
                if !elements.is_some_and(|elements| elements.remove(&index).is_some()) {
                    return Err(RpcError::NotFound);
                }
                remove_if_empty(unit);
                unit.meta.revision = self.request.revision;
                unit.meta.last_sync = None;
                Ok(Accepted::Updated(unit.meta.remaining(self.now)))
            }
            (PublishMode::Delete, None) => Ok(self.deleted(unit)),
            // the owner keeps the element alive: it stores it again
            (PublishMode::Refresh, Some(_)) if current.is_none() => Err(RpcError::NotFound),
            (PublishMode::Refresh, _) => Ok(self.refreshed(&mut unit.meta)),
        }
    }

    /// Applies a Delete or Refresh without selector to all pairs of a
    /// Dictionary owned by the requester.
    ///
    /// Pairs of other owners are left alone.
    fn all_pairs(&self, pairs: &mut BTreeMap<String, Unit<Vec<u8>>>) -> Result<Accepted, RpcError> {
        let owned: Vec<&mut Unit<Vec<u8>>> = pairs
            .values_mut()
            .filter(|unit| unit.meta.token == self.request.token)
            .collect();
        // the entry is live, so other owners hold its pairs
        if owned.is_empty() {
            return Err(RpcError::Token);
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

impl Store {
    /// Whether `request` changes an element of an Array whose preceding revision this
    /// node lacks.
    ///
    /// The root accepts the revisions of one owner one after another, so a gap means that
    /// it missed some: e.g. a new root that wasn't seeded yet, or a replica that became
    /// root after missing a Replicate. An element is a change of the whole Array, so
    /// applying it would create the root's revision without the elements it missed. Other
    /// units are replaced as a whole.
    pub fn lacks_base(&self, request: &Publication, now: Instant) -> bool {
        let element = matches!(
            (&request.target, &request.mode),
            (
                Target::Index(_),
                PublishMode::Write(_) | PublishMode::Delete
            )
        );
        if !element {
            return false;
        }
        match self.get(&request.key, now) {
            None => request.revision > 1,
            Some(StoredEntry::Array(unit)) => {
                unit.meta.token == request.token
                    && unit.meta.revision.saturating_add(1) < request.revision
            }
            // another type is rejected
            Some(_) => false,
        }
    }

    /// Validates and applies a Store, Delete or Refresh at the root.
    ///
    /// The granted lifetime is `min(requested, max_lifetime)`.
    pub fn accept(
        &mut self,
        request: Publication,
        max_lifetime: Duration,
        now: Instant,
    ) -> Result<Accepted, RpcError> {
        let lifetime = request.lifetime.min(max_lifetime);
        if let PublishMode::Write(value) = &request.mode {
            // whole-entry writes only exist for Single entries
            if matches!(request.target, Target::WholeArray | Target::AllPairs) {
                return Err(RpcError::Invalid);
            }
            if value.len() > self.max_value_size {
                return Err(RpcError::TooLarge);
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
            _ => Err(RpcError::Unsupported),
        };
        self.entries.insert(request.key, entry);
        result
    }
}
