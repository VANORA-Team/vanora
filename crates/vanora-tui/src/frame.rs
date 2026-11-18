//! Frame pacing for the on-demand redraw loop.

use std::time::{Duration, Instant};

/// Shortest gap between two emitted frames, so a burst of input or worker
/// events still coalesces into one paint.
pub(crate) const MIN_FRAME_INTERVAL: Duration = Duration::from_millis(16);

pub(crate) struct FrameClock {
    last: Option<Instant>,
}

impl FrameClock {
    pub(crate) fn new() -> Self {
        Self { last: None }
    }

    pub(crate) fn is_due(&self, now: Instant) -> bool {
        self.last
            .is_none_or(|last| now.saturating_duration_since(last) >= MIN_FRAME_INTERVAL)
    }

    pub(crate) fn mark(&mut self, now: Instant) {
        self.last = Some(now);
    }

    pub(crate) fn deadline(&self, now: Instant) -> Instant {
        if self.is_due(now) {
            now
        } else {
            self.last.unwrap_or(now) + MIN_FRAME_INTERVAL
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_frame_is_due_immediately() {
        let clock = FrameClock::new();
        let now = Instant::now();
        assert!(clock.is_due(now));
        assert_eq!(clock.deadline(now), now);
    }

    #[test]
    fn frame_is_not_due_within_the_interval() {
        let mut clock = FrameClock::new();
        let now = Instant::now();
        clock.mark(now);
        assert!(!clock.is_due(now + Duration::from_millis(15)));
        assert_eq!(
            clock.deadline(now + Duration::from_millis(15)),
            now + MIN_FRAME_INTERVAL
        );
    }

    #[test]
    fn frame_is_due_again_after_the_interval() {
        let mut clock = FrameClock::new();
        let now = Instant::now();
        clock.mark(now);
        assert!(clock.is_due(now + MIN_FRAME_INTERVAL));
        assert_eq!(
            clock.deadline(now + MIN_FRAME_INTERVAL),
            now + MIN_FRAME_INTERVAL
        );
    }
}
