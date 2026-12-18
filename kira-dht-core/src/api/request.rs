use std::time::Duration;

use derive_more::Display;

use super::{
    EntryType,
    KeyId,
    Selector,
};

/// Identifies a [Request] until the core answers it.
///
/// Chosen by the driver: unique among the requests the core hasn't answered yet.
#[derive(Debug, Display, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RequestId(pub u64);

/// An application operation handed to the [DHT core](crate::Dht).
///
/// Front ends validate the arguments before (e.g. with [Selector::check]).
/// The core answers with the [Answer](crate::api::Answer) of the same variant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// Store data at the DHT.
    Put(Put),
    /// Obtain an entry of the DHT.
    Get(Get),
    /// Query metadata of an entry of the DHT.
    Stat(Stat),
    /// Delete an entry of the DHT.
    Delete(Delete),
    /// List all locally stored entries of the DHT.
    DumpLocal,
}

impl Request {
    /// The key the request operates on; [`None`] for [Request::DumpLocal].
    pub fn key(&self) -> Option<KeyId> {
        match self {
            Self::Put(put) => Some(put.key),
            Self::Get(get) => Some(get.key),
            Self::Stat(stat) => Some(stat.key),
            Self::Delete(delete) => Some(delete.key),
            Self::DumpLocal => None,
        }
    }
}

/// Arguments of a request to store a value in the DHT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Put {
    /// The entry.
    pub key: KeyId,
    /// Type of the entry.
    pub entry_type: EntryType,
    /// The element.
    ///
    /// [`None`] for single entries.
    pub selector: Option<Selector>,
    /// The value.
    pub value: Vec<u8>,
    /// Requested lifetime.
    ///
    /// [`None`] requests the default lifetime.
    pub lifetime: Option<Duration>,
    /// Refresh the entry before it expires.
    pub keep_alive: bool,
}

/// Arguments of a request to obtain a value from the DHT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Get {
    /// The entry.
    pub key: KeyId,
    /// Expected type of the entry, if known.
    pub entry_type: Option<EntryType>,
    /// The element, or all elements.
    pub selector: Option<Selector>,
}

/// Arguments of a request to remove a value from the DHT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delete {
    /// The entry.
    pub key: KeyId,
    /// Type of the entry.
    pub entry_type: EntryType,
    /// The element, or the whole entry.
    pub selector: Option<Selector>,
    /// Requested lifetime of the tombstone of an element that doesn't exist; the default
    /// lifetime if [`None`].
    pub lifetime: Option<Duration>,
    /// Refresh the tombstone before it expires, keeping the element deleted.
    pub keep_alive: bool,
}

/// Arguments of a request to query the metadata of a value in the DHT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stat {
    /// The entry.
    pub key: KeyId,
    /// Expected type of the entry, if known.
    pub entry_type: Option<EntryType>,
    /// The element of an Array or Dictionary to describe instead of the entry.
    pub selector: Option<Selector>,
}
