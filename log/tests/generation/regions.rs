//! What a reader says of a damaged region in a restored store's log: whose generation its positions are, and the last
//! one in force its segment can have held (`spec.md` §3 Recovery rule 2, §8 Restore).

use std::sync::Arc;

use kvik_log::batch::SegmentIdentity;
use kvik_log::fs::MemFs;
use kvik_log::reader::{LogReader, ReadEvent, ReaderConfig};
use kvik_log::scan::{ScanLimit, scan};
use kvik_log::setaside::SetAside;
use kvik_log::writer::SystemClock;

use super::rig::*;

/// (generation, last sequence before, first sequence after, through) of each region a reader meets.
type Met = (u32, Option<u64>, Option<u64>, Option<u64>);

fn regions(r: &Rig, set_aside: SetAside) -> Vec<Met> {
    let mut cfg = ReaderConfig::new(
        dir(),
        Arc::new(r.fs.clone()),
        Arc::new(SystemClock::default()),
        Some([r.boot; 16]),
        [8; 16],
    );
    cfg.set_aside = set_aside;
    let mut reader = LogReader::open(cfg).unwrap();
    let update = reader.refresh().unwrap();
    reader.close().unwrap();
    let met = |e: &ReadEvent| match e {
        ReadEvent::Corruption {
            generation,
            region,
            through,
            ..
        } => Some((
            *generation,
            region.last_sequence_before,
            region.first_sequence_after,
            *through,
        )),
        _ => None,
    };
    update.events.iter().filter_map(met).collect()
}

fn facts(r: &mut Rig, n: i64) {
    for k in 0..n {
        r.submit(vec![fact(5, k)]);
        r.drain();
    }
}

/// Damages batch `k` of the segment of `generation`, the only one that holds a batch.
fn damage(r: &Rig, generation: u32, k: usize) {
    for (n, path) in r.segments() {
        let id = SegmentIdentity {
            store_id: STORE_ID,
            file_id: n.file_id,
            generation: n.generation,
        };
        let bytes = r.fs.read(&path).unwrap();
        if n.generation == generation
            && let Some(b) = scan(&bytes, &id, ScanLimit::End).unwrap().batches.get(k)
        {
            r.fs.poke(&path, b.offset as usize + 40, &[0xff; 8]);
        }
    }
}

#[test]
fn a_region_carries_the_generation_of_its_segment_and_the_last_position_it_can_hold() {
    let mut source = Rig::on(MemFs::new(), cfg(), None);
    source.open();
    source.submit(vec![interval_series(5)]);
    source.drain();
    facts(&mut source, 5);
    source.timed_seal();
    let files = sealed_files(&source);
    assert_eq!(files.len(), 1);
    let last = source.acked.last().unwrap().sequence;
    assert_eq!(last, 6);
    for (end, aside, through) in [
        (last, true, last),
        (last + 4, true, last),
        (4, true, 4),
        (4, false, last),
    ] {
        for (k, before, after) in [
            (0, None, Some(2)),
            (3, Some(3), Some(5)),
            (5, Some(5), None),
        ] {
            let mut r = restored_from(&files, generation_start(end), cfg());
            r.open();
            facts(&mut r, 3);
            damage(&r, 0, k);
            damage(&r, 1, 1);
            let aside = if aside {
                generation_start(end).set_aside
            } else {
                SetAside::default()
            };
            let mut want = vec![(0, before, after, Some(through))];
            // Restored positions no segment holds are of one gone whole (Q-13639).
            if end > last {
                want.push((0, Some(last), None, Some(end)));
            }
            want.push((1, Some(1), Some(3), None));
            assert_eq!(regions(&r, aside), want, "end {end}, batch {k}");
        }
    }
}
