use std::time::Duration;

use derive_more::{
    Display,
    Error,
};

#[cfg(doc)]
use super::{
    Delete,
    Get,
    Request,
    Stat,
};
use super::{
    ElementStat,
    Entry,
    EntryType,
    KeyId,
    LocalElement,
};

/// The result of a [Request].
pub type Response = Result<Answer, Error>;

/// The successful result of a [Request].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// [Request::Put]: The granted lifetime.
    Put(Duration),
    /// [Request::Get]: The values.
    Get(Entry),
    /// [Request::Stat]: The metadata.
    Stat(Metadata),
    /// [Request::Delete]: The remaining lifetime of the tombstone.
    Delete(Duration),
    /// [Request::DumpLocal]: The locally stored entries.
    DumpLocal(Vec<LocalEntry>),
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
    /// Only with a selector; the elements of an Array share the metadata of the entry.
    pub element: Option<ElementStat>,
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

/// Role of this node for a [locally stored entry](LocalEntry).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    /// No known valid contact is closer to the key.
    Root,
    /// One of the replicas of the key.
    Replica,
    /// Neither root nor replica of the key; holds the entry until the closest node it
    /// knows confirmed that it holds it.
    Draining,
    /// Neither root nor replica of the key, and the closest node it knows confirmed that
    /// it holds the entry.
    ///
    /// Deleted by the next periodic collect; until then never synced or used to answer
    /// a Fetch or Stat.
    Dislodged,
    /// Cached the entry.
    Cache,
}
