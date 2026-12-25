//! The scan below the seed over damage and segments that are gone (`docs/spec.md` §3 Order of a start).

use super::*;

/// No consumer and no query: the scan alone finds the damage on both sides of the segment that is gone.
#[test]
fn the_scan_below_the_seed_goes_on_past_a_gone_segment() {
    // Where no record lists it, damage right above a gone segment is found as one loss with it (Q-12742).
    for (kept, at) in [(Kept::Unlisted, 3), (Kept::Listed, 3), (Kept::Listed, 2)] {
        let b = base("scan", kept);
        let hit = |i: usize| {
            let (f, lost) = b.segments[i];
            b.fs.poke(&b.path(f), HEADER_LEN + 20, &[0xff; 4]);
            lost
        };
        let (below, above) = (hit(1), hit(4));
        let (f, gone) = b.segments[at];
        b.remove(f);
        let d = b.start(true);
        let through = LogPos {
            generation: 0,
            sequence: b.segments.last().unwrap().1.1,
        };
        let stop = AtomicBool::new(false);
        let scanned = scan_below(&b.dir, &b.env, through, &d.latch, &stop);
        assert!(scanned.unwrap().is_some(), "{kept:?}");
        let of =
            |l: &crate::health::LossReport| (l.first.unwrap().sequence, l.last.unwrap().sequence);
        let found: Vec<_> = d.latch.found().iter().map(of).collect();
        let from = if kept == Kept::Unlisted {
            gone.0
        } else {
            above.0
        };
        // Damage right below a listed one is noted with it.
        let (want, first) = if at == 2 {
            (vec![(from, above.1)], below.0)
        } else {
            (vec![below, (from, above.1)], gone.0)
        };
        assert_eq!(found, want, "{kept:?} {at}");
        let holes = d.latch.holes();
        let holes: Vec<_> = holes.iter().map(|h| (h.first, h.last)).collect();
        // Each stretch with no batch is noted, the damage's own too: what a record names by then is not owed.
        let mut each = vec![(first, gone.1), (from, above.1)];
        if at != 2 {
            each.insert(0, below);
        }
        assert_eq!(holes, each, "{kept:?} {at}");
    }
}
