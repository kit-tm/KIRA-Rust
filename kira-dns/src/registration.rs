//! Registration of the names of this node: its own name and the aliases.
//!
//! The names are registered like the leases of applications (ADR-0006): with a lifetime
//! that `kira-dns` renews, so they expire if `kira-dns` stops. Renewing also stores them
//! again after the DHT module restarted.
//!
//! The NodeID and NodeIP of this node come from kirad. kirad may restart with another
//! NodeID, so they are polled: the names of the previous NodeID are removed and the names
//! are registered for the new one.

use std::time::{
    Duration,
    Instant,
};

use kira_northbound::client::{
    KiraClient,
    Node,
};

use crate::{
    server::Identity,
    store::NameStore,
};

/// Lifetime requested for the names.
const LIFETIME: Duration = Duration::from_secs(60 * 60);
/// Interval of renewing the names, at most half of the granted lifetime.
const RENEW: Duration = Duration::from_secs(10 * 60);
/// Interval of asking kirad for the NodeID and NodeIP of this node.
const POLL: Duration = Duration::from_secs(10);
/// Delay before asking kirad again after it failed; doubled up to [MAX_RECONNECT_DELAY].
const MIN_RECONNECT_DELAY: Duration = Duration::from_millis(500);
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(30);
/// Timeout of a request to kirad.
const KIRAD_TIMEOUT: Duration = Duration::from_secs(5);
/// Timeout of registering or removing a name.
const STORE_TIMEOUT: Duration = Duration::from_secs(15);
/// Delay before the first retry of a failed registration.
const MIN_RETRY: Duration = Duration::from_secs(1);
/// Maximum delay between two retries of a failed registration.
const MAX_RETRY: Duration = Duration::from_secs(30);

/// Keeps `names` registered for this node and `identity` up to date. Never returns.
pub async fn maintain(store: &impl NameStore, kirad: &str, identity: &Identity, names: &[String]) {
    let mut next = Instant::now();
    let mut retry = MIN_RETRY;
    let mut reconnect = MIN_RECONNECT_DELAY;
    loop {
        let poll = match node(kirad).await {
            Ok(node) => {
                if identity.get() != Some(node) {
                    if let Some(previous) = identity.get() {
                        tracing::warn!(
                            previous = %previous.id,
                            node_id = %node.id,
                            address = %node.address,
                            "NodeID or NodeIP of this node changed"
                        );
                        withdraw(store, previous, names).await;
                    } else {
                        tracing::info!(node_id = %node.id, address = %node.address, "This node");
                    }
                    identity.set(Some(node));
                    next = Instant::now();
                }
                reconnect = MIN_RECONNECT_DELAY;
                POLL
            }
            Err(e) => {
                tracing::warn!(address = kirad, error = %e, retry_in = ?reconnect, "Asking kirad for this node failed");
                let delay = reconnect;
                reconnect = (reconnect * 2).min(MAX_RECONNECT_DELAY);
                delay
            }
        };

        if let Some(node) = identity.get()
            && next <= Instant::now()
        {
            match register(store, node, names).await {
                Some(granted) => {
                    retry = MIN_RETRY;
                    next = Instant::now() + RENEW.min(granted / 2);
                }
                None => {
                    next = Instant::now() + retry;
                    retry = (retry * 2).min(MAX_RETRY);
                }
            }
        }

        // renewals don't wait for kirad
        let wait = match identity.get() {
            Some(_) => poll.min(next.saturating_duration_since(Instant::now())),
            None => poll,
        };
        tokio::time::sleep(wait).await;
    }
}

/// Removes the registrations of `names` for `node`, e.g. when `kira-dns` stops.
pub async fn withdraw(store: &impl NameStore, node: Node, names: &[String]) {
    let owner = node.id.to_string();
    for fqdn in names {
        match tokio::time::timeout(STORE_TIMEOUT, store.deregister(fqdn, &owner)).await {
            Ok(Ok(())) => tracing::info!(fqdn, address = %node.address, "Removed a name"),
            Ok(Err(e)) => tracing::warn!(fqdn, error = %e, "Removing a name failed"),
            Err(_) => tracing::warn!(fqdn, "Removing a name timed out"),
        }
    }
}

/// Registers all `names` for `node`; the shortest granted lifetime, [None] if one failed.
async fn register(store: &impl NameStore, node: Node, names: &[String]) -> Option<Duration> {
    let mut shortest = LIFETIME;
    let mut failed = false;
    for fqdn in names {
        match tokio::time::timeout(STORE_TIMEOUT, store.register(fqdn, node, Some(LIFETIME))).await
        {
            Ok(Ok(granted)) => {
                tracing::debug!(fqdn, address = %node.address, ?granted, "Registered a name");
                shortest = shortest.min(granted);
            }
            Ok(Err(e)) => {
                tracing::info!(fqdn, error = %e, "Registering a name failed");
                failed = true;
            }
            Err(_) => {
                tracing::info!(fqdn, "Registering a name timed out");
                failed = true;
            }
        }
    }
    (!failed).then_some(shortest)
}

/// This node as reported by kirad.
async fn node(kirad: &str) -> Result<Node, String> {
    let request = async {
        KiraClient::connect(kirad)
            .map_err(|e| e.to_string())?
            .node()
            .await
            .map_err(|e| e.to_string())
    };
    tokio::time::timeout(KIRAD_TIMEOUT, request)
        .await
        .unwrap_or_else(|_| Err("kirad didn't answer in time".to_string()))
}
