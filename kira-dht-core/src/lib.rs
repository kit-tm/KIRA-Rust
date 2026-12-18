//! Sans-IO core of the distributed hash table (DHT) module of KIRA, as specified in
//! `docs/dht-proto.md`.
//!
//! The core does no IO, runs no async runtime and never reads a clock or the OS's
//! randomness: [`Dht`] is a state machine fed with inputs and the current time, and
//! asked for the datagrams and answers it produced. The crate `kira-dht` drives it on
//! tokio, with UDP, the varlink front end and the connection to kirad. Owning all state
//! in one `&mut Dht` lets the borrow checker rule out conflicting accesses, keeps every
//! operation's progress an explicit value, and makes runs repeatable from a seed.
//!
//! # Layers
//!
//! ```text
//!  kira-dht            the daemon: all IO
//!  ├── main.rs         wiring; converts kirad's notifications into KiraEvents
//!  ├── driver.rs       Calls of the front ends, UdpLink, the only select! loop
//!  ├── varlink/        the varlink front end: parses arguments, sends Calls
//!  ├── secret.rs       the token secret
//!  └── socket.rs       systemd socket activation
//!
//!  kira-dht-core       the sans-IO core
//!  ├── api             the application operations in domain types
//!  ├── dht             Dht: inputs, outputs, timers and the protocol tasks
//!  ├── store           the entries held by this node and the rules changing them
//!  ├── units           units of entries in transit between holders
//!  ├── overlay         this node's view of the overlay: itself and its valid contacts
//!  ├── transport       pending RPCs by nonce, retries and the outbox
//!  ├── rpc             the messages and their wire format
//!  └── entry, key, token, util
//! ```
//!
//! The core doesn't depend on kirad's client: it has its own [`Node`], [`Contact`] and
//! [`ContactEvent`], which `kira-dht` converts from kirad's notifications.
//!
//! # Contract
//!
//! The driver calls [`Dht::handle_input`] for every application request, datagram and
//! notification of kirad, and [`Dht::handle_timeout`] when [`Dht::poll_timeout`] is due,
//! each with the current time; after each call it sends what [`Dht::poll_output`] yields.
//!
//! * `handle_input` first handles the timeouts due at `now`, so an input never overtakes
//!   a due timeout.
//! * Time never goes back: the core keeps the latest time it was given.
//! * `poll_output` yields all queued datagrams before any responses.
//! * Every [`Input::Request`](dht::Input::Request) gets exactly one
//!   [`Output::Response`](dht::Output::Response) with its [`RequestId`](api::RequestId),
//!   possibly within the same `handle_input` call, e.g. at the root or without kirad.
//!   The driver chooses the ids.
//! * Given its seed, inputs and times, the core produces the same outputs: randomness
//!   comes from a seeded generator, and all maps are ordered.
//!
//! # Limitations
//!
//! * There is no cancellation: a caller that stops waiting doesn't stop its operation.
//! * Every call scans the pending RPCs and the kept-alive elements for due timeouts,
//!   which is linear in their number.
//! * The core depends on `kira-r2kad` for [`NodeId`](kira_r2kad::domain::NodeId), which
//!   pulls in tokio's `sync` feature.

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
