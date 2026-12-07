//! Adaptive catalog sync: 5 min at rest, 60 s after an error burst, backing off
//! to 15 min when quiet.
//!
//! The scheduler is pure: it takes `now` from the injected clock and never
//! sleeps, which is what makes the behaviour testable without a timer.

use std::collections::{HashMap, VecDeque};

pub const REST_INTERVAL_MS: i64 = 5 * 60 * 1_000;
pub const BURST_INTERVAL_MS: i64 = 60 * 1_000;
pub const QUIET_INTERVAL_MS: i64 = 15 * 60 * 1_000;
/// How long a burst keeps the fast interval alive.
pub const BURST_HOLD_MS: i64 = 5 * 60 * 1_000;
/// After this much quiet, drop to the 15-minute interval.
pub const QUIET_AFTER_MS: i64 = 30 * 60 * 1_000;
/// A burst is this many `404 model_not_found`/`402` outcomes inside the window.
pub const BURST_THRESHOLD: usize = 2;
pub const BURST_WINDOW_MS: i64 = 60 * 1_000;

#[derive(Debug)]
pub struct Scheduler {
    last_sync: i64,
    last_error: Option<i64>,
    burst_until: i64,
    /// The provider that needs an immediate refresh, if any.
    forced: Option<String>,
    bursts: HashMap<String, VecDeque<i64>>,
}

impl Scheduler {
    pub fn new(now: i64) -> Self {
        Self {
            // Bootstrap just synced; the next interval starts now.
            last_sync: now,
            last_error: None,
            burst_until: 0,
            forced: None,
            bursts: HashMap::new(),
        }
    }

    /// The interval in force at `now`.
    pub fn interval_ms(&self, now: i64) -> i64 {
        if now < self.burst_until {
            return BURST_INTERVAL_MS;
        }
        match self.last_error {
            Some(last_error) if now - last_error >= QUIET_AFTER_MS => QUIET_INTERVAL_MS,
            Some(_) => REST_INTERVAL_MS,
            // Never seen an error: the ordinary resting cadence.
            None => REST_INTERVAL_MS,
        }
    }

    pub fn due(&self, now: i64) -> bool {
        now >= self.last_sync + self.interval_ms(now)
    }

    pub fn wait_ms(&self, now: i64) -> i64 {
        (self.last_sync + self.interval_ms(now) - now).max(0)
    }

    pub fn record_sync(&mut self, now: i64) {
        self.last_sync = now;
    }

    /// Record an upstream failure. `severe` means `404 model_not_found` or
    /// `402`: those usually mean the snapshot is stale.
    pub fn record_error(&mut self, provider: &str, now: i64, severe: bool) {
        self.last_error = Some(now);
        self.burst_until = self.burst_until.max(now + BURST_HOLD_MS);

        if !severe {
            return;
        }
        let bursts = self.bursts.entry(provider.to_owned()).or_default();
        bursts.push_back(now);
        while bursts.front().is_some_and(|at| now - at > BURST_WINDOW_MS) {
            bursts.pop_front();
        }
        if bursts.len() >= BURST_THRESHOLD {
            bursts.clear();
            self.forced = Some(provider.to_owned());
        }
    }

    /// Take a pending forced refresh, once.
    pub fn take_forced_refresh(&mut self) -> Option<String> {
        self.forced.take()
    }

    pub fn last_sync(&self) -> i64 {
        self.last_sync
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_000_000_000;

    #[test]
    fn resting_interval_is_five_minutes() {
        let scheduler = Scheduler::new(NOW);
        assert_eq!(scheduler.interval_ms(NOW), REST_INTERVAL_MS);
        assert!(!scheduler.due(NOW));
        assert!(scheduler.due(NOW + REST_INTERVAL_MS));
    }

    #[test]
    fn an_error_burst_shrinks_the_interval_then_it_backs_off() {
        let mut scheduler = Scheduler::new(NOW);
        scheduler.record_error("acme", NOW, true);
        assert_eq!(scheduler.interval_ms(NOW), BURST_INTERVAL_MS);
        assert_eq!(scheduler.interval_ms(NOW + 60_000), BURST_INTERVAL_MS);

        // Burst hold is five minutes; after that, ordinary rest.
        assert_eq!(scheduler.interval_ms(NOW + 6 * 60_000), REST_INTERVAL_MS);

        // Quiet for a long while: back off to 15 minutes.
        assert_eq!(scheduler.interval_ms(NOW + 31 * 60_000), QUIET_INTERVAL_MS);
        assert_eq!(
            scheduler.interval_ms(NOW + 24 * 3_600_000),
            QUIET_INTERVAL_MS
        );
    }

    #[test]
    fn two_severe_errors_force_an_immediate_provider_refresh() {
        let mut scheduler = Scheduler::new(NOW);
        scheduler.record_error("acme", NOW, true);
        assert_eq!(scheduler.take_forced_refresh(), None);
        scheduler.record_error("acme", NOW + 1_000, true);
        assert_eq!(scheduler.take_forced_refresh(), Some("acme".to_owned()));
        assert_eq!(scheduler.take_forced_refresh(), None);
    }

    #[test]
    fn severe_errors_outside_the_window_do_not_burst() {
        let mut scheduler = Scheduler::new(NOW);
        scheduler.record_error("acme", NOW, true);
        scheduler.record_error("acme", NOW + BURST_WINDOW_MS + 1, true);
        assert_eq!(scheduler.take_forced_refresh(), None);
    }

    #[test]
    fn benign_errors_never_force_a_refresh() {
        let mut scheduler = Scheduler::new(NOW);
        for step in 0..5 {
            scheduler.record_error("acme", NOW + step, false);
        }
        assert_eq!(scheduler.take_forced_refresh(), None);
        // They still shrink the interval for a while.
        assert_eq!(scheduler.interval_ms(NOW), BURST_INTERVAL_MS);
    }

    #[test]
    fn wait_is_never_negative() {
        let scheduler = Scheduler::new(NOW);
        assert_eq!(scheduler.wait_ms(NOW), REST_INTERVAL_MS);
        assert_eq!(scheduler.wait_ms(NOW + REST_INTERVAL_MS + 5), 0);
    }
}
