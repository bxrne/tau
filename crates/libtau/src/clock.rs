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
//! then run in parallel, each driving its own clock. Every value including
//! `0` is a valid pinned time; [`Clock::clear_fixed`] is the only way back to
//! the system clock.
//!
//! # Monotonicity guarantee
//!
//! While pinned, [`Clock::now_ms`] is strictly increasing: when a pin (or a
//! backwards re-pin) would produce a value less than or equal to the previous
//! issued one, the clock saturates forward to `previous + 1`. `written_at`
//! stamps on appended layers are therefore strictly increasing under any
//! pinning pattern, including pinning backwards between appends. The
//! guarantee covers the pinned path; the system-clock path follows wall time.

use std::sync::atomic::{AtomicI64, Ordering};

use crate::model::Timestamp;

/// `fixed_ms` sentinel meaning "follow the system clock". `i64::MIN` is
/// reserved and cannot be pinned.
const UNPINNED: i64 = i64::MIN;

/// Millisecond-resolution virtual clock. No `Default`: `fixed_ms == 0` is a
/// valid pin, so the only unpinned constructor is [`Clock::system`].
#[derive(Debug)]
pub struct Clock {
    fixed_ms: AtomicI64,
    /// Last value issued while pinned. Starts at `UNPINNED` (nothing issued).
    last_issued_ms: AtomicI64,
}

impl Clock {
    /// A clock that follows the system wall clock until pinned.
    #[must_use]
    pub const fn system() -> Self {
        Self {
            fixed_ms: AtomicI64::new(UNPINNED),
            last_issued_ms: AtomicI64::new(UNPINNED),
        }
    }

    /// Pin "now" (millisecond resolution) for deterministic simulation.
    ///
    /// Every value including `0` is a valid pin. `i64::MIN` is reserved as the
    /// unpinned sentinel and behaves like [`Clock::clear_fixed`]. Use
    /// [`Clock::clear_fixed`] to restore the system clock.
    pub fn set_fixed_now_ms(&self, ms: Timestamp) {
        self.fixed_ms.store(ms, Ordering::Relaxed);
    }

    /// Restore the system wall clock.
    pub fn clear_fixed(&self) {
        self.fixed_ms.store(UNPINNED, Ordering::Relaxed);
    }

    /// Milliseconds since Unix epoch: the pinned value or system time. This is
    /// the transaction timestamp written onto each appended layer.
    ///
    /// While pinned, the returned value is strictly increasing (see the module
    /// docs): a pin that would move "now" backwards saturates forward instead.
    #[must_use]
    pub fn now_ms(&self) -> Timestamp {
        let fixed = self.fixed_ms.load(Ordering::Relaxed);
        if fixed == UNPINNED {
            return system_now_ms();
        }
        // Pinned path: never issue a value at or below the previous one.
        let mut prev = self.last_issued_ms.load(Ordering::Acquire);
        loop {
            let candidate = if fixed > prev {
                fixed
            } else {
                prev.saturating_add(1)
            };
            match self.last_issued_ms.compare_exchange(
                prev,
                candidate,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return candidate,
                Err(actual) => prev = actual,
            }
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_is_a_valid_pinned_time() {
        let clock = Clock::system();
        clock.set_fixed_now_ms(0);
        assert_eq!(clock.now_ms(), 0);
        // A second read while pinned at 0 moves forward, never back.
        assert!(clock.now_ms() > 0);
    }

    #[test]
    fn clear_fixed_restores_system_time() {
        let clock = Clock::system();
        clock.set_fixed_now_ms(1_000_000);
        assert_eq!(clock.now_ms(), 1_000_000);
        clock.clear_fixed();
        let sys = system_now_ms();
        // The unpinned clock tracks system time (within test tolerance).
        assert!(clock.now_ms() >= sys);
    }

    #[test]
    fn backwards_repin_saturates_forward() {
        let clock = Clock::system();
        clock.set_fixed_now_ms(1_000);
        assert_eq!(clock.now_ms(), 1_000);
        clock.set_fixed_now_ms(500);
        assert_eq!(clock.now_ms(), 1_001);
        clock.set_fixed_now_ms(1_000);
        assert_eq!(clock.now_ms(), 1_002);
        // Re-pinning far forward resumes at the pinned value.
        clock.set_fixed_now_ms(5_000);
        assert_eq!(clock.now_ms(), 5_000);
    }

    #[test]
    fn equal_repin_is_strictly_increasing() {
        let clock = Clock::system();
        clock.set_fixed_now_ms(42);
        let mut prev = clock.now_ms();
        for _ in 0..8 {
            let next = clock.now_ms();
            assert!(
                next > prev,
                "now_ms must strictly increase: {prev} -> {next}"
            );
            prev = next;
        }
    }

    #[test]
    fn now_secs_follows_pinned_ms() {
        let clock = Clock::system();
        clock.set_fixed_now_ms(1_500);
        assert_eq!(clock.now_secs(), 1);
    }
}
