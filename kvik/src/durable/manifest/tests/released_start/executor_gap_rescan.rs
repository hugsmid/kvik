//! Spec §7 step 3 over a gap segment compacted but not released: its loss's own record corrupt (Q-10030).

use super::executor::{appender, drive, everything, later, present, releaser};
use super::executor_recovery_loss::{on17, open_segment, seal_and_release_as};
use super::*;
use crate::config::ReaderConfig;
use crate::durable::release_executor::Did;
use crate::store::Reader;
use kvik_files::release::{Held, open_log_loss};

fn losses(r: &Rig) -> Vec<String> {
    Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone()))
        .unwrap()
        .losses()
        .iter()
        .map(|l| format!("{:?} {:?} {:?}", l.identity, l.first, l.last))
        .collect()
}

/// Compacts the gap segment over its loss, leaves it held `LossOpen`, then corrupts the loss's `0x23` record.
/// Returns the rows, the readers' losses and the open loss before the corruption.
fn corrupt_the_loss_of_a_compacted_held_segment(name: &str) -> (Rig, FileDescription, Before) {
    let r = on17(name);
    let (_, did, d, id) = seal_and_release_as(&r, true);
    let before = Before {
        id,
        rows: everything(&r, id),
        lost: losses(&r),
        open: open_log_loss(appender(&r).catalogue(), d.file_id, d.range.unwrap()),
        logged: logged(&r),
    };
    assert!(
        matches!(did.last(), Some(Did::Held(Held::LossOpen(_)))),
        "{did:?}"
    );
    corrupt_the_loss_record(&r);
    (r, d, before)
}

fn corrupt_the_loss_record(r: &Rig) {
    let store_id = descriptor_id_of(r);
    let image = read_image(&manifest_bytes(&r.fs, &r.dir), &store_id).unwrap();
    let i = image
        .records
        .iter()
        .rposition(|p| matches!(p.record.body, Body::LostRange(_)))
        .unwrap();
    r.fs.poke(
        &r.dir.join(MANIFEST),
        image.records[i].offset as usize + 20,
        b"\xff\xff",
    );
}

struct Before {
    id: SeriesId,
    rows: Vec<String>,
    lost: Vec<String>,
    open: Option<kvik_log::manifest::RecordPosition>,
    logged: Vec<String>,
}

/// The log-scoped losses, by what the scan restates (not the boot id, the id floor or the stamp), and whether a
/// commit time after each is known: a loss first found as a tail had no batch after it.
fn logged(r: &Rig) -> Vec<String> {
    appender(r)
        .catalogue()
        .losses()
        .filter_map(|l| l.log.as_ref())
        .map(|x| {
            format!(
                "{:?} {:?} {:?} {} {} {} {:?} {:?}",
                x.identity, x.first, x.last, x.file_id, x.offset, x.length, x.cause, x.time_before,
            )
        })
        .collect()
}

#[test]
fn a_rebuild_records_the_loss_of_a_compacted_unreleased_gap_segment_again_q10030() {
    let (r, d, before) = corrupt_the_loss_of_a_compacted_held_segment("gap-rescan");
    assert!(before.open.is_some());
    let w = Writer::open(&r.config).unwrap();
    w.shutdown().unwrap();
    let mut a = appender(&r);
    let open = open_log_loss(a.catalogue(), d.file_id, d.range.unwrap());
    assert!(open.is_some(), "the loss is open in the manifest again");
    assert_eq!(open, before.open, "recorded under its first position");
    assert_eq!(logged(&r), before.logged);
    assert!(
        a.catalogue()
            .losses()
            .filter_map(|l| l.log.as_ref())
            .all(|x| x.time_after > x.time_before),
        "the commit time of the batch after the gap"
    );
    assert_eq!(everything(&r, before.id), before.rows);
    assert_eq!(losses(&r), before.lost);
    let did = drive(&mut releaser(), &mut a, &r, &later(&r));
    assert!(matches!(did.last(), Some(Did::Held(_))), "{did:?}");
    assert!(present(&r, &d));
}

/// Once the copy sources answer that they hold none, the rebuild is final: the segment must still be held.
#[test]
fn a_final_rebuild_over_the_corrupt_loss_of_a_compacted_gap_segment_still_holds_its_release_q10030()
{
    let (r, d, _) = corrupt_the_loss_of_a_compacted_held_segment("gap-rescan-final");
    Writer::open(&r.config).unwrap().shutdown().unwrap();
    let mut a = appender(&r);
    for gap in a.pending().to_vec() {
        kvik_files::rebuild::resolve(
            &mut a,
            gap,
            &kvik_files::rebuild::Answer::HoldsNone,
            &kvik_files::rebuild::Answer::HoldsNone,
        )
        .unwrap();
    }
    assert!(!a.holds());
    let did = drive(&mut releaser(), &mut a, &r, &later(&r));
    assert!(
        matches!(did.last(), Some(Did::Held(Held::LossOpen(_)))),
        "{did:?}"
    );
    assert!(present(&r, &d));
}

/// The scan of a sealed segment takes the log start's gaps: positions a recovery entry voids come back as a
/// truncated tail.
#[test]
fn the_sealed_segment_scan_finds_the_positions_a_recovery_entry_voids() {
    let (r, w, id) = sealed_store("sealed-scan-entry", 0);
    emit(&w, id, 10, "A");
    emit(&w, id, 11, "B");
    let after = w.log().as_ref().unwrap().stats().durable.sequence - 2;
    let voids = kvik_log::entries::Recovery {
        after,
        stamp: None,
        boot_id: [0; 16],
        tail_bytes: 0,
        readable_commits: 0,
        mark_state: kvik_log::entries::MarkState::Readable,
        id_floor: 0,
        consumers: Vec::new(),
    };
    let entry = kvik_log::entries::Entry::Recovery(voids);
    let pending = w
        .log()
        .as_ref()
        .unwrap()
        .submit(vec![entry.into()])
        .unwrap();
    until("the entry durable", || {
        r.clock.advance(Duration::from_millis(100));
        w.log().as_ref().unwrap().stats().durable.sequence > after + 2
    });
    pending.wait().unwrap();
    r.clock.advance(SEAL + Duration::from_secs(1));
    emit(&w, id, 12, "C");
    until("a segment sealed", || {
        r.clock.advance(Duration::from_millis(100));
        w.log().as_ref().unwrap().stats().sealed_segments > 0
    });
    let store_id = w.store_id;
    w.shutdown().unwrap();
    let files = super::super::super::local_scan::scan(&r.fs, &r.dir, store_id).unwrap();
    let found: Vec<_> =
        super::super::super::sealed_losses::sealed_losses(&r.fs, &r.dir, store_id, &files)
            .unwrap()
            .into_iter()
            .map(|l| (l.first, l.last, l.cause))
            .collect();
    assert_eq!(
        found,
        [(
            (0, after + 1),
            (0, after + 2),
            Some(kvik_log::manifest::LossCause::TruncatedTail)
        )]
    );
}

/// Writes on through two seals, so the segment holding a loss and the one after it are both sealed, then appends a
/// record after the loss's so that its corruption is not a torn tail.
fn seal_twice(r: &Rig) {
    let w = Writer::open(&r.config).unwrap();
    let id = define(&w);
    for k in 0..2 {
        r.clock.advance(SEAL + Duration::from_secs(1));
        emit(&w, id, 100 + 10 * k as i64, "C");
        emit(&w, id, 101 + 10 * k as i64, "D");
        until("a segment sealed", || {
            r.clock.advance(Duration::from_millis(100));
            w.log().as_ref().unwrap().stats().sealed_segments > k
        });
    }
    w.shutdown().unwrap();
    appender(r).append(Body::Empty, 20).unwrap();
}

/// A store whose second segment's first batch was corrupt at a power loss, both segments then sealed: the loss is
/// below the sealed segment's first kept batch.
fn a_loss_at_a_sealed_segments_head(name: &str) -> Rig {
    a_loss_at_a_sealed_segments_head_at(name).0
}

/// The rig and the sequence of the batch it corrupted: which batch opens the new segment depends on when the seal
/// lands against the emits, so tests read it rather than fix it.
fn a_loss_at_a_sealed_segments_head_at(name: &str) -> (Rig, u64) {
    super::super::super::super::LOG_ON_ENV_CLOCK.set(true);
    listing::LISTS.set(false);
    let mut r = rig(name, true);
    let w = Writer::open(&r.config).unwrap();
    let id = define(&w);
    emit(&w, id, 0, "A");
    r.clock.advance(SEAL + Duration::from_secs(1));
    emit(&w, id, 1, "B");
    until("a segment sealed", || {
        r.clock.advance(Duration::from_millis(100));
        w.log().as_ref().unwrap().stats().sealed_segments > 0
    });
    emit(&w, id, 2, "C");
    emit(&w, id, 3, "D");
    let top = w.log().as_ref().unwrap().stats().durable.sequence;
    until("the mark past D", || {
        r.clock.advance(Duration::from_millis(100));
        synced(&w).1 >= top
    });
    let p = open_segment(&r);
    let n = SegmentName::parse(p.file_name().unwrap().to_str().unwrap()).unwrap();
    let id = SegmentIdentity {
        store_id: w.store_id,
        file_id: n.file_id,
        generation: n.generation,
    };
    let b = r.fs.read_durable(&p).unwrap();
    let scanned = kvik_log::scan::scan(&b, &id, kvik_log::scan::ScanLimit::End).unwrap();
    let lost = scanned.batches[0].commit.first_sequence;
    let end = scanned.batches[0].end() as usize;
    r.fs.poke(&p, end - 8, &[!b[end - 8]]);
    r.power_loss();
    drop(w);
    seal_twice(&r);
    (r, lost)
}

/// The log-scoped losses without where their bytes lie.
fn spans(r: &Rig) -> Vec<String> {
    appender(r)
        .catalogue()
        .losses()
        .filter_map(|l| l.log.as_ref())
        .map(|x| {
            format!(
                "{:?} {:?} {:?} {:?} {:?}",
                x.identity, x.first, x.last, x.cause, x.time_before
            )
        })
        .collect()
}

#[test]
fn a_rebuild_records_a_loss_below_a_sealed_segments_first_kept_batch_again_q10650() {
    let r = a_loss_at_a_sealed_segments_head("head-rescan");
    let before = logged(&r);
    assert_eq!(before.len(), 1, "{before:?}");
    corrupt_the_loss_record(&r);
    Writer::open(&r.config).unwrap().shutdown().unwrap();
    assert_eq!(logged(&r), before);
}

/// The loss was first recorded as the tail below the mark; the walk finds it below the next segment's base, so only
/// its place differs (Q-10880).
#[test]
fn a_rebuild_records_a_loss_after_a_sealed_segments_last_kept_batch_again_q10650() {
    let r = on17("tail-rescan");
    seal_twice(&r);
    let before = spans(&r);
    assert_eq!(before.len(), 1, "{before:?}");
    corrupt_the_loss_record(&r);
    Writer::open(&r.config).unwrap().shutdown().unwrap();
    assert_eq!(spans(&r), before);
}

fn found_in_sealed(r: &Rig, place: Option<kvik_files::rebuild::Place>) -> Vec<String> {
    let store_id = descriptor_id_of(r);
    let mut files = super::super::super::local_scan::scan(&r.fs, &r.dir, store_id).unwrap();
    for f in files.iter_mut() {
        f.place = place.unwrap_or(f.place);
    }
    super::super::super::sealed_losses::sealed_losses(&r.fs, &r.dir, store_id, &files)
        .unwrap()
        .iter()
        .map(|l| format!("{:?} {:?} {}", l.first, l.last, l.file_id))
        .collect()
}

#[test]
fn the_sealed_segment_scan_reads_hot_segments_only_q10651() {
    let (r, lost) = a_loss_at_a_sealed_segments_head_at("sealed-scan-hot");
    let at = format!("(0, {lost})");
    assert_eq!(found_in_sealed(&r, None), [format!("{at} {at} 2")]);
    let quarantined = Some(kvik_files::rebuild::Place::Quarantine);
    assert_eq!(found_in_sealed(&r, quarantined), Vec::<String>::new());
}

/// With the middle segment under `quarantine/`, its positions are not the walk's to call lost.
#[test]
fn a_segment_named_between_two_hot_sealed_ones_stops_the_walk_carrying_across_q10880() {
    let r = a_loss_at_a_sealed_segments_head("sealed-scan-gapless");
    let names = sealed_names(&r);
    assert_eq!(names.len(), 3, "{names:?}");
    let q = r.dir.join(super::super::super::local_scan::QUARANTINE_DIR);
    r.fs.create_dir_all(&q).unwrap();
    let middle = names[1].to_string();
    r.fs.rename(&r.dir.join(LOG_DIR).join(&middle), &q.join(&middle))
        .unwrap();
    assert_eq!(found_in_sealed(&r, None), Vec::<String>::new());
}

/// A segment whose scan is refused after the local scan listed it (here, its header now names another store) holds
/// positions the walk cannot read; its name stops the walk carrying across it.
#[test]
fn a_segment_whose_scan_is_refused_stops_the_walk_carrying_across_q10880() {
    let r = a_loss_at_a_sealed_segments_head("sealed-scan-refused");
    let store_id = descriptor_id_of(&r);
    let mut files = super::super::super::local_scan::scan(&r.fs, &r.dir, store_id).unwrap();
    files.sort_by_key(|f| f.description.file_id);
    assert_eq!(files.len(), 3);
    let middle = SegmentName {
        generation: files[1].description.generation,
        file_id: files[1].description.file_id,
        sealed: true,
    };
    let p = r.dir.join(LOG_DIR).join(middle.to_string());
    let b = r.fs.read(&p).unwrap();
    let mut h = kvik_log::header::FileHeader::decode(&b).unwrap();
    h.store_id = [0xee; 16];
    r.fs.poke(&p, 0, &h.encode());
    let found =
        super::super::super::sealed_losses::sealed_losses(&r.fs, &r.dir, store_id, &files).unwrap();
    assert!(found.is_empty(), "{found:?}");
}
