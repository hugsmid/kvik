use super::parts_and_lookup::{fact, names, reader, store};
use super::*;

/// The batches of segment `file_id` a refresh reads.
fn refreshed(fs: &Arc<MemFs>, file_id: u64) -> Vec<WholeBatch> {
    let events = reader(fs, 92).refresh().unwrap().events;
    let batches = events.into_iter().filter_map(|e| match e {
        ReadEvent::Batch(b) if b.file_id == file_id => Some(WholeBatch {
            file_id,
            offset: b.offset,
            first: b.first,
            last: b.last,
        }),
        _ => None,
    });
    batches.collect()
}

fn path(fs: &MemFs, file_id: u64) -> std::path::PathBuf {
    let n = names(fs).into_iter().find(|n| n.file_id == file_id);
    Path::new("s")
        .join(crate::store::LOG_DIR)
        .join(n.unwrap().to_string())
}

fn flip(fs: &MemFs, b: &WholeBatch) {
    let (path, at) = (path(fs, b.file_id), b.offset as usize + 40);
    let byte = fs.read(&path).unwrap()[at];
    fs.poke(&path, at, &[byte ^ 0xFF]);
}

/// Writes the mark anew with `change` made to it.
fn mark_behind(fs: &MemFs, change: impl FnOnce(&mut crate::mark::MarkSlot)) {
    let path = Path::new("s")
        .join(crate::store::LOG_DIR)
        .join(crate::store::MARK);
    let (_, mut m) = crate::mark::read_mark(&fs.read(&path).unwrap(), &[1; 16])
        .unwrap()
        .unwrap();
    m.counter += 1;
    change(&mut m);
    fs.poke(&path, 0, &crate::mark::encode_mark_file([Some(m), None]));
}

/// The batches of `r` that reach `a`'s first position to `z`'s last, and the regions met.
fn whole(r: &mut LogReader, a: &WholeBatch, z: &WholeBatch) -> (Vec<WholeBatch>, Vec<(u64, u64)>) {
    let regions = std::cell::RefCell::new(Vec::new());
    let met = |_, start, end| regions.borrow_mut().push((start, end));
    let got = r.whole_batches(a.file_id, a.first, z.last, &met).unwrap();
    (got, regions.into_inner())
}

#[test]
fn the_whole_batches_of_a_range_are_those_beside_a_lost_one_and_it_too_once_its_bytes_are_back() {
    let (fs, log) = store(60);
    log.shutdown().unwrap();
    let all = refreshed(&fs, 1);
    let [a, b, c] = [all[1], all[2], all[3]];
    let mut r = reader(&fs, 1);
    assert_eq!(whole(&mut r, &a, &c), (vec![a, b, c], vec![]));
    assert_eq!(whole(&mut r, &b, &b).0, [b], "none beside the range");
    flip(&fs, &b);
    let region = (b.offset, c.offset);
    assert_eq!(whole(&mut r, &a, &c), (vec![a, c], vec![region]));
    flip(&fs, &b);
    assert_eq!(
        whole(&mut r, &a, &c),
        (vec![a, b, c], vec![]),
        "scanned anew"
    );
}

#[test]
fn a_lookup_after_the_whole_batches_were_read_gives_what_a_new_readers_does() {
    let (fs, log) = store(60);
    log.shutdown().unwrap();
    let all = refreshed(&fs, 1);
    let everything = [Wanted {
        series_id: 5,
        from: i64::MIN,
        to: i64::MAX,
    }];
    let want = reader(&fs, 2)
        .lookup(&everything, &|_, _, _| false)
        .unwrap();
    let mut r = reader(&fs, 1);
    whole(&mut r, &all[0], &all[0]);
    let got = r.lookup(&everything, &|_, _, _| false).unwrap();
    assert_eq!((got.facts, got.complete), (want.facts, want.complete));
}

#[test]
fn the_whole_batches_leave_out_those_above_the_mark_and_the_positions_a_recovery_entry_voids() {
    let (fs, log) = store(3);
    let kept = refreshed(&fs, 1);
    let before = log.stats().durable.sequence;
    log.submit(vec![fact(4, 1_000, 1), fact(4, 1_001, 1)])
        .unwrap()
        .wait()
        .unwrap();
    let cut = kept[1].first.sequence;
    let entry = |after| {
        Item::from(crate::entries::Entry::Recovery(crate::entries::Recovery {
            after,
            stamp: None,
            boot_id: [0; 16],
            tail_bytes: 0,
            readable_commits: 0,
            mark_state: crate::entries::MarkState::Readable,
            id_floor: 0,
            consumers: Vec::new(),
        }))
    };
    log.submit(vec![entry(before)]).unwrap().wait().unwrap();
    let all = refreshed(&fs, 1);
    let mut r = reader(&fs, 1);
    let last = all[all.len() - 1];
    let mut want = kept.clone();
    want.push(last);
    assert_eq!(whole(&mut r, &all[0], &last).0, want, "a batch voided");
    log.submit(vec![entry(cut)]).unwrap().wait().unwrap();
    let last = *refreshed(&fs, 1).last().unwrap();
    let mut half = kept[1];
    half.last.sequence = cut;
    assert_eq!(
        whole(&mut r, &all[0], &last).0,
        [kept[0], half, last],
        "and one in part"
    );
    log.shutdown().unwrap();
    mark_behind(&fs, |m| m.last_sequence = kept[1].last.sequence);
    assert_eq!(whole(&mut reader(&fs, 3), &all[0], &last).0, kept[..2]);
}

#[test]
fn a_region_above_the_mark_is_not_met() {
    let (fs, log) = store(6);
    log.shutdown().unwrap();
    let all = refreshed(&fs, 1);
    let [a, b, c] = [all[1], all[2], all[3]];
    flip(&fs, &c);
    let region = (c.offset, all[4].offset);
    assert_eq!(whole(&mut reader(&fs, 1), &a, &b).1, [region]);
    mark_behind(&fs, |m| {
        assert_eq!(m.file_id, 1);
        m.last_sequence = b.last.sequence;
        m.offset = c.offset;
    });
    assert_eq!(whole(&mut reader(&fs, 2), &a, &b), (vec![a, b], vec![]));
}

#[test]
fn a_segment_that_is_gone_or_past_the_mark_has_no_whole_batch() {
    let (fs, log) = store(60);
    log.shutdown().unwrap();
    let all = refreshed(&fs, 1);
    let mut r = reader(&fs, 1);
    assert!(!whole(&mut r, &all[0], &all[1]).0.is_empty());
    fs.remove_file(&path(&fs, 1)).unwrap();
    assert_eq!(whole(&mut r, &all[0], &all[1]).0, []);
    let last = names(&fs).last().unwrap().file_id;
    let past = WholeBatch {
        file_id: last + 1,
        ..all[0]
    };
    assert_eq!(whole(&mut r, &past, &past).0, []);
}
