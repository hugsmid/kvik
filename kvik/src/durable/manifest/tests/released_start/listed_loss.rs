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

/// Three listed segments, the middle one's first batch damaged and recorded lost by a run, then two empty records;
/// with that segment's path and its bytes before the damage.
fn recorded(name: &str) -> (Rig, SeriesId, LostRange, (std::path::PathBuf, Vec<u8>)) {
    let (mut r, w, id) = sealed_store(name, 3);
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
        let (r, id, before, (path, whole)) = recorded(&format!("listed-loss-{own}"));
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
            assert!(matches!(e, Some(OpenError::Corrupt { .. })), "{own}: {e:?}");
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
