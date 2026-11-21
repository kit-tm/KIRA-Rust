//! Distributed hash table (DHT) module of KIRA.
//!
//! The DHT runs as a separate process next to `kirad` (see `docs/dht-draft.md`):
//!
//! ```text
//!   Application
//!       |  varlink edu.kit.tm.telematics.kira.dht        (module varlink)
//!   +---v--------------+
//!   |   DHT module     |  DHT core, fed by DhtRequests    (module api)
//!   +---^--------------+
//!       |  varlink edu.kit.tm.telematics.kira            (crate kira-northbound)
//!   +---v--------------+
//!   |  kirad           |
//!   +------------------+
//! ```
//!
//! - [`api`]: the application operations in domain types, handed to the DHT core
//!   as [`DhtRequest`](api::DhtRequest)s.
//! - [`varlink`]: varlink service `edu.kit.tm.telematics.kira.dht` exposing [`api`] to
//!   locally running applications.
//! - [`key`]: mapping of application keys to key IDs.
//! - [`config`]: parameters of the module.
//! - [`token`]: ownership tokens of the entries.
//! - [`node`]: the DHT core: application operations, RPCs, replication and keep-alive.
//! - [`overlay`]: this node's view of the valid contacts of kirad.
//! - [`rpc`]: RPCs between DHT modules and their encoding.
//! - [`store`]: entries stored on this node and the rules for changing them.
//! - [`transport`]: sending RPCs and matching their responses.
//!
//! DHT modules talk to each other via UDP over the fast-forwarding tier of KIRA, using the
//! IPv6 addresses of the contacts reported by kirad.

#![warn(missing_docs)]

pub mod api;
pub mod config;
pub mod key;
pub mod node;
pub mod overlay;
pub mod rpc;
pub mod store;
pub mod token;
pub mod transport;
pub mod varlink;

mod socket;
