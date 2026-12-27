//! Stores with two losses of one run whose ranges meet, each file under its own first position, as a store wrote them
//! before a file took the identity of the loss it meets (Q-13109).

use super::*;
use crate::env::{Fs as _, OpenMode};

/// The clock when the stores stopped; `old_store/README.md` says how they were made.
const WALL: Timestamp = Timestamp(1_767_679_209_766_000_000);
const QUARTER: i64 = DAY.as_nanos() as i64 / 4;
const LOWER_FILE: u64 = 0x100_0040_0000;
const UPPER_FILE: u64 = 0x100_0040_0001;

/// Each store and its files in the order they were lost.
const STORES: [(&[u8], [u64; 2]); 2] = [
    (
        include_bytes!("old_store/upper_first.bin"),
        [UPPER_FILE, LOWER_FILE],
    ),
    (
        include_bytes!("old_store/lower_first.bin"),
        [LOWER_FILE, UPPER_FILE],
    ),
];

fn unpack(mut pack: &[u8]) -> MemFs {
    let fs = MemFs::new();
    let dir = Path::new(DIR);
    fn take<'a>(pack: &mut &'a [u8], n: usize) -> &'a [u8] {
        let (a, rest) = pack.split_at(n);
        *pack = rest;
        a
    }
    while !pack.is_empty() {
        let mut take = |n| take(&mut pack, n);
        let n = u32::from_le_bytes(take(4).try_into().unwrap()) as usize;
        let path = dir.join(std::str::from_utf8(take(n)).unwrap());
        let len = u64::from_le_bytes(take(8).try_into().unwrap());
        let n = u64::from_le_bytes(take(8).try_into().unwrap()) as usize;
        fs.create_dir_all(path.parent().unwrap()).unwrap();
        fs.open(&path, OpenMode::CreateNew).unwrap();
        fs.poke(&path, len as usize - 1, &[0]);
        fs.poke(&path, 0, take(n));
    }
    fs
}

fn open(pack: &[u8]) -> (Arc<Writer>, ManualClock, StoreConfig) {
    let clock = ManualClock::new(WALL);
    let config = base::config(&unpack(pack), &clock, quiet());
    (base::open(&config), clock, config)
}

fn at(sequence: u64) -> Position {
    Position::new(0, sequence)
}

/// What a build before the change read, but for the identity each finding names.
#[test]
fn a_store_with_a_loss_under_two_identities_reads_as_it_did() {
    for (pack, order) in STORES {
        let (w, ..) = open(pack);
        for _ in 0..2 {
            let losses = w.losses();
            let [l] = &losses[..] else {
                panic!("one loss: {losses:?}");
            };
            assert_eq!((l.identity, &l.absorbed[..]), (at(13), &[at(14)][..]));
            assert_eq!((l.first, l.last), (Some(at(13)), Some(at(18))));
            assert_eq!((l.file_id, l.bytes), (Some(LOWER_FILE), 848));
            assert!(l.recorded && !l.acknowledged);
            // From the second file's record, a quarter day before the stop.
            let until = Timestamp(WALL.0 + 3 * QUARTER);
            assert_eq!(l.state, Some(LossState::AwaitingResend { until }));
            let every = lock(&w.acks).every_corruption();
            let found: Vec<_> = every
                .iter()
                .map(|(c, seen)| match c.id {
                    CorruptionId::File { file_id, .. } => {
                        (file_id, c.found_at.0, c.repaired, *seen)
                    }
                    _ => panic!("{c:?}"),
                })
                .collect();
            let mut want = [
                (order[0], WALL.0 - 2 * QUARTER, false, false),
                (order[1], WALL.0 - QUARTER, false, false),
            ];
            want.sort();
            assert_eq!(found, want);
            for file_id in order {
                let file = CompactedFile {
                    generation: 0,
                    file_id,
                };
                let call = RecordLost {
                    file,
                    accept_unreadable: false,
                    abandon_sources: false,
                };
                // The base answered `OutcomeUnknown` for the file of the absorbed identity.
                let again = w.record_file_lost(call).unwrap();
                assert_eq!(&again.report, l);
            }
            assert!(every.iter().all(|(c, _)| c.loss == Some(l.identity)));
        }
        w.shutdown().unwrap();
    }
}

#[test]
fn a_loss_under_two_identities_closes_by_one_record_each() {
    for (pack, _) in STORES {
        let (w, clock, config) = open(pack);
        // An absorbed identity ends nothing (Q-13713).
        w.repair_done(at(14)).unwrap();
        assert!(matches!(
            w.losses()[0].state,
            Some(LossState::AwaitingResend { .. })
        ));
        clock.advance(DAY);
        assert_eq!(w.drive_repair(), 2);
        w.shutdown().unwrap();
        let w = base::open(&config);
        assert_eq!(
            w.losses()[0].state,
            Some(LossState::Closed(Closed::ResendEnded))
        );
        w.shutdown().unwrap();
    }
}
