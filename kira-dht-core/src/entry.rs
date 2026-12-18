//! The data model of the DHT:
//! [Entries](Entry), their [elements](Element) and how they're [selected](Selector).

use std::time::Duration;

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
/// Single entries take no selector.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Selector {
    /// Index of an element of an array.
    Index(u32),
    /// Identifier of an element of a dictionary.
    Identifier(String),
}

/// An element of an entry, the result of a [Get](crate::api::Get).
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

/// Values of an entry, the result of a [Get](crate::api::Get).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Type of the entry.
    pub entry_type: EntryType,
    /// The selected element, or all elements without a selector.
    pub elements: Vec<Element>,
}

/// Metadata of an element of an Array or Dictionary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ElementStat {
    /// False if the element has been deleted.
    pub exists: bool,
    /// Remaining lifetime.
    pub lifetime: Duration,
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
