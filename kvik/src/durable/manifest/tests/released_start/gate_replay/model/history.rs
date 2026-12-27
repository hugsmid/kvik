//! What a generated history does to the store.

use proptest::prelude::*;

#[derive(Clone, Debug)]
pub(super) enum Op {
    /// A reading of gauge 0 or 1 after `dt` seconds, its time `ahead` seconds from then, and `more` in its batch: a
    /// value of the other gauge, or a note.
    Emit {
        gauge: usize,
        dt: u64,
        v: f64,
        ahead: u64,
        more: Vec<Option<f64>>,
    },
    Note(u64),
    /// The clock moves on and the timers run.
    Tick(u64),
    Label(u64),
    /// Another consumer's route: every series, or one.
    Route(bool),
    Watch(usize),
    /// A gate in force is unwatched, but not the last (Q-13412).
    Unwatch(usize),
    /// Everything ready is taken and this many of the oldest unconfirmed deliveries are confirmed.
    Take(usize),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Release {
    Nothing,
    /// Segments below what a replay from the checkpoint reads.
    Below,
    /// Every compacted segment where that puts the checkpoint in a released one, else as `Below`.
    Past,
}

/// A stop and the start after it.
#[derive(Clone, Debug)]
pub(super) struct Restart {
    pub(super) kill: bool,
    /// Seconds the store is down.
    pub(super) down: u64,
    /// The sealed segments are compacted, once in a history.
    pub(super) compact: bool,
    pub(super) release: Release,
    /// A series directory as of this many batches before the last, written while the log is whole.
    pub(super) directory: Option<usize>,
}

/// Operations in blocks, each beginning with a batch of both gauges' values and a segment sealed between two, then a
/// restart.
#[derive(Clone, Debug)]
pub(super) struct Leg {
    pub(super) blocks: Vec<([f64; 2], Vec<Op>)>,
    pub(super) confirm: usize,
    pub(super) restart: Restart,
}

fn value() -> impl Strategy<Value = f64> {
    prop_oneof![Just(0.0), Just(100.0), 0f64..100.0]
}

fn confirm() -> impl Strategy<Value = usize> {
    prop_oneof![1 => Just(0usize), 2 => 1usize..6, 1 => Just(usize::MAX)]
}

fn op() -> impl Strategy<Value = Op> {
    let ahead = prop_oneof![8 => Just(0u64), 1 => 1u64..30];
    let more = prop::collection::vec(prop::option::of(value()), 0..3);
    prop_oneof![
        6 => (0usize..2, 0u64..12, value(), ahead, more)
            .prop_map(|(gauge, dt, v, ahead, more)| Op::Emit { gauge, dt, v, ahead, more }),
        2 => (0u64..12).prop_map(Op::Note),
        2 => (1u64..40).prop_map(Op::Tick),
        3 => (0u64..12).prop_map(Op::Label),
        1 => any::<bool>().prop_map(Op::Route),
        2 => (0usize..5).prop_map(Op::Watch),
        1 => (0usize..5).prop_map(Op::Unwatch),
        2 => confirm().prop_map(Op::Take),
    ]
}

fn restart() -> impl Strategy<Value = Restart> {
    let release = prop_oneof![
        1 => Just(Release::Nothing),
        3 => Just(Release::Below),
        2 => Just(Release::Past),
    ];
    let directory =
        prop_oneof![2 => Just(Some(0)), 2 => (1usize..12).prop_map(Some), 1 => Just(None)];
    let down = prop_oneof![Just(0u64), 1u64..90];
    (
        any::<bool>(),
        down,
        prop::bool::weighted(0.7),
        release,
        directory,
    )
        .prop_map(|(kill, down, compact, release, directory)| Restart {
            kill,
            down,
            compact,
            release,
            directory,
        })
}

pub(super) fn leg() -> impl Strategy<Value = Leg> {
    let block = ([value(), value()], prop::collection::vec(op(), 1..8));
    (prop::collection::vec(block, 1..5), confirm(), restart()).prop_map(
        |(blocks, confirm, restart)| Leg {
            blocks,
            confirm,
            restart,
        },
    )
}
