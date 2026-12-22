//! A start over a store with a withdrawn segment (`format.md` A.14 `0x2B`; Q-13009, Q-13092). Nothing in the store
//! writes the record yet, so it is appended here.

use kvik_files::appender::{Appender, Opened};
use kvik_files::catalogue::Catalogue;
use kvik_files::record::OUTCOME_RESTORED;
use kvik_files::withdrawn::SegmentWithdrawn;
use kvik_log::manifest::{LossCause, LostRange};

use super::super::super::super::compact::{Output, Plan, next_run};
use super::super::released_start::unlink;
use super::sweep::{poke_records, position_of, record_bodies, rows, sweep};
use super::*;
use crate::error::OpenError;

struct Withdrawn {
    r: Rig,
    store_id: [u8; 16],
    /// The withdrawn segment.
    middle: FileDescription,
    /// The segments left, lowest first.
    kept: Vec<FileDescription>,
}

impl Withdrawn {
    fn appender(&self) -> Appender {
        match Appender::open(&self.r.fs, &self.r.dir, self.store_id, 0).unwrap() {
            Opened::Ready(a) => *a,
            Opened::Corrupt(_) => panic!("a whole manifest"),
        }
    }

    fn catalogue(&self) -> Catalogue {
        self.appender().catalogue().clone()
    }

    /// Compacts segment `d` alone and publishes its outputs.
    fn compact(&self, d: &FileDescription, first_file_id: u64) {
        let outputs = self.outputs_of(&[d], first_file_id);
        self.appender().append(record(&outputs), 12).unwrap();
    }

    /// The outputs of one run over `ds`, segments of one generation, under final names no record names.
    fn outputs_of(&self, ds: &[&FileDescription], first_file_id: u64) -> Vec<Output> {
        let r = &self.r;
        let segs: Vec<_> = candidates(&r.fs, &r.dir, &self.store_id)
            .unwrap()
            .into_iter()
            .filter(|c| ds.iter().any(|d| d.file_id == c.file_id))
            .collect();
        let (set_aside, weeks) = (SetAside::new(vec![]), BTreeSet::new());
        let input = RunInput {
            fs: &r.fs,
            dir: &r.dir,
            store_id: self.store_id,
            generation: ds[0].generation,
            first_file_id,
            run_id: None,
            created_at: 11,
            set_aside: &set_aside,
            weeks_merged: &weeks,
            registry: &|_| None,
        };
        let outputs = run(&input, &segs).unwrap();
        for o in &outputs {
            let to = final_path(&r.dir, o.id.generation, o.id.file_id);
            r.fs.rename(&o.path, &to).unwrap();
        }
        r.fs.sync_dir(&r.dir.join("data")).unwrap();
        outputs
    }

    /// The middle segment's name in `log/` and the one its damaged bytes are kept under.
    fn middle_paths(&self) -> (PathBuf, PathBuf) {
        let name = SegmentName {
            generation: self.middle.generation,
            file_id: self.middle.file_id,
            sealed: true,
        };
        let log = self.r.dir.join(LOG_DIR);
        (
            log.join(name.to_string()),
            log.join(format!("{name}.damaged-5")),
        )
    }

    fn rename_in_log(&self, from: &Path, to: &Path) {
        self.r.fs.rename(from, to).unwrap();
        self.r.fs.sync_dir(&self.r.dir.join(LOG_DIR)).unwrap();
    }

    fn release(&self, d: &FileDescription) {
        let residence = Residence {
            segments: vec![d.clone()],
            residence: RELEASED_NO_COPY,
        };
        self.appender().append(residence.to_body(), 13).unwrap();
        unlink(&self.r, std::slice::from_ref(d));
    }

    fn poke(&self, f: fn(&Body) -> bool) {
        let i = position_of(&self.r, &self.store_id, f);
        poke_records(&self.r.fs, &self.r.dir, &self.store_id, &[i]);
    }

    fn middle_ref(&self) -> FileRef {
        self.middle.file_ref()
    }
}

fn is_withdrawal(b: &Body) -> bool {
    SegmentWithdrawn::from_body(b).is_some()
}

fn is_loss(b: &Body) -> bool {
    matches!(b, Body::LostRange(_))
}

fn lost(d: &FileDescription, first: u64, last: u64) -> Body {
    let g = d.generation;
    Body::LostRange(LostRange {
        positions: None,
        identity: (g, first),
        first: (g, first),
        last: (g, last),
        file_id: d.file_id,
        offset: 64,
        length: 8,
        cause: LossCause::Corruption,
        boot_id: [0; 16],
        id_floor: 0,
        time_before: None,
        time_after: None,
        extends: false,
        stamp: None,
    })
}

/// A shut store of three listed sealed segments. The first `uncovered` positions of the middle one are recorded nowhere
/// and the rest in two losses; its file is kept aside as damaged bytes are. With `withdraw`, a record withdraws it.
fn middle_gone(name: &str, uncovered: u64, withdraw: bool) -> Withdrawn {
    let (r, w, id) = sealed_store(name, 1);
    for k in 1..3 {
        for i in 0..3 {
            emit(&w, id, 100 * k + i, &format!("SEG-{k}-{i}"));
        }
        r.clock.advance(SEAL + Duration::from_secs(1));
        emit(&w, id, 100 * k + 50, &format!("NEXT-{k}"));
        until("a segment sealed", || {
            r.clock.advance(Duration::from_millis(100));
            w.log().as_ref().unwrap().stats().sealed_segments > k as u64
        });
    }
    emit(&w, id, 1_000, "ABOVE");
    let store_id = w.store_id;
    w.shutdown().unwrap();
    drop(w);
    let mut kept: Vec<_> = sealed_names(&r)
        .iter()
        .map(|n| describe(&r, store_id, n))
        .collect();
    let listed = kept.clone();
    let middle = kept.remove(1);
    let ((_, first), (_, last)) = middle.range.unwrap();
    assert!(last > first, "two losses and a position to leave out");
    let s = Withdrawn {
        r,
        store_id,
        middle,
        kept,
    };
    let mut a = s.appender();
    a.append(Body::Sealed(listed), 10).unwrap();
    for (from, to) in [(first + uncovered, first), (first + 1, last)] {
        if from <= to {
            a.append(lost(&s.middle, from, to), 10).unwrap();
        }
    }
    drop(a);
    let (sealed, aside) = s.middle_paths();
    s.rename_in_log(&sealed, &aside);
    if withdraw {
        let w = SegmentWithdrawn {
            file: s.middle.clone(),
            finding: None,
        };
        s.appender().append(w.to_body(), 11).unwrap();
    }
    s
}

/// [`middle_gone`] with the withdrawal and `after` empty records above it.
fn withdrawn_store(name: &str, after: usize) -> Withdrawn {
    let s = middle_gone(name, 0, true);
    for _ in 0..after {
        s.appender().append(Body::Empty, 12).unwrap();
    }
    s
}

type Pos = (u32, u64);

fn losses(c: &Catalogue) -> Vec<(Pos, Pos, Pos)> {
    c.losses()
        .map(|l| {
            let r = l.log.as_ref().unwrap();
            (l.identity(), r.first, r.last)
        })
        .collect()
}

/// Opens and shuts the store; the epoch of the rebuild it reports, this start's or an earlier one's.
fn start(s: &Withdrawn) -> Option<u64> {
    let w = Writer::open(&s.r.config).unwrap();
    let rebuilt = rebuilt_reason(&w).map(|(epoch, _)| epoch);
    w.shutdown().unwrap();
    rebuilt
}

fn assert_refused(s: &Withdrawn) {
    let found = manifest_bytes(&s.r.fs, &s.r.dir);
    assert!(matches!(
        Writer::open(&s.r.config),
        Err(OpenError::Corrupt { .. })
    ));
    assert_eq!(manifest_bytes(&s.r.fs, &s.r.dir), found);
}

#[test]
fn a_start_with_the_withdrawal_corrupt_opens_and_lists_the_segment_again() {
    let s = withdrawn_store("withdrawal-corrupt", 1);
    let (before, seen) = (losses(&s.catalogue()), rows(&s.r.fs, &s.r));
    assert_eq!(before.len(), 2);
    s.poke(is_withdrawal);
    let rebuilt = start(&s);
    assert!(rebuilt.is_some());
    let c = s.catalogue();
    assert!(c.file(s.middle_ref()).unwrap().is_live());
    assert_eq!(losses(&c), before);
    assert_eq!(rows(&s.r.fs, &s.r), seen);
    assert_eq!(start(&s), rebuilt, "not again");
    assert_eq!(losses(&s.catalogue()), before);
}

#[test]
fn a_start_with_a_torn_withdrawal_opens() {
    let s = withdrawn_store("withdrawal-torn", 0);
    let (before, seen) = (losses(&s.catalogue()), rows(&s.r.fs, &s.r));
    let path = s.r.dir.join(MANIFEST);
    let bytes = manifest_bytes(&s.r.fs, &s.r.dir);
    let image = read_image(&bytes, &s.store_id).unwrap();
    let last = image.records.last().unwrap();
    assert!(is_withdrawal(&last.record.body));
    let off = last.offset as usize;
    s.r.fs.poke(&path, off, &vec![0xee; bytes.len() - off]);
    assert_eq!(start(&s), None, "the log's start truncates it");
    let c = s.catalogue();
    assert!(c.file(s.middle_ref()).unwrap().is_live());
    assert_eq!(losses(&c), before);
    assert_eq!(rows(&s.r.fs, &s.r), seen);
}

#[test]
fn a_start_with_another_record_corrupt_keeps_the_withdrawal() {
    for (name, record) in [
        (
            "listing",
            (|b| matches!(b, Body::Sealed(_))) as fn(&Body) -> bool,
        ),
        ("loss", is_loss),
    ] {
        let s = withdrawn_store(&format!("withdrawal-kept-{name}"), 1);
        let (before, seen) = (losses(&s.catalogue()), rows(&s.r.fs, &s.r));
        s.poke(record);
        assert!(start(&s).is_some(), "{name}");
        let c = s.catalogue();
        assert!(c.is_withdrawn(s.middle_ref()), "{name}");
        assert!(c.losses_hold(&s.middle), "{name}");
        if name == "listing" {
            assert_eq!(losses(&c), before);
        }
        assert_eq!(rows(&s.r.fs, &s.r), seen, "{name}");
    }
}

#[test]
fn a_listed_segment_gone_that_no_loss_covers_is_refused_as_before() {
    let s = middle_gone("gone-uncovered", 0, false);
    s.appender().append(Body::Empty, 12).unwrap();
    let idx: Vec<usize> = record_bodies(&s.r, &s.store_id)
        .iter()
        .enumerate()
        .filter(|(_, b)| is_loss(b))
        .map(|(i, _)| i)
        .collect();
    poke_records(&s.r.fs, &s.r.dir, &s.store_id, &idx);
    assert_refused(&s);
}

#[test]
fn a_listed_segment_gone_with_one_position_uncovered_is_refused_as_before() {
    let s = middle_gone("gone-one-uncovered", 1, false);
    s.appender().append(Body::Empty, 12).unwrap();
    s.appender().append(Body::Empty, 12).unwrap();
    let last = record_bodies(&s.r, &s.store_id).len() - 2;
    poke_records(&s.r.fs, &s.r.dir, &s.store_id, &[last]);
    assert_refused(&s);
}

/// Q-13093: the facts were in the segment again, and it is gone.
#[test]
fn a_listed_segment_gone_whose_loss_was_closed_as_restored_is_refused() {
    let s = middle_gone("gone-restored", 0, false);
    let ((g, first), (_, last)) = s.middle.range.unwrap();
    let closing = Acknowledgement {
        losses: vec![AckedLoss {
            identity: (g, first + 1),
            first: (g, first + 1),
            last: (g, last),
        }],
        outcome: Some(OUTCOME_RESTORED),
        restored: Some(last - first),
        ..Acknowledgement::default()
    };
    let mut a = s.appender();
    for b in [Body::Acknowledgement(closing), Body::Empty, Body::Empty] {
        a.append(b, 12).unwrap();
    }
    drop(a);
    corrupt(&s.r.fs, &s.r.dir, &s.store_id);
    assert_refused(&s);
}

/// A run stopped before its publish record, over a segment withdrawn since.
#[test]
fn a_start_with_an_unnamed_output_over_the_withdrawn_segment_opens_and_keeps_the_output() {
    let s = withdrawn_store("withdrawn-unnamed", 0);
    let seen = rows(&s.r.fs, &s.r);
    let (sealed, aside) = s.middle_paths();
    s.rename_in_log(&aside, &sealed);
    let outputs = s.outputs_of(&[&s.kept[0], &s.middle], 1 << 40);
    s.rename_in_log(&sealed, &aside);
    assert!(!outputs.is_empty());
    for _ in 0..2 {
        s.appender().append(Body::Empty, 12).unwrap();
    }
    corrupt(&s.r.fs, &s.r.dir, &s.store_id);
    assert!(start(&s).is_some());
    let c = s.catalogue();
    assert!(c.is_withdrawn(s.middle_ref()));
    for o in &outputs {
        let path = final_path(&s.r.dir, o.id.generation, o.id.file_id);
        assert!(s.r.fs.read(&path).is_some());
        assert!(c.files().all(|e| e.description.file_id != o.id.file_id));
    }
    assert_eq!(rows(&s.r.fs, &s.r), seen);
}

#[test]
fn every_record_of_a_store_with_a_withdrawn_segment_corrupted_in_turn_answers_every_row_lists_a_loss_or_refuses()
 {
    let s = withdrawn_store("withdrawn-sweep", 1);
    sweep(&s.r, s.store_id, |_| false);
}

/// Q-13092: the segments around the withdrawn one compacted, the lowest released, then both.
#[test]
fn every_record_of_a_withdrawn_store_compacted_past_it_corrupted_in_turn_keeps_every_row_or_refuses()
 {
    let s = withdrawn_store("withdrawn-compacted", 0);
    let seen = rows(&s.r.fs, &s.r);
    s.compact(&s.kept[0], 1 << 40);
    s.compact(&s.kept[1], 1 << 41);
    s.release(&s.kept[0]);
    s.release(&s.kept[1]);
    s.appender().append(Body::Empty, 14).unwrap();
    assert_eq!(rows(&s.r.fs, &s.r), seen);
    let bodies = record_bodies(&s.r, &s.store_id);
    let mut refused = Vec::new();
    for (i, b) in bodies.iter().enumerate() {
        let fs = s.r.fs.snapshot();
        poke_records(&fs, &s.r.dir, &s.store_id, &[i]);
        let config = config_on(&fs, &s.r.clock, &s.r.dir, true);
        match Writer::open(&config) {
            Ok(w) => w.shutdown().unwrap(),
            Err(OpenError::Corrupt { .. }) => {
                refused.push(b.record_type());
                continue;
            }
            Err(e) => panic!("record {i}: {e}"),
        }
        // `sweep` lets rows go missing where a loss is listed; here none may.
        assert_eq!(rows(&fs, &s.r), seen, "record {i}: {b:?}");
    }
    use kvik_files::record::record_type::{PUBLISH, SEALED};
    assert!(
        refused.iter().all(|t| [PUBLISH, SEALED].contains(t)),
        "{refused:x?}"
    );
}

#[test]
fn compaction_passes_the_withdrawn_segment_after_a_start() {
    let s = withdrawn_store("withdrawn-plan", 1);
    s.compact(&s.kept[0], 1 << 40);
    start(&s);
    let c = s.catalogue();
    let Plan::Run(run) = next_run(&s.r.fs, &s.r.dir, &s.store_id, &c, 1).unwrap() else {
        panic!("a run past the withdrawn segment")
    };
    let ids: Vec<u64> = run.iter().map(|c| c.file_id).collect();
    assert_eq!(ids, [s.kept[1].file_id]);
}
