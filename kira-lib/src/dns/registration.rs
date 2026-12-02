//! Registration of the name of the node in the DHT.

use std::{
    net::Ipv6Addr,
    time::Duration,
};

use super::record::{
    dht_key,
    encode_aaaa,
};
use crate::dht::DhtClient;

/// Timeout of a single store attempt.
const STORE_TIMEOUT: Duration = Duration::from_secs(15);
/// Delay before the first retry of a failed store.
const MIN_RETRY: Duration = Duration::from_secs(1);
/// Maximum delay between two retries of a failed store.
const MAX_RETRY: Duration = Duration::from_secs(30);
/// Interval of the refreshes after the first successful store, while the routing
/// of the network may still converge.
const STARTUP_REFRESH: Duration = Duration::from_secs(10);
/// Number of refreshes with [STARTUP_REFRESH] before the interval grows.
const STARTUP_REFRESHES: u32 = 12;
/// Maximum interval between two refreshes.
const MAX_REFRESH: Duration = Duration::from_secs(10 * 60);

/// Registers the address of the node under its fully qualified name in the DHT
/// and keeps the registration up to date. Never returns.
///
/// Failed stores (e.g., while the node is still isolated after startup) are retried
/// with exponential backoff.
/// A store right after startup only reaches the few nodes known at that time, which
/// are usually not the nodes closest to the key, and until the routing of the network
/// converged, requests may end at nodes that only believe to be closest.
/// Therefore the value is stored again after successful stores, every 10 s
/// (`STARTUP_REFRESH`) for the first 12 times (`STARTUP_REFRESHES`) and then with
/// exponentially growing intervals up to 10 min (`MAX_REFRESH`). This also keeps the
/// value from expiring and lets it reach the closest nodes after the network changed
/// (e.g., partitions merged).
///
/// The periodic restore of the DHT injector is not used, since every store with
/// `restore` set would add another restore timer.
pub async fn register(dht: DhtClient, fqdn: String, addr: Ipv6Addr) {
    let key = dht_key(&fqdn);
    let value = encode_aaaa(addr);
    let mut retry = MIN_RETRY;
    let mut refresh = STARTUP_REFRESH;
    let mut refreshes = 0u32;
    let mut registered = false;
    loop {
        let delay = match dht.store(key, value.clone(), false, STORE_TIMEOUT).await {
            Ok(status) => {
                if registered {
                    log::debug!(target: "dns", "Refreshed {fqdn} -> {addr} in the DHT: {status:?}");
                } else {
                    log::info!(target: "dns", "Registered {fqdn} -> {addr} in the DHT (key {key}): {status:?}");
                    registered = true;
                }
                retry = MIN_RETRY;
                let delay = refresh;
                refreshes = refreshes.saturating_add(1);
                if refreshes >= STARTUP_REFRESHES {
                    refresh = (refresh * 2).min(MAX_REFRESH);
                }
                delay
            }
            Err(e) => {
                log::debug!(
                    target: "dns",
                    "Storing {fqdn} in the DHT failed, retrying in {}s: {e}",
                    retry.as_secs()
                );
                let delay = retry;
                retry = (retry * 2).min(MAX_RETRY);
                delay
            }
        };
        tokio::time::sleep(delay).await;
    }
}
