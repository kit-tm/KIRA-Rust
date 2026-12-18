//! [Varlink](https://varlink.org) service `edu.kit.tm.telematics.kira.dht` exposing the
//! [application interface](kira_dht_core::api) of the DHT to locally running applications.
//!
//! See `edu.kit.tm.telematics.kira.dht.varlink` for the definition of the interface.
//! The service validates and converts the arguments and forwards each call as a
//! [Request] to the [driver](crate::driver) of the DHT core. Operations the core doesn't implement fail with
//! `org.varlink.service.MethodNotImplemented`.
//!
//! The service runs on the calling task; all connections are served concurrently.
//! As the server of [zlink] isn't `Send`, run it on a current-thread runtime or a
//! [LocalSet](tokio::task::LocalSet).
//!
//! # Example
//!
//! ```sh
//! varlinkctl call unix:/run/edu.kit.tm.telematics.kira.dht \
//!     edu.kit.tm.telematics.kira.dht.Put \
//!     '{"key": {"name": "hello"}, "entry_type": "single", "value": "d29ybGQ=", "lifetime_secs": 600}'
//! varlinkctl call unix:/run/edu.kit.tm.telematics.kira.dht \
//!     edu.kit.tm.telematics.kira.dht.Get '{"key": {"name": "hello"}}'
//! ```

use std::{
    borrow::Cow,
    io,
    str::FromStr,
    time::Duration,
};

use base64::{
    Engine as _,
    engine::general_purpose::STANDARD as BASE64,
};
use kira_dht_core::api::{
    self,
    Answer,
    KeyId,
    Request,
};
use kira_northbound::Address;
use serde::{
    Deserialize,
    Serialize,
};
use tokio::sync::oneshot;
use zlink::introspect;

use crate::{
    driver::{
        Call,
        CallSender,
    },
    socket,
};

/// Name of the varlink interface.
pub const INTERFACE: &str = "edu.kit.tm.telematics.kira.dht";

/// Default address the service listens on.
pub const DEFAULT_ADDRESS: &str = "unix:/run/edu.kit.tm.telematics.kira.dht";

// ---------------------------------------------------------------------------
// Types of the interface (see `edu.kit.tm.telematics.kira.dht.varlink`)
// ---------------------------------------------------------------------------

/// Identifies an entry. Exactly one field must be set.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, introspect::CustomType)]
pub struct Key {
    /// Application key, mapped to a key ID by SHAKE-256 (ADR-0004).
    pub name: Option<String>,
    /// Key ID as hexadecimal string of up to 28 characters (112 bit).
    pub id: Option<String>,
}

impl Key {
    /// Key given by the application key `name`.
    pub fn name(name: impl Into<String>) -> Self {
        Self {
            name: Some(name.into()),
            id: None,
        }
    }

    fn key_id(&self) -> Result<KeyId, api::Error> {
        match (&self.name, &self.id) {
            (Some(name), None) if !name.is_empty() => Ok(api::key_id(name)),
            (None, Some(id)) => {
                KeyId::from_str(id).map_err(|_| api::Error::invalid_argument("key.id"))
            }
            _ => Err(api::Error::invalid_argument("key")),
        }
    }
}

/// Type of an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, introspect::CustomType)]
#[serde(rename_all = "lowercase")]
#[zlink(rename_all = "lowercase")]
#[allow(missing_docs)]
pub enum EntryType {
    Single,
    Array,
    Dictionary,
}

impl From<EntryType> for api::EntryType {
    fn from(entry_type: EntryType) -> Self {
        match entry_type {
            EntryType::Single => Self::Single,
            EntryType::Array => Self::Array,
            EntryType::Dictionary => Self::Dictionary,
        }
    }
}

impl From<api::EntryType> for EntryType {
    fn from(entry_type: api::EntryType) -> Self {
        match entry_type {
            api::EntryType::Single => Self::Single,
            api::EntryType::Array => Self::Array,
            api::EntryType::Dictionary => Self::Dictionary,
        }
    }
}

/// Selects an element of an entry. At most one field may be set.
/// Single entries take no selector.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, introspect::CustomType)]
pub struct Selector {
    /// Index of an element of an array.
    pub index: Option<u32>,
    /// Identifier of an element of a dictionary.
    pub identifier: Option<String>,
}

impl Selector {
    fn parse(selector: Option<Self>) -> Result<Option<api::Selector>, api::Error> {
        match selector {
            None
            | Some(Self {
                index: None,
                identifier: None,
            }) => Ok(None),
            Some(Self {
                index: Some(index),
                identifier: None,
            }) => Ok(Some(api::Selector::Index(index))),
            Some(Self {
                index: None,
                identifier: Some(identifier),
            }) => Ok(Some(api::Selector::Identifier(identifier))),
            Some(_) => Err(api::Error::invalid_argument("selector")),
        }
    }
}

impl From<api::Selector> for Selector {
    fn from(selector: api::Selector) -> Self {
        match selector {
            api::Selector::Index(index) => Self {
                index: Some(index),
                identifier: None,
            },
            api::Selector::Identifier(identifier) => Self {
                index: None,
                identifier: Some(identifier),
            },
        }
    }
}

/// An element of an entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::CustomType)]
pub struct Element {
    /// Selector of the element; null for single entries.
    pub selector: Option<Selector>,
    /// The value, base64 encoded.
    pub value: String,
    /// Remaining lifetime in seconds.
    pub lifetime_secs: u64,
}

/// Metadata of an element of an array or dictionary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, introspect::CustomType)]
pub struct ElementStat {
    /// False if the element has been deleted.
    pub exists: bool,
    /// Remaining lifetime in seconds.
    pub lifetime_secs: u64,
}

/// Role of this node for an entry stored locally.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, introspect::CustomType)]
#[serde(rename_all = "lowercase")]
#[zlink(rename_all = "lowercase")]
#[allow(missing_docs)]
pub enum Role {
    Root,
    Replica,
    Draining,
    Dislodged,
    Cache,
}

/// An element of an entry stored locally.
/// Single and array entries share one set of metadata among their elements.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::CustomType)]
pub struct LocalElement {
    /// Selector of the element; null for single entries.
    pub selector: Option<Selector>,
    /// Revision set by the data owner.
    pub revision: u64,
    /// False for a tombstone.
    pub exists: bool,
    /// Remaining lifetime in seconds.
    pub lifetime_secs: u64,
    /// Size of the value in bytes.
    pub size: u64,
}

/// An entry stored locally on this node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::CustomType)]
pub struct LocalEntry {
    /// Key ID as hexadecimal string.
    pub key_id: String,
    #[allow(missing_docs)]
    pub entry_type: EntryType,
    #[allow(missing_docs)]
    pub role: Role,
    #[allow(missing_docs)]
    pub elements: Vec<LocalElement>,
}

/// Reply of `Put`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
#[allow(missing_docs)]
pub struct PutReply {
    pub lifetime_secs: u64,
}

/// Reply of `Delete`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
#[allow(missing_docs)]
pub struct DeleteReply {
    pub lifetime_secs: u64,
}

/// Reply of `Get`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
#[allow(missing_docs)]
pub struct GetReply {
    pub entry_type: EntryType,
    pub elements: Vec<Element>,
}

/// Reply of `Stat`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
#[allow(missing_docs)]
pub struct StatReply {
    pub entry_type: EntryType,
    pub exists: bool,
    pub owned: bool,
    pub lifetime_secs: u64,
    pub element: Option<ElementStat>,
}

/// Reply of `DumpLocal`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
#[allow(missing_docs)]
pub struct DumpLocalReply {
    pub entries: Vec<LocalEntry>,
}

/// Errors of the interface.
#[derive(Debug, Clone, PartialEq, Eq, zlink::ReplyError, introspect::ReplyError)]
#[zlink(interface = "edu.kit.tm.telematics.kira.dht")]
pub enum DhtError {
    /// There is no live entry or element under the key.
    NotFound,
    /// This node is not the data owner of the entry.
    PermissionDenied,
    /// A newer version of the entry exists.
    Conflict,
    /// The operation or selector does not fit the type of the entry.
    Unsupported,
    /// The key, value or entry exceeds a limit of a node.
    TooLarge,
    /// An argument is malformed, e.g. the key, selector, value or lifetime.
    #[allow(missing_docs)]
    InvalidArgument { argument: String },
    /// The operation has not been answered in time.
    Timeout,
}

/// Error reply of the service: an error of the interface, or of `org.varlink.service`
/// for operations that are not implemented.
#[derive(Debug, Serialize)]
#[serde(untagged)]
enum ServiceError {
    Dht(DhtError),
    Varlink(zlink::varlink_service::Error<'static>),
}

/// Only the errors of the interface are part of its description.
impl introspect::ReplyError for ServiceError {
    const VARIANTS: &'static [&'static zlink::idl::Error<'static>] =
        <DhtError as introspect::ReplyError>::VARIANTS;
}

impl ServiceError {
    fn new(method: &str, error: api::Error) -> Self {
        Self::Dht(match error {
            api::Error::NotFound => DhtError::NotFound,
            api::Error::PermissionDenied => DhtError::PermissionDenied,
            api::Error::Conflict => DhtError::Conflict,
            api::Error::Unsupported => DhtError::Unsupported,
            api::Error::TooLarge => DhtError::TooLarge,
            api::Error::InvalidArgument { argument } => DhtError::InvalidArgument { argument },
            api::Error::Timeout => DhtError::Timeout,
            api::Error::NotImplemented => {
                return Self::Varlink(zlink::varlink_service::Error::MethodNotImplemented {
                    method: Cow::Owned(format!("{INTERFACE}.{method}")),
                });
            }
        })
    }
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

/// Client of the interface, implemented for every varlink connection, e.g. of
/// [Address::connect_varlink].
///
/// Each method returns the error of the connection, or the reply of the service.
#[zlink::proxy("edu.kit.tm.telematics.kira.dht")]
pub trait DhtProxy {
    /// Stores a value, see `Put` of the interface.
    async fn put(
        &mut self,
        key: &Key,
        entry_type: EntryType,
        selector: Option<&Selector>,
        value: &str,
        lifetime_secs: Option<u64>,
        keep_alive: Option<bool>,
    ) -> zlink::Result<Result<PutReply, DhtError>>;
    /// Fetches the value of an entry, see `Get` of the interface.
    async fn get(
        &mut self,
        key: &Key,
        entry_type: Option<EntryType>,
        selector: Option<&Selector>,
    ) -> zlink::Result<Result<GetReply, DhtError>>;
    /// Fetches the metadata of an entry, see `Stat` of the interface.
    async fn stat(
        &mut self,
        key: &Key,
        entry_type: Option<EntryType>,
        selector: Option<&Selector>,
    ) -> zlink::Result<Result<StatReply, DhtError>>;
    /// Deletes an entry or an element of it, see `Delete` of the interface.
    async fn delete(
        &mut self,
        key: &Key,
        entry_type: EntryType,
        selector: Option<&Selector>,
        lifetime_secs: Option<u64>,
        keep_alive: Option<bool>,
    ) -> zlink::Result<Result<DeleteReply, DhtError>>;
    /// The entries stored locally, see `DumpLocal` of the interface.
    async fn dump_local(&mut self) -> zlink::Result<Result<DumpLocalReply, DhtError>>;
}

// ---------------------------------------------------------------------------
// Serving
// ---------------------------------------------------------------------------

/// Takes the listener passed by systemd socket activation, if any.
///
/// Expects exactly one `ListenStream=` socket in the socket unit. Must be called at most
/// once and within a tokio runtime.
pub fn activated() -> io::Result<Option<zlink::tokio::unix::Listener>> {
    socket::listen_fds()
}

/// Binds the listener of the service to `address` (`unix:PATH` or `unix:@NAME`).
///
/// Fails with [AddrInUse](io::ErrorKind::AddrInUse) if a varlink service already
/// answers on the address. Must be called within a tokio runtime.
pub fn bind(address: &str) -> io::Result<zlink::tokio::unix::Listener> {
    let address =
        Address::try_from(address).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    address.ensure_unused()?;
    address.bind()
}

/// Serves the interface on `listener`, forwarding calls to the DHT core via `requests`.
///
/// Runs until the listener fails. The returned future isn't `Send`.
pub async fn serve(
    listener: zlink::tokio::unix::Listener,
    requests: CallSender,
) -> zlink::Result<()> {
    zlink::Server::new(listener, service::DhtVarlinkService::new(requests))
        .run()
        .await
}

fn secs(duration: Duration) -> u64 {
    duration.as_secs()
}

fn element(element: api::Element) -> Element {
    Element {
        selector: element.selector.map(Selector::from),
        value: BASE64.encode(element.value),
        lifetime_secs: secs(element.lifetime),
    }
}

fn local_entry(entry: api::LocalEntry) -> LocalEntry {
    LocalEntry {
        key_id: entry.key.to_string(),
        entry_type: entry.entry_type.into(),
        role: match entry.role {
            api::Role::Root => Role::Root,
            api::Role::Replica => Role::Replica,
            api::Role::Draining => Role::Draining,
            api::Role::Dislodged => Role::Dislodged,
            api::Role::Cache => Role::Cache,
        },
        elements: entry
            .elements
            .into_iter()
            .map(|element| LocalElement {
                selector: element.selector.map(Selector::from),
                revision: element.revision,
                exists: element.exists,
                lifetime_secs: secs(element.lifetime),
                size: u64::try_from(element.size).unwrap_or(u64::MAX),
            })
            .collect(),
    }
}

mod service {
    // `zlink::interface` generates undocumented public items.
    #![allow(missing_docs)]

    use super::*;

    /// The varlink service: [DhtVarlink] plus `org.varlink.service`.
    #[derive(zlink::Service)]
    #[zlink(
        vendor = "Karlsruhe Institute of Technology (KIT)",
        product = "kira-dht",
        version = env!("CARGO_PKG_VERSION"),
        url = env!("CARGO_PKG_HOMEPAGE")
    )]
    pub(super) struct DhtVarlinkService(DhtVarlink);

    impl DhtVarlinkService {
        pub(super) fn new(requests: CallSender) -> Self {
            Self(DhtVarlink { requests })
        }
    }

    /// Implementation of the varlink interface forwarding calls to the DHT core.
    struct DhtVarlink {
        requests: CallSender,
    }

    impl DhtVarlink {
        /// Sends a request to the DHT core and waits for its answer.
        async fn request(&self, method: &str, request: Request) -> Result<Answer, ServiceError> {
            let (responder, response) = oneshot::channel();
            if self
                .requests
                .send(Call { request, responder })
                .await
                .is_err()
            {
                tracing::error!(method, "DHT core stopped");
                return Err(ServiceError::Dht(DhtError::Timeout));
            }
            match response.await {
                Ok(result) => result.map_err(|e| ServiceError::new(method, e)),
                // the core dropped the request
                Err(_) => Err(ServiceError::Dht(DhtError::Timeout)),
            }
        }
    }

    /// The core answered with the [Answer] of another request.
    fn mismatch(method: &str, answer: &Answer) -> ServiceError {
        tracing::error!(method, ?answer, "Answer doesn't fit the request");
        ServiceError::Dht(DhtError::Timeout)
    }

    #[zlink::interface(
        "edu.kit.tm.telematics.kira.dht",
        types = [Key, EntryType, Selector, Element, ElementStat, Role, LocalElement, LocalEntry]
    )]
    impl DhtVarlink {
        /// Stores a value. Creates the entry or element, or overwrites it.
        /// Only the data owner may update an existing entry.
        /// `lifetime_secs` is the requested lifetime; null requests the default lifetime.
        /// With `keep_alive`, this node refreshes the entry before it expires.
        /// Returns the granted lifetime, which may be shorter than requested.
        async fn put(
            &self,
            key: Key,
            entry_type: EntryType,
            selector: Option<Selector>,
            value: String,
            lifetime_secs: Option<u64>,
            keep_alive: Option<bool>,
        ) -> Result<PutReply, ServiceError> {
            let put = (|| {
                let entry_type = entry_type.into();
                let selector = Selector::parse(selector)?;
                api::Selector::check(entry_type, selector.as_ref(), true)?;
                let lifetime = match lifetime_secs {
                    Some(0) => return Err(api::Error::invalid_argument("lifetime_secs")),
                    lifetime => lifetime.map(Duration::from_secs),
                };
                Ok(api::Put {
                    key: key.key_id()?,
                    entry_type,
                    selector,
                    value: BASE64
                        .decode(&value)
                        .map_err(|_| api::Error::invalid_argument("value"))?,
                    lifetime,
                    keep_alive: keep_alive.unwrap_or(false),
                })
            })()
            .map_err(|e| ServiceError::new("Put", e))?;

            let granted = match self.request("Put", Request::Put(put)).await? {
                Answer::Put(granted) => granted,
                other => return Err(mismatch("Put", &other)),
            };
            Ok(PutReply {
                lifetime_secs: secs(granted),
            })
        }

        /// Fetches the value of an entry.
        /// Without a selector, all elements of an array or dictionary are returned.
        /// If `entry_type` is given, it must match the type of the entry.
        async fn get(
            &self,
            key: Key,
            entry_type: Option<EntryType>,
            selector: Option<Selector>,
        ) -> Result<GetReply, ServiceError> {
            let (key, entry_type, selector) =
                lookup_args(key, entry_type, selector).map_err(|e| ServiceError::new("Get", e))?;
            let get = api::Get {
                key,
                entry_type,
                selector,
            };
            let entry = match self.request("Get", Request::Get(get)).await? {
                Answer::Get(entry) => entry,
                other => return Err(mismatch("Get", &other)),
            };
            Ok(GetReply {
                entry_type: entry.entry_type.into(),
                elements: entry.elements.into_iter().map(element).collect(),
            })
        }

        /// Fetches the metadata of an entry.
        /// `owned` is set if this node is the data owner.
        /// `element` is only set with a selector: the metadata of the selected element.
        /// If `entry_type` is given, it must match the type of the entry.
        async fn stat(
            &self,
            key: Key,
            entry_type: Option<EntryType>,
            selector: Option<Selector>,
        ) -> Result<StatReply, ServiceError> {
            let (key, entry_type, selector) =
                lookup_args(key, entry_type, selector).map_err(|e| ServiceError::new("Stat", e))?;
            let stat = api::Stat {
                key,
                entry_type,
                selector,
            };
            let stat = match self.request("Stat", Request::Stat(stat)).await? {
                Answer::Stat(stat) => stat,
                other => return Err(mismatch("Stat", &other)),
            };
            Ok(StatReply {
                entry_type: stat.entry_type.into(),
                exists: stat.exists,
                owned: stat.owned,
                lifetime_secs: secs(stat.lifetime),
                element: stat.element.map(|element| ElementStat {
                    exists: element.exists,
                    lifetime_secs: secs(element.lifetime),
                }),
            })
        }

        /// Deletes an entry, or an element of it with a selector: replaces it by a
        /// tombstone, which keeps it deleted and reserved for this node until it expires.
        /// Only the data owner may delete an entry.
        /// Deleting an element that doesn't exist creates its tombstone.
        /// `lifetime_secs` is the requested lifetime of a new tombstone; null requests the
        /// default lifetime.
        /// With `keep_alive`, this node refreshes the tombstone before it expires.
        /// Returns the remaining lifetime of the tombstone.
        async fn delete(
            &self,
            key: Key,
            entry_type: EntryType,
            selector: Option<Selector>,
            lifetime_secs: Option<u64>,
            keep_alive: Option<bool>,
        ) -> Result<DeleteReply, ServiceError> {
            let delete = (|| {
                let entry_type = api::EntryType::from(entry_type);
                let selector = Selector::parse(selector)?;
                api::Selector::check(entry_type, selector.as_ref(), false)?;
                let lifetime = match lifetime_secs {
                    Some(0) => return Err(api::Error::invalid_argument("lifetime_secs")),
                    lifetime => lifetime.map(Duration::from_secs),
                };
                Ok(api::Delete {
                    key: key.key_id()?,
                    entry_type,
                    selector,
                    lifetime,
                    keep_alive: keep_alive.unwrap_or(false),
                })
            })()
            .map_err(|e| ServiceError::new("Delete", e))?;
            match self.request("Delete", Request::Delete(delete)).await? {
                Answer::Delete(remaining) => Ok(DeleteReply {
                    lifetime_secs: secs(remaining),
                }),
                other => Err(mismatch("Delete", &other)),
            }
        }

        /// The entries stored locally on this node for diagnostics.
        async fn dump_local(&self) -> Result<DumpLocalReply, ServiceError> {
            let entries = match self.request("DumpLocal", Request::DumpLocal).await? {
                Answer::DumpLocal(entries) => entries,
                other => return Err(mismatch("DumpLocal", &other)),
            };
            Ok(DumpLocalReply {
                entries: entries.into_iter().map(local_entry).collect(),
            })
        }
    }

    /// Arguments of `Get` and `Stat`.
    fn lookup_args(
        key: Key,
        entry_type: Option<EntryType>,
        selector: Option<Selector>,
    ) -> Result<(KeyId, Option<api::EntryType>, Option<api::Selector>), api::Error> {
        let entry_type = entry_type.map(api::EntryType::from);
        let selector = Selector::parse(selector)?;
        if let Some(entry_type) = entry_type {
            api::Selector::check(entry_type, selector.as_ref(), false)?;
        }
        Ok((key.key_id()?, entry_type, selector))
    }
}

#[cfg(test)]
mod tests {
    use tokio::task::LocalSet;
    use zlink::varlink_service::Proxy as _;

    use super::*;

    /// Serves the interface on a unique abstract socket within `local`.
    fn serve_test(local: &LocalSet, name: &str, requests: CallSender) -> String {
        let address = format!("unix:@kira-dht-test-{name}-{}", std::process::id());
        let listener = bind(&address).unwrap();
        local.spawn_local(serve(listener, requests));
        address
    }

    fn connect(address: &str) -> zlink::Connection<zlink::tokio::unix::Stream> {
        Address::try_from(address)
            .unwrap()
            .connect_varlink()
            .unwrap()
    }

    /// The interface description generated from the Rust types matches the IDL file.
    #[tokio::test]
    async fn interface_description_matches_idl() {
        let local = LocalSet::new();
        let (sender, receiver) = crate::driver::channel();
        local.spawn_local(crate::driver::unimplemented(receiver));
        let address = serve_test(&local, "idl", sender);
        local
            .run_until(async {
                let mut conn = connect(&address);
                let description = conn
                    .get_interface_description(INTERFACE.try_into().unwrap())
                    .await
                    .unwrap()
                    .unwrap();
                let raw = description.as_raw().unwrap();

                // Everything but the comment of the interface itself, which zlink doesn't
                // generate.
                let generated = description.parse().unwrap();
                let file = include_str!("edu.kit.tm.telematics.kira.dht.varlink");
                let expected = zlink::idl::Interface::try_from(file).unwrap();
                assert_eq!(generated.name(), expected.name());
                assert_eq!(
                    generated.custom_types().collect::<Vec<_>>(),
                    expected.custom_types().collect::<Vec<_>>(),
                    "generated:\n{raw}"
                );
                assert_eq!(
                    generated.methods().collect::<Vec<_>>(),
                    expected.methods().collect::<Vec<_>>(),
                    "generated:\n{raw}"
                );
                assert_eq!(
                    generated.errors().collect::<Vec<_>>(),
                    expected.errors().collect::<Vec<_>>(),
                    "generated:\n{raw}"
                );
            })
            .await;
    }

    /// Arguments are validated and converted before they reach the DHT core.
    #[tokio::test]
    async fn forwards_validated_requests() {
        let local = LocalSet::new();
        let (sender, mut receiver) = crate::driver::channel();
        // fake core: grants at most an hour, returns what was put last
        local.spawn_local(async move {
            let mut stored = None;
            while let Some(Call { request, responder }) = receiver.recv().await {
                let response = match request {
                    Request::Put(put) => {
                        let granted = put
                            .lifetime
                            .unwrap_or(Duration::from_secs(4 * 3600))
                            .min(Duration::from_secs(3600));
                        stored = Some((put, granted));
                        Ok(Answer::Put(granted))
                    }
                    Request::Get(get) => match &stored {
                        Some((put, granted)) if put.key == get.key => Ok(Answer::Get(api::Entry {
                            entry_type: put.entry_type,
                            elements: vec![api::Element {
                                selector: put.selector.clone(),
                                value: put.value.clone(),
                                lifetime: *granted,
                            }],
                        })),
                        _ => Err(api::Error::NotFound),
                    },
                    Request::Delete(_) => Err(api::Error::NotImplemented),
                    Request::Stat(_) | Request::DumpLocal => unreachable!(),
                };
                responder.send(response).unwrap();
            }
        });
        let address = serve_test(&local, "forward", sender);

        local
            .run_until(async {
                let mut conn = connect(&address);
                let key = Key::name("hello");
                let identifier = Selector {
                    index: None,
                    identifier: Some("a".to_string()),
                };

                let put = conn
                    .put(
                        &key,
                        EntryType::Dictionary,
                        Some(&identifier),
                        "d29ybGQ=",
                        Some(24 * 3600),
                        None,
                    )
                    .await
                    .unwrap();
                assert_eq!(
                    put,
                    Ok(PutReply {
                        lifetime_secs: 3600
                    })
                );

                // by key ID
                let by_id = Key {
                    name: None,
                    id: Some(api::key_id("hello").to_string()),
                };
                let get = conn.get(&by_id, None, None).await.unwrap().unwrap();
                assert_eq!(get.entry_type, EntryType::Dictionary);
                assert_eq!(
                    get.elements,
                    [Element {
                        selector: Some(identifier.clone()),
                        value: "d29ybGQ=".to_string(),
                        lifetime_secs: 3600,
                    }]
                );
                assert_eq!(
                    conn.get(&Key::name("other"), None, None).await.unwrap(),
                    Err(DhtError::NotFound)
                );

                // rejected before reaching the core
                fn invalid<T>(argument: &str) -> Result<T, DhtError> {
                    Err(DhtError::InvalidArgument {
                        argument: argument.to_string(),
                    })
                }
                let both = Key {
                    name: Some("hello".to_string()),
                    id: Some("1".to_string()),
                };
                assert_eq!(
                    conn.put(&both, EntryType::Single, None, "", None, None)
                        .await
                        .unwrap(),
                    invalid("key")
                );
                assert_eq!(
                    conn.put(&key, EntryType::Single, None, "not base64!", None, None)
                        .await
                        .unwrap(),
                    invalid("value")
                );
                assert_eq!(
                    conn.put(&key, EntryType::Single, None, "", Some(0), None)
                        .await
                        .unwrap(),
                    invalid("lifetime_secs")
                );
                assert_eq!(
                    conn.put(&key, EntryType::Single, Some(&identifier), "", None, None)
                        .await
                        .unwrap(),
                    invalid("selector")
                );
                assert_eq!(
                    conn.put(&key, EntryType::Array, Some(&identifier), "", None, None)
                        .await
                        .unwrap(),
                    Err(DhtError::Unsupported)
                );
                let invalid_id = Key {
                    name: None,
                    id: Some("no-hex".to_string()),
                };
                assert_eq!(
                    conn.get(&invalid_id, None, None).await.unwrap(),
                    invalid("key.id")
                );

                // not implemented by the core
                let error = conn
                    .delete(&key, EntryType::Single, None, None, None)
                    .await
                    .unwrap_err();
                let zlink::Error::VarlinkService(error) = error else {
                    panic!("expected an org.varlink.service error: {error:?}");
                };
                assert_eq!(
                    error.inner(),
                    &zlink::varlink_service::Error::MethodNotImplemented {
                        method: "edu.kit.tm.telematics.kira.dht.Delete".into(),
                    }
                );
            })
            .await;
    }

    #[test]
    fn refuses_live_address() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = LocalSet::new();
        let (sender, _receiver) = crate::driver::channel();
        let address = rt.block_on(async { serve_test(&local, "live", sender) });
        rt.block_on(local.run_until(async {
            assert_eq!(bind(&address).unwrap_err().kind(), io::ErrorKind::AddrInUse);
        }));
    }
}
