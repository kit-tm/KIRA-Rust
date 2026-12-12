//! Distributed hash table (DHT) module of KIRA.
//!
//! The DHT runs as a separate process next to `kirad` (see `docs/dht-draft.md`):
//!
//! ```text
//!   Application
//!       |  varlink edu.kit.tm.telematics.kira.dht        (module varlink)
//!   +---v--------------+
//!   |   DHT module     |  tokio driver                    (module driver)
//!   |                  |  sans-IO DHT core                (crate kira-dht-core)
//!   +---^--------------+
//!       |  varlink edu.kit.tm.telematics.kira            (crate kira-northbound)
//!   +---v--------------+
//!   |  kirad           |
//!   +------------------+
//! ```
//!
//! This crate does the IO around the [sans-IO core](kira_dht_core):
//!
//! - [`driver`]: drives the core on tokio: UDP, the calls of the front ends, kirad's
//!   notifications and the timeouts.
//! - [`varlink`]: varlink service `edu.kit.tm.telematics.kira.dht` exposing the
//!   [application interface](kira_dht_core::api) to locally running applications.
//! - [`secret`]: the token secret of this node, from a file or at random.
//!
//! DHT modules talk to each other via UDP over the fast-forwarding tier of KIRA, using the
//! IPv6 addresses of the contacts reported by kirad.

#![warn(missing_docs)]

pub mod driver;
pub mod secret;
pub mod varlink;

mod socket;
