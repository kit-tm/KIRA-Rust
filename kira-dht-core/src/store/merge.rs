//! Merging units received from other holders by Replicate, Sync or Pulled
//! (docs/dht-proto.md, Sections 11 and 14).

use super::*;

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

impl Store {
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

    /// Merges a Replicate of `request` from `sender` (Section 11): returns the units this
    /// node took with their values.
    ///
    /// A Refresh is replicated as a digest sync instead, so it is never taken. An Array
    /// element is only part of its unit: it is taken from an authoritative sender only,
    /// and syncs bring the rest of the Array.
    pub fn replicate(
        &mut self,
        request: &Publication,
        sender: Sender,
        now: Instant,
    ) -> Option<Units> {
        if let (Target::Index(index), Sender::Authoritative) = (&request.target, sender) {
            return self
                .replicate_element(request, *index, now)
                .then_some(Units::All);
        }
        let entry = self.replicated_entry(request, now)?;
        self.merge(request.key, entry, sender, now).taken
    }

    /// Takes the Array element `index` of an authoritative Replicate as is; whether it
    /// was taken.
    fn replicate_element(&mut self, request: &Publication, index: u32, now: Instant) -> bool {
        let value = match &request.mode {
            PublishMode::Write(value) if value.len() > self.max_value_size => return false,
            PublishMode::Write(value) => Some(value.clone()),
            PublishMode::Delete => None,
            PublishMode::Refresh => return false,
        };
        let meta = Metadata {
            revision: request.revision,
            token: request.token,
            deadline: now + request.lifetime,
            last_sync: Some(now),
        };
        let unit = match self.take_live(&request.key, now) {
            Some(StoredEntry::Array(unit)) => Some(unit),
            // another type is replaced
            _ => None,
        };
        let Some(mut unit) = unit else {
            let Some(value) = value else {
                // the root holds the rest of the Array; syncs bring it
                return false;
            };
            let elements = Elements::from([(index, value)]);
            let unit = Unit {
                meta,
                value: Some(elements),
            };
            self.entries.insert(request.key, StoredEntry::Array(unit));
            return true;
        };
        let mut elements = unit.value.take().unwrap_or_default();
        let taken = match value {
            // the whole Array must fit
            Some(value) if size_without(&elements, index) + value.len() > self.max_value_size => {
                false
            }
            Some(value) => {
                elements.insert(index, value);
                true
            }
            None => {
                elements.remove(&index);
                true
            }
        };
        unit.value = Some(elements);
        if taken {
            unit.meta = meta;
            remove_if_empty(&mut unit);
        }
        self.entries.insert(request.key, StoredEntry::Array(unit));
        taken
    }

    /// The units a Replicate of `request` carries, as a sync with values.
    ///
    /// [`None`] for a Refresh, which is replicated as a digest, and for an element of an
    /// Array, which is only part of its unit.
    fn replicated_entry(&self, request: &Publication, now: Instant) -> Option<SyncEntry> {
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
}
