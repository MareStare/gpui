use std::time::{Duration, Instant};

/// The wait after a lost device before the first try to make a new one. The driver
/// of the GPU can need this time to come back, e.g. after a driver update.
const FIRST_WAIT: Duration = Duration::from_millis(350);

/// The longest wait between two tries.
const LONGEST_WAIT: Duration = Duration::from_secs(5);

/// After this number of failed tries, a try also takes a software adapter.
const SOFTWARE_AFTER: u32 = 3;

/// When a renderer tries to make a new device after it lost one. The wait between
/// two tries doubles after each failed try. The renderer checks at each frame and
/// draws nothing until a try is due, so the thread never sleeps.
#[derive(Debug, Default)]
pub(crate) struct DeviceRetry {
    failed_tries: u32,

    /// `None` until the first check after a lost device.
    next_try: Option<Instant>,
}

impl DeviceRetry {
    /// Tells whether a try is due at `now`. The first check after a lost device
    /// starts the wait for the first try.
    pub(crate) fn due(&mut self, now: Instant) -> bool {
        now >= *self.next_try.get_or_insert(now + FIRST_WAIT)
    }

    /// Records a try that failed at `now`.
    pub(crate) fn failed(&mut self, now: Instant) {
        self.failed_tries += 1;
        let wait = FIRST_WAIT
            .saturating_mul(1 << self.failed_tries.min(16))
            .min(LONGEST_WAIT);
        self.next_try = Some(now + wait);
    }

    /// Whether the next try also takes a software adapter, when no GPU can draw.
    pub(crate) fn admits_software(&self) -> bool {
        self.failed_tries >= SOFTWARE_AFTER
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_try_waits_for_the_driver() {
        let lost = Instant::now();
        let mut retry = DeviceRetry::default();
        assert!(!retry.due(lost));
        assert!(!retry.due(lost + FIRST_WAIT / 2));
        assert!(retry.due(lost + FIRST_WAIT));
    }

    #[test]
    fn the_wait_doubles_after_each_failed_try_up_to_a_limit() {
        let tried = Instant::now();
        let mut retry = DeviceRetry::default();
        for wait in [700, 1400, 2800, 5000, 5000] {
            retry.failed(tried);
            let wait = Duration::from_millis(wait);
            assert!(!retry.due(tried + wait - Duration::from_millis(1)));
            assert!(retry.due(tried + wait));
        }
    }

    #[test]
    fn a_software_adapter_comes_in_after_some_failed_tries() {
        let now = Instant::now();
        let mut retry = DeviceRetry::default();
        for _ in 0..SOFTWARE_AFTER {
            assert!(!retry.admits_software());
            retry.failed(now);
        }
        assert!(retry.admits_software());
    }
}
