//! The schedule of the bucket's check under a wall clock that is behind the last pass's start, or at its top (Q-12779).

mod check_support;
mod upload_support;

use std::time::Duration;

use check_support::*;
use kvik_backup::check::CheckStep;
use upload_support::T0;

const HOUR: Duration = Duration::from_secs(3_600);

/// The lists and the downloads made.
fn calls(r: &Run) -> (usize, usize) {
    (r.lists(), r.downloads().len())
}

fn wall(at: Duration) -> i64 {
    T0 + at.as_nanos() as i64
}

/// A store whose last pass started on day 400, checked again by a new process.
fn passed_on_day_400() -> Run {
    let mut r = Run::new(2, every(5 * MIN));
    r.now = 400 * DAY;
    r.pass();
    r.restart();
    r
}

/// A start with the clock a year behind, then the correction.
#[test]
fn a_clock_behind_the_last_pass_starts_none_for_an_hour_and_none_once_set_right() {
    let mut r = passed_on_day_400();
    let made = calls(&r);
    let behind = wall(35 * DAY);
    // Set right for a moment, the clock is behind for an hour from there again.
    for _ in 0..2 {
        for _ in 0..60 {
            let s = r.step_at(behind);
            assert!(matches!(s, CheckStep::Idle { next: None }), "{s:?}");
            r.now += MIN;
        }
        let s = r.step_at(wall(400 * DAY + HOUR));
        let due = wall(430 * DAY);
        assert!(
            matches!(s, CheckStep::Idle { next: Some(n) } if n >= due),
            "{s:?}"
        );
        assert_eq!(calls(&r), made);
    }
}

#[test]
fn a_clock_behind_for_an_hour_starts_a_pass_that_ends() {
    let mut r = passed_on_day_400();
    let (lists, downloads) = calls(&r);
    let behind = wall(35 * DAY);
    assert!(matches!(r.step_at(behind), CheckStep::Idle { next: None }));
    r.now += HOUR;
    let mut steps = 0;
    let next = loop {
        match r.step_at(behind) {
            CheckStep::Idle { next } => break next,
            CheckStep::Retry { after } => r.now += after,
            CheckStep::Failed(e) => panic!("{e}"),
            _ => {}
        }
        steps += 1;
        assert!(steps < 100);
    };
    assert_eq!(next, Some(wall(65 * DAY)));
    let made = (2 * lists, downloads + 1);
    assert_eq!(calls(&r), made);
    r.now += HOUR;
    assert!(matches!(r.step_at(behind), CheckStep::Idle { next: Some(n) } if Some(n) == next));
    assert_eq!(calls(&r), made);
}

/// The clock is set back while a pass runs: it goes on, and its end starts no other.
#[test]
fn a_pass_under_way_when_the_clock_is_set_back_ends_and_starts_no_other() {
    for restart in [false, true] {
        let mut r = Run::new(2, every(5 * MIN));
        r.now = 400 * DAY;
        assert!(matches!(r.step(), CheckStep::Listed));
        if restart {
            r.restart();
        }
        let behind = wall(35 * DAY);
        let mut steps = 0;
        let next = loop {
            if let CheckStep::Idle { next } = r.step_at(behind) {
                break next;
            }
            steps += 1;
            assert!(steps < 100);
        };
        assert_eq!(next, None);
        let made = calls(&r);
        assert_eq!(made.1, 1);
        assert!(matches!(r.step_at(behind), CheckStep::Idle { next: None }));
        assert_eq!(calls(&r), made);
    }
}

/// The hour behind counts from the pass's end.
#[test]
fn a_pass_that_took_over_an_hour_with_the_clock_set_back_is_not_followed_at_once_by_another() {
    let mut r = Run::new(2, every(5 * MIN));
    r.now = 400 * DAY;
    assert!(matches!(r.step(), CheckStep::Listed));
    let behind = wall(35 * DAY);
    let to_the_end = |r: &mut Run| {
        for _ in 0..100 {
            if let CheckStep::Idle { next } = r.step_at(behind) {
                return next;
            }
        }
        panic!("no end to the pass")
    };
    let s = r.step_at(behind);
    assert!(!matches!(s, CheckStep::Idle { .. }), "{s:?}");
    r.now += 2 * HOUR;
    assert_eq!(to_the_end(&mut r), None);
    let (lists, downloads) = calls(&r);
    assert_eq!(downloads, 1);
    let ended = r.now;
    for since in [Duration::ZERO, HOUR - Duration::from_secs(1)] {
        r.now = ended + since;
        let s = r.step_at(behind);
        assert!(matches!(s, CheckStep::Idle { next: None }), "{s:?}");
        assert_eq!(calls(&r), (lists, downloads));
    }
    r.now = ended + HOUR;
    assert_eq!(to_the_end(&mut r), Some(wall(65 * DAY)));
    assert_eq!(calls(&r), (2 * lists, downloads + 1));
}

/// As a system clock past 2262 reads.
#[test]
fn a_wall_clock_at_its_top_starts_one_pass_and_not_one_after_another() {
    for wall in [i64::MAX, i64::MAX - 1] {
        let mut r = Run::new(2, every(5 * MIN));
        for _ in 0..50 {
            while !matches!(r.step_at(wall), CheckStep::Idle { .. }) {}
            r.now += Duration::from_secs(5);
        }
        assert_eq!(r.downloads().len(), 1, "{wall}");
        // Set right, the clock lies behind the pass's start.
        r.pass();
        assert_eq!(r.downloads().len(), 1, "{wall}");
        r.now += HOUR;
        r.pass();
        assert_eq!(r.downloads().len(), 2, "{wall}");
    }
}
