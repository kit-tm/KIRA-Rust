//! Parameters of the DHT module.
//!
//! The parameters may differ between DHT module instances.

use std::time::Duration;

use rand::RngExt as _;

/// UDP port the DHT modules talk to each other on.
///
/// kirad uses 19219 for the KIRA protocol.
pub const DEFAULT_PORT: u16 = 19220;

/// Configuration of the DHT module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Redundancy factor *k*: the number of replicas, excluding the root.
    ///
    /// Defaults to the bucket size of kirad (20).
    pub redundancy: usize,
    /// Lifetime of entries whose put doesn't request one.
    pub default_lifetime: Duration,
    /// Maximum lifetime the root grants.
    pub max_lifetime: Duration,
    /// Interval of refreshes of keep-alive entries.
    pub keepalive_interval: Duration,
    /// Interval of periodic restores.
    pub restore_interval: Duration,
    /// Interval of removing expired and dislodged entries.
    ///
    /// The interval is jittered by 0.5–1.5x.
    pub collect_interval: Duration,
    /// Time to wait for the answer to an RPC.
    pub rpc_timeout: Duration,
    /// UDP port of the DHT modules.
    ///
    /// The UDP port _must_ be set to the same value on _all_ nodes.
    pub port: u16,
    /// Maximum size of a value in bytes (`TooLarge`).
    ///
    /// Every RPC fits into one UDP datagram over the fast-forwarding tier, so values
    /// are limited well below 64 KiB.
    pub max_value_size: usize,
    /// Maximum number of overlay hops of a key-based routed RPC before it's dropped.
    pub max_hops: u8,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            redundancy: 20,
            default_lifetime: Duration::from_secs(4 * 60 * 60),
            // no limit configured by the operator
            max_lifetime: Duration::from_secs(7 * 24 * 60 * 60),
            keepalive_interval: Duration::from_secs(60 * 60),
            restore_interval: Duration::from_secs(5 * 60),
            collect_interval: Duration::from_secs(60),
            rpc_timeout: Duration::from_secs(5),
            port: DEFAULT_PORT,
            max_value_size: 16 * 1024,
            max_hops: 64,
        }
    }
}

/// Randomizes `interval` by a factor in `0.5..1.5` (±50 %)-
///
/// Avoids synchronized timers and traffic spikes between nodes.
pub fn jitter(interval: Duration) -> Duration {
    let mut rng = rand::rng();
    let factor = rng.random_range(0.5..1.5);
    interval.mul_f64(factor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jitter_within_half_and_one_and_a_half() {
        let interval = Duration::from_secs(60);
        for _ in 0..1000 {
            let jittered = jitter(interval);
            assert!(jittered >= interval / 2, "{jittered:?}");
            assert!(jittered < interval * 3 / 2, "{jittered:?}");
        }
    }
}
