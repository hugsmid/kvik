//! Each manifest record corrupted in turn (restore design B.6, I-15, I-16, I-19; Q-8510, Q-8511).

use kvik_files::rebuild::FLOOR_MARGIN;
use kvik_files::record::Body as RecordBody;
use kvik_log::mark::read_mark;
use kvik_log::store::MARK;

use super::super::released_start::{compact_and_release, descriptor_id_of, released_store, unlink};
use super::*;
use crate::config::ReaderConfig;
use crate::error::OpenError;
use crate::read::View;
use crate::store::Reader;
use crate::time::TimeRange;

pub(super) fn rows(fs: &MemFs, r: &Rig) -> Vec<String> {
    let env = config_on(fs, &r.clock, &r.dir, true).env;
    let reader = Reader::open(ReaderConfig::new(&r.dir).env(env)).unwrap();
    let all = TimeRange {
        from: Timestamp(i64::MIN),
        to: Timestamp(i64::MAX),
    };
    let mut out = Vec::new();
    for id in 1..=4 {
        if let Ok(it) = reader.facts(SeriesId(id), all, View::History) {
            out.extend(it.map(|f| format!("{id} {:?}", f.unwrap())));
        }
    }
    out
}

fn compacted_files(fs: &MemFs, dir: &Path) -> Vec<PathBuf> {
    fs.paths()
        .into_iter()
        .filter(|p| p.starts_with(dir.join("data")) && !p.to_string_lossy().ends_with(".tmp"))
        .collect()
}

fn poke_record(fs: &MemFs, dir: &Path, store_id: &[u8; 16], i: usize) {
    poke_records(fs, dir, store_id, &[i]);
}

/// Offsets are taken from the intact image: a corrupt record stops the image from reading.
pub(super) fn poke_records(fs: &MemFs, dir: &Path, store_id: &[u8; 16], idx: &[usize]) {
    let image = read_image(&manifest_bytes(fs, dir), store_id).unwrap();
    for &i in idx {
        fs.poke(
            &dir.join(MANIFEST),
            image.records[i].offset as usize + 20,
            b"\xff\xff",
        );
    }
}

/// I-15 and I-19 with the records at `idx` corrupted: the open refuses (only where `may_refuse`) with the manifest as
/// found, or every row reads as `before` (or a loss is listed and the rows are a subset), on the open and the next,
/// and an open that rebuilt removes no compacted file.
fn corrupt_and_check(
    r: &Rig,
    store_id: &[u8; 16],
    before: &[String],
    idx: &[usize],
    may_refuse: bool,
) {
    let fs = r.fs.snapshot();
    poke_records(&fs, &r.dir, store_id, idx);
    let found = manifest_bytes(&fs, &r.dir);
    let kept = compacted_files(&fs, &r.dir);
    let config = config_on(&fs, &r.clock, &r.dir, true);
    let w = match Writer::open(&config) {
        Ok(w) => w,
        Err(e) => {
            assert!(may_refuse, "records {idx:?} refused: {e}");
            assert_eq!(manifest_bytes(&fs, &r.dir), found, "records {idx:?}");
            return;
        }
    };
    let lost = !w.losses().is_empty();
    let rebuilt = rebuilt_reason(&w).is_some();
    w.shutdown().unwrap();
    drop(w);
    if rebuilt {
        for p in &kept {
            assert!(fs.read(p).is_some(), "records {idx:?}: {p:?} removed");
        }
    }
    for open in 0..2 {
        let now = rows(&fs, r);
        if lost {
            assert!(
                now.iter().all(|x| before.contains(x)),
                "records {idx:?} open {open}"
            );
        } else {
            assert_eq!(now, before, "records {idx:?} open {open}");
        }
        if open == 0 {
            Writer::open(&config).unwrap().shutdown().unwrap();
        }
    }
}

pub(super) fn record_bodies(r: &Rig, store_id: &[u8; 16]) -> Vec<RecordBody> {
    read_image(&manifest_bytes(&r.fs, &r.dir), store_id)
        .unwrap()
        .records
        .into_iter()
        .map(|p| p.record.body)
        .collect()
}

/// [`corrupt_and_check`] over every record of `r` in turn; a refusal is allowed only where `refusable`.
pub(super) fn sweep(r: &Rig, store_id: [u8; 16], refusable: fn(&RecordBody) -> bool) {
    let before = rows(&r.fs, r);
    assert!(!before.is_empty());
    for (i, body) in record_bodies(r, &store_id).iter().enumerate() {
        corrupt_and_check(r, &store_id, &before, &[i], refusable(body));
    }
}

/// [`corrupt_and_check`] over every pair of records of `r` (Q-8640); a refusal is allowed only where `may_refuse`.
fn pair_sweep(r: &Rig, store_id: [u8; 16], may_refuse: bool) {
    let before = rows(&r.fs, r);
    let n = record_bodies(r, &store_id).len();
    for i in 0..n {
        for j in i + 1..n {
            corrupt_and_check(r, &store_id, &before, &[i, j], may_refuse);
        }
    }
}

pub(super) fn position_of(r: &Rig, store_id: &[u8; 16], f: fn(&RecordBody) -> bool) -> usize {
    record_bodies(r, store_id).iter().position(f).unwrap()
}

fn is_residence(b: &RecordBody) -> bool {
    matches!(b, RecordBody::Other { .. })
}

fn assert_pair_refuses(name: &str, a: fn(&RecordBody) -> bool, b: fn(&RecordBody) -> bool) {
    let r = released_store(name);
    let store_id = descriptor_id_of(&r);
    let (i, j) = (position_of(&r, &store_id, a), position_of(&r, &store_id, b));
    poke_records(&r.fs, &r.dir, &store_id, &[i, j]);
    let found = manifest_bytes(&r.fs, &r.dir);
    assert!(matches!(
        Writer::open(&r.config),
        Err(OpenError::Corrupt { .. })
    ));
    assert_eq!(manifest_bytes(&r.fs, &r.dir), found);
}

#[test]
fn corrupt_sealed_and_publish_records_over_a_released_prefix_refuse_the_open() {
    assert_pair_refuses(
        "r1-sealed-publish",
        |b| matches!(b, RecordBody::Sealed(_)),
        |b| matches!(b, RecordBody::Publish(_)),
    );
}

#[test]
fn corrupt_publish_and_residence_records_over_a_released_prefix_refuse_the_open() {
    assert_pair_refuses(
        "r1-publish-residence",
        |b| matches!(b, RecordBody::Publish(_)),
        is_residence,
    );
}

#[test]
fn every_pair_of_records_of_a_released_store_corrupted_answers_every_row_or_refuses() {
    let r = released_store("pairs-released");
    let store_id = descriptor_id_of(&r);
    pair_sweep(&r, store_id, true);
}

#[test]
fn every_pair_of_records_of_a_store_with_an_unnamed_run_corrupted_answers_every_row_or_refuses() {
    let (r, store_id, _) = unnamed_run_store_intact("pairs-unnamed");
    pair_sweep(&r, store_id, true);
}

#[test]
fn every_pair_of_records_of_a_store_compacted_with_its_inputs_local_corrupted_answers_every_row_or_refuses()
 {
    let (r, w, id) = sealed_store("pairs-local", 3);
    compact_and_release(&r, &w, 2, false);
    emit(&w, id, 1_000, "ABOVE");
    let store_id = w.store_id;
    w.shutdown().unwrap();
    drop(w);
    pair_sweep(&r, store_id, true);
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig {
        failure_persistence: None,
        ..proptest::prelude::ProptestConfig::default()
    })]

    /// B.6, I-15: one or two corrupt records over a generated store whose prefix may be compacted and released.
    #[test]
    fn one_or_two_corrupt_records_over_a_generated_store_answer_every_row_list_a_loss_or_refuse(
        n in 2usize..=4,
        compacted in 1usize..=3,
        released in proptest::bool::ANY,
        a in proptest::prelude::any::<proptest::sample::Index>(),
        b in proptest::option::of(proptest::prelude::any::<proptest::sample::Index>()),
    ) {
        let (r, w, id) = sealed_store("b6-property", n);
        let gone = compact_and_release(&r, &w, compacted.min(n - 1), released);
        emit(&w, id, 1_000, "ABOVE");
        let store_id = w.store_id;
        w.shutdown().unwrap();
        drop(w);
        if released {
            unlink(&r, &gone);
        }
        let before = rows(&r.fs, &r);
        let len = record_bodies(&r, &store_id).len();
        let mut idx = vec![a.index(len)];
        if let Some(b) = b {
            let j = b.index(len);
            if j != idx[0] {
                idx.push(j);
            }
        }
        corrupt_and_check(&r, &store_id, &before, &idx, true);
    }
}

#[test]
fn a_corrupt_sealed_record_over_a_released_prefix_refuses_the_open_and_leaves_the_manifest() {
    let r = released_store("b1");
    let store_id = descriptor_id_of(&r);
    let image = read_image(&manifest_bytes(&r.fs, &r.dir), &store_id).unwrap();
    let i = image
        .records
        .iter()
        .position(|p| matches!(p.record.body, RecordBody::Sealed(_)))
        .unwrap();
    poke_record(&r.fs, &r.dir, &store_id, i);
    let found = manifest_bytes(&r.fs, &r.dir);
    assert!(matches!(
        Writer::open(&r.config),
        Err(OpenError::Corrupt { .. })
    ));
    assert_eq!(manifest_bytes(&r.fs, &r.dir), found);
}

#[test]
fn every_record_of_a_released_store_corrupted_in_turn_answers_every_row_or_refuses() {
    let r = released_store("sweep-released");
    let store_id = descriptor_id_of(&r);
    sweep(&r, store_id, |b| {
        matches!(b, RecordBody::Sealed(_) | RecordBody::Publish(_))
    });
}

#[test]
fn every_record_of_a_store_with_an_unnamed_run_corrupted_in_turn_answers_every_row_or_refuses() {
    let (r, store_id, _) = unnamed_run_store_intact("sweep-unnamed");
    sweep(&r, store_id, |_| false);
}

#[test]
fn the_rebuild_floor_for_log_segments_is_above_the_marks_segment() {
    let (r, store_id, _) = unnamed_run_store("mark-floor");
    let mark = r.fs.read(&r.dir.join(LOG_DIR).join(MARK)).unwrap();
    let marked = read_mark(&mark, &store_id).unwrap().unwrap().1.file_id;
    let top = sealed_names(&r).last().unwrap().file_id;
    assert!(marked > top, "the mark names the open segment");
    rebuild_if_corrupt(&r.fs, &r.dir, store_id, 1)
        .unwrap()
        .unwrap();
    let image = read_image(&manifest_bytes(&r.fs, &r.dir), &store_id).unwrap();
    let floor = image
        .records()
        .find_map(|rec| match &rec.body {
            RecordBody::Rebuild(b) => b
                .floors
                .iter()
                .find(|(k, _)| *k == kind::LOG_SEGMENT)
                .map(|f| f.1),
            _ => None,
        })
        .unwrap();
    assert!(floor >= marked + FLOOR_MARGIN, "{floor} {marked}");
}

#[test]
fn a_read_error_in_the_local_scan_fails_the_open_and_leaves_the_manifest_as_found() {
    let (r, _, finals) = unnamed_run_store("scan-io");
    let seg = sealed_names(&r)[0].to_string();
    let out = finals[0]
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    for name in [seg, out] {
        let fs = r.fs.snapshot();
        let found = manifest_bytes(&fs, &r.dir);
        fs.fail_nth(FaultOp::Read, &name, 0, std::io::ErrorKind::Other);
        let config = config_on(&fs, &r.clock, &r.dir, true);
        assert!(
            matches!(Writer::open(&config), Err(OpenError::Io { .. })),
            "{name}"
        );
        assert_eq!(manifest_bytes(&fs, &r.dir), found, "{name}");
        assert!(
            Writer::open(&config).is_ok(),
            "{name}: the next open tries again"
        );
    }
}

#[test]
fn a_manifest_with_a_bad_header_or_an_unsupported_version_is_left_to_the_log_start() {
    let (r, store_id) = corrupt_store("header");
    let bytes = manifest_bytes(&r.fs, &r.dir);
    let mut h = kvik_log::header::FileHeader::decode(&bytes).unwrap();
    h.format_major += 1;
    for poke in [b"XXXX".to_vec(), h.encode().to_vec()] {
        let fs = r.fs.snapshot();
        fs.poke(&r.dir.join(MANIFEST), 0, &poke);
        fs.clear_ops();
        assert!(
            rebuild_if_corrupt(&fs, &r.dir, store_id, 1)
                .unwrap()
                .is_none()
        );
        assert!(fs.ops().is_empty());
    }
}

#[test]
fn a_reader_across_a_rebuild_errors_or_answers_and_never_answers_wrongly() {
    let r = rig("i16", true);
    let w = Writer::open(&r.config).unwrap();
    let id = define(&w);
    emit(&w, id, 1, "ONE");
    emit(&w, id, 2, "TWO");
    let mut d = slot(&w).wait().unwrap();
    d.append(Body::Empty, 6).unwrap();
    d.append(Body::Empty, 7).unwrap();
    let store_id = w.store_id;
    drop(d);
    w.shutdown().unwrap();
    drop(w);
    let before = rows(&r.fs, &r);
    let env = r.config.env.clone();
    let reader = Reader::open(ReaderConfig::new(&r.dir).env(env)).unwrap();
    let all = TimeRange {
        from: Timestamp(i64::MIN),
        to: Timestamp(i64::MAX),
    };
    let read = |want: &[String]| {
        if reader.refresh().is_ok()
            && let Ok(it) = reader.facts(id, all, View::History)
        {
            let got: Vec<String> = it.map(|f| format!("{} {:?}", id.0, f.unwrap())).collect();
            assert_eq!(got, want);
        }
    };
    corrupt(&r.fs, &r.dir, &store_id);
    read(&before);
    let w = Writer::open(&r.config).unwrap();
    assert!(rebuilt_reason(&w).is_some());
    read(&before);
    emit(&w, id, 3, "THREE");
    w.shutdown().unwrap();
    drop(w);
    read(&rows(&r.fs, &r));
    assert_eq!(rows(&r.fs, &r).len(), before.len() + 1);
}

#[test]
fn every_record_of_a_store_compacted_with_its_inputs_still_local_corrupted_in_turn_answers_every_row()
 {
    let (r, w, id) = sealed_store("sweep-local", 3);
    compact_and_release(&r, &w, 2, false);
    emit(&w, id, 1_000, "ABOVE");
    let store_id = w.store_id;
    w.shutdown().unwrap();
    drop(w);
    sweep(&r, store_id, |_| false);
}

#[test]
fn a_torn_tail_that_leaves_every_row_accounted_for_is_left_to_the_log_start() {
    let r = released_store("torn-left");
    let store_id = descriptor_id_of(&r);
    let last = record_bodies(&r, &store_id).len() - 1;
    poke_records(&r.fs, &r.dir, &store_id, &[last]);
    r.fs.clear_ops();
    assert!(
        rebuild_if_corrupt(&r.fs, &r.dir, store_id, 1)
            .unwrap()
            .is_none()
    );
    assert!(
        !r.fs
            .ops()
            .iter()
            .any(|o| format!("{o:?}").contains("Write"))
    );
}

/// Q-8821: with release on, a corrupt file-scoped loss record over a released prefix refuses the open, never
/// rebuilds with the loss forgotten.
#[test]
fn each_record_corrupted_after_a_file_is_recorded_lost_over_a_released_prefix_refuses_or_lists_the_loss()
 {
    use crate::lost::{CompactedFile, RecordLost};
    let r = released_store("probe-lost-released");
    let full = rows(&r.fs, &r);
    let w = Writer::open(&r.config).unwrap();
    let f = {
        let s = slot(&w);
        let d = s.wait().unwrap();
        d.appender()
            .catalogue()
            .live()
            .filter(|e| e.description.kind == kind::COMPACTED)
            .map(|e| e.description.clone())
            .next()
            .unwrap()
    };
    r.fs.poke(
        &final_path(&r.dir, f.generation, f.file_id),
        64,
        b"XXXXXXXX",
    );
    w.record_file_lost(RecordLost {
        file: CompactedFile {
            generation: f.generation,
            file_id: f.file_id,
        },
        accept_unreadable: false,
        abandon_sources: false,
    })
    .unwrap();
    let store_id = w.store_id;
    let listed = w.losses().len();
    w.shutdown().unwrap();
    drop(w);
    assert!(rows(&r.fs, &r).len() < full.len() && listed > 0);
    let mut silent = Vec::new();
    for i in 0..record_bodies(&r, &store_id).len() {
        let fs = r.fs.snapshot();
        poke_records(&fs, &r.dir, &store_id, &[i]);
        let config = config_on(&fs, &r.clock, &r.dir, true);
        let Ok(w) = Writer::open(&config) else {
            // Record 0 is not the loss record, which still names the file lost: no cause to refuse.
            assert_ne!(i, 0, "refused with the loss record intact");
            continue;
        };
        let first = w.losses();
        w.shutdown().unwrap();
        drop(w);
        if rows(&fs, &r).len() < full.len() && first.is_empty() {
            silent.push(i);
        }
    }
    assert!(
        silent.is_empty(),
        "rows gone with no loss listed: {silent:?}"
    );
}

/// Every run holds its inputs' facts, as an operator's rebuild finds; a start's rebuild cannot say.
struct Holds;

impl Verifier for Holds {
    fn verify(&self, _: &[&LocalFile], _: &[&LocalFile]) -> Verdict {
        Verdict::Holds
    }
}

/// A whole file recorded lost while its inputs are still local, its publish and retirement and then each record of the
/// rebuilt manifest damaged: no start lists the file live again or closes its loss as restored.
#[test]
fn a_lost_file_stays_lost_when_the_manifest_is_rebuilt_twice() {
    use super::super::released_start::lost_file::w1_w2;
    use crate::health::{Closed, LossState};
    use kvik_files::quarantine::Quarantine;
    use kvik_files::record::Publish;
    let (r, w, _) = sealed_store("lost-rebuilt-twice", 3);
    compact_and_release(&r, &w, 2, false);
    let store_id = w.store_id;
    let f = {
        let s = slot(&w);
        let mut d = s.wait().unwrap();
        let c = d.appender().catalogue();
        let mut live = c.live().filter(|e| e.description.kind == kind::COMPACTED);
        let f = live.next().unwrap().description.clone();
        drop(live);
        let records = w1_w2(c, &f);
        for b in records {
            d.append(b, 13).unwrap();
        }
        let retire = Publish {
            retired: vec![f.clone()],
            ..Publish::default()
        };
        d.append(Body::Publish(retire), 13).unwrap();
        d.append(Body::Empty, 13).unwrap();
        f
    };
    w.shutdown().unwrap();
    drop(w);
    let publishes =
        |b: &RecordBody| matches!(b, RecordBody::Publish(p) if p.published.contains(&f));
    let bodies = record_bodies(&r, &store_id);
    let publish = bodies.iter().position(publishes).unwrap();
    let finding = bodies
        .iter()
        .position(|b| Quarantine::from_body(b).is_some())
        .unwrap();
    let retired = bodies
        .iter()
        .position(|b| matches!(b, RecordBody::Publish(p) if p.published.is_empty()))
        .unwrap();
    // With its retirement kept, the rebuild has the file's description and restates no publish.
    for first in [vec![publish, retired], vec![publish, finding, retired]] {
        let fs = r.fs.snapshot();
        poke_records(&fs, &r.dir, &store_id, &first);
        let files = scan(&fs, &r.dir, store_id).unwrap();
        let mark = fs.read(&r.dir.join(LOG_DIR).join(MARK)).unwrap();
        let state = LocalState {
            files: &files,
            losses: &[],
            lease_epoch: 0,
            mark_file_id: read_mark(&mark, &store_id).unwrap().unwrap().1.file_id,
        };
        rebuild_manifest(&fs, &r.dir, store_id, state, &Holds, Finality::Final, 1).unwrap();
        let bodies: Vec<RecordBody> = read_image(&manifest_bytes(&fs, &r.dir), &store_id)
            .unwrap()
            .records
            .into_iter()
            .map(|p| p.record.body)
            .collect();
        assert!(bodies.iter().any(publishes), "{first:?}: not restated");
        for (i, body) in bodies.iter().enumerate().take(bodies.len() - 1) {
            // Without the loss record nothing names the file lost.
            if matches!(body, RecordBody::LostRange(_)) {
                continue;
            }
            let what = format!("{first:?}, then {i}");
            let fs = fs.snapshot();
            poke_records(&fs, &r.dir, &store_id, &[i]);
            let w = Writer::open(&config_on(&fs, &r.clock, &r.dir, true))
                .unwrap_or_else(|e| panic!("{what}: {e}"));
            w.drive_repair();
            let c = crate::durable::acks::catalogue(&fs, &r.dir, &store_id).unwrap();
            assert!(c.is_lost_file(f.file_ref()), "{what}: not lost");
            let live = c.file(f.file_ref()).is_some_and(|e| e.is_live());
            assert!(!live, "{what}: listed live");
            let restored = |s: &Option<LossState>| {
                matches!(s, Some(LossState::Closed(Closed::Restored { .. })))
            };
            assert!(!w.losses().iter().any(|l| restored(&l.state)), "{what}");
            w.shutdown().unwrap();
        }
    }
}
