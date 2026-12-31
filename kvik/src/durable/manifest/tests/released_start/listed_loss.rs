//! A manifest rebuild that meets a damaged, still listed segment whose loss a run recorded (Q-12745).

use super::executor::{appender, everything};
use super::*;
use crate::OpenError;
use kvik_log::manifest::{LossCause, LostRange};

fn log_losses(r: &Rig) -> Vec<LostRange> {
    let a = appender(r);
    a.catalogue()
        .losses()
        .filter_map(|l| l.log.clone())
        .collect()
}

/// Seals the open segment, the log's `k`-th, with no emission: whether one made once the seal is due joins this segment
/// or the next depends on whether the next has been created yet.
fn seal_as_is(r: &Rig, w: &Arc<Writer>, k: u64) {
    r.clock.advance(SEAL + Duration::from_secs(1));
    until("a segment sealed", || {
        r.clock.advance(Duration::from_millis(100));
        // A mark sync gives the writer a turn.
        w.log().as_ref().unwrap().sync_mark().unwrap();
        w.log().as_ref().unwrap().stats().sealed_segments > k
    });
}

/// Three listed segments, the middle one's first batch, its only one or not with `part`, damaged and recorded lost by a
/// run, then two empty records; with that segment's path and its bytes before the damage.
fn recorded(name: &str, part: bool) -> (Rig, SeriesId, LostRange, (std::path::PathBuf, Vec<u8>)) {
    let (mut r, w, id) = sealed_store(name, 0);
    for k in 0..3 {
        emit(&w, id, 10 * k as i64, &format!("SEG-{k}"));
        if part && k == 1 {
            emit(&w, id, 15, "MORE");
        }
        seal_as_is(&r, &w, k);
    }
    emit(&w, id, 30, "OPEN");
    w.shutdown().unwrap();
    drop(w);
    r.config.compaction = crate::config::CompactionConfig::default().enabled(false);
    listing::LISTS.set(true);
    let w = Writer::open(&r.config).unwrap();
    listing::LISTS.set(false);
    w.wait_scan();
    let n = &sealed_names(&r)[1];
    let d = describe(&r, w.store_id, n);
    let f = FileRef {
        kind: kind::LOG_SEGMENT,
        file_id: d.file_id,
    };
    until("the segment listed", || {
        r.clock.advance(Duration::from_millis(100));
        let image = read_image(&manifest_bytes(&r.fs, &r.dir), &w.store_id).unwrap();
        let c = Catalogue::replay(image.records.iter().map(|p| &p.record)).unwrap();
        c.file(f).is_some_and(|e| e.description.hash == d.hash)
    });
    let p = r.dir.join(LOG_DIR).join(n.to_string());
    let identity = SegmentIdentity {
        store_id: w.store_id,
        file_id: d.file_id,
        generation: d.generation,
    };
    let bytes = r.fs.read(&p).unwrap();
    let s = kvik_log::scan::scan(&bytes, &identity, kvik_log::scan::ScanLimit::End).unwrap();
    assert_eq!(s.batches.len() > 1, part);
    r.fs.poke(&p, s.batches[0].offset as usize, &[0; 16]);
    w.reader().unwrap().with(|_, _| Ok(())).unwrap();
    until("the loss recorded", || {
        r.clock.advance(Duration::from_millis(100));
        w.losses().iter().any(|l| l.recorded)
    });
    w.shutdown().unwrap();
    let mut a = appender(&r);
    a.append(Body::Empty, 20).unwrap();
    a.append(Body::Empty, 21).unwrap();
    drop(a);
    let l = log_losses(&r);
    assert_eq!(l.len(), 1, "{l:?}");
    assert_eq!(
        (l[0].file_id, l[0].cause),
        (d.file_id, LossCause::Corruption)
    );
    (r, id, l[0].clone(), (p, bytes))
}

/// Spoils the last record of the manifest that `f` picks.
fn corrupt(r: &Rig, f: impl Fn(&Body) -> bool) {
    let image = read_image(&manifest_bytes(&r.fs, &r.dir), &descriptor_id_of(r)).unwrap();
    let i = image
        .records
        .iter()
        .rposition(|p| f(&p.record.body))
        .unwrap();
    let at = image.records[i].offset as usize + 20;
    r.fs.poke(&r.dir.join(MANIFEST), at, b"\xff\xff");
}

/// The start refuses while the segment does not verify, as for a listed segment that is not local (Q-8510), so neither
/// form drops a position. The rebuild behind the refusal carries the valid `0x23`.
#[test]
fn a_rebuild_that_meets_a_damaged_listed_segment_keeps_or_restates_its_loss() {
    for own in [false, true] {
        let (r, id, before, (path, whole)) = recorded(&format!("listed-loss-{own}"), false);
        let rows = everything(&r, id);
        let last = std::cell::Cell::new(true);
        corrupt(&r, |b| match b {
            Body::LostRange(_) => own,
            Body::Empty => !own && !last.replace(false),
            _ => false,
        });
        let manifest = manifest_bytes(&r.fs, &r.dir);
        for _ in 0..2 {
            let e = Writer::open(&r.config).err();
            let Some(OpenError::CorruptBesideDamaged {
                segment,
                lost_whole,
                ..
            }) = e
            else {
                panic!("{own}: {e:?}");
            };
            assert_eq!((&segment, lost_whole), (&path, !own), "{own}");
            assert_eq!(manifest_bytes(&r.fs, &r.dir), manifest, "{own}");
        }
        if !own {
            assert_eq!(carried(&r), [before]);
            continue;
        }
        r.fs.poke(&path, 0, &whole);
        Writer::open(&r.config).unwrap().shutdown().unwrap();
        assert_eq!(log_losses(&r), [], "the whole segment lost nothing");
        assert_eq!(everything(&r, id).len(), rows.len() + 1);
    }
}

/// Each step that the refusal names opens the store with the rows it had, and it names the second only where that works.
#[test]
fn a_start_refused_beside_a_damaged_segment_names_it_and_the_steps_that_open_the_store() {
    for (part, remove) in [(true, false), (true, true), (false, false), (false, true)] {
        let what = format!("part {part}, remove {remove}");
        let (r, id, _, (path, bytes)) = recorded(&format!("steps-{part}-{remove}"), part);
        let rows = everything(&r, id).len();
        corrupt_first_empty(&r);
        let told = Writer::open(&r.config).err().unwrap().to_string();
        assert!(told.contains(&format!("{path:?}")), "{what}: {told}");
        assert_eq!(told.contains("move its file away"), !part, "{told}");
        if remove {
            r.fs.remove_file(&path).unwrap();
        } else {
            r.fs.poke(&path, 0, &bytes);
        }
        let opened = Writer::open(&r.config);
        if part && remove {
            // Nothing is left to name but the manifest.
            let e = opened.err();
            assert!(
                matches!(e, Some(OpenError::Corrupt { .. })),
                "{what}: {e:?}"
            );
            continue;
        }
        opened.unwrap().shutdown().unwrap();
        let back = usize::from(!remove);
        assert_eq!(everything(&r, id).len(), rows + back, "{what}");
        if remove {
            assert_eq!(log_losses(&r).len(), 1, "{what}: still listed");
        }
    }
}

/// Spoils the first of the two empty records of [`recorded`].
fn corrupt_first_empty(r: &Rig) {
    let last = std::cell::Cell::new(true);
    corrupt(r, |b| matches!(b, Body::Empty) && !last.replace(false));
}

/// The losses after the rebuild the start refuses, made here.
fn carried(r: &Rig) -> Vec<LostRange> {
    use super::super::super::{corrupt_start::NoContext, local_scan, sealed_losses};
    use kvik_files::rebuild::{Finality, LocalState, rebuild_manifest};
    let id = descriptor_id_of(r);
    let files = local_scan::scan(&r.fs, &r.dir, id).unwrap();
    let losses = sealed_losses::sealed_losses(&r.fs, &r.dir, id, &files).unwrap();
    assert_eq!((files.len(), losses.len()), (2, 0));
    let state = LocalState {
        files: &files,
        losses: &losses,
        lease_epoch: 0,
        mark_file_id: 0,
    };
    rebuild_manifest(&r.fs, &r.dir, id, state, &NoContext, Finality::Final, 30).unwrap();
    log_losses(r)
}

mod torn;
