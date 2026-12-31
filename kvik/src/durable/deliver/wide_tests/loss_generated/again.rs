//! One or two lost batches of a generated history read whole again, then lost again or changing places with another
//! (Q-13773, Q-13582, Q-13775), whether a record or only a find names them (Q-13776).

mod pinned;

use std::collections::{BTreeMap, BTreeSet};

use proptest::strategy::ValueTree;

use super::*;
use crate::durable::loss::Served;
use crate::durable::seed::tests::world::write_directory;

/// How the bytes come back.
#[derive(Clone, Copy, Debug)]
enum Back {
    /// While the store is shut; `.0`: a series directory written before that, as of the batch it picks.
    Shut(Option<usize>),
    /// While it runs, with the loss then withdrawn (Q-10420).
    Withdrawn,
    /// While it runs, which nothing tells it.
    Untold,
}

/// What happens to the bytes next.
#[derive(Clone, Copy, Debug)]
enum Next {
    /// Those put back are lost again.
    Lost,
    /// So they are, and a batch that was lost till then reads whole.
    Swap,
    /// A batch more reads whole.
    More,
}

#[derive(Clone, Debug)]
pub(super) struct Again {
    which: Index,
    /// Another put back with it.
    with: Option<Index>,
    next: Next,
    other: Index,
    /// Whether a query is the first to follow the bytes put back.
    query: bool,
    before: Place,
    back: Back,
    /// A reader process is opened over the batch read whole.
    open: bool,
    restored: Vec<Op>,
    whole: Place,
    met: Met,
    lost: Vec<Op>,
    last: Place,
}

/// The batches put back.
#[derive(Debug, Default)]
pub(super) struct Moved {
    /// By index among those damaged, whether it reads whole now.
    pub(super) whole: BTreeMap<usize, bool>,
    /// Those the writer's process, and the reader's, has not read since their bytes last changed.
    pub(super) unmet: [BTreeSet<usize>; 2],
    /// Those the writer's process knows to read whole from a withdrawal alone, which does not say where the batch lies.
    unplaced: BTreeSet<usize>,
}

/// What the histories met: each with the batch read whole, then lost again.
#[derive(Debug, Default)]
pub(super) struct Seen {
    /// Evaluations given nodes.
    nodes: [u32; 2],
    /// Nodes used by the reads of the writer's process, and of the reader's.
    read_nodes: [[u64; 2]; 2],
    /// Returns by [`Back`].
    back: [u32; 3],
    /// Starts seeded above the batch read whole.
    seeded: u32,
    /// Returns, and losses again, that changed the facts of a window.
    changed: [u32; 2],
    /// Histories in which the tree was discarded while the batch read whole.
    discarded: u32,
    /// Histories in which two batches changed places, one of a range of two alone read whole, and a batch came back that no
    /// record names.
    swapped: u32,
    partly: u32,
    unrecorded: u32,
    /// Batches a process first knew to read whole from a query.
    told: u32,
}

fn agains() -> impl Strategy<Value = Again> {
    let back = prop_oneof![
        2 => Just(Back::Shut(None)),
        2 => any::<usize>().prop_map(|k| Back::Shut(Some(k))),
        3 => Just(Back::Withdrawn),
        2 => Just(Back::Untold),
    ];
    let next = prop_oneof![
        2 => Just(Next::Lost),
        2 => Just(Next::Swap),
        1 => Just(Next::More),
    ];
    (
        (any::<Index>(), place(), back, any::<bool>()),
        (
            prop::option::weighted(0.3, any::<Index>()),
            next,
            any::<Index>(),
            any::<bool>(),
        ),
        (ops(0..4), place()),
        (loss(), place()),
    )
        .prop_map(
            |(
                (which, before, back, open),
                (with, next, other, query),
                (restored, whole),
                (loss, last),
            )| Again {
                which,
                with,
                next,
                other,
                query,
                before,
                back,
                open,
                restored,
                whole,
                met: loss.met,
                lost: loss.then,
                last,
            },
        )
}

fn histories_again() -> impl Strategy<Value = History> {
    (histories(), agains(), any::<bool>()).prop_map(|(mut h, a, twin)| {
        h.twin = twin;
        h.losses.truncate(2);
        h.again = Some(a);
        h
    })
}

impl Run {
    /// Whether batch `i` of those damaged was put back and has not been lost since.
    pub(super) fn reads_whole(&self, i: usize) -> bool {
        let moved = self.moved.as_ref();
        moved.is_some_and(|m| m.whole.get(&i) == Some(&true))
    }

    /// The process has read the log for damage: what it reads whole then it does not say.
    pub(super) fn found(&mut self, process: usize) {
        if let Some(m) = &mut self.moved {
            let whole = &m.whole;
            m.unmet[process].retain(|i| whole[i]);
        }
    }

    /// A start reads the whole log, or its background scan the part below its seed.
    pub(super) fn restarted(&mut self) {
        let w = self.writer();
        if let Some(m) = &mut self.moved {
            w.wait_scan();
            m.unmet[0].clear();
            m.unplaced.clear();
        }
    }

    /// A reader process reads the whole log unless it is seeded above a batch.
    pub(super) fn opened(&mut self) {
        let r = self.outside.clone().unwrap();
        if let Some(m) = &mut self.moved {
            r.end(r.snapshot().unwrap()).unwrap();
            m.unmet[1] = if r.seeded() {
                m.whole.keys().copied().collect()
            } else {
                BTreeSet::new()
            };
        }
    }

    /// The lookups of `r`, a reader of `process`, have asked for every fact. One that passes over a batch lost again tells
    /// the deliverer's own nothing (Q-13775 item 7), so such a batch stays unmet.
    pub(super) fn looked_up(&mut self, process: usize, r: &DurableReader) {
        let Some(m) = &mut self.moved else { return };
        let v = r.snapshot().unwrap();
        let left_out = r.latch().left_out(v.lost_ranges(), Served::By(v.chunks()));
        for (&i, _) in m.whole.iter().filter(|(_, whole)| **whole) {
            let d = &self.damaged[i];
            // Its lookups may hold on to a region that nothing has told them reads whole.
            if !left_out.log().reaches(d.first, d.last) {
                self.told += u32::from(m.unmet[process].remove(&i));
                if process == 0 {
                    m.unplaced.remove(&i);
                }
            }
        }
        r.end(v).unwrap();
    }

    /// Whether a reader of `process` that reads the facts first then answers as they do: its lookups say what each batch
    /// put back reads as, if the process knows of those lost and where they lie (Q-13775 items 6 and 8).
    pub(super) fn meets_by_lookup(
        &self,
        process: usize,
        latch: &Latch,
        recorded: &[LostRange],
    ) -> bool {
        self.moved.as_ref().is_some_and(|m| {
            self.damaged.iter().enumerate().all(|(i, d)| {
                let placed = process == 1 || !m.unplaced.contains(&i);
                self.reads_whole(i) || (placed && (records(recorded, d) || finds(latch, d)))
            })
        })
    }

    /// 0 while every batch put back reads whole, else 1.
    fn lost_now(&self) -> usize {
        let moved = self.moved.as_ref();
        usize::from(moved.is_some_and(|m| m.whole.values().any(|w| !w)))
    }

    pub(super) fn nodes_again<'a>(&self, seen: &'a mut Seen) -> &'a mut u32 {
        &mut seen.nodes[self.lost_now()]
    }

    pub(super) fn reads_again(&self, which: usize, used: u64, seen: &mut Seen) {
        seen.read_nodes[self.lost_now()][which] += used;
    }

    fn floor(&self) -> u64 {
        let root = kvik_tree::read::newest_root(&self.r.fs, &self.r.config.dir, |_| true);
        root.map_or(0, |r| r.floor)
    }

    fn change(&mut self, which: &[usize], whole: bool) {
        let (fs, dir) = (&self.r.fs, &self.r.config.dir);
        let m = self.moved.get_or_insert_default();
        for &i in which {
            let region = &self.damaged[i].region;
            if whole {
                region.reads_whole(fs, dir);
            } else {
                region.lost(fs, dir);
            }
            m.whole.insert(i, whole);
            for unmet in &mut m.unmet {
                unmet.insert(i);
            }
        }
    }

    /// Whether a device read may find the segments of `which` whole once they are, and withdraw losses the writer's
    /// process has found.
    fn may_withdraw(&self, which: &[usize]) -> bool {
        let w = self.writer();
        let of = |i: &usize| &self.damaged[*i];
        let mut others = (0..self.damaged.len()).filter(|i| !which.contains(i));
        which.iter().all(|i| finds(&w.latch, of(i)))
            && self.knows(0, &w.latch, &w.latch.recorded())
            && others.all(|o| which.iter().all(|i| of(&o).file_id != of(i).file_id))
    }

    /// Whether a batch beside one of `which`, under one record with it, stays as it is.
    fn parts_a_range(&self, which: &[usize]) -> bool {
        which.iter().any(|&i| {
            let d = &self.damaged[i];
            let beside = |o: &Damaged| {
                o.first.sequence == d.last.sequence + 1 || d.first.sequence == o.last.sequence + 1
            };
            let mut others = self.damaged.iter().enumerate();
            others.any(|(o, other)| {
                !which.contains(&o) && beside(other) && self.reads_whole(o) != self.reads_whole(i)
            })
        })
    }

    pub(super) fn again(&mut self, a: &Again, seen: &mut super::Seen) {
        if self.damaged.is_empty() {
            return;
        }
        let n = self.damaged.len();
        let mut which = vec![a.which.index(n)];
        which.extend(a.with.map(|i| i.index(n)).filter(|i| *i != which[0]));
        let w = self.writer();
        // A loss that nothing has met leaves the process with nothing to say of the others.
        if !self.knows(0, &w.latch, &w.latch.recorded()) {
            self.meet(Met::Recorded);
        }
        drop(w);
        let back = match a.back {
            Back::Withdrawn if !self.may_withdraw(&which) => Back::Shut(None),
            back => back,
        };
        if !matches!(back, Back::Withdrawn) {
            self.r.scan();
        }
        self.place(a.before);
        self.check(seen);
        let recorded = self.writer().latch.recorded();
        let all_recorded = self.all_recorded(&recorded);
        let named = |i: &usize| records(&recorded, &self.damaged[*i]);
        seen.again.unrecorded += u32::from(!which.iter().all(named));
        let mut floors = vec![self.floor()];
        let facts = self.facts();
        match back {
            Back::Shut(directory) => {
                self.r.close();
                if let Some(k) = directory {
                    write_directory(&self.r.config.env, &self.r.config.dir, k);
                }
                self.change(&which, true);
                self.r.restart(true);
                let seeded = crate::durable::lock(&self.writer().counters).start_seeded;
                seen.again.seeded += u32::from(seeded);
                self.restarted();
                seen.again.back[0] += 1;
            }
            Back::Withdrawn => {
                self.change(&which, true);
                let latch = self.writer().latch.clone();
                for &i in &which {
                    self.damaged[i].region.withdrawn(&latch);
                }
                let m = self.moved.as_mut().expect("changed");
                m.unmet[0].clear();
                m.unplaced.extend(&which);
                self.check(seen);
                self.settle();
                seen.again.back[1] += 1;
            }
            Back::Untold => {
                self.change(&which, true);
                seen.again.back[2] += 1;
            }
        }
        seen.again.partly += u32::from(self.parts_a_range(&which));
        seen.again.changed[0] += u32::from(self.facts() != facts);
        if a.query {
            self.query();
        }
        self.check(seen);
        floors.push(self.floor());
        if a.open {
            self.open();
            self.check(seen);
        }
        for o in &a.restored {
            self.op(o);
            self.check(seen);
            floors.push(self.floor());
        }
        self.place(a.whole);
        self.check(seen);
        floors.push(self.floor());
        floors.dedup();
        // Untold, each batch is read on its own; and a start discards over a loss it finds and may not record (Q-1002).
        let most = match back {
            Back::Untold => 1 + which.len(),
            _ => 2,
        };
        assert!(
            !all_recorded || floors.len() <= most,
            "one discard a change at most: {floors:?}"
        );
        seen.again.discarded += u32::from(floors.len() >= 2);

        let facts = self.facts();
        let lost: Vec<usize> = (0..n).filter(|i| !self.reads_whole(*i)).collect();
        let other = (!lost.is_empty()).then(|| lost[a.other.index(lost.len())]);
        if !matches!((a.next, other), (Next::More, Some(_))) {
            self.change(&which, false);
        }
        if let (Next::Swap | Next::More, Some(o)) = (a.next, other) {
            self.change(&[o], true);
            seen.again.swapped += u32::from(matches!(a.next, Next::Swap));
            seen.again.partly += u32::from(self.parts_a_range(&[o]));
        }
        seen.again.changed[1] += u32::from(self.facts() != facts);
        self.check(seen);
        self.meet(a.met);
        self.check(seen);
        for o in &a.lost {
            self.op(o);
            self.check(seen);
        }
        self.place(a.last);
        self.check(seen);
        seen.again.told += self.told;
    }
}

#[test]
fn wide_windows_over_losses_restored_and_lost_again_give_what_the_facts_give() {
    let config = ProptestConfig {
        cases: cases(),
        max_shrink_iters: 256,
        ..ProptestConfig::default()
    };
    TestRunner::new(config)
        .run(&histories_again(), |h| {
            run(&h, &mut super::Seen::default());
            Ok(())
        })
        .unwrap();
}

#[test]
fn the_drawn_histories_reach_nodes_while_a_batch_reads_whole_and_after_it_is_lost_again() {
    let mut runner = TestRunner::deterministic();
    let mut seen = super::Seen::default();
    for _ in 0..48 {
        let h = histories_again().new_tree(&mut runner).unwrap().current();
        run(&h, &mut seen);
    }
    let s = &seen.again;
    assert!(
        s.nodes.iter().all(|n| *n >= 50)
            && s.read_nodes.iter().all(|n| n[0] >= 250 && n[1] >= 40)
            && s.back.iter().all(|n| *n >= 3)
            && s.seeded >= 4
            && s.changed.iter().all(|n| *n >= 4)
            && s.discarded >= 12
            && s.swapped >= 3
            && s.partly >= 3
            && s.unrecorded >= 3
            && s.told >= 3,
        "{s:?}"
    );
}
