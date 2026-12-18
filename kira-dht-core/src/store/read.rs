//! Reads of the entries stored on this node: Fetch and Stat (docs/dht-proto.md,
//! Section 9).

use super::*;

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

impl Store {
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
}
