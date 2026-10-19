// SPDX-License-Identifier: LGPL-3.0-or-later
use anyhow::{Result, ensure};
use std::time::{Duration, Instant};

/// Child operations may shorten this deadline, but never restart its clock.
#[derive(Clone, Copy)]
pub(crate) struct Deadline(Instant);
impl Deadline {
    pub(crate) fn after(duration: Duration) -> Self {
        Self(Instant::now() + duration)
    }
    pub(crate) fn capped(self, duration: Duration) -> Self {
        Self(self.0.min(Instant::now() + duration))
    }
    pub(crate) fn remaining(self) -> Result<Duration> {
        let remaining = self.0.saturating_duration_since(Instant::now());
        ensure!(!remaining.is_zero(), "Operation deadline reached");
        Ok(remaining)
    }
    pub(crate) fn sleep(self, duration: Duration) -> Result<()> {
        std::thread::sleep(duration.min(self.remaining()?));
        self.remaining()?;
        Ok(())
    }
}

pub(crate) struct Backoff {
    initial: Duration,
    maximum: Duration,
    next: Duration,
}
impl Backoff {
    pub(crate) fn new(initial: Duration, maximum: Duration) -> Self {
        assert!(!initial.is_zero() && initial <= maximum);
        Self {
            initial,
            maximum,
            next: initial,
        }
    }
    pub(crate) fn delay(&mut self, progress: bool) -> Duration {
        if progress {
            self.next = self.initial;
        }
        let delay = self.next;
        self.next = self.next.saturating_mul(2).min(self.maximum);
        delay
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn children_and_sleeps_cannot_extend_expired_deadlines() {
        let parent = Deadline::after(Duration::from_secs(1));
        assert_eq!(parent.capped(Duration::from_secs(12)).0, parent.0);
        assert!(parent.capped(Duration::ZERO).remaining().is_err());
        assert!(
            Deadline::after(Duration::ZERO)
                .sleep(Duration::from_secs(5))
                .is_err()
        );
    }

    #[test]
    fn polling_and_idle_delays_are_bounded_and_reset_on_progress() {
        let mut backoff = Backoff::new(Duration::from_millis(1), Duration::from_millis(4));
        for expected in [1, 2, 4, 4, 4] {
            assert_eq!(backoff.delay(false), Duration::from_millis(expected));
        }
        assert_eq!(backoff.delay(true), Duration::from_millis(1));
        assert_eq!(backoff.delay(false), Duration::from_millis(2));
    }
}
