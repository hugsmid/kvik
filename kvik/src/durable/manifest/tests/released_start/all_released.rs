//! A start with no sealed segment left in the log directory (`docs/spec.md` §3 Recovery rule 2; Q-321, Q-13290).

use super::*;

/// The lost ranges the manifest records, by first and last position.
fn lost(r: &Rig, store_id: &[u8; 16]) -> Vec<(RecordPosition, RecordPosition)> {
    let read = read_manifest(&manifest_bytes(&r.fs, &r.dir), store_id).unwrap();
    read.lost_ranges().map(|l| (l.first, l.last)).collect()
}

/// The unsealed segments with bytes after the header, lowest first.
fn in_use(r: &Rig) -> Vec<PathBuf> {
    let used = |p: &PathBuf| {
        let b = r.fs.read(p).unwrap();
        b[kvik_log::header::HEADER_LEN..].iter().any(|x| *x != 0)
    };
    let open = |p: &PathBuf| p.extension().is_some_and(|e| e == "open");
    let mut v: Vec<_> = r.fs.paths().into_iter().filter(open).filter(used).collect();
    v.sort();
    v
}

/// A closed store whose three sealed segments are all released and removed, with facts above them, and the last released position.
fn all_released(name: &str) -> (Rig, [u8; 16], RecordPosition) {
    let (r, w, id) = sealed_store(name, 3);
    let gone = compact_and_release(&r, &w, 3, true);
    for k in 0..3 {
        emit(&w, id, 1_000 + k, "ABOVE");
    }
    let store_id = w.store_id;
    w.shutdown().unwrap();
    drop(w);
    unlink(&r, &gone);
    (r, store_id, gone.last().unwrap().range.unwrap().1)
}

fn restart(r: &Rig) {
    Writer::open(&r.config).unwrap().shutdown().unwrap();
}

#[test]
fn a_start_with_every_sealed_segment_released_records_no_loss() {
    let (r, store_id, _) = all_released("all-released");
    restart(&r);
    assert_eq!(lost(&r, &store_id), []);
}

#[test]
fn a_start_with_every_sealed_segment_released_and_no_residence_record_records_the_loss() {
    let got = start_after_release("all-unrecorded", 3, 3, false, 0, Duration::ZERO);
    assert_eq!(got, (1, 1));
}

#[test]
fn a_loss_at_the_head_of_the_kept_log_starts_above_the_released_prefix() {
    let (r, store_id, through) = all_released("all-released-head");
    let head = in_use(&r).remove(0);
    r.fs.poke(&head, kvik_log::header::HEADER_LEN + 40, b"XXXXXXXX");
    restart(&r);
    let got = lost(&r, &store_id);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].0, (through.0, through.1 + 1));
}
