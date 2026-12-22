//! The other files of a lost file's period merged while its loss was open: the file comes back beside a merged file
//! whose range spans its own (Q-12876).

use kvik_files::compaction::{Judgement, judge};
use kvik_files::release::expected_positions;

use super::super::super::executor_loss::compact;
use super::*;
use crate::durable::compact::merge::{MergeInput, merge};
use crate::durable::compact::merge_plan::{Upper, live, next_merge};

/// The fact every segment revises.
const SHARED: i64 = 1_000_000;

/// A released store of three lower segments compacted in a run each, and the middle run's file with its bytes. Each
/// segment holds a fact of its own and a revision of the one at [`SHARED`].
fn three_runs(name: &str) -> (Rig, FileDescription, Vec<u8>) {
    let (r, w, id) = sealed_store(name, 0);
    for k in 0..4u64 {
        emit(&w, id, 10 * k as i64, &format!("SEG-{k}"));
        emit(&w, id, SHARED, &format!("SHARED-{k}"));
        r.clock.advance(SEAL + Duration::from_secs(1));
        emit(&w, id, 10 * k as i64 + 1, &format!("NEXT-{k}"));
        until("a segment sealed", || {
            r.clock.advance(Duration::from_millis(100));
            w.log().as_ref().unwrap().stats().sealed_segments > k
        });
    }
    let names = sealed_names(&r);
    let segments: Vec<_> = names.iter().map(|n| describe(&r, w.store_id, n)).collect();
    let top = segments.last().unwrap().range.unwrap().1;
    until("the mark past the sealed segments", || {
        r.clock.advance(Duration::from_millis(100));
        synced(&w) >= top
    });
    emit(&w, id, 2 * SHARED, "ABOVE");
    w.shutdown().unwrap();
    drop(w);
    let mut a = appender(&r);
    a.append(Body::Sealed(segments.clone()), 10).unwrap();
    let gone = segments[..3].to_vec();
    for (n, s) in gone.iter().enumerate() {
        compact(&r, &mut a, s, n as u64);
    }
    let residence = Residence {
        segments: gone.clone(),
        residence: RELEASED_NO_COPY,
    };
    a.append(residence.to_body(), 12).unwrap();
    unlink(&r, &gone);
    let middle: Vec<FileDescription> = compacted(a.catalogue())
        .into_iter()
        .filter(|d| d.inputs.contains(&gone[1].file_ref()))
        .collect();
    let [f] = <[_; 1]>::try_from(middle).expect("one file a run");
    let plain = r.fs.read(&n_path(&r, &f)).unwrap();
    let cv = CopyVerified {
        file: f.clone(),
        tier: Tier::Deep,
        copy: DeepCopy {
            restatement: 0,
            size: plain.len() as u64 + 40,
            sha256: [7; 32],
        },
    };
    a.append(cv.to_body(), 13).unwrap();
    (r, f, plain)
}

fn compacted(c: &Catalogue) -> Vec<FileDescription> {
    c.live()
        .filter(|e| e.description.kind == kind::COMPACTED)
        .map(|e| e.description.clone())
        .collect()
}

/// The live compacted files of `f`'s period.
fn beside(c: &Catalogue, f: &FileDescription) -> Vec<FileDescription> {
    let period = |d: &FileDescription| c.layout(d.file_ref()).unwrap().period_start;
    let mut v = compacted(c);
    v.retain(|d| period(d) == period(f));
    v
}

/// Merges `retired` as the job does and publishes the outputs in the open writer's manifest.
fn merge_into(r: &Rig, w: &Writer, retired: &[FileDescription], first_file_id: u64) {
    let c = records(r);
    let l = c.layout(retired[0].file_ref()).unwrap();
    let files: Vec<MergeInput> = retired
        .iter()
        .map(|d| MergeInput {
            generation: d.generation,
            file_id: d.file_id,
        })
        .collect();
    let input = RunInput {
        fs: &*r.config.env.fs,
        dir: &r.dir,
        store_id: w.store_id,
        generation: retired[0].generation,
        first_file_id,
        run_id: None,
        created_at: 11,
        set_aside: &SetAside::new(vec![]),
        weeks_merged: &BTreeSet::new(),
        registry: &|_| None,
    };
    let period = (l.period_start, l.period_len);
    let outputs = merge(&input, &files, kvik_chunk::file::Level::Day, period).unwrap();
    slot(w)
        .wait()
        .unwrap()
        .publish(&*r.config.env.fs, &r.dir, &outputs, retired, 21)
        .unwrap();
}

/// Every known series' facts under each view: as [`facts`], the whole history, and as of `at`.
fn views(reader: &Reader, at: Position) -> Vec<Vec<String>> {
    let all = TimeRange {
        from: Timestamp(i64::MIN),
        to: Timestamp(i64::MAX),
    };
    let mut out = vec![facts(reader).unwrap()];
    for view in [View::History, View::AsOf(at)] {
        let rows = reader.facts(SeriesId(1), all, view).unwrap();
        out.push(rows.map(|f| format!("{:?}", f.unwrap())).collect());
    }
    out
}

#[test]
fn a_file_back_beside_a_merge_of_its_neighbours_is_served_counted_and_merged_again() {
    let (r, f, plain) = three_runs("back-merged");
    let ((g, first), (_, last)) = f.range.unwrap();
    let at = Position::new(g, last);
    let whole = views(&open_reader(&r), at);
    assert!(whole.iter().all(|v| !v.is_empty()));
    assert!(whole[1].len() > whole[0].len(), "a revised fact");
    let expected = expected_positions(&records(&r), g);
    damage(&r, &f);
    let source = Fake::new(plain.clone());
    source.set(Answer::Unreachable);
    let w = open_with(&r, &source);
    w.latch
        .mark_damaged((f.generation, f.file_id), "a read failed".into());
    give_up(&r, &w, &f);
    let l = Lost {
        r,
        f,
        plain,
        source,
        w,
    };
    let n = l.positions();
    let c = l.catalogue();
    assert_eq!(expected_positions(&c, g), expected - n);

    let neighbours = beside(&c, &l.f);
    assert_eq!(neighbours.len(), 2);
    let now = l.r.clock.wall().0;
    let plan = next_merge(&live(&c, None, &[]), now, Upper::default()).expect("a merge is due");
    assert_eq!(plan.retired, neighbours, "the planner does not wait for it");
    merge_into(&l.r, &l.w, &neighbours, 1 << 41);
    let across = open_reader(&l.r);
    let partial = views(&across, at);
    assert!(partial.iter().zip(&whole).all(|(p, w)| p.len() < w.len()));
    assert!(beside(&l.catalogue(), &l.f).iter().any(|m| {
        let (a, z) = m.range.unwrap();
        a.1 < first && last < z.1
    }));

    let served = |what: &str| {
        for reader in [&across, &open_reader(&l.r)] {
            reader.refresh().unwrap();
            assert_eq!(views(reader, at), whole, "{what}");
            assert_eq!(state_of(&reader.losses(), &l.f), l.restored(), "{what}");
        }
        let c = l.catalogue();
        assert_eq!(judge(&c), Judgement::Holds, "{what}");
        assert_eq!(expected_positions(&c, g), expected, "{what}");
        assert_eq!(restored_closings(&c), [(Some(n), false)], "{what}");
        assert!(!c.is_lost_file(l.f.file_ref()), "{what}");
    };
    l.source.set(Answer::Copy);
    assert!(matches!(swap(&l.w), CopyStep::Swapped { .. }));
    assert_eq!(l.state(), l.restored());
    assert!(!has_data_lost(&l.w));
    served("listed beside the merged file");

    let all = beside(&l.catalogue(), &l.f);
    assert!(all.contains(&l.f) && all.len() > 1);
    merge_into(&l.r, &l.w, &all, 1 << 42);
    assert!(!beside(&l.catalogue(), &l.f).contains(&l.f));
    served("merged again");
    l.w.shutdown().unwrap();
    let w = Writer::open(&l.r.config).unwrap();
    assert_eq!(state_of(&w.losses(), &l.f), l.restored());
    served("after a restart");
    w.shutdown().unwrap();
}
