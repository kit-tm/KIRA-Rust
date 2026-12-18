//! Sans-IO core of the distributed hash table (DHT) module of KIRA.
//!
//! The core does no IO, runs no async runtime and never reads a clock or the OS's
//! randomness: [`Dht`] is a state machine fed with inputs and the current time, and
//! asked for the datagrams and answers it produced. The crate `kira-dht` drives it on
//! tokio, with UDP, the varlink front end and the connection to kirad.
//!
//! - [`api`]: the application operations in domain types, handed to the DHT core
//!   as [`Request`](api::Request)s.
//! - [`dht`]: the DHT core.

#![warn(missing_docs)]

pub use self::{
    dht::Dht,
    overlay::{
        Contact,
        ContactEvent,
        Node,
    },
    rpc::MAX_DATAGRAM,
    token::Secret,
};

pub mod api;
pub mod dht;

mod entry;
mod key;
mod overlay;
mod rpc;
mod store;
mod token;
mod transport;
mod units;
mod util;
