// SPDX-License-Identifier: GPL-3.0-or-later
//! Minimal monotonic time helpers.
//!
//! These wrap `std::time::Instant`, which is monotonic and unaffected by
//! wall-clock adjustments on all supported desktop platforms.

use std::time::{Duration, Instant};

/// Current monotonic timestamp.
pub fn monotonic_now() -> Instant {
    Instant::now()
}

/// Time elapsed since a monotonic timestamp captured by [`monotonic_now`].
pub fn monotonic_elapsed_since(start: Instant) -> Duration {
    start.elapsed()
}

/// Saturating duration between two monotonic timestamps.
pub fn monotonic_elapsed_between(start: Instant, end: Instant) -> Duration {
    end.saturating_duration_since(start)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monotonic_timestamps_are_ordered() {
        let start = monotonic_now();
        let end = monotonic_now();
        assert!(end >= start);
        assert_eq!(
            monotonic_elapsed_between(start, end),
            end.saturating_duration_since(start)
        );
        assert!(
            monotonic_elapsed_since(start) <= monotonic_elapsed_between(start, monotonic_now())
        );
    }
}
