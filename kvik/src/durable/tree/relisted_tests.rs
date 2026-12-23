use kvik_log::entries::Entry;

use super::*;
use crate::durable::registry::definition_of;
use crate::series::{Kind, SeriesSpec, ValueType};

const K: LogPos = LogPos {
    generation: 1,
    sequence: 100,
};

fn file(file_id: u64) -> FileRef {
    FileRef {
        kind: kvik_files::desc::kind::COMPACTED,
        file_id,
    }
}

fn owed(epoch: u64, span: Option<(i64, i64)>, names: Option<(&str, &str)>) -> Relisted {
    Relisted {
        file: file(1),
        epoch,
        span,
        names: names.map(|(a, b)| (a.into(), b.into())),
    }
}

/// Series 1 `a/b/c`, 2 `a/b/d` and 3 `b/b/c`.
fn registry() -> Registry {
    let mut r = Registry::default();
    for (id, name) in [(1, "a/b/c"), (2, "a/b/d"), (3, "b/b/c")] {
        let kind = Kind::Gauge {
            value: ValueType::F64,
        };
        let spec = SeriesSpec::new(name, kind, "W");
        let def = definition_of(&spec, id, std::time::Duration::from_secs(300)).unwrap();
        r.apply(&Entry::Definition(Box::new(def)));
    }
    r
}

#[test]
fn a_checkpoint_whose_cut_was_opened_before_the_listing_does_not_clear_the_marks() {
    let (d, r) = (Dirty::default(), registry());
    d.relist([owed(5, Some((0, DAY)), None)]);
    let before = d.mark_relisted(&r, K, 4);
    assert_eq!((before.len(), d.len()), (0, 0), "the cut lacks the rows");
    d.relist_done(&before);
    assert!(d.relisted());
    let after = d.mark_relisted(&r, K, 5);
    let (keys, days, rebuild) = d.take();
    let want: Vec<Day> = (1..=3).flat_map(|s| [(s, 0), (s, DAY)]).collect();
    assert_eq!((keys.len(), &days, rebuild.len()), (0, &want, 0));
    d.cleared(&keys, &days, &rebuild, K);
    assert!(d.relisted(), "owed until the checkpoint says so");
    d.relist_done(&after);
    assert!(!d.relisted() && d.len() == 0);
}

#[test]
fn a_file_listed_again_while_a_checkpoint_runs_stays_owed_after_it() {
    let (d, r) = (Dirty::default(), registry());
    d.relist([owed(5, Some((0, 0)), None)]);
    let done = d.mark_relisted(&r, K, 9);
    let late = Relisted {
        file: file(2),
        ..owed(9, Some((0, 0)), None)
    };
    d.relist([late.clone()]);
    d.relist_done(&done);
    assert_eq!(d.mark_relisted(&r, K, 9), [late]);
}

#[test]
fn a_split_part_marks_the_series_of_its_name_range_alone() {
    let (d, r) = (Dirty::default(), registry());
    d.relist([owed(1, Some((5, 5)), Some(("a/b/d", "a/c/a")))]);
    d.mark_relisted(&r, K, 1);
    assert_eq!(d.take().1, [(2, 0)]);
}

#[test]
fn a_span_of_more_days_than_the_set_holds_or_none_marks_the_series_for_rebuilding() {
    for span in [None, Some((0, i64::MAX)), Some((i64::MIN, i64::MAX))] {
        let (d, r) = (Dirty::default(), registry());
        d.relist([owed(1, span, None)]);
        d.mark_relisted(&r, K, 1);
        let (keys, days, rebuild) = d.take();
        assert!(keys.is_empty() && days.is_empty(), "{span:?}");
        assert_eq!(rebuild, BTreeSet::from([1, 2, 3]), "{span:?}");
    }
}

#[test]
fn a_day_mark_takes_the_pairs_under_it_and_outlives_a_call_not_offered() {
    let (d, r) = (Dirty::default(), registry());
    d.begin(&[(1, QUARTER)]);
    d.relist([owed(1, Some((0, 0)), Some(("a/b/c", "a/b/c")))]);
    d.mark_relisted(&r, K, 1);
    assert!(d.routing_holds());
    assert_eq!(d.covering((1, 0)), Some((1, 1, K)));
    d.settle(&[(1, QUARTER)], Ok(None));
    assert_eq!(d.covering((1, 0)), Some((1, 0, K)));
}
