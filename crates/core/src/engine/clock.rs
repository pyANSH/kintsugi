//! Engine time as a host makes it.
use super::types::Millis;

/// Stamps new log entries. The engine takes the largest stamp for the time, so a leader that is behind what an
/// earlier one has stamped would stop all leases and sleeps until its own clock gets there. This one goes on
/// from the engine's time at normal speed, and is back in step as soon as the time of day has caught up.
///
/// Every host asks it for the time when it proposes, and after it has applied something, whether it leads or
/// not: only then does it know, once it leads, how much time has passed since.
#[derive(Clone, Copy, Debug, Default)]
pub struct HostClock {
    last: Millis,
    /// `steady` at that moment.
    at: Millis,
}

impl HostClock {
    /// `wall` is the time of day, which may be wrong and may jump. `steady` counts milliseconds from anywhere and
    /// does nothing else. `engine` is [`Engine::clock`](super::Engine::clock).
    pub fn now(&mut self, wall: Millis, steady: Millis, engine: Millis) -> Millis {
        let passed = steady.saturating_sub(self.at);
        self.last = self.last.saturating_add(passed).max(wall).max(engine);
        self.at = steady;
        self.last
    }
}

#[cfg(test)]
mod tests {
    use super::HostClock;

    const HOUR: u64 = 3_600_000;

    #[test]
    fn time_goes_on_from_what_the_engine_has_seen() {
        let mut clock = HostClock::default();
        assert_eq!(clock.now(10 * HOUR, 5, 0), 10 * HOUR);
        // An earlier leader was an hour ahead. Nothing arrives for a while, and then this node leads.
        assert_eq!(clock.now(10 * HOUR + 1, 6, 11 * HOUR), 11 * HOUR);
        assert_eq!(clock.now(10 * HOUR + 501, 506, 11 * HOUR), 11 * HOUR + 500);
        // Later on the time of day counts again.
        assert_eq!(clock.now(12 * HOUR, 507, 11 * HOUR), 12 * HOUR);
    }

    #[test]
    fn a_clock_that_is_put_right_neither_stops_time_nor_makes_it_jump() {
        let mut clock = HostClock::default();
        let mut last = clock.now(10 * HOUR, 0, 0);
        // Set back by an hour, and right again, over and over.
        for s in 1..=100 {
            let wall = 10 * HOUR + 1000 * s - HOUR * (s / 10 % 2);
            assert_eq!(clock.now(wall, 1000 * s, last), last + 1000);
            last += 1000;
        }
    }

    #[test]
    fn extreme_times_do_no_harm() {
        let mut clock = HostClock::default();
        assert_eq!(clock.now(0, 9, u64::MAX), u64::MAX);
        assert_eq!(clock.now(5, 3, 0), u64::MAX);
    }
}
