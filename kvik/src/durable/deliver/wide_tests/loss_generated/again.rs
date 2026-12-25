//! One lost batch of a generated history read whole again, then lost again (Q-13773, Q-13582). One alone: the count of
//! losses left out cannot tell two that change places (Q-13775).

use proptest::strategy::ValueTree;

use super::*;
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

#[derive(Clone, Debug)]
pub(super) struct Again {
    which: Index,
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

/// The batch put back.
pub(super) struct Moved {
    pub(super) which: usize,
    whole: bool,
    /// The writer's process, and the reader's, has read it since its bytes last changed.
    pub(super) met: [bool; 2],
    /// The writer's process knows that it reads whole from a withdrawal alone, which does not say where the batch lies.
    unplaced: bool,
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
}

fn agains() -> impl Strategy<Value = Again> {
    let back = prop_oneof![
        2 => Just(Back::Shut(None)),
        2 => any::<usize>().prop_map(|k| Back::Shut(Some(k))),
        3 => Just(Back::Withdrawn),
        2 => Just(Back::Untold),
    ];
    (
        (any::<Index>(), place(), back, any::<bool>()),
        (ops(0..4), place()),
        (loss(), place()),
    )
        .prop_map(
            |((which, before, back, open), (restored, whole), (loss, last))| Again {
                which,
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
    (histories(), agains()).prop_map(|(mut h, a)| {
        h.losses.truncate(2);
        h.again = Some(a);
        h
    })
}

impl Run {
    /// The process has read the batch put back since its bytes changed.
    pub(super) fn met(&mut self, process: usize) {
        if let Some(m) = &mut self.moved {
            m.met[process] = true;
        }
    }

    /// A start reads the whole log, or its background scan the part below its seed.
    pub(super) fn restarted(&mut self) {
        if self.moved.is_some() {
            self.writer().wait_scan();
            self.met(0);
            self.moved.as_mut().expect("checked").unplaced = false;
        }
    }

    /// A reader process reads the whole log unless it is seeded above the batch.
    pub(super) fn opened(&mut self) {
        let r = self.outside.clone().unwrap();
        if let Some(m) = &mut self.moved {
            r.end(r.snapshot().unwrap()).unwrap();
            m.met[1] = !r.seeded();
        }
    }

    /// Whether every loss is recorded and the batch put back is lost again: a lookup of a reader of `process` that
    /// passes it over then tells the process, if a scan of it ever told where the batch lies (Q-13775).
    pub(super) fn meets_by_lookup(&self, process: usize, recorded: &[LostRange]) -> bool {
        let lost = |m: &Moved| !m.whole && !(process == 0 && m.unplaced);
        self.moved.as_ref().is_some_and(lost) && self.all_recorded(recorded)
    }

    fn lost_now(&self) -> usize {
        usize::from(self.moved.as_ref().is_some_and(|m| !m.whole))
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

    fn change(&mut self, which: usize, whole: bool) {
        let (fs, dir) = (&self.r.fs, &self.r.config.dir);
        let region = &self.damaged[which].region;
        if whole {
            region.reads_whole(fs, dir);
        } else {
            region.lost(fs, dir);
        }
        let unplaced = self.moved.as_ref().is_some_and(|m| m.unplaced);
        self.moved = Some(Moved {
            which,
            whole,
            met: [false; 2],
            unplaced,
        });
    }

    /// Whether a device read may find the segment of `which` whole once it is, and withdraw a loss the writer's process
    /// has found.
    fn may_withdraw(&self, which: usize) -> bool {
        let (w, d) = (self.writer(), &self.damaged[which]);
        let mut others = self.damaged.iter().enumerate().filter(|(i, _)| *i != which);
        finds(&w.latch, d)
            && self.knows(0, &w.latch, &w.latch.recorded())
            && others.all(|(_, o)| o.file_id != d.file_id)
    }

    pub(super) fn again(&mut self, a: &Again, seen: &mut super::Seen) {
        if self.damaged.is_empty() {
            return;
        }
        let which = a.which.index(self.damaged.len());
        let back = match a.back {
            Back::Withdrawn if !self.may_withdraw(which) => Back::Shut(None),
            back => back,
        };
        // A loss found and answered but in no record would leave the nodes without its facts, unsaid (Q-13776).
        if !matches!(back, Back::Withdrawn) {
            if !self.all_recorded(&self.writer().latch.recorded()) {
                self.meet(Met::Recorded);
            }
            self.r.scan();
        }
        self.place(a.before);
        self.check(seen);
        let mut floors = vec![self.floor()];
        let facts = self.facts();
        match back {
            Back::Shut(directory) => {
                self.r.close();
                if let Some(k) = directory {
                    write_directory(&self.r.config.env, &self.r.config.dir, k);
                }
                self.change(which, true);
                self.r.restart(true);
                let seeded = crate::durable::lock(&self.writer().counters).start_seeded;
                seen.again.seeded += u32::from(seeded);
                self.restarted();
                seen.again.back[0] += 1;
            }
            Back::Withdrawn => {
                // Nothing on disk tells a reader process of a loss withdrawn before the tree is written again (Q-13776).
                self.outside = None;
                self.change(which, true);
                self.damaged[which].region.withdrawn(&self.writer().latch);
                self.met(0);
                self.moved.as_mut().expect("changed").unplaced = true;
                self.check(seen);
                self.settle();
                seen.again.back[1] += 1;
            }
            Back::Untold => {
                self.change(which, true);
                seen.again.back[2] += 1;
            }
        }
        seen.again.changed[0] += u32::from(self.facts() != facts);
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
        assert!(floors.len() <= 2, "one discard at most: {floors:?}");
        seen.again.discarded += u32::from(floors.len() == 2);

        let facts = self.facts();
        self.change(which, false);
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
    for _ in 0..24 {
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
            && s.discarded >= 12,
        "{s:?}"
    );
}
