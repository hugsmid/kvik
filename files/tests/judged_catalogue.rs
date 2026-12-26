//! The verdict kept by judging what each record changes: equal to the full judge and to scans after every record of
//! generated valid and broken histories, and reached without the full judge, or a walk of the history, on valid ones.

#[path = "judged_catalogue/ops.rs"]
mod ops;
mod support;

use std::collections::{BTreeMap, BTreeSet};

use kvik_files::appender::{AppendError, Appender, Opened};
use kvik_files::catalogue::Catalogue;
use kvik_files::compaction::{
    Change, JudgedCatalogue, Judgement, compacted_through, judge, publish_shape,
};
use kvik_files::desc::{FileRef, kind};
use kvik_files::layout::CompactedLayout;
use kvik_files::record::{AckedLoss, Acknowledgement, Body, OUTCOME_RESTORED, Record};
use kvik_log::fs::MemFs;
use kvik_log::manifest::LossCause;
use ops::*;
use proptest::prelude::*;
use support::*;

// ---- Scans ----

type Seg = (u64, u64, FileRef);

/// Per generation its listed segments in order, each with whether it is compacted: named, or inside a named range.
fn scan_segments(c: &Catalogue) -> BTreeMap<u32, Vec<(Seg, bool)>> {
    let named: BTreeSet<FileRef> = c
        .files()
        .filter(|e| e.description.kind == kind::COMPACTED)
        .flat_map(|e| e.description.inputs.iter().copied())
        .collect();
    let mut by_gen: BTreeMap<u32, Vec<Seg>> = BTreeMap::new();
    for e in c
        .files()
        .filter(|e| e.description.kind == kind::LOG_SEGMENT && e.withdrawn.is_none())
    {
        if let Some(((g, a), (g2, b))) = e.description.range
            && g == g2
        {
            let s = (a, b, e.description.file_ref());
            by_gen.entry(g).or_default().push(s);
        }
    }
    by_gen
        .into_iter()
        .map(|(g, mut segs)| {
            segs.sort();
            let inside = |s: &Seg| {
                segs.iter()
                    .any(|x| named.contains(&x.2) && x.0 <= s.0 && s.1 <= x.1)
            };
            (g, segs.iter().map(|s| (*s, inside(s))).collect())
        })
        .collect()
}

/// C(g) of each generation, and the first segment skipped below a compacted one that losses do not hold (Q-13092).
fn scan_prefixes(c: &Catalogue) -> (BTreeMap<u32, u64>, Option<FileRef>) {
    let mut through = BTreeMap::new();
    let mut skipped = None;
    for (g, mut segs) in scan_segments(c) {
        segs.retain(|s| s.1 || !c.losses_hold(&c.file(s.0.2).unwrap().description));
        let end = segs.iter().take_while(|s| s.1).map(|s| s.0.1).max();
        through.extend(end.map(|e| (g, e)));
        let mut rest = segs.iter().skip_while(|s| s.1);
        if let Some(first) = rest.next()
            && rest.any(|s| s.1)
        {
            skipped = skipped.or(Some(first.0.2));
        }
    }
    (through, skipped)
}

fn covered(c: &Catalogue) -> BTreeSet<FileRef> {
    let all = scan_segments(c).into_values().flatten();
    all.filter(|s| s.1).map(|s| s.0.2).collect()
}

fn scan_id_floor(c: &Catalogue, k: u8) -> u64 {
    let files = c.files().flat_map(|e| {
        let d = &e.description;
        std::iter::once(d.file_ref()).chain(d.inputs.iter().copied())
    });
    let lost = c.losses().filter_map(|l| l.log.as_ref());
    let lost = lost.map(|r| seg_ref(r.file_id));
    let lost_files = c.lost_files().map(|l| l.file);
    let floors = c.rebuilds().flat_map(|r| r.record.floors.iter());
    files
        .chain(lost)
        .chain(lost_files)
        .filter(|f| f.kind == k)
        .map(|f| f.file_id)
        .chain(floors.filter(|f| f.0 == k).map(|f| f.1))
        .max()
        .unwrap_or(0)
}

/// Every held answer against the full judge, a fresh fold's state and the scans.
fn assert_as_judged_in_full(j: &JudgedCatalogue) {
    let c = j.catalogue();
    assert_eq!(j.verdict(), &judge(c));
    assert_eq!(j.compacted_through(), compacted_through(c));
    assert!(*j == JudgedCatalogue::new(c.clone()));
    let (through, skipped) = scan_prefixes(c);
    assert_eq!(j.compacted_through(), through);
    match (j.verdict(), skipped) {
        (Judgement::Broken(b), Some(f)) if b.rule == 2 => assert_eq!(b.file, f),
        // These two are looked for before a skipped segment.
        (Judgement::Broken(b), Some(_)) => assert!(
            b.rule == 1 || b.what == "inputs both log segments and compacted files",
            "{b:?}"
        ),
        (v, Some(f)) => panic!("{f:?} is skipped, yet {v:?}"),
        (v, None) => assert!(!matches!(v, Judgement::Broken(b) if b.rule == 2)),
    }
    let named = c
        .files()
        .flat_map(|e| e.description.inputs.iter().copied())
        .chain(c.files().map(|e| e.description.file_ref()));
    for f in named.collect::<BTreeSet<_>>() {
        let scan: Vec<_> = c
            .files()
            .filter(|e| e.description.inputs.contains(&f))
            .map(|e| e.description.file_ref())
            .collect();
        assert_eq!(c.naming(f).collect::<Vec<_>>(), scan, "{f:?}");
    }
    for k in [kind::LOG_SEGMENT, kind::COMPACTED] {
        assert_eq!(c.id_floor(k), scan_id_floor(c, k));
    }
}

/// A change said to leave the rule holding names what a comparison of the two catalogues finds.
fn assert_change(before: &Catalogue, after: &Catalogue, change: &Change) {
    let files = |c: &Catalogue, retired: bool| -> BTreeSet<FileRef> {
        c.files()
            .filter(|e| !retired || !e.is_live())
            .map(|e| e.description.file_ref())
            .collect()
    };
    let new = |retired| -> Vec<FileRef> {
        let old = files(before, retired);
        files(after, retired).difference(&old).copied().collect()
    };
    match change {
        Change::Untouched => {
            assert!(new(false).is_empty() && new(true).is_empty());
            assert_eq!(judge(before), judge(after));
        }
        Change::StillHolds {
            covered: joined,
            entered,
            retired,
        } => {
            assert_eq!(judge(after), Judgement::Holds);
            assert_eq!((entered, retired), (&new(false), &new(true)));
            let old = covered(before);
            let now: BTreeSet<_> = covered(after).difference(&old).copied().collect();
            assert_eq!(joined.iter().copied().collect::<BTreeSet<_>>(), now);
            assert_eq!(joined.len(), now.len());
        }
        Change::JudgedInFull => {}
    }
}

proptest! {
    #[test]
    fn the_verdict_c_g_and_the_input_index_equal_the_full_judge_and_a_scan_after_every_record(
        steps in steps(any_op()),
        restore in prop::bool::weighted(0.3),
        at_once in 1usize..8,
    ) {
        let mut kept = Vec::new();
        let mut j = JudgedCatalogue::new(Catalogue::new());
        let mut epoch = 1;
        let generation = u32::from(restore);
        if restore {
            prop_assert_eq!(j.apply(&restored()).unwrap(), Change::JudgedInFull);
            kept.push((restored(), Change::JudgedInFull));
            assert_as_judged_in_full(&j);
            epoch = 2;
        }
        for (op, carried, keep) in &steps {
            let w = World { c: j.catalogue(), generation, run_id: epoch };
            let Some(body) = w.body(op) else { continue };
            let mut r = Record::new(epoch, generation, T0, body);
            r.old_epoch = carried.then_some(epoch);
            let before = j.clone();
            let Ok(change) = j.apply(&r) else {
                prop_assert!(j == before);
                continue;
            };
            assert_as_judged_in_full(&j);
            assert_change(before.catalogue(), j.catalogue(), &change);
            epoch += 1;
            if before.verdict() == &Judgement::Holds && j.verdict().holds_compaction() && !keep {
                j = before;
            } else {
                kept.push((r, change));
            }
        }
        let mut several = JudgedCatalogue::new(Catalogue::new());
        for part in kept.chunks(at_once) {
            let (records, changes): (Vec<_>, Vec<_>) = part.iter().cloned().unzip();
            let want = (!changes.contains(&Change::JudgedInFull)).then_some(changes);
            prop_assert_eq!(several.apply_all(&records).unwrap(), want);
        }
        prop_assert!(several == j);
    }

    #[test]
    fn valid_seals_and_publishes_never_need_the_full_judge(
        steps in steps(prop_oneof![5 => seal_run_merge(), 1 => beside_the_rule()]),
    ) {
        let mut j = JudgedCatalogue::new(Catalogue::new());
        for (epoch, (op, carried, _)) in (1..).zip(&steps) {
            let w = World { c: j.catalogue(), generation: 0, run_id: epoch };
            let mut r = Record::new(epoch, 0, T0, w.body(op).unwrap_or(Body::Empty));
            r.old_epoch = carried.then_some(epoch);
            let enters = matches!(r.body, Body::Publish(_) | Body::Sealed(_));
            // A merge may not retire a file recorded lost.
            let Ok(change) = j.apply(&r) else { continue };
            prop_assert_eq!(j.verdict(), &Judgement::Holds);
            match change {
                Change::Untouched => prop_assert!(!enters),
                Change::StillHolds { .. } => prop_assert!(enters),
                Change::JudgedInFull => prop_assert!(false, "{:?}", op),
            }
        }
    }

    #[test]
    fn a_publish_is_refused_exactly_as_by_judging_a_copy_of_the_catalogue(
        steps in steps(any_op()),
    ) {
        let (_, mut a) = appender_with(&[Record::new(1, 0, T0, Body::Empty)]);
        for (op, _, keep) in &steps {
            let epoch = a.next_epoch();
            let w = World { c: a.catalogue(), generation: 0, run_id: epoch };
            let Some(body) = w.body(op) else { continue };
            let r = Record::new(epoch, 0, T0, body);
            let before = (a.catalogue().clone(), a.compaction().clone());
            let want = by_a_copy(&before.0, &before.1, &r);
            let got = a.append(r.body.clone(), T0);
            match (want, got) {
                (Ok(after), Ok(e)) => {
                    prop_assert_eq!(e, epoch);
                    prop_assert_eq!(a.compaction(), &judge(&after));
                    prop_assert_eq!(a.catalogue(), &after);
                }
                (Err(want), Err(got)) => {
                    prop_assert_eq!(format!("{want:?}"), format!("{got:?}"));
                    prop_assert_eq!((a.catalogue(), a.compaction()), (&before.0, &before.1));
                }
                (want, got) => prop_assert!(false, "{:?}: {:?}, {:?}", op, want.err(), got),
            }
            // Nothing is published once the rule is not held.
            if a.compaction().holds_compaction() && !keep {
                break;
            }
        }
    }
}

/// What appending `r` gives when a copy of the catalogue is judged in full.
fn by_a_copy(c: &Catalogue, compaction: &Judgement, r: &Record) -> Result<Catalogue, AppendError> {
    let mut after = c.clone();
    after.apply(r)?;
    if let Body::Publish(p) = &r.body
        && p.published.iter().any(|d| d.kind == kind::COMPACTED)
    {
        let laid: BTreeSet<_> = p.layouts.iter().map(CompactedLayout::file_ref).collect();
        let outputs = p.published.iter().filter(|d| d.kind == kind::COMPACTED);
        if let Some(d) = outputs.into_iter().find(|d| !laid.contains(&d.file_ref())) {
            return Err(AppendError::Unlaid(d.file_ref()));
        }
        if compaction.holds_compaction() {
            return Err(AppendError::CompactionHeld);
        }
        publish_shape(p)?;
        match judge(&after) {
            Judgement::Holds => {}
            Judgement::Undecided(f) => return Err(AppendError::Undecided(f)),
            Judgement::Broken(b) => return Err(b.into()),
        }
    }
    r.encode()?;
    Ok(after)
}

fn appender_with(records: &[Record]) -> (MemFs, Appender) {
    let fs = fs_with(&manifest_bytes(records));
    let Opened::Ready(a) = Appender::open(&fs, &dir(), STORE_ID, 0).unwrap() else {
        panic!("corrupt")
    };
    (fs, *a)
}

// ---- The cost of a record ----

const FILES: u64 = 1_000_000;

fn run_of(i: u64) -> Out {
    output(FILES + i, i, i, &[seg_ref(i)])
}

/// `n` segments of one position, the first `compacted` of them each with a run; every ten runs but the last ten merged.
fn history(n: u64, compacted: u64) -> Vec<Record> {
    let segs = (1..=n).map(|i| segment(i, i, i)).collect();
    let mut bodies = vec![Body::Sealed(segs)];
    bodies.extend((1..=compacted).map(|i| publish(vec![run_of(i)], Vec::new())));
    for k in 0..compacted / 10 - 1 {
        let ins: Vec<_> = (k * 10 + 1..=k * 10 + 10).map(run_of).collect();
        bodies.push(merge_of(2 * FILES + k, &ins));
    }
    (1..)
        .zip(bodies)
        .map(|(epoch, b)| Record::new(epoch, 0, T0, b))
        .collect()
}

/// The files looked at for a seal, a run, a merge and a replacement after [`history`], by the catalogue and by an
/// appender alike.
fn visits(n: u64, compacted: u64) -> Vec<u64> {
    let records = history(n, compacted);
    let mut j = JudgedCatalogue::new(Catalogue::replay(&records).unwrap());
    let (_, mut a) = appender_with(&records);
    assert_eq!(j.verdict(), &Judgement::Holds);
    let last: Vec<_> = (compacted - 9..=compacted).map(run_of).collect();
    let merged = merge_of(3 * FILES, &last);
    let Body::Publish(p) = &merged else {
        unreachable!()
    };
    let file = (p.published[0].clone(), p.layouts[0].clone());
    let bodies = [
        Body::Sealed(vec![segment(n + 1, n + 1, n + 1)]),
        publish(vec![run_of(compacted + 1)], Vec::new()),
        merged,
        publish(
            vec![replacement_of(3 * FILES + 1, &file)],
            vec![file.0.clone()],
        ),
    ];
    let mut seen = Vec::new();
    for (epoch, b) in (j.catalogue().last_epoch() + 1..).zip(bodies) {
        let before = (j.visited(), a.visited());
        let change = j.apply(&Record::new(epoch, 0, T0, b.clone())).unwrap();
        assert!(matches!(change, Change::StillHolds { .. }));
        assert_eq!(a.append(b, T0).unwrap(), epoch);
        let after = (j.visited() - before.0, a.visited() - before.1);
        assert_eq!(after.0, after.1, "the appender's");
        seen.push(after.0);
    }
    seen
}

#[test]
fn a_publish_visits_as_many_files_at_ten_times_the_history() {
    let all = visits(1_000, 1_000);
    assert_eq!(all, visits(10_000, 10_000));
    let half = visits(1_000, 500);
    assert_eq!(half, visits(10_000, 5_000));
    // The merge names ten files and retires them.
    for seen in [all, half] {
        assert!(seen.iter().all(|n| (1..60).contains(n)), "{seen:?}");
    }
}

// ---- The appender's state ----

#[test]
fn a_failed_sync_leaves_the_judged_state_as_it_was() {
    let sealed = Record::new(
        1,
        0,
        T0,
        Body::Sealed(vec![segment(1, 1, 10), segment(2, 11, 20)]),
    );
    let first = output(100, 1, 10, &[seg_ref(1)]);
    let run = Record::new(2, 0, T0, publish(vec![first], Vec::new()));
    let second = publish(vec![output(101, 11, 20, &[seg_ref(2)])], Vec::new());
    // A late copy inside the compacted range, which only the full judge accepts.
    let Body::Publish(mut p) = second.clone() else {
        unreachable!()
    };
    p.published.insert(0, segment(3, 2, 5));
    let undecided = Record::new(
        1,
        0,
        T0,
        publish(vec![output(100, 1, 10, &[seg_ref(1)])], Vec::new()),
    );
    let holds = vec![sealed.clone(), run];
    for (records, body) in [
        (holds.clone(), second),
        (holds.clone(), Body::Publish(p)),
        (holds, Body::Sealed(vec![segment(4, 21, 30)])),
        (vec![undecided], sealed.body.clone()),
    ] {
        let (_, mut accepting) = appender_with(&records);
        let (fs, mut a) = appender_with(&records);
        let before = (a.catalogue().clone(), a.compaction().clone());
        fs.fail_syncs(true);
        assert!(matches!(
            a.append(body.clone(), T0),
            Err(AppendError::Io(_))
        ));
        assert_eq!((a.catalogue(), a.compaction()), (&before.0, &before.1));
        accepting.append(body, T0).unwrap();
        assert_ne!(accepting.catalogue(), &before.0);
        assert_eq!(accepting.compaction(), &Judgement::Holds);
    }
}

#[test]
fn files_held_unlocated_leave_the_verdict_undecided_until_a_record_names_them() {
    let sealed = Record::new(1, 0, T0, Body::Sealed(vec![segment(1, 1, 10)]));
    let (_, mut a) = appender_with(&[sealed]);
    let held = BTreeSet::from([comp_ref(100), seg_ref(2)]);
    a.hold_unlocated(held.clone());
    assert_eq!(a.compaction(), &Judgement::Undecided(held));
    let run = publish(vec![output(100, 1, 10, &[seg_ref(1)])], Vec::new());
    assert!(matches!(
        a.append(run.clone(), T0),
        Err(AppendError::CompactionHeld)
    ));
    a.append(Body::Sealed(vec![segment(2, 11, 20)]), T0)
        .unwrap();
    let left = BTreeSet::from([comp_ref(100)]);
    assert_eq!(a.compaction(), &Judgement::Undecided(left));
}

/// Q-13092: segments 1 to 3 with a run over the first and the last.
#[test]
fn a_verdict_that_rests_on_a_recorded_loss_follows_the_losses() {
    let mut j = JudgedCatalogue::new(Catalogue::new());
    let mut epoch = 0;
    let mut then = |body: Body| {
        epoch += 1;
        let change = j.apply(&Record::new(epoch, 0, T0, body)).unwrap();
        assert_as_judged_in_full(&j);
        let through = j.compacted_through().get(&0).copied();
        (change, j.verdict() == &Judgement::Holds, through)
    };
    let run = |i: u64, file| publish(vec![output(file, i, i, &[seg_ref(i)])], Vec::new());
    let loss = |identity, first, last| {
        Body::LostRange(lost(identity, first, last, LossCause::Corruption, false))
    };
    then(Body::Sealed((1..=4).map(|i| segment(i, i, i)).collect()));
    then(run(1, 100));
    assert_eq!(then(loss(2, 2, 2)), (Change::Untouched, true, Some(1)));
    assert_eq!(then(run(3, 101)), (Change::JudgedInFull, true, Some(3)));
    let restored = Body::Acknowledgement(Acknowledgement {
        losses: vec![AckedLoss {
            identity: (0, 2),
            first: (0, 2),
            last: (0, 2),
        }],
        outcome: Some(OUTCOME_RESTORED),
        restored: Some(1),
        ..Default::default()
    });
    assert_eq!(then(restored), (Change::JudgedInFull, false, Some(1)));
    assert_eq!(then(loss(2, 2, 2)), (Change::JudgedInFull, true, Some(3)));
    let gone = withdraw(segment(2, 2, 2));
    assert_eq!(then(gone), (Change::JudgedInFull, true, Some(3)));
    assert!(matches!(
        then(run(4, 102)),
        (Change::StillHolds { .. }, true, Some(4))
    ));
}

/// A segment past the prefix's end, with one after it inside the named range: the rule breaks at the first.
#[test]
fn a_publish_that_leaves_a_segment_between_two_covered_ones_is_judged_in_full() {
    let segs = vec![segment(1, 1, 50), segment(2, 20, 60), segment(3, 30, 40)];
    let mut j = JudgedCatalogue::new(Catalogue::new());
    j.apply(&Record::new(1, 0, T0, Body::Sealed(segs))).unwrap();
    let r = Record::new(
        2,
        0,
        T0,
        publish(vec![output(100, 1, 50, &[seg_ref(1)])], vec![]),
    );
    assert_eq!(j.apply(&r).unwrap(), Change::JudgedInFull);
    assert_as_judged_in_full(&j);
}
