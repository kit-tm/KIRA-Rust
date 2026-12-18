//! The churn signal: how much the closest contacts of this node change.
//!
//! The contact changes of the innermost 4 buckets of kirad are counted per window,
//! relative to the contacts these buckets hold (4 × bucket size). The relative churn of
//! each window feeds an exponentially weighted moving average that rises fast and falls
//! slowly. The average delays seeding, forwarding and their retries
//! ([Churn::delay]), so that syncs aren't sent to contacts that are about to change.

use std::time::{
    Duration,
    Instant,
};

use super::Config;

/// The churn signal of this node.
#[derive(Debug, Clone)]
pub struct Churn {
    window: Duration,
    alpha_up: f64,
    alpha_down: f64,
    max_delay: Duration,
    /// Number of contacts the innermost 4 buckets hold.
    observed: usize,
    /// Start of the current window.
    window_start: Instant,
    /// Contact changes in the current window.
    changes: usize,
    /// The moving average of the relative churn of the closed windows.
    level: f64,
}

impl Churn {
    /// No churn yet; the first window starts `now`.
    pub fn new(config: &Config, now: Instant) -> Self {
        tracing::debug!(
            window = ?config.churn_window,
            alpha_up = config.churn_alpha_up,
            alpha_down = config.churn_alpha_down,
            observed = Self::observed(config.bucket_size),
            max_delay = ?config.max_churn_delay,
            "Churn signal"
        );
        Self {
            window: config.churn_window,
            alpha_up: config.churn_alpha_up,
            alpha_down: config.churn_alpha_down,
            max_delay: config.max_churn_delay,
            observed: Self::observed(config.bucket_size),
            window_start: now,
            changes: 0,
            level: 0.0,
        }
    }

    /// Number of closest contacts whose changes count: those of the innermost 4 buckets.
    pub fn observed(bucket_size: usize) -> usize {
        4 * bucket_size.max(1)
    }

    /// Counts a change of one of the observed contacts.
    pub fn record(&mut self, now: Instant) {
        self.roll(now);
        self.changes += 1;
        tracing::debug!(changes = self.changes, "Counted a contact change");
    }

    /// The moving average of the relative churn per window.
    pub fn level(&mut self, now: Instant) -> f64 {
        self.roll(now);
        self.level
    }

    /// The delay of seeding, forwarding and their retries: the churn level times the
    /// window, at most `max_churn_delay`.
    pub fn delay(&mut self, now: Instant) -> Duration {
        let secs = self.level(now) * self.window.as_secs_f64();
        Duration::from_secs_f64(secs.min(self.max_delay.as_secs_f64()))
    }

    /// Closes the windows that ended by `now`.
    ///
    /// The windows after the first closed one had no changes; they are folded in at once,
    /// so the signal needs no timer.
    fn roll(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.window_start);
        let window = self.window.as_nanos().max(1);
        let closed = elapsed.as_nanos() / window;
        if closed == 0 {
            return;
        }
        let relative = self.changes as f64 / self.observed as f64;
        let alpha = if relative > self.level {
            self.alpha_up
        } else {
            self.alpha_down
        };
        self.level += alpha * (relative - self.level);
        let idle = i32::try_from(closed - 1).unwrap_or(i32::MAX);
        self.level *= (1.0 - self.alpha_down).powi(idle);
        tracing::debug!(
            closed,
            changes = self.changes,
            level = self.level,
            delay = ?Duration::from_secs_f64(
                (self.level * self.window.as_secs_f64()).min(self.max_delay.as_secs_f64())
            ),
            "Churn windows closed"
        );
        self.changes = 0;
        let into_window = u64::try_from(elapsed.as_nanos() % window).unwrap_or(0);
        self.window_start = now - Duration::from_nanos(into_window);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: Duration = Duration::from_secs(10);

    fn churn(now: Instant) -> Churn {
        let config = Config {
            bucket_size: 5,
            ..Config::default()
        };
        Churn::new(&config, now)
    }

    /// `changes` changes in the window starting at `start`; returns the next window's start.
    fn window(churn: &mut Churn, start: Instant, changes: usize) -> Instant {
        for _ in 0..changes {
            churn.record(start);
        }
        start + WINDOW
    }

    #[test]
    fn rises_fast_and_falls_slowly() {
        let start = Instant::now();
        let mut churn = churn(start);
        assert_eq!(churn.level(start), 0.0);

        // all 20 observed contacts changed: 0.35 of the way to 1
        let next = window(&mut churn, start, 20);
        let up = churn.level(next);
        assert!((up - 0.35).abs() < 1e-9, "{up}");

        // a quiet window: 0.09 of the way back to 0
        let next = window(&mut churn, next, 0);
        let down = churn.level(next);
        assert!((down - 0.35 * 0.91).abs() < 1e-9, "{down}");
    }

    #[test]
    fn idle_windows_decay_without_timer() {
        let start = Instant::now();
        let mut churn = churn(start);
        let next = window(&mut churn, start, 20);
        // the window with the changes and 9 idle ones close at once
        let level = churn.level(next + WINDOW * 9);
        assert!((level - 0.35 * 0.91f64.powi(9)).abs() < 1e-9, "{level}");
        // changes within the current window don't count yet
        churn.record(next + WINDOW * 9);
        assert!((churn.level(next + WINDOW * 9) - level).abs() < 1e-12);
    }

    #[test]
    fn delay_is_level_times_window_and_capped() {
        let start = Instant::now();
        let mut churn = churn(start);
        let next = window(&mut churn, start, 20);
        assert_eq!(churn.delay(next), WINDOW.mul_f64(0.35));

        // a whole turnover of the observed contacts every window for a long time
        let mut next = next;
        for _ in 0..50 {
            next = window(&mut churn, next, 400);
        }
        assert_eq!(churn.delay(next), Config::default().max_churn_delay);
    }
}
