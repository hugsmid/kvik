use std::time::Duration;

/// The pressure flag with its hold (the query design's Q-8304, Q-8330): set at once while ingest back-pressure is in
/// force, cleared only after a whole hold without it, so a flapping signal changes the status file at most once a hold.
#[derive(Debug, Default)]
pub(crate) struct PressureHold {
    seen: Option<Duration>,
    /// Wall time the flag was set (`format.md` A.18 field 24).
    pub(crate) since: Option<i64>,
}

impl PressureHold {
    /// The flag at `now`, given whether back-pressure is in force.
    pub(crate) fn observe(&mut self, raw: bool, now: Duration, wall: i64, hold: Duration) -> bool {
        if raw {
            self.seen = Some(now);
            self.since.get_or_insert(wall);
        }
        let held = self.seen.is_some_and(|t| now < t + hold);
        if !held {
            self.seen = None;
            self.since = None;
        }
        held
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOLD: Duration = Duration::from_secs(60);

    fn s(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn the_flag_is_set_at_once_with_its_wall_time() {
        let mut p = PressureHold::default();
        assert!(!p.observe(false, s(0), 5, HOLD));
        assert!(p.observe(true, s(1), 7, HOLD));
        assert_eq!(p.since, Some(7));
    }

    #[test]
    fn the_flag_clears_one_hold_after_the_last_back_pressure_and_not_sooner() {
        let mut p = PressureHold::default();
        p.observe(true, s(10), 1, HOLD);
        assert!(p.observe(false, s(69), 2, HOLD));
        assert!(!p.observe(false, s(70), 3, HOLD));
        assert_eq!(p.since, None);
    }

    #[test]
    fn a_signal_flapping_faster_than_the_hold_changes_the_flag_once() {
        let mut p = PressureHold::default();
        let mut last = false;
        let mut changes = 0;
        for t in 0..600 {
            let f = p.observe(t % 3 == 0, s(t), t as i64, HOLD);
            changes += u32::from(f != last);
            last = f;
        }
        assert_eq!(changes, 1);
        assert_eq!(p.since, Some(0));
    }
}
