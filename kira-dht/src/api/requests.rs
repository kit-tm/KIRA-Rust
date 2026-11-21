use std::time::Duration;

use crate::{
    api::{
        Entry,
        EntryType,
        LocalEntry,
        Metadata,
        Responder,
        Selector,
    },
    key::KeyId,
};

/// An application operation handed to the [DHT core](crate::node::Dht).
///
/// Front ends validate the arguments before (e.g. with [Selector::check]).
#[derive(Debug)]
pub enum DhtRequest {
    /// Store data at the DHT.
    Put {
        /// The arguments.
        put: Put,
        /// Receives the granted lifetime.
        responder: Responder<Duration>,
    },
    /// Obtain an entry of the DHT.
    Get {
        /// The arguments.
        get: Get,
        /// Receives the values.
        responder: Responder<Entry>,
    },
    /// Query metadata of an entry of the DHT.
    Stat {
        /// The arguments.
        stat: Stat,
        /// Receives the metadata.
        responder: Responder<Metadata>,
    },
    /// Delete an entry of the DHT.
    Delete {
        /// The arguments.
        delete: Delete,
        /// Receives the remaining lifetime of the tombstone.
        responder: Responder<Duration>,
    },
    /// List all locally stored entries of the DHT.
    DumpLocal {
        /// Receives the locally stored entries.
        responder: Responder<Vec<LocalEntry>>,
    },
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
}

/// Arguments of a request to query the metadata of a value in the DHT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stat {
    /// The entry.
    pub key: KeyId,
    /// Expected type of the entry, if known.
    pub entry_type: Option<EntryType>,
    /// The element of a dictionary.
    pub selector: Option<Selector>,
}
