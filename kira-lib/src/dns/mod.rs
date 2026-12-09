//! DNS resolver for names registered in the DHT.
//!
//! KIRA nodes register their name (e.g. `k11.kira.internal`) together with their
//! NodeIP in the DHT ([register]). The [DnsServer] answers DNS queries for names of
//! the zone by looking them up in the DHT, so that applications can use these names
//! without knowing about KIRA, e.g. `ssh k11.kira.internal`.
//! The host's resolver has to forward queries of the zone to the [DnsServer]
//! (see `docs/dns.md`).
//!
//! See [record] for how names and addresses are stored in the DHT.

pub mod record;
mod registration;
mod server;
pub mod wire;

pub use registration::register;
pub use server::{
    DnsServer,
    DnsServerConfig,
    NameStore,
};

/// Default zone of the names of KIRA nodes.
pub const DEFAULT_ZONE: &str = "kira.internal";
/// Default address the DNS server listens on.
pub const DEFAULT_LISTEN: &str = "[::1]:53";
