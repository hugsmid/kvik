//! Any damage to the segments of earlier generations: each position is read or named once, by every way to read them.

use std::collections::BTreeSet;

use kvik_log::batch::SegmentIdentity;
use kvik_log::reader::{LogReader, ReadEvent};
use kvik_log::scan::{ScanLimit, scan};
use kvik_log::setaside::{RestoredEnd, SetAside};
use kvik_log::writer::Position;
use proptest::prelude::*;

use super::lost_tail::*;
use super::rig::*;

#[derive(Clone, Copy, Debug)]
enum Damage {
    /// From this share, in 1/65,536, of the segment to its end.
    End(u16, Fill),
    Header,
    /// The header and what follows it, up to this share of the batches: the seal still reads. A reader that
    /// kept the segment's index does not miss a batch it needs no fact of.
    Head(u16),
    /// The whole file.
    Missing,
}

fn damages() -> impl Strategy<Value = Vec<(usize, Damage)>> {
    let fill = prop::sample::select(FILLS.to_vec());
    // Offsets in the header and just past it are drawn often: those of a segment damaged whole.
    let from = prop_oneof![3 => any::<u16>(), 1 => 0u16..1_024];
    // A segment that keeps its trailer alone is drawn often.
    let to = prop_oneof![1 => any::<u16>(), 1 => Just(u16::MAX)];
    let any = prop_oneof![
        4 => (from, fill).prop_map(|(at, f)| Damage::End(at, f)),
        1 => Just(Damage::Header),
        3 => Just(Damage::Missing),
    ];
    // In the mark's generation a pass may name one position by such a region and by a hole.
    let damage = prop_oneof![
        4 => (0usize..10, any),
        1 => (0usize..8, to.prop_map(Damage::Head)),
    ];
    prop::collection::vec(damage, 1..4).prop_map(|mut damages| {
        // No segment is missing after one whose seal reads past a damaged head (Q-13643). Index 5 begins generation 1.
        let missing: Vec<usize> = damages
            .iter()
            .filter(|d| matches!(d.1, Damage::Missing) && d.0 != 5)
            .map(|d| d.0)
            .collect();
        for (s, d) in &mut damages {
            if matches!(d, Damage::Head(_)) && missing.contains(&(*s + 1)) {
                *d = Damage::Header;
            }
        }
        damages
    })
}

/// Every position a pass by `r`, in parts of `part`, reads or names, each once, and the spans of the losses. A hole may lie
/// over positions a loss names, and a loss with no end in the mark's generation is the hole after it.
fn once(r: &mut LogReader, part: usize, ends: [u64; 2]) -> Named {
    once_after(Vec::new(), r, part, ends)
}

/// [`once`] for a reader that has given `events`.
fn once_after(mut events: Vec<ReadEvent>, r: &mut LogReader, part: usize, ends: [u64; 2]) -> Named {
    loop {
        let (u, more) = r.refresh_some(part).unwrap();
        events.extend(u.events);
        if !more {
            break;
        }
    }
    let (all, spans) = seen(&events);
    let (mut read, mut lost, mut holed) = (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
    let (mut holes, mut headless) = (false, false);
    for s in &all {
        let (g, a, z) = match *s {
            Read(g, a, z) => (g, a, z),
            Lost(g, a, z) => {
                let end = ends.get(g as usize);
                assert!(end.is_none_or(|&e| z.unwrap() <= e), "{s:?} past the end");
                (g, a, z.unwrap_or(a - 1))
            }
            Hole(g, a, z) => {
                holes = true;
                headless |= a == 1;
                (g, a, z)
            }
        };
        for q in a..=z {
            let new = !read.contains(&(g, q)) && !lost.contains(&(g, q));
            assert!(new, "{g}:{q} twice in {all:?}");
            // Of a batch the restored end lies in, and of a hole past it, what is in force.
            if ends.get(g as usize).is_some_and(|&e| q > e) {
                continue;
            }
            match s {
                Read(..) => read.insert((g, q)),
                Lost(..) => lost.insert((g, q)),
                Hole(..) => holed.insert((g, q)),
            };
        }
    }
    assert!(read.is_disjoint(&holed), "{all:?}");
    lost.extend(holed);
    Named {
        read,
        lost,
        spans,
        holes,
        headless,
    }
}

struct Named {
    read: BTreeSet<(u32, u64)>,
    lost: BTreeSet<(u32, u64)>,
    spans: Vec<Span>,
    holes: bool,
    /// A hole from a generation's first position.
    headless: bool,
}

impl std::fmt::Debug for Named {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "lost {:?}, spans {:?}, holes {}",
            self.lost, self.spans, self.holes
        )
    }
}

/// Checks that every position in force, generations 0 and 1 restored up to `ends`, is read or named, never both, and
/// that a pass, a reader that read what lies below the damage before it, a lookup and the next start name the same.
fn check(damages: &[(usize, Damage)], ends: [u64; 2], part: usize) {
    check_by(damages, ends, part, true);
}

/// [`check`], with a lookup by the reader from before the damage only if `live_looks_up`.
fn check_by(damages: &[(usize, Damage)], ends: [u64; 2], part: usize, live_looks_up: bool) {
    let mut log = twice_restored();
    let restored = |(generation, end): (usize, &u64)| RestoredEnd {
        generation: generation as u32 + 1,
        end: (generation as u32, *end),
    };
    log.set_aside = SetAside::new(ends.iter().enumerate().map(restored).collect());
    let whole = once(&mut log.reader(), usize::MAX, ends);
    assert_eq!((whole.lost.len(), whole.holes), (0, false));
    let segments = [0, 1, 2].map(|g| log.segments(g)).concat();
    let lowest = segments[damages.iter().map(|d| d.0).min().unwrap()];
    let mut live = log.reader();
    let below = Position {
        generation: lowest.generation,
        sequence: log.layout(lowest).first() - 1,
    };
    let (before, _) = live.refresh_upto(usize::MAX, below).unwrap();
    assert_eq!(missing(&seen(&before.events).0), []);
    assert!(log.looks_whole(&mut live, &[]));
    let is_missing = |s: usize| {
        damages
            .iter()
            .any(|d| d.0 == s && matches!(d.1, Damage::Missing))
    };
    for &(s, d) in damages {
        let n = segments[s];
        // Without its header a segment does not show the positions missing before it.
        let shows = s == 0 || segments[s - 1].generation != n.generation || !is_missing(s - 1);
        if !log.fs.paths().contains(&log_path(&n.to_string())) {
            continue;
        }
        let len = log.bytes(n).len() as u64;
        match d {
            Damage::End(at, fill) => log.damage(n, len * u64::from(at) / 65_536, fill),
            Damage::Header if len >= 64 && shows => log.spoil_header(n),
            Damage::Head(at) if len > 64 && shows => {
                let id = SegmentIdentity {
                    store_id: STORE_ID,
                    file_id: n.file_id,
                    generation: n.generation,
                };
                let seal = scan(&log.bytes(n), &id, ScanLimit::End).unwrap().seal;
                let batches = seal.map_or(len, |s| s.start) - 64;
                let to = 65 + (batches - 1) * u64::from(at) / 65_535;
                let ones = vec![0xff; to as usize];
                log.fs.poke(&log_path(&n.to_string()), 0, &ones);
            }
            Damage::Header | Damage::Head(_) => {}
            Damage::Missing => log.remove(n),
        }
    }
    let got = once(&mut log.reader(), part, ends);
    let met: BTreeSet<_> = got.read.union(&got.lost).copied().collect();
    assert!(met == whole.read, "{got:?}");

    let after = once_after(before.events, &mut live, part, ends);
    assert!(
        (&after.read, &after.lost) == (&got.read, &got.lost),
        "{after:?}, {got:?}"
    );
    assert_eq!(live.refresh().unwrap().events, []);
    let gone = damages.iter().any(|d| matches!(d.1, Damage::Missing));
    let live_looks_up = live_looks_up && !gone;
    let mut new = log.reader();
    // A reader that took a fact from a segment now gone answers nothing as whole (Q-1066), and a lookup judges the
    // holes between segments present alone.
    let readers = std::iter::once(&mut new).chain(live_looks_up.then_some(&mut live));
    for r in readers.filter(|_| !got.headless) {
        // No caller can take a hole as lost, but with a region at the head of the segment after it (Q-951).
        let whole = log.looks_whole(r, &got.spans);
        let at_head = got.spans.iter().any(|s| s.1 == 64);
        assert!(whole != got.holes || (whole && at_head), "{got:?}");
        // One past the restored end counts too, and so does a region before a seal that reads.
        let past = has_head(damages) && !got.spans.is_empty();
        let whole = got.lost.is_empty() && !got.holes && !past;
        assert_eq!(log.looks_whole(r, &[]), whole, "{got:?}");
        for k in 0..got.spans.len() {
            let mut less = got.spans.clone();
            less.remove(k);
            assert!(!log.looks_whole(r, &less), "without {k} of {got:?}");
        }
    }

    let mut start = generation_start(0);
    start.generation = 2;
    start.set_aside = log.set_aside.clone();
    let mut r = Rig::on(log.fs.clone(), cfg(), Some(start));
    let losses = r.open().losses;
    let mut then = once(&mut log.reader(), part, ends);
    then.lost.extend(
        losses
            .iter()
            .flat_map(|l| (l.first.unwrap()..=l.last.unwrap()).map(|q| (2, q))),
    );
    then.lost.retain(|p| !got.read.contains(p));
    assert_eq!(then.lost, got.lost, "{losses:?}");
}

fn has_head(damages: &[(usize, Damage)]) -> bool {
    damages.iter().any(|d| matches!(d.1, Damage::Head(_)))
}

/// The last positions of generations 0 and 1.
fn lasts() -> [u64; 2] {
    let log = twice_restored();
    [0, 1].map(|g| log.set_aside.through_of(g).unwrap())
}

#[test]
fn the_last_two_segments_of_a_generation_damaged_whole_past_its_restored_end_lose_nothing() {
    let whole = Damage::End(0, Fill::Ones);
    check(&[(4, whole), (3, whole)], [5, 0], 1);
}

/// The middle one keeps its trailer.
#[test]
fn three_segments_of_an_older_generation_that_read_nothing_are_one_loss_to_a_lookup() {
    let whole = Damage::End(0, Fill::Ones);
    let middle = Damage::Head(u16::MAX);
    check(&[(1, whole), (2, middle), (3, whole)], lasts(), 1);
}

/// The reader kept what it read of the segment before the damage.
#[test]
fn a_loss_at_the_head_of_an_older_segment_is_one_loss_to_a_lookup_that_kept_the_one_before_it() {
    for at in [0, u16::MAX] {
        let trailer = Damage::End(u16::MAX, Fill::Ones);
        check(&[(1, trailer), (2, Damage::Head(at))], lasts(), 1);
    }
}

/// The first damaged one keeps its trailer, and the restored end is its first position, inside it, or its last.
#[test]
fn a_segment_that_reads_nothing_after_one_that_keeps_its_trailer_past_the_restored_end_is_no_loss_to_a_lookup()
 {
    let damages = [(1, Damage::Head(u16::MAX)), (2, Damage::End(0, Fill::Ones))];
    for end in [14, 20, 25] {
        check(&damages, [end, lasts()[1]], 1);
    }
}

/// Three segments that read nothing but the middle one's trailer.
#[test]
fn a_restored_end_one_past_a_kept_trailer_leaves_the_segments_around_it_one_loss_to_a_lookup() {
    let whole = Damage::End(0, Fill::Ones);
    for (first, end) in [(0, 26), (1, 38)] {
        let middle = Damage::Head(u16::MAX);
        let damages = [(first, whole), (first + 1, middle), (first + 2, whole)];
        check(&damages, [end, lasts()[1]], 1);
    }
}

proptest! {
    #[test]
    fn every_position_of_a_damaged_older_segment_is_read_or_reported_never_both(
        damages in damages(),
        shares in [0u64..=16, 0u64..=16],
        part in prop_oneof![1usize..12, Just(usize::MAX)],
    ) {
        // A share of 12 to 16 is the whole generation.
        let lasts = lasts();
        let ends = [0, 1].map(|g| lasts[g] * shares[g].min(12) / 12);
        check_by(&damages, ends, part, !has_head(&damages));
    }
}
