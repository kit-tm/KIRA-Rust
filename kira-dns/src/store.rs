//! Where the names are registered: the DHT, via the varlink interface
//! `edu.kit.tm.telematics.kira.dht` of the DHT module (see [record](crate::record) for
//! the encoding).

use std::{
    net::Ipv6Addr,
    time::Duration,
};

use base64::{
    Engine as _,
    engine::general_purpose::STANDARD as BASE64,
};
use derive_more::{
    Display,
    Error,
};
use kira_dht::varlink::{
    DhtError,
    DhtProxy as _,
    EntryType,
    Key,
    Selector,
};
use kira_northbound::{
    Address,
    client::Node,
};

use crate::record::{
    decode_aaaa,
    dht_key,
    encode_aaaa,
};

/// A name couldn't be looked up, registered or removed.
#[derive(Debug, Display, Error, Clone, PartialEq, Eq)]
#[display("{_0}")]
pub struct StoreError(#[error(not(source))] pub String);

/// Storage the names are registered in, usually the [Dht].
pub trait NameStore {
    /// The addresses registered under `fqdn`; empty if there are none.
    async fn lookup(&self, fqdn: &str) -> Result<Vec<Ipv6Addr>, StoreError>;

    /// Registers the NodeIP of `node` under `fqdn` for the requested `lifetime`, the default
    /// lifetime of the DHT if [None].
    ///
    /// Returns the lifetime the DHT granted.
    async fn register(
        &self,
        fqdn: &str,
        node: Node,
        lifetime: Option<Duration>,
    ) -> Result<Duration, StoreError>;

    /// Removes the registration of the node with the NodeID `owner` (hexadecimal) under
    /// `fqdn`. Succeeds if there is none.
    async fn deregister(&self, fqdn: &str, owner: &str) -> Result<(), StoreError>;
}

/// The DHT, reached via the varlink interface of the DHT module at `address`.
///
/// Every operation uses a connection of its own, so that operations run concurrently.
#[derive(Debug, Clone)]
pub struct Dht {
    address: String,
}

impl Dht {
    /// The DHT module at the varlink `address` (`unix:PATH` or `unix:@NAME`).
    pub fn new(address: impl Into<String>) -> Self {
        Self {
            address: address.into(),
        }
    }

    fn connect(&self) -> Result<zlink::Connection<zlink::tokio::unix::Stream>, StoreError> {
        Address::try_from(self.address.as_str())
            .map_err(|e| StoreError(format!("invalid address of the DHT module: {e}")))?
            .connect_varlink()
            .map_err(|e| StoreError(format!("connecting to the DHT module failed: {e}")))
    }
}

/// The pair of a node in the entry of a name.
fn selector(owner: &str) -> Selector {
    Selector {
        index: None,
        identifier: Some(owner.to_string()),
    }
}

fn connection_failed(e: zlink::Error) -> StoreError {
    StoreError(format!("connection to the DHT module failed: {e}"))
}

fn dht_failed(e: &DhtError) -> StoreError {
    StoreError(format!("the DHT module answered with an error: {e:?}"))
}

impl NameStore for Dht {
    async fn lookup(&self, fqdn: &str) -> Result<Vec<Ipv6Addr>, StoreError> {
        let key = Key::name(dht_key(fqdn));
        let reply = self
            .connect()?
            .get(&key, Some(EntryType::Dictionary), None)
            .await
            .map_err(connection_failed)?;
        let elements = match reply {
            Ok(reply) => reply.elements,
            // an entry of another type holds no names
            Err(DhtError::NotFound | DhtError::Unsupported) => return Ok(Vec::new()),
            Err(e) => return Err(dht_failed(&e)),
        };
        let values: Vec<Vec<u8>> = elements
            .iter()
            .filter_map(|element| BASE64.decode(&element.value).ok())
            .collect();
        Ok(decode_aaaa(values.iter().map(Vec::as_slice)))
    }

    async fn register(
        &self,
        fqdn: &str,
        node: Node,
        lifetime: Option<Duration>,
    ) -> Result<Duration, StoreError> {
        let key = Key::name(dht_key(fqdn));
        let value = BASE64.encode(encode_aaaa(node.address));
        let reply = self
            .connect()?
            .put(
                &key,
                EntryType::Dictionary,
                Some(&selector(&node.id.to_string())),
                &value,
                lifetime.map(|lifetime| lifetime.as_secs()),
                Some(false),
            )
            .await
            .map_err(connection_failed)?;
        match reply {
            Ok(reply) => Ok(Duration::from_secs(reply.lifetime_secs)),
            Err(e) => Err(dht_failed(&e)),
        }
    }

    async fn deregister(&self, fqdn: &str, owner: &str) -> Result<(), StoreError> {
        let key = Key::name(dht_key(fqdn));
        let reply = self
            .connect()?
            .delete(
                &key,
                EntryType::Dictionary,
                Some(&selector(owner)),
                None,
                None,
            )
            .await
            .map_err(connection_failed)?;
        match reply {
            // deleting a missing record succeeds (RFC 2136)
            Ok(_) | Err(DhtError::NotFound) => Ok(()),
            Err(e) => Err(dht_failed(&e)),
        }
    }
}
