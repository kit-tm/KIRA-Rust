//! Application interface of the DHT in domain types.
//!
//! Front ends such as the varlink service of `kira-dht` validate and convert their
//! input and hand each operation to the DHT core as a [Request] with a [RequestId]
//! ([Input::Request](crate::node::Input::Request)). The core answers every request with
//! a [Response] carrying the same [RequestId]
//! ([Output::Response](crate::node::Output::Response)).
//! Requests are processed in the order they are handed over per key.

mod request;
mod response;

pub use self::{
    request::{
        Delete,
        Get,
        Put,
        Request,
        RequestId,
        Stat,
    },
    response::{
        Answer,
        Error,
        LocalEntry,
        Metadata,
        Response,
        Role,
    },
};
pub use crate::{
    entry::{
        Element,
        ElementStat,
        Entry,
        EntryType,
        LocalElement,
        Selector,
    },
    key::{
        KeyId,
        key_id,
    },
};

// in `api` rather than `entry`: the check fails with the application's [Error]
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
