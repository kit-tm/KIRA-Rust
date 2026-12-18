//! The application interface of the DHT module (docs/dht-proto.md, Section 6): checking
//! the arguments of an operation, answering a dump, and the errors of the protocol as the
//! application sees them.
//!
//! The operations themselves run as the data owner ([owner](super::owner)).

use std::time::Duration;

use super::Dht;
use crate::{
    api::{
        Answer,
        Error,
        LocalEntry,
        Request,
        RequestId,
    },
    entry::Selector,
    rpc::{
        Response,
        RpcError,
    },
    transport::RpcFailure,
};

impl Dht {
    /// Starts an application operation, unless its arguments don't fit Section 6.1.
    ///
    /// Operations on the same key take effect in call order.
    pub(super) fn application(&mut self, id: RequestId, request: Request) {
        if let Err(e) = check(&request, self.config.max_value_size) {
            self.respond(id, Err(e));
            return;
        }
        match request.key() {
            Some(key) => self.start(key, id, request),
            None => {
                let entries = self.dump_local();
                self.respond(id, Ok(Answer::DumpLocal(entries)));
            }
        }
    }

    /// The locally stored entries.
    fn dump_local(&self) -> Vec<LocalEntry> {
        let now = self.now;
        self.store
            .entries(now)
            .map(|(key, entry)| LocalEntry {
                key: *key,
                entry_type: entry.entry_type(),
                role: self.role(key),
                elements: self.store.local_elements(key, now),
            })
            .collect()
    }
}

/// Checks the arguments of `request` against Section 6.1, before anything is sent.
///
/// This module doesn't translate between an index and an identifier: a selector of the
/// wrong kind is [Error::Unsupported].
fn check(request: &Request, max_value_size: usize) -> Result<(), Error> {
    let lifetime = |lifetime: Option<Duration>| match lifetime {
        Some(Duration::ZERO) => Err(Error::invalid_argument("lifetime")),
        _ => Ok(()),
    };
    match request {
        Request::Put(put) => {
            Selector::check(put.entry_type, put.selector.as_ref(), true)?;
            lifetime(put.lifetime)?;
            if put.value.len() > max_value_size {
                return Err(Error::TooLarge);
            }
            Ok(())
        }
        Request::Delete(delete) => {
            Selector::check(delete.entry_type, delete.selector.as_ref(), false)?;
            lifetime(delete.lifetime)
        }
        Request::Get(get) => get.entry_type.map_or(Ok(()), |entry_type| {
            Selector::check(entry_type, get.selector.as_ref(), false)
        }),
        Request::Stat(stat) => stat.entry_type.map_or(Ok(()), |entry_type| {
            Selector::check(entry_type, stat.selector.as_ref(), false)
        }),
        Request::DumpLocal => Ok(()),
    }
}

/// A response that doesn't fit the request: the operation got no usable answer.
pub(super) fn unexpected(response: Response) -> Error {
    tracing::warn!(?response, "Unexpected response");
    Error::Timeout
}

/// The errors of the protocol as the application sees them (Section 6.3).
impl From<RpcError> for Error {
    fn from(e: RpcError) -> Self {
        match e {
            RpcError::Unsupported => Self::Unsupported,
            RpcError::Token => Self::PermissionDenied,
            RpcError::Outdated { .. } => Self::Conflict,
            RpcError::NotFound => Self::NotFound,
            RpcError::TooLarge => Self::TooLarge,
            RpcError::Invalid => Self::invalid_argument("selector"),
            RpcError::HopLimit => Self::Timeout,
        }
    }
}

impl From<RpcFailure> for Error {
    fn from(e: RpcFailure) -> Self {
        match e {
            RpcFailure::Timeout => Self::Timeout,
            RpcFailure::TooLarge => Self::TooLarge,
        }
    }
}
