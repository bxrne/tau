//! Deterministic I/O fault injection at the storage syscall boundary.
//!
//! Every [`Tau`](crate::Tau) engine owns one [`FaultInjector`], shared into
//! each database's WAL. Arming it makes a chosen upcoming WAL write fail
//! with an injected `io::Error`. This exercises the WAL-first invariant: a
//! failed WAL write must leave the in-memory store untouched and surface as
//! a clean [`ExecError::Io`](crate::ExecError::Io), never a panic or a
//! half-applied statement. No file on disk is touched.
//!
//! The injector is per-engine: simulations that arm faults in parallel do not
//! interfere with each other.

use std::io;
use std::sync::atomic::{AtomicI64, Ordering};

/// Message carried by every injected write failure, so tests can assert the
/// error came from the injector and not a real I/O problem.
pub const INJECTED_WAL_WRITE_ERROR: &str = "injected fault: WAL write failed";

/// Countdown-armed fault source. It is disarmed by default and re-arms only
/// when asked, so a fired fault never leaks into later operations.
#[derive(Debug, Default)]
pub struct FaultInjector {
    /// WAL writes remaining until one fails: `-1` disarmed, `1` means the
    /// very next write fails. It is decremented on each write; firing disarms.
    wal_writes_until_failure: AtomicI64,
}

impl FaultInjector {
    /// A disarmed injector.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            wal_writes_until_failure: AtomicI64::new(-1),
        }
    }

    /// Arm a failure on the `nth` upcoming WAL write (`1` = the very next).
    /// The injector disarms itself after firing.
    pub fn arm_wal_write_failure(&self, nth: u64) {
        let armed = i64::try_from(nth.max(1)).unwrap_or(i64::MAX);
        self.wal_writes_until_failure.store(armed, Ordering::SeqCst);
    }

    /// Cancel any armed fault.
    pub fn disarm(&self) {
        self.wal_writes_until_failure.store(-1, Ordering::SeqCst);
    }

    /// Whether a WAL-write fault is currently armed.
    #[must_use]
    pub fn is_armed(&self) -> bool {
        self.wal_writes_until_failure.load(Ordering::SeqCst) > 0
    }

    /// Called by the WAL before each write. Counts down and, when the armed
    /// write is reached, disarms and returns the injected error.
    pub(crate) fn check_wal_write(&self) -> io::Result<()> {
        let fired = self
            .wal_writes_until_failure
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| match n {
                n if n < 0 => None,             // disarmed: no update
                1 => Some(-1),                  // firing write: disarm
                n => Some(n.saturating_sub(1)), // count down
            })
            .is_ok_and(|prev| prev == 1);
        if fired {
            Err(io::Error::other(INJECTED_WAL_WRITE_ERROR))
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::arithmetic_side_effects,
        clippy::as_conversions,
        clippy::cast_lossless,
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        clippy::cast_precision_loss,
        clippy::cast_sign_loss,
        clippy::float_cmp
    )]
}
