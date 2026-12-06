//! Per-engine virtual clock.
//!
//! Every [`Tau`](crate::Tau) engine owns one `Clock`, shared with the db and
//! query services (and each database's state). It backs transaction stamps
//! (`written_at` on appended layers, the coordinate `AS OF` filters on) and
//! TTL cutoffs.
//!
//! By default the clock reads system time. Pinning it
//! ([`Clock::set_fixed_now_ms`]) makes one engine fully deterministic without
//! touching any other engine in the process. Deterministic simulations can
//! then run in parallel, each driving its own clock.

use std::sync::atomic::{AtomicI64, Ordering};

use crate::model::Timestamp;

/// Millisecond-resolution virtual clock. `0` means "follow the system clock".
#[derive(Debug, Default)]
pub struct Clock {
    fixed_ms: AtomicI64,
}

impl Clock {
    /// A clock that follows the system wall clock until pinned.
    #[must_use]
    pub const fn system() -> Self {
        Self {
            fixed_ms: AtomicI64::new(0),
        }
    }

    /// Pin "now" (millisecond resolution) for deterministic simulation.
    /// Pass `0` to [`Clock::clear_fixed`] to restore the system clock.
    pub fn set_fixed_now_ms(&self, ms: Timestamp) {
        self.fixed_ms.store(ms, Ordering::Relaxed);
    }

    /// Restore the system wall clock.
    pub fn clear_fixed(&self) {
        self.fixed_ms.store(0, Ordering::Relaxed);
    }

    /// Milliseconds since Unix epoch: the pinned value or system time. This is
    /// the transaction timestamp written onto each appended layer.
    #[must_use]
    pub fn now_ms(&self) -> Timestamp {
        let fixed = self.fixed_ms.load(Ordering::Relaxed);
        if fixed != 0 {
            return fixed;
        }
        system_now_ms()
    }

    /// Seconds since Unix epoch: the pinned value (derived from the
    /// millisecond clock) or system time. TTL cutoffs use this resolution.
    #[must_use]
    pub fn now_secs(&self) -> Timestamp {
        self.now_ms().checked_div(1000).unwrap_or(0)
    }
}

/// Milliseconds since Unix epoch from the system clock (no override).
pub(crate) fn system_now_ms() -> Timestamp {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| {
            i64::try_from(d.as_millis()).unwrap_or(Timestamp::MAX)
        })
}
