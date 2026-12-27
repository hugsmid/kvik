//! The pass above a seed gives way to the whole log on a void and on a region at or below the seed (Q-1116). Neither
//! reaches the pass through [`Seed::find`]: a reset below a directory's `through` makes it no seed, and recovery
//! truncates what a reboot leaves above the mark; so the pass is fed the events directly.

use kvik_log::reader::{ReadEvent, VoidCause};
use kvik_log::registry::RegistryFile;
use kvik_log::scan::{InvalidRegion, LossCause};
use kvik_log::writer::Position as LogPos;

use super::super::Seed;
use crate::durable::loss::Latch;
use crate::durable::start::{GiveWay, Tail, pass_recorded};

const S: u64 = 10;

fn pos(sequence: u64) -> LogPos {
    LogPos {
        generation: 0,
        sequence,
    }
}

fn tail() -> Tail {
    let seed = Seed {
        through: pos(S),
        series: Vec::new(),
        judged_at: 0,
        registry: RegistryFile {
            generation: 0,
            through: S,
            max_series_id: 0,
            entries: Vec::new(),
        },
    };
    Tail::new(&seed, 1 << 20)
}

fn region(before: Option<u64>, after: Option<u64>) -> ReadEvent {
    ReadEvent::Corruption {
        file_id: 1,
        generation: 0,
        earlier: false,
        region: InvalidRegion {
            start: 64,
            end: 128,
            last_sequence_before: before,
            first_sequence_after: after,
            cause: LossCause::Corruption,
        },
        through: None,
    }
}

#[test]
fn a_void_above_the_seed_gives_way() {
    let void = ReadEvent::Void {
        above: pos(S + 1),
        cause: VoidCause::Recovery { entry: pos(S + 3) },
    };
    assert_eq!(
        tail().take(&[void], pos(S + 3), &Latch::default()),
        Err(GiveWay::Void)
    );
}

#[test]
fn a_region_holding_the_seed_gives_way_and_one_above_it_does_not() {
    let latch = Latch::default();
    assert_eq!(
        tail().take(&[region(Some(S - 2), Some(S + 2))], pos(S + 4), &latch),
        Err(GiveWay::Below)
    );
    assert_eq!(
        tail().take(&[region(Some(S), Some(S + 2))], pos(S + 4), &latch),
        Ok(())
    );
}

/// Q-10571: only a region before the seed's batch that a recorded lost range holds whole is passed over.
#[test]
fn a_pass_drops_the_recorded_regions_before_its_first_batch_and_no_other_event() {
    let range = |file_id, offset, length| kvik_log::manifest::LostRange {
        positions: None,
        identity: (0, 1),
        first: (0, 1),
        last: (0, 2),
        file_id,
        offset,
        length,
        cause: kvik_log::manifest::LossCause::Corruption,
        boot_id: [0; 16],
        id_floor: 0,
        time_before: None,
        time_after: None,
        extends: false,
        stamp: None,
    };
    let void = ReadEvent::Void {
        above: pos(S + 1),
        cause: VoidCause::Recovery { entry: pos(S + 3) },
    };
    let held = region(Some(S - 4), Some(S - 2));
    let passed = |recorded: &[kvik_log::manifest::LostRange], events: &[ReadEvent]| {
        let mut events = events.to_vec();
        pass_recorded(&mut events, recorded);
        events.len()
    };
    let one = std::slice::from_ref(&held);
    assert_eq!(
        passed(&[range(1, 64, 64)], &[held.clone(), held.clone()]),
        0
    );
    assert_eq!(passed(&[], one), 1, "not recorded");
    assert_eq!(passed(&[range(2, 64, 64)], one), 1, "another segment");
    assert_eq!(passed(&[range(1, 65, 64)], one), 1, "starts inside");
    assert_eq!(passed(&[range(1, 64, 63)], one), 1, "ends inside");
    assert_eq!(
        passed(
            &[range(1, 64, 64)],
            &[held.clone(), void.clone(), held.clone()]
        ),
        2,
        "one after another event stays"
    );
    assert_eq!(passed(&[range(1, 64, 64)], &[void, held]), 2);
}
