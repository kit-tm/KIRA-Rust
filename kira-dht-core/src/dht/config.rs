//! Parameters of the DHT module (docs/dht-proto.md, Section 18).
//!
//! The parameters of [Config] may differ between DHT module instances; the constants are
//! fixed by the protocol.

use std::time::Duration;

use kira_r2kad::domain::bucket::DEFAULT_BUCKET_SIZE;

// Fixed by the protocol (docs/dht-proto.md, Section 18).

/// Attempts of a seeding without an acknowledgement.
pub(super) const SEEDING_ATTEMPTS: u32 = 5;

/// Attempts of a handover Sync of a draining entry without an acknowledgement; the next
/// re-replication round tries again.
pub(super) const HANDOVER_ATTEMPTS: u32 = 3;

/// How long the first attempt of an acknowledged sync waits for its acknowledgement;
/// doubled for each further attempt.
pub(super) const ACK_WAIT: Duration = Duration::from_secs(3);

/// Attempts of a Pull without a response.
pub(super) const PULL_ATTEMPTS: usize = 3;

/// Delay of forwarding received elements and of the first handover, jittered: the
/// elements of a key that arrive in several datagrams are forwarded at once.
pub(super) const FORWARD_DELAY: Duration = Duration::from_secs(3);

/// Configuration of the DHT module.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    /// Bucket size of kirad.
    pub bucket_size: usize,
    /// Redundancy factor *k*: the number of replicas, excluding the root.
    ///
    /// Defaults to [Config::redundancy_for] the bucket size.
    pub redundancy: usize,
    /// Lifetime of entries whose put doesn't request one.
    pub default_lifetime: Duration,
    /// Maximum lifetime the root grants.
    pub max_lifetime: Duration,
    /// Interval of refreshes of keep-alive entries.
    pub keepalive_interval: Duration,
    /// Interval of re-replication: every entry is synced at least once per interval.
    pub restore_interval: Duration,
    /// Interval of removing expired and dislodged entries.
    ///
    /// The interval is jittered by 0.5–1.5x.
    pub collect_interval: Duration,
    /// Time to wait for the answer to an RPC.
    pub rpc_timeout: Duration,
    /// Maximum size of a value in bytes (`TooLarge`).
    ///
    /// Every RPC fits into one UDP datagram over the fast-forwarding tier, so values
    /// are limited well below 64 KiB.
    pub max_value_size: usize,
    /// Maximum number of overlay hops of a key-based routed RPC before it's dropped.
    pub max_hops: u8,
    /// Window the churn of the closest contacts is measured over.
    ///
    /// The probing interval of kirad's close contacts.
    pub churn_window: Duration,
    /// Weight of a window with more churn than the average.
    pub churn_alpha_up: f64,
    /// Weight of a window with less churn than the average.
    pub churn_alpha_down: f64,
    /// Maximum delay of seeding and forwarding due to churn.
    pub max_churn_delay: Duration,
}

impl Config {
    /// The default redundancy factor for kirad's bucket size: half a bucket, at least 3.
    pub fn redundancy_for(bucket_size: usize) -> usize {
        (bucket_size / 2).max(3)
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bucket_size: DEFAULT_BUCKET_SIZE,
            redundancy: Self::redundancy_for(DEFAULT_BUCKET_SIZE),
            default_lifetime: Duration::from_secs(4 * 60 * 60),
            // no limit configured by the operator
            max_lifetime: Duration::from_secs(7 * 24 * 60 * 60),
            keepalive_interval: Duration::from_secs(60 * 60),
            restore_interval: Duration::from_secs(5 * 60),
            collect_interval: Duration::from_secs(60),
            rpc_timeout: Duration::from_secs(5),
            max_value_size: 16 * 1024,
            max_hops: 64,
            churn_window: Duration::from_secs(10),
            churn_alpha_up: 0.35,
            churn_alpha_down: 0.09,
            max_churn_delay: Duration::from_secs(60),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redundancy_is_half_a_bucket_but_at_least_three() {
        assert_eq!(Config::redundancy_for(20), 10);
        assert_eq!(Config::redundancy_for(40), 20);
        assert_eq!(Config::redundancy_for(3), 3);
        assert_eq!(Config::default().redundancy, 10);
    }
}
