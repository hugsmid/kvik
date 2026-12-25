//! A sealed segment damaged before any record listed it stops the listing of all behind it (Q-13026): the store says
//! so, and the queue counts what waits.

use super::*;

const DAMAGED: usize = 2;

fn public(on: bool) -> impl Fn(StoreConfig) -> StoreConfig {
    move |mut c| {
        c.chunk_job = false;
        c.compaction(CompactionConfig::default().enabled(on))
    }
}

/// Waits until every position committed at the call is sealed; with compaction off none is listed, which
/// [`Rig::seal`] waits for. The log seals on real time, so the last batch may be sealed before the call, and no
/// further seal then comes (Q-9010).
fn seal_now(r: &Rig, s: &Store) {
    let target = w(s).log().as_ref().unwrap().stats().durable;
    r.clock.advance(Duration::from_secs(1));
    until(
        "the positions committed at the call were never sealed",
        || {
            s.tick().unwrap();
            r.sealed_through(SRC, target)
        },
    );
}

/// The `file_id` of each sealed segment on disk, ascending.
fn sealed(r: &Rig) -> Vec<u64> {
    let mut ids: Vec<u64> =
        r.fs.read_dir(&Path::new(SRC).join(LOG_DIR))
            .unwrap()
            .iter()
            .filter_map(|e| SegmentName::parse(&e.name))
            .filter(|n| n.sealed)
            .map(|n| n.file_id)
            .collect();
    ids.sort_unstable();
    ids
}

fn flip(r: &Rig, file_id: u64) {
    let name = SegmentName {
        generation: 0,
        file_id,
        sealed: true,
    };
    let path = Path::new(SRC).join(LOG_DIR).join(name.to_string());
    let f = r.fs.open(&path, OpenMode::ReadWrite).unwrap();
    let mut b = [0u8; 1];
    let at = f.len().unwrap() / 2;
    f.read_at(&mut b, at).unwrap();
    f.write_at(&[b[0] ^ 1], at).unwrap();
}

fn blocked(s: &Store) -> Vec<(u64, u64)> {
    let reasons = match s.health() {
        crate::Health::Degraded { reasons } => reasons,
        crate::Health::Ok => Vec::new(),
        h => panic!("{h:?}"),
    };
    reasons
        .iter()
        .filter_map(|r| match r {
            Reason::ListingBlocked { file_id, waiting } => Some((*file_id, *waiting)),
            _ => None,
        })
        .collect()
}

/// Eight segments of `per` facts sealed with compaction off, then three starts with it on and a bucket attached.
fn history(per: i64, harm: bool) {
    let r = Rig::new();
    let s = open_with(&r, public(false));
    let a = block_on(s.define_series(gauge("site/a/power"))).unwrap();
    for i in 0..8 * per {
        emit(&s, a, i, i as f64);
        if (i + 1) % per == 0 {
            seal_now(&r, &s);
        }
    }
    shut(s);
    let harmed = harm.then(|| sealed(&r)[DAMAGED]);
    if let Some(id) = harmed {
        flip(&r, id);
    }
    let sink = Arc::new(MemSink::new());
    for start in 0..3 {
        let s = open_with(&r, public(true));
        attach(&s, sink.clone()).unwrap();
        for i in 0..3 {
            emit(&s, a, 1_000 + 10 * start + i, i as f64);
            seal_now(&r, &s);
        }
        let Some(id) = harmed else {
            until("the queue never emptied", || {
                assert_eq!(blocked(&s), []);
                all_copied(&s) && s.stats().backup.queued_files == 0
            });
            shut(s);
            continue;
        };
        let above = || sealed(&r).iter().filter(|f| **f > id).count() as u64;
        until("the blocking segment was never named", || {
            blocked(&s) == [(id, above())]
        });
        crate::durable::reasons::tests::agree(w(&s));
        until("the queue never held what waits", || {
            all_copied(&s) && s.stats().backup.queued_files == above() + 1
        });
        let b = s.stats().backup;
        assert!(b.queued_files > 0 && b.queued_bytes > 0, "{b:?}");
        let bytes: u64 = sealed(&r)
            .iter()
            .filter(|f| **f >= id)
            .map(|f| {
                crate::durable::manifest::listing::sealed_lens(&r.fs, &Path::new(SRC).join(LOG_DIR))
                    [f]
            })
            .sum();
        assert_eq!(b.queued_bytes, bytes);
        shut(s);
    }
}

#[test]
fn a_damaged_unlisted_segment_is_named_and_everything_behind_it_is_counted_as_queued() {
    history(1, true);
    history(20, true);
}

#[test]
fn undamaged_segments_sealed_before_compaction_was_on_are_all_copied_and_nothing_is_named() {
    history(1, false);
}
