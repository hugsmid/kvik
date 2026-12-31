//! A lost segment above one whose trailer ends past the positions the log went on from (Q-13892).

use std::time::Duration;

use super::*;
use crate::reader::tests::parts_and_lookup::store_of;
use crate::store::StoreDir;
use crate::writer::LogWriter;

/// Three segments whose second, listed and gone, held fewer positions than the first one's trailer has above it: the
/// first is a longer log's.
fn built() -> (Arc<MemFs>, Vec<SegmentName>, Spans) {
    let (fs, all, spans) = stopped();
    let (longer, log) = store_of(300, 40 << 10);
    log.shutdown().unwrap();
    let path = segment_path(all[0]);
    fs.poke(&path, 0, &longer.read(&path).unwrap());
    list_sealed(&fs, &all);
    fs.remove_file(&segment_path(all[1])).unwrap();
    (fs, all, spans)
}

/// The present answer: complete, although the manifest lists the segment that is gone.
#[test]
fn a_segment_gone_above_a_voided_tail_is_not_missed_in_a_shape_no_start_leaves() {
    let (fs, all, spans) = built();
    let mut r = reader(&fs, 96);
    let last = r.in_force_through(all[0]).unwrap().unwrap();
    assert!(last > spans[&all[1].file_id].1);
    assert!(complete(&mut r));
    assert!(holes(&r.refresh().unwrap().events).is_empty());
}

/// Why no start leaves it: whatever mark is found, the log goes on above every sealed segment's trailer.
#[test]
fn a_start_goes_on_above_the_trailers_of_all_sealed_segments_whatever_the_mark() {
    let mark = Path::new("s")
        .join(crate::store::LOG_DIR)
        .join(crate::store::MARK);
    for (boot, at) in [([2; 16], 0), ([2; 16], 3), ([3; 16], 0), ([3; 16], 3)] {
        for unsealed_kept in [false, true] {
            let (fs, all, spans) = stopped();
            let (_, m) = crate::mark::read_mark(&fs.read(&mark).unwrap(), &STORE)
                .unwrap()
                .unwrap();
            let (first, last) = spans[&all[at].file_id];
            let behind = crate::mark::MarkSlot {
                counter: m.counter + 1,
                file_id: all[at].file_id,
                last_sequence: (first + last) / 2,
                ..m
            };
            fs.poke(
                &mark,
                0,
                &crate::mark::encode_mark_file([Some(behind), None]),
            );
            for n in names(&fs) {
                if !n.sealed && !unsealed_kept {
                    fs.remove_file(&segment_path(n)).unwrap();
                }
            }
            let store = StoreDir::open(fs.clone(), Path::new("s"), None).unwrap();
            let cfg = crate::writer::WriterConfig {
                disk_critical: 0,
                disk_low_bytes: 0,
                relaxed_limits: true,
                ..Default::default()
            };
            let w = LogWriter::open(store, cfg, Some(boot), Duration::ZERO, 0).unwrap();
            let entry = w.start_report().entry.as_ref().unwrap().sequence;
            let sealed = all.last().unwrap();
            assert!(
                entry > spans[&sealed.file_id].1,
                "{boot:?} {at} {unsealed_kept}"
            );
        }
    }
}
