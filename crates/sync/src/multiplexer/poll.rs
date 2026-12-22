//! Adaptive poll cadence.
//!
//! Each scope's poll task tracks an interval and a quiet streak. Failed
//! drives, primary mail and viewed scopes reset to the minimum interval.
//! Otherwise cursor progress halves the interval and five quiet polls
//! double it, within the configured bounds. An interruption without
//! progress clears only the streak.

use std::time::Duration;

use bifrost_types::CursorScope;

#[derive(Debug, Clone, Copy)]
pub struct AdaptiveCadence {
    pub interval: Duration,
    pub no_change_streak: u32,
}

impl Default for AdaptiveCadence {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(60),
            no_change_streak: 0,
        }
    }
}

/// A scope paired with its poll cadence.
#[derive(Debug, Clone)]
pub struct PollSchedule {
    pub scope: CursorScope,
    pub cadence: AdaptiveCadence,
}

impl PollSchedule {
    #[must_use]
    pub fn new(scope: CursorScope, initial: Duration) -> Self {
        Self {
            scope,
            cadence: AdaptiveCadence {
                interval: initial,
                no_change_streak: 0,
            },
        }
    }
}
