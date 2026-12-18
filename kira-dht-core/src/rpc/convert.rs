//! Conversions between the wire types of the messages and the domain types of the core.

use std::time::Duration;

use super::*;

impl From<WirePublishMode> for PublishMode {
    fn from(mode: WirePublishMode) -> Self {
        match mode {
            WirePublishMode::Write(value) => Self::Write(value.0),
            WirePublishMode::Delete => Self::Delete,
            WirePublishMode::Refresh => Self::Refresh,
        }
    }
}

impl From<PublishMode> for WirePublishMode {
    fn from(mode: PublishMode) -> Self {
        match mode {
            PublishMode::Write(value) => Self::Write(Bytes(value)),
            PublishMode::Delete => Self::Delete,
            PublishMode::Refresh => Self::Refresh,
        }
    }
}

impl From<UnitStat> for WireUnitStat {
    fn from(stat: UnitStat) -> Self {
        Self {
            exists: stat.exists,
            revision: stat.revision,
            lifetime: stat.lifetime.into(),
        }
    }
}

impl From<WireUnitStat> for UnitStat {
    fn from(stat: WireUnitStat) -> Self {
        Self {
            exists: stat.exists,
            revision: stat.revision,
            lifetime: stat.lifetime.into(),
        }
    }
}

/// The units of `entry` with their values, for a [SyncContent::Values] or [PulledRsp].
pub fn wire_units(entry: SyncEntry) -> (WireEntryType, Vec<WireUnit>) {
    let bytes = |value: Vec<u8>| WireUnitValue::Bytes(Bytes(value));
    let array = |elements: Elements| {
        WireUnitValue::Array(List(
            elements
                .into_iter()
                .map(|(index, value)| WireIndexed {
                    index,
                    value: Bytes(value),
                })
                .collect(),
        ))
    };
    let entry_type = entry.entry_type().into();
    let units = match entry {
        SyncEntry::Single(unit) => vec![wire_unit(None, unit, bytes)],
        SyncEntry::Array(unit) => vec![wire_unit(None, unit, array)],
        SyncEntry::Dictionary(pairs) => pairs
            .into_iter()
            .map(|(id, unit)| wire_unit(Some(id), unit, bytes))
            .collect(),
    };
    (entry_type, units)
}

/// The digest of `units`: their metadata without values.
pub fn wire_digests(units: Vec<WireUnit>) -> Vec<WireDigest> {
    units.into_iter().map(|unit| unit.digest).collect()
}

/// `unit` on the wire, `wire` encodes its value.
fn wire_unit<V: Default>(
    key: Option<String>,
    unit: SyncUnit<V>,
    wire: impl Fn(V) -> WireUnitValue,
) -> WireUnit {
    let (exists, value) = match unit.content {
        Content::Digest { exists } => (exists, V::default()),
        // a tombstone carries the empty value of its type
        Content::Value(value) => (value.is_some(), value.unwrap_or_default()),
    };
    WireUnit {
        digest: WireDigest {
            key: WireOption(key.map(Text)),
            revision: unit.revision,
            exists,
            remaining: unit.remaining.into(),
            token: unit.token,
        },
        value: wire(value),
    }
}

/// The entry carried by a [SyncContent] or the units of a [PulledRsp] of `entry_type`.
///
/// Units that don't fit the type are left out.
/// [`None`] if a Single entry or an Array has no unit left.
pub fn received_entry(entry_type: WireEntryType, content: SyncContent) -> Option<SyncEntry> {
    let bytes = |value| match value {
        WireUnitValue::Bytes(value) => Some(value.0),
        WireUnitValue::Array(_) => None,
    };
    let array = |value| match value {
        WireUnitValue::Array(elements) => Some(
            elements
                .0
                .into_iter()
                .map(|element| (element.index, element.value.0))
                .collect(),
        ),
        WireUnitValue::Bytes(_) => None,
    };
    let units: Vec<(WireDigest, Option<WireUnitValue>)> = match content {
        SyncContent::Digest(digests) => digests.0.into_iter().map(|d| (d, None)).collect(),
        SyncContent::Values(units) => units
            .0
            .into_iter()
            .map(|unit| (unit.digest, Some(unit.value)))
            .collect(),
    };
    let units = units.into_iter();
    match EntryType::from(entry_type) {
        EntryType::Single => units
            .filter(|(digest, _)| digest.key.0.is_none())
            .find_map(|(digest, value)| received_unit(digest, value, bytes))
            .map(SyncEntry::Single),
        EntryType::Array => units
            .filter(|(digest, _)| digest.key.0.is_none())
            .find_map(|(digest, value)| received_unit(digest, value, array))
            .map(SyncEntry::Array),
        EntryType::Dictionary => Some(SyncEntry::Dictionary(
            units
                .filter_map(|(mut digest, value)| {
                    let id = digest.key.0.take()?.0;
                    Some((id, received_unit(digest, value, bytes)?))
                })
                .collect(),
        )),
    }
}

/// The state of a received unit: a digest without `value`.
///
/// [`None`] if `decode` can't decode its value.
fn received_unit<V>(
    digest: WireDigest,
    value: Option<WireUnitValue>,
    decode: impl Fn(WireUnitValue) -> Option<V>,
) -> Option<SyncUnit<V>> {
    let content = match value {
        None => Content::Digest {
            exists: digest.exists,
        },
        Some(wire) => {
            let value = decode(wire)?;
            Content::Value(digest.exists.then_some(value))
        }
    };
    Some(SyncUnit {
        revision: digest.revision,
        remaining: digest.remaining.into(),
        token: digest.token,
        content,
    })
}

impl From<EntryType> for WireEntryType {
    fn from(entry_type: EntryType) -> Self {
        match entry_type {
            EntryType::Single => Self::Single,
            EntryType::Array => Self::Array,
            EntryType::Dictionary => Self::Dictionary,
        }
    }
}

impl From<WireEntryType> for EntryType {
    fn from(entry_type: WireEntryType) -> Self {
        match entry_type {
            WireEntryType::Single => Self::Single,
            WireEntryType::Array => Self::Array,
            WireEntryType::Dictionary => Self::Dictionary,
        }
    }
}

impl From<Option<Selector>> for WireSelector {
    fn from(selector: Option<Selector>) -> Self {
        match selector {
            None => Self::None,
            Some(Selector::Index(index)) => Self::Index(index),
            Some(Selector::Identifier(id)) => Self::Identifier(Text(id)),
        }
    }
}

impl From<WireSelector> for Option<Selector> {
    fn from(selector: WireSelector) -> Self {
        match selector {
            WireSelector::None => None,
            WireSelector::Index(index) => Some(Selector::Index(index)),
            WireSelector::Identifier(id) => Some(Selector::Identifier(id.0)),
        }
    }
}

impl From<Duration> for Millis {
    fn from(duration: Duration) -> Self {
        Self(u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
    }
}

impl From<Millis> for Duration {
    fn from(millis: Millis) -> Self {
        Duration::from_millis(millis.0)
    }
}
