//! A reader that opened the damaged file before its copy was swapped in does not mark the repaired one (Q-11994).

use super::*;
use crate::durable::repair_copy::fake::Between;
use crate::read::View;
use crate::time::TimeRange;

#[test]
fn a_read_that_held_the_old_file_does_not_mark_the_repaired_one() {
    let (r, f, plain) = copy_store_with("second-read", false);
    let fs = Between::new(r.fs.clone());
    let source = Fake::new(plain.clone());
    let w = open_on(&r, Arc::new(fs.clone()), &source);
    let key = (f.generation, f.file_id);
    let (at, swapper) = (n_path(&r, &f), Arc::downgrade(&w));
    let repair = move || {
        let w = swapper.upgrade().unwrap();
        w.latch.mark_damaged(key, "another read failed".into());
        assert!(matches!(swap(&w), CopyStep::Swapped { .. }));
    };
    fs.at_open(at, 0, repair);
    let all = TimeRange {
        from: Timestamp(i64::MIN),
        to: Timestamp(i64::MAX),
    };
    let reader = w.reader().unwrap();
    let read = |id| -> Result<usize, String> {
        let it = crate::durable::facts(reader.clone(), SeriesId(id), all, View::Current);
        let it = it.map_err(|e| e.to_string())?;
        it.map(|f| f.map(|_| 1).map_err(|e| e.to_string())).sum()
    };
    let met = (0..8).filter_map(|id| read(id).err());
    let met: Vec<_> = met.filter(|e| e != "unknown series").collect();
    assert!(fs.ran());
    assert_eq!(met.len(), 1, "the old bytes are an error: {met:?}");
    assert_eq!(w.latch.damage(key), None);
    assert_eq!(step(&w), CopyStep::Idle);
    assert_eq!(source.fetches.load(AtomicOrdering::SeqCst), 1);
    assert_eq!(r.fs.read(&n_path(&r, &f)), Some(plain));
    w.shutdown().unwrap();
}
