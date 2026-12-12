use std::time::Duration;

use rand::{
    Rng,
    RngExt as _,
};

/// Randomizes `interval` by a factor in `0.5..1.5` (±50 %).
///
/// Avoids synchronized timers and traffic spikes between nodes.
pub fn jitter(rng: &mut (impl Rng + ?Sized), interval: Duration) -> Duration {
    let factor = rng.random_range(0.5..1.5);
    interval.mul_f64(factor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jitter_within_half_and_one_and_a_half() {
        let interval = Duration::from_secs(60);
        let mut rng = rand::rng();
        for _ in 0..1000 {
            let jittered = jitter(&mut rng, interval);
            assert!(jittered >= interval / 2, "{jittered:?}");
            assert!(jittered < interval * 3 / 2, "{jittered:?}");
        }
    }
}
