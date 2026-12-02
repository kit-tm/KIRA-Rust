//! Application interface of the DHT in domain types.
//!
//! Front ends such as the [varlink service](crate::varlink) validate and convert their
//! input and hand each operation to the DHT core as a [DhtRequest]. The core answers
//! via the request's [Responder].
//! Requests are processed in the order they are sent per key (and per node).

use std::time::Duration;

use derive_more::{
    Display,
    Error,
};
use tokio::sync::{
    mpsc,
    oneshot,
};

use crate::key::KeyId;

mod requests;
pub use requests::{
    Delete,
    DhtRequest,
    Get,
    Put,
    Stat,
};

/// Channel to answer a [DhtRequest].
pub type Responder<T> = oneshot::Sender<Result<T, Error>>;

/// Buffer size of the request channel.
const REQUEST_BUFFER: usize = 64;

/// Sender of [DhtRequest]s to the DHT core.
pub type DhtSender = mpsc::Sender<DhtRequest>;
/// Receiver of [DhtRequest]s used by the DHT core.
pub type DhtReceiver = mpsc::Receiver<DhtRequest>;

/// Creates the channel connecting front ends with the DHT core.
pub fn channel() -> (DhtSender, DhtReceiver) {
    mpsc::channel(REQUEST_BUFFER)
}

/// Errors of the application operations.
#[derive(Debug, Display, Error, Clone, PartialEq, Eq)]
pub enum Error {
    /// No live entry (or element) under the key.
    #[display("no live entry under the key")]
    NotFound,
    /// This node is not the data owner.
    #[display("not the data owner")]
    PermissionDenied,
    /// A newer version exists.
    #[display("a newer version exists")]
    Conflict,
    /// The operation or selector does not fit the entry type.
    #[display("operation does not fit the entry type")]
    Unsupported,
    /// Key, value or entry exceeds a node limit.
    #[display("exceeds a node limit")]
    TooLarge,
    /// Malformed argument, e.g. key, selector or lifetime.
    #[display("invalid argument `{argument}`")]
    InvalidArgument {
        /// Name of the argument.
        argument: String,
    },
    /// No answer in time.
    #[display("no answer in time")]
    Timeout,
    /// The operation is not implemented.
    #[display("not implemented")]
    NotImplemented,
}

impl Error {
    /// [Error::InvalidArgument] for `argument`.
    pub fn invalid_argument(argument: impl Into<String>) -> Self {
        Self::InvalidArgument {
            argument: argument.into(),
        }
    }
}

/// Stand-in for the DHT core: answers every request with [Error::NotImplemented].
///
/// For testing front ends without the [DHT core](crate::node).
///
/// Returns once all senders are dropped.
pub async fn unimplemented(mut requests: DhtReceiver) {
    while let Some(request) = requests.recv().await {
        // a dropped responder means the caller doesn't wait for the answer anymore
        match request {
            DhtRequest::Put { responder, .. } => drop(responder.send(Err(Error::NotImplemented))),
            DhtRequest::Get { responder, .. } => drop(responder.send(Err(Error::NotImplemented))),
            DhtRequest::Stat { responder, .. } => drop(responder.send(Err(Error::NotImplemented))),
            DhtRequest::Delete { responder, .. } => {
                drop(responder.send(Err(Error::NotImplemented)))
            }
            DhtRequest::DumpLocal { responder } => drop(responder.send(Err(Error::NotImplemented))),
        }
    }
}

/// Type of an entry
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EntryType {
    /// One opaque byte string.
    Single,
    /// Byte strings addressed by an index; indices may be empty.
    Array,
    /// Byte strings addressed by an identifier.
    Dictionary,
}

/// Selects an element of an array or dictionary.
///
/// Single entries take no selector
/// Operations take an `Option<Selector>`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Selector {
    /// Index of an element of an array.
    Index(u32),
    /// Identifier of an element of a dictionary.
    Identifier(String),
}

impl Selector {
    /// Checks whether `selector` fits `entry_type`.
    ///
    /// - A single entry takes no selector: [Error::InvalidArgument].
    /// - An index on a dictionary or an identifier on an array: [Error::Unsupported].
    /// - If `element_required` (e.g. for a put), arrays and dictionaries need a selector:
    ///   [Error::InvalidArgument].
    pub fn check(
        entry_type: EntryType,
        selector: Option<&Selector>,
        element_required: bool,
    ) -> Result<(), Error> {
        match (entry_type, selector) {
            (EntryType::Single, None) => Ok(()),
            (EntryType::Single, Some(_)) => Err(Error::invalid_argument("selector")),
            (EntryType::Array, Some(Selector::Index(_)))
            | (EntryType::Dictionary, Some(Selector::Identifier(_))) => Ok(()),
            (EntryType::Array, Some(Selector::Identifier(_)))
            | (EntryType::Dictionary, Some(Selector::Index(_))) => Err(Error::Unsupported),
            (EntryType::Array | EntryType::Dictionary, None) if element_required => {
                Err(Error::invalid_argument("selector"))
            }
            (EntryType::Array | EntryType::Dictionary, None) => Ok(()),
        }
    }
}

/// An element of an entry, the result of a [Get].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Element {
    /// Selector of the element.
    ///
    /// [`None`] for single entries.
    pub selector: Option<Selector>,
    /// The value.
    pub value: Vec<u8>,
    /// Remaining lifetime.
    pub lifetime: Duration,
}

/// Values of an entry, the result of a [Get].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Type of the entry.
    pub entry_type: EntryType,
    /// The selected element, or all elements without a selector.
    pub elements: Vec<Element>,
}

/// Metadata of an element of a dictionary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ElementStat {
    /// False if the element has been deleted.
    pub exists: bool,
    /// Remaining lifetime.
    pub lifetime: Duration,
}

/// Metadata of an entry, the result of a [Stat].
///
/// Never exposes ownership credentials.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Metadata {
    /// Type of the entry.
    pub entry_type: EntryType,
    /// False if the entry has been deleted.
    pub exists: bool,
    /// Whether this node is the data owner.
    pub owned: bool,
    /// Remaining lifetime.
    pub lifetime: Duration,
    /// Metadata of the selected element.
    ///
    /// Only for dictionaries with a selector.
    pub element: Option<ElementStat>,
}

/// Role of this node for a locally stored entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    /// No known valid contact is closer to the key.
    Root,
    /// One of the replicas of the key ([Overlay::is_replica](crate::overlay::Overlay::is_replica)).
    Replica,
    /// No longer a replica of the key.
    ///
    /// Deleted by the next periodic collect; until then never restored or used to answer
    /// a Fetch or Stat (DHT-17).
    Dislodged,
    /// Cached the entry (OFR-4).
    Cache,
}

/// An element of a locally stored entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalElement {
    /// Selector of the element; `None` for single entries.
    pub selector: Option<Selector>,
    /// Revision set by the data owner.
    pub revision: u64,
    /// False for a tombstone.
    pub exists: bool,
    /// Remaining lifetime.
    pub lifetime: Duration,
    /// Size of the value in bytes.
    pub size: usize,
}

/// A locally stored entry, for diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalEntry {
    /// The entry.
    pub key: KeyId,
    /// Type of the entry.
    pub entry_type: EntryType,
    /// Role of this node for the entry.
    pub role: Role,
    /// The elements. Single and array entries share one set of metadata.
    pub elements: Vec<LocalElement>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selector_fits_entry_type() {
        let index = Selector::Index(1);
        let identifier = Selector::Identifier("a".to_string());

        assert_eq!(Selector::check(EntryType::Single, None, true), Ok(()));
        assert_eq!(
            Selector::check(EntryType::Single, Some(&index), false),
            Err(Error::invalid_argument("selector"))
        );
        assert_eq!(
            Selector::check(EntryType::Array, Some(&index), true),
            Ok(())
        );
        assert_eq!(
            Selector::check(EntryType::Array, Some(&identifier), false),
            Err(Error::Unsupported)
        );
        assert_eq!(
            Selector::check(EntryType::Dictionary, Some(&identifier), true),
            Ok(())
        );
        assert_eq!(
            Selector::check(EntryType::Dictionary, Some(&index), false),
            Err(Error::Unsupported)
        );
        // whole entry
        assert_eq!(Selector::check(EntryType::Dictionary, None, false), Ok(()));
        assert_eq!(
            Selector::check(EntryType::Array, None, true),
            Err(Error::invalid_argument("selector"))
        );
    }
}
