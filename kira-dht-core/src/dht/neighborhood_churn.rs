//! The neighborhood churn signal: how much the closest contacts of this node change
//! (docs/dht-proto.md, Section 12.6).
//!
//! Every change of a valid contact among the `2 × bucket_size` closest contacts adds 1 to
//! a level that decays continuously with the time constant τ: at any time, the level is
//! `Σ e^(−age/τ)` over the past changes. Decay composes, `e^(−a/τ) · e^(−b/τ) =
//! e^(−(a+b)/τ)`, so the level is brought up to date only when a change is counted or
//! the signal is read, and needs no timer.
//!
//! The signal is `min(1, level / max(10, 2k))` for the redundancy *k*: a replaced replica
//! takes two changes, one out and one in, so 2*k* changes replace about all replicas of a
//! key near this node. At least 10 changes saturate it, so that a single change, e.g. a
//! join, costs at most a tenth of the maximum with a small redundancy. Consumers scale it
//! by the delay they allow at most.

use std::time::{
    Duration,
    Instant,
};

use super::Config;

/// Changes that saturate the signal at least.
const MIN_SATURATION: usize = 10;

/// A level below this counts as no churn, so that reactive messages go out right away
/// again: a single change falls below it after `τ × ln 100`, about 4.6 τ.
const NEGLIGIBLE: f64 = 0.01;

/// The neighborhood churn of this node.
#[derive(Debug, Clone)]
pub struct NeighborhoodChurn {
    time_constant: Duration,
    /// The level at which the signal reaches 1: twice the redundancy, at least
    /// [MIN_SATURATION].
    saturation: f64,
    /// The decayed number of changes as of `updated`.
    level: f64,
    updated: Instant,
}

impl NeighborhoodChurn {
    /// No churn yet.
    pub fn new(config: &Config, now: Instant) -> Self {
        let saturation = (2 * config.redundancy).max(MIN_SATURATION) as f64;
        tracing::debug!(
            time_constant = ?config.neighborhood_churn_time_constant,
            saturation,
            observed = Self::observed(config.bucket_size),
            max_delay = ?config.max_churn_delay,
            "Neighborhood churn signal"
        );
        Self {
            time_constant: config.neighborhood_churn_time_constant,
            saturation,
            level: 0.0,
            updated: now,
        }
    }

    /// Number of closest contacts whose changes count: those of the innermost 2 buckets.
    pub fn observed(bucket_size: usize) -> usize {
        2 * bucket_size.max(1)
    }

    /// Counts a change of one of the observed contacts.
    pub fn record(&mut self, now: Instant) {
        self.level = self.level_at(now) + 1.0;
        self.updated = now;
        tracing::debug!(
            level = self.level,
            signal = self.signal(now),
            "Counted a neighborhood change"
        );
    }

    /// The neighborhood churn signal, from 0 (no churn) to 1.
    pub fn signal(&self, now: Instant) -> f64 {
        (self.level_at(now) / self.saturation).min(1.0)
    }

    /// The level decayed until `now`.
    fn level_at(&self, now: Instant) -> f64 {
        let tau = self.time_constant.as_secs_f64();
        if tau <= 0.0 {
            return 0.0;
        }
        let age = now.saturating_duration_since(self.updated).as_secs_f64();
        let level = self.level * (-age / tau).exp();
        if level < NEGLIGIBLE { 0.0 } else { level }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TAU: Duration = Duration::from_secs(2);

    /// k = 3: saturates at the minimum of 10 changes.
    fn churn(now: Instant) -> NeighborhoodChurn {
        let config = Config {
            redundancy: 3,
            neighborhood_churn_time_constant: TAU,
            ..Config::default()
        };
        NeighborhoodChurn::new(&config, now)
    }

    #[test]
    fn rises_with_each_change() {
        let start = Instant::now();
        let mut churn = churn(start);
        assert_eq!(churn.signal(start), 0.0);
        churn.record(start);
        assert!((churn.signal(start) - 1.0 / 10.0).abs() < 1e-12);
        churn.record(start);
        assert!((churn.signal(start) - 2.0 / 10.0).abs() < 1e-12);
    }

    #[test]
    fn decays_continuously_without_timer() {
        let start = Instant::now();
        let mut churn = churn(start);
        churn.record(start);
        // reading in steps or at once gives the same value
        let stepped = churn.signal(start + TAU);
        assert!(
            (stepped - (-1.0f64).exp() / 10.0).abs() < 1e-12,
            "{stepped}"
        );
        churn.record(start + TAU);
        let level = (-1.0f64).exp() + 1.0;
        let later = churn.signal(start + TAU * 3);
        assert!(
            (later - level * (-2.0f64).exp() / 10.0).abs() < 1e-12,
            "{later}"
        );
        // almost nothing is left 4 time constants after the last change, none soon after
        assert!(churn.signal(start + TAU * 5) < 0.02 * level / 10.0 + 1e-12);
        assert_eq!(churn.signal(start + TAU * 7), 0.0);
    }

    #[test]
    fn saturates_at_twice_the_redundancy_or_10() {
        let start = Instant::now();
        let mut churn = churn(start);
        for _ in 0..10 {
            churn.record(start);
        }
        assert_eq!(churn.signal(start), 1.0);

        let config = Config {
            redundancy: 10,
            ..Config::default()
        };
        let mut wide = NeighborhoodChurn::new(&config, start);
        for _ in 0..10 {
            wide.record(start);
        }
        assert!((wide.signal(start) - 0.5).abs() < 1e-12);
        for _ in 0..100 {
            churn.record(start);
        }
        assert_eq!(churn.signal(start), 1.0);
    }
}
