use std::collections::BTreeMap;

use kvik_model::labels as m;
use kvik_model::registry::{Registry, RegistryEvent, SeriesOptions};
use kvik_model::types::{Kind, Position, SeriesId, ValueType};
use proptest::prelude::*;

use super::*;

const DEFINED: u32 = 3;
const SERIES: u32 = 4;
const KEYS: [&str; 3] = ["a", "b", "room"];
const VALUES: [&str; 2] = ["x", "y"];
const FROMS: [Option<i64>; 4] = [None, Some(-5), Some(0), Some(10)];
const TIMES: [i64; 7] = [i64::MIN, -5, 0, 5, 10, 20, i64::MAX];

fn defined(id: u32) -> bool {
    (1..=DEFINED).contains(&id)
}

fn registry() -> Registry {
    let mut r = Registry::default();
    for i in 0..DEFINED {
        let ev = r
            .plan_define(
                &format!("plant/dev-{i}/temperature"),
                Kind::Gauge,
                ValueType::Number,
                "degC",
                None,
                SeriesOptions::default(),
                100,
            )
            .unwrap()
            .unwrap();
        r.apply(&ev);
    }
    r
}

fn mpos(p: LogPos) -> Position {
    Position::new(p.generation, p.sequence)
}

fn lpos(p: Position) -> LogPos {
    LogPos {
        generation: p.generation,
        sequence: p.sequence,
    }
}

fn meff(from: Option<i64>) -> m::Effective {
    from.map_or(m::Effective::Always, m::Effective::At)
}

fn mitem(op: &LabelOp) -> m::LabelItem {
    match op {
        LabelOp::Set(v) => m::LabelItem::Set(v.clone()),
        LabelOp::Remove => m::LabelItem::Remove,
        LabelOp::Withdraw => m::LabelItem::Withdraw,
    }
}

fn mentry(r: &LabelRow) -> m::LabelEntry {
    m::LabelEntry {
        position: mpos(r.pos),
        recorded_at: r.recorded_at,
        series: SeriesId(r.id),
        from: meff(r.from),
        items: r
            .items
            .iter()
            .map(|(k, op)| (k.clone(), mitem(op)))
            .collect(),
    }
}

fn mview(v: LabelView) -> m::LabelView {
    match v {
        LabelView::Current => m::LabelView::Current,
        LabelView::AsOf(p) => m::LabelView::AsOf(mpos(p)),
        LabelView::AsOfTime(t) => m::LabelView::AsOfTime(t),
    }
}

fn mversion(v: &LabelVersion, id: u32) -> m::LabelVersion {
    m::LabelVersion {
        series: SeriesId(id),
        key: v.key.clone(),
        from: meff(v.from),
        position: mpos(v.pos),
        recorded_at: v.recorded_at,
        item: mitem(&v.item),
        superseded: v.superseded,
    }
}

fn merror(e: &LabelError) -> m::LabelError {
    match e.clone() {
        LabelError::UnknownSeries(id) => m::LabelError::UnknownSeries(SeriesId(id)),
        LabelError::BadKey { key } => m::LabelError::BadKey { key },
        LabelError::Reserved { key } => m::LabelError::Reserved { key },
        LabelError::BadValue { key } => m::LabelError::BadValue { key },
        LabelError::Duplicate { key } => m::LabelError::Duplicate { key },
        LabelError::TooManyItems => m::LabelError::TooManyItems,
        LabelError::TooManyKeys { limit } => m::LabelError::TooManyKeys { limit },
        LabelError::SeriesLimit { limit } => m::LabelError::SeriesLimit { limit },
        LabelError::StoreLimit { which, limit } => m::LabelError::StoreLimit {
            which: match which {
                StoreLimit::Versions => m::StoreLimit::Versions,
                StoreLimit::Bytes => m::StoreLimit::Bytes,
            },
            limit,
        },
    }
}

fn arb_op() -> impl Strategy<Value = LabelOp> {
    prop_oneof![
        3 => (0..VALUES.len()).prop_map(|v| LabelOp::Set(VALUES[v].to_string())),
        1 => Just(LabelOp::Remove),
        1 => Just(LabelOp::Withdraw),
    ]
}

fn arb_items() -> impl Strategy<Value = Vec<(String, LabelOp)>> {
    proptest::sample::subsequence(KEYS.to_vec(), 1..=KEYS.len())
        .prop_flat_map(|keys| {
            let n = keys.len();
            (Just(keys), proptest::collection::vec(arb_op(), n))
        })
        .prop_map(|(keys, ops)| keys.into_iter().map(String::from).zip(ops).collect())
}

/// An item some check refuses, or a key repeated.
fn arb_bad_item() -> impl Strategy<Value = (String, LabelOp)> {
    prop_oneof![
        Just(("Bad".to_string(), set("x"))),
        Just(("site".to_string(), set("x"))),
        Just(("kvik_x".to_string(), LabelOp::Remove)),
        Just(("a".to_string(), set(""))),
        Just(("a".to_string(), set("\u{7f}"))),
        Just(("room".to_string(), LabelOp::Withdraw)),
    ]
}

/// `(id, from, items, recorded_at)` before positions are given.
type Change = (u32, Option<i64>, Vec<(String, LabelOp)>, i64);

fn arb_change() -> impl Strategy<Value = Change> {
    (
        1..=SERIES,
        proptest::sample::select(FROMS.to_vec()),
        arb_items(),
        -2i64..25,
    )
}

/// The kept chain of a history restored into generation 1 at `cut`:
/// generation 0 up to its restore position, then generation 1 from 1.
fn kept(gen0: &[Change], cut: usize, gen1: &[Change]) -> Vec<LabelRow> {
    let row = |generation, i: usize, c: &Change| LabelRow {
        pos: LogPos {
            generation,
            sequence: 2 * i as u64 + 1,
        },
        recorded_at: c.3,
        id: c.0,
        from: c.1,
        items: c.2.clone(),
    };
    gen0.iter()
        .take(cut)
        .enumerate()
        .map(|(i, c)| row(0, i, c))
        .chain(gen1.iter().enumerate().map(|(i, c)| row(1, i, c)))
        .collect()
}

fn views(rows: &[LabelRow]) -> Vec<LabelView> {
    let mut out = vec![LabelView::Current, LabelView::AsOf(LogPos::default())];
    for r in rows {
        out.push(LabelView::AsOf(r.pos));
        out.push(LabelView::AsOf(LogPos {
            sequence: r.pos.sequence + 1,
            ..r.pos
        }));
        out.push(LabelView::AsOfTime(r.recorded_at));
        out.push(LabelView::AsOfTime(r.recorded_at - 1));
    }
    out.push(LabelView::AsOfTime(i64::MIN));
    out.push(LabelView::AsOfTime(i64::MAX));
    out
}

fn assert_reads_equal(index: &LabelIndex, log: &m::LabelLog, reg: &Registry, rows: &[LabelRow]) {
    for id in 0..=SERIES + 1 {
        let s = SeriesId(id);
        for v in views(rows) {
            for t in TIMES {
                assert_eq!(
                    index.labels_at(defined, id, t, v),
                    log.labels_at(reg, s, t, mview(v)),
                    "labels_at series {id} t {t} view {v:?}"
                );
            }
        }
        let history: Vec<_> = index
            .history(defined, id)
            .iter()
            .map(|v| mversion(v, id))
            .collect();
        assert_eq!(history, log.history(reg, s), "history of {id}");
    }
    for t in TIMES {
        assert_eq!(
            index.keys(defined, t),
            log.label_keys(reg, t),
            "keys at {t}"
        );
        for key in KEYS {
            assert_eq!(
                index.values(defined, key, t),
                log.label_values(reg, key, t),
                "values of {key} at {t}"
            );
        }
    }
    assert_eq!(index.orphaned(defined), log.orphaned_entries(reg) as u64);
}

fn arb_limits() -> impl Strategy<Value = Limits> {
    (1u64..12, 1u64..30, 48u64..700).prop_map(|(per, all, bytes)| Limits {
        versions_per_series: per,
        versions: all,
        bytes,
    })
}

fn arb_call() -> impl Strategy<Value = Call> {
    let labels = proptest::sample::subsequence(KEYS.to_vec(), 1..=KEYS.len()).prop_flat_map(|k| {
        let n = k.len();
        (
            Just(k),
            proptest::collection::vec(proptest::sample::select(VALUES.to_vec()), n),
        )
            .prop_map(|(k, v)| {
                k.into_iter()
                    .zip(v)
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect::<Vec<_>>()
            })
    });
    prop_oneof![
        3 => arb_change().prop_map(|c| Call::Set {
            id: c.0,
            from: c.1,
            items: c.2,
        }),
        1 => (arb_change(), arb_bad_item(), 0usize..4).prop_map(|(c, bad, at)| {
            let mut items = c.2;
            items.insert(at.min(items.len()), bad);
            Call::Set { id: c.0, from: c.1, items }
        }),
        1 => (0..=SERIES, labels.clone(), proptest::sample::select(TIMES.to_vec()))
            .prop_map(|(id, labels, now)| Call::Declare { id, labels, now }),
        1 => (SERIES + 1..=SERIES + 3, labels).prop_map(|(id, labels)| Call::Define { id, labels }),
    ]
}

/// The model's answer to `calls`: one `set_labels_many` of the `Set` calls,
/// or one `declare`; with its new entries and `resolves_at`.
type ModelAnswer = Result<(Vec<m::LabelEntry>, u32, u32, Option<Position>), m::LabelError>;

fn model_plan(
    log: &m::LabelLog,
    reg: &Registry,
    limits: &Limits,
    calls: &[Call],
    batch: m::Batch,
) -> ModelAnswer {
    let limits = m::LabelLimits {
        versions_per_series: limits.versions_per_series,
        versions: limits.versions,
        bytes: limits.bytes,
    };
    let mut next = log.clone();
    let outcome = match calls {
        [Call::Declare { id, labels, now }] => {
            let labels: Vec<(&str, &str)> = labels
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            next.declare(reg, &limits, SeriesId(*id), &labels, *now, batch)?
        }
        _ => {
            // As `Model::define_many`: define in the registry, then label from `Always`.
            let mut reg = reg.clone();
            for c in calls {
                if let Call::Define { id, .. } = c {
                    reg.apply(&RegistryEvent::Define {
                        id: SeriesId(*id),
                        name: format!("plant/new-{id}/temperature"),
                        kind: Kind::Gauge,
                        value_type: ValueType::Number,
                        unit: "degC".into(),
                        staleness: None,
                        options: SeriesOptions::default(),
                    });
                }
            }
            let changes: Vec<_> = calls
                .iter()
                .map(|c| match c {
                    Call::Set { id, from, items } => (
                        SeriesId(*id),
                        meff(*from),
                        items
                            .iter()
                            .fold(m::LabelChange::new(), |ch, (k, op)| ch.item(k, mitem(op))),
                    ),
                    Call::Define { id, labels } => (
                        SeriesId(*id),
                        m::Effective::Always,
                        labels
                            .iter()
                            .fold(m::LabelChange::new(), |ch, (k, v)| ch.set(k, v)),
                    ),
                    Call::Declare { .. } => unreachable!("a declare is planned alone"),
                })
                .collect();
            next.set_labels_many(&reg, &limits, &changes, batch)?
        }
    };
    let added = next.entries()[log.entries().len()..].to_vec();
    Ok((
        added,
        outcome.recorded,
        outcome.duplicates,
        outcome.resolves_at,
    ))
}

fn index_plan(index: &LabelIndex, limits: &Limits, calls: &[Call], batch: m::Batch) -> ModelAnswer {
    let plan = index.plan(limits, defined, calls).map_err(|e| merror(&e))?;
    let mut pos = batch.first;
    let mut last = None;
    let added = plan
        .entries
        .iter()
        .map(|(id, from, items)| {
            let row = LabelRow {
                pos: lpos(pos),
                recorded_at: batch.recorded_at,
                id: *id,
                from: *from,
                items: items.clone(),
            };
            last = Some(pos);
            pos = pos.next();
            mentry(&row)
        })
        .collect();
    let resolves = plan.matched.map(mpos).max(last);
    Ok((added, plan.recorded, plan.duplicates, resolves))
}

fn check_history(gen0: &[Change], cut: usize, gen1: &[Change]) {
    let reg = registry();
    let rows = kept(gen0, cut, gen1);
    let index = LabelIndex::load(rows.clone()).unwrap();
    let log = m::LabelLog::replay(rows.iter().map(mentry));
    assert_reads_equal(&index, &log, &reg, &rows);
}

fn check_calls(rows: &[LabelRow], limits: &Limits, calls: &[Call]) {
    let reg = registry();
    let index = LabelIndex::load(rows.to_vec()).unwrap();
    let log = m::LabelLog::replay(rows.iter().map(mentry));
    let first = rows
        .last()
        .map_or(Position::new(1, 1), |r| mpos(r.pos).next());
    let batch = m::Batch {
        first,
        recorded_at: 30,
    };
    assert_eq!(
        index_plan(&index, limits, calls, batch),
        model_plan(&log, &reg, limits, calls, batch),
        "calls {calls:?}"
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(
        std::env::var("PROPTEST_CASES").ok().and_then(|c| c.parse().ok()).unwrap_or(256)
    ))]

    #[test]
    fn index_reads_equal_label_log_across_a_restore(
        gen0 in proptest::collection::vec(arb_change(), 0..12),
        cut in 0usize..13,
        gen1 in proptest::collection::vec(arb_change(), 0..8),
    ) {
        check_history(&gen0, cut, &gen1);
    }

    #[test]
    fn index_plan_equals_label_log_calls(
        gen0 in proptest::collection::vec(arb_change(), 0..10),
        limits in arb_limits(),
        calls in proptest::collection::vec(arb_call(), 1..4),
    ) {
        let rows = kept(&gen0, gen0.len(), &[]);
        let calls: Vec<Call> = match calls.iter().find(|c| matches!(c, Call::Declare { .. })) {
            Some(d) => vec![d.clone()],
            None => {
                let mut seen = std::collections::BTreeSet::new();
                calls
                    .into_iter()
                    .filter(|c| !matches!(c, Call::Define { id, .. } if !seen.insert(*id)))
                    .collect()
            }
        };
        check_calls(&rows, &limits, &calls);
    }

    #[test]
    fn a_clone_is_unchanged_by_later_applies(
        rows in proptest::collection::vec(arb_change(), 1..10),
        split in 0usize..10,
    ) {
        let all = kept(&rows, rows.len(), &[]);
        let split = split.min(all.len());
        let mut index = LabelIndex::load(all[..split].to_vec()).unwrap();
        let before = index.clone();
        for r in &all[split..] {
            index.apply(r.clone());
        }
        prop_assert_eq!(&before, &LabelIndex::load(all[..split].to_vec()).unwrap());
        prop_assert_eq!(&index, &LabelIndex::load(all).unwrap());
    }
}

fn row(
    seq: u64,
    recorded_at: i64,
    id: u32,
    from: Option<i64>,
    items: &[(&str, LabelOp)],
) -> LabelRow {
    LabelRow {
        pos: LogPos {
            generation: 0,
            sequence: seq,
        },
        recorded_at,
        id,
        from,
        items: items
            .iter()
            .map(|(k, op)| (k.to_string(), op.clone()))
            .collect(),
    }
}

fn set(v: &str) -> LabelOp {
    LabelOp::Set(v.to_string())
}

#[test]
fn load_refuses_rows_that_do_not_rise() {
    let rows = vec![
        row(2, 0, 1, None, &[("a", set("x"))]),
        row(2, 0, 1, None, &[("b", set("x"))]),
    ];
    let p = LogPos {
        generation: 0,
        sequence: 2,
    };
    assert_eq!(LabelIndex::load(rows), Err(NotRising { after: p, at: p }));
}

#[test]
fn as_of_time_stops_at_the_first_row_committed_after_t() {
    let rows = vec![
        row(1, 10, 1, None, &[("a", set("x"))]),
        row(2, 30, 1, None, &[("a", set("y"))]),
        row(3, 20, 1, None, &[("b", set("x"))]),
    ];
    let index = LabelIndex::load(rows).unwrap();
    let at = |t| index.labels_at(defined, 1, 0, LabelView::AsOfTime(t));
    assert_eq!(at(25), BTreeMap::from([("a".into(), "x".into())]));
    assert_eq!(at(9), BTreeMap::new());
}

#[test]
fn as_of_includes_the_position_itself_across_generations() {
    let mut rows = vec![row(5, 0, 1, None, &[("a", set("x"))])];
    rows.push(LabelRow {
        pos: LogPos {
            generation: 1,
            sequence: 1,
        },
        ..row(0, 0, 1, None, &[("a", set("y"))])
    });
    let index = LabelIndex::load(rows).unwrap();
    let p = |generation, sequence| {
        LabelView::AsOf(LogPos {
            generation,
            sequence,
        })
    };
    let x = BTreeMap::from([("a".to_string(), "x".to_string())]);
    assert_eq!(index.labels_at(defined, 1, 0, p(0, 5)), x);
    assert_eq!(index.labels_at(defined, 1, 0, p(0, 4)), BTreeMap::new());
    assert_eq!(index.labels_at(defined, 1, 0, p(0, u64::MAX)), x);
    assert_eq!(
        index.labels_at(defined, 1, 0, p(1, 1)),
        BTreeMap::from([("a".to_string(), "y".to_string())])
    );
}

#[test]
fn duplicate_rule_compares_the_version_at_its_own_from_not_the_one_in_force() {
    let rows = vec![
        row(1, 0, 1, None, &[("a", set("x"))]),
        row(2, 0, 1, Some(10), &[("a", set("y"))]),
    ];
    let index = LabelIndex::load(rows).unwrap();
    let limits = Limits {
        versions_per_series: 100,
        versions: 100,
        bytes: 10_000,
    };
    let call = |from| Call::Set {
        id: 1,
        from,
        items: vec![("a".to_string(), set("x"))],
    };
    let dup = index.plan(&limits, defined, &[call(None)]).unwrap();
    assert_eq!((dup.recorded, dup.duplicates), (0, 1));
    assert_eq!(dup.matched.map(|p| p.sequence), Some(1));
    let fresh = index.plan(&limits, defined, &[call(Some(20))]).unwrap();
    assert_eq!((fresh.recorded, fresh.duplicates), (1, 0));
}

#[test]
fn a_definition_skips_the_unknown_series_check_and_keeps_the_limits() {
    let index = LabelIndex::default();
    let limits = Limits {
        versions_per_series: 1,
        versions: 100,
        bytes: 10_000,
    };
    let labels = vec![("a".to_string(), "x".to_string())];
    let plan = index
        .plan(
            &limits,
            defined,
            &[Call::Define {
                id: 9,
                labels: labels.clone(),
            }],
        )
        .unwrap();
    assert_eq!(
        plan.entries,
        vec![(9, None, vec![("a".to_string(), set("x"))])]
    );
    let two = vec![labels[0].clone(), ("b".to_string(), "x".to_string())];
    assert_eq!(
        index.plan(&limits, defined, &[Call::Define { id: 9, labels: two }]),
        Err(LabelError::SeriesLimit { limit: 1 })
    );
}

const WIDE: Limits = Limits {
    versions_per_series: 1_000,
    versions: 1_000,
    bytes: 1_000_000,
};

fn key_sets(range: std::ops::Range<usize>) -> Vec<(String, LabelOp)> {
    range
        .map(|i| (format!("k{i}"), LabelOp::Set("x".into())))
        .collect()
}

fn index_outcome(rows: &[LabelRow], calls: &[Call]) -> ModelAnswer {
    check_calls(rows, &WIDE, calls);
    let batch = m::Batch {
        first: rows
            .last()
            .map_or(Position::new(1, 1), |r| mpos(r.pos).next()),
        recorded_at: 30,
    };
    index_plan(
        &LabelIndex::load(rows.to_vec()).unwrap(),
        &WIDE,
        calls,
        batch,
    )
}

fn borrowed(v: &[(String, LabelOp)]) -> Vec<(&str, LabelOp)> {
    v.iter().map(|(k, op)| (k.as_str(), op.clone())).collect()
}

fn set_call(id: u32, items: Vec<(String, LabelOp)>) -> Call {
    Call::Set {
        id,
        from: None,
        items,
    }
}

#[test]
fn a_change_of_64_items_is_planned_and_65_is_refused_as_too_many_items() {
    assert!(index_outcome(&[], &[set_call(1, key_sets(0..64))]).is_ok());
    assert_eq!(
        index_outcome(&[], &[set_call(1, key_sets(0..65))]),
        Err(m::LabelError::TooManyItems)
    );
}

#[test]
fn keys_counted_over_rows_with_remove_only_keys_allow_64_and_refuse_65() {
    let sets: Vec<(String, LabelOp)> = key_sets(0..32);
    let removes: Vec<(String, LabelOp)> = (32..63)
        .map(|i| (format!("k{i}"), LabelOp::Remove))
        .collect();
    let rows = [
        row(1, 1, 1, None, &borrowed(&sets)),
        row(2, 2, 1, Some(0), &borrowed(&removes)),
    ];
    assert!(index_outcome(&rows, &[set_call(1, key_sets(63..64))]).is_ok());
    assert!(matches!(
        index_outcome(&rows, &[set_call(1, key_sets(63..65))]),
        Err(m::LabelError::TooManyKeys { .. })
    ));
}

#[test]
fn a_definition_carrying_65_labels_is_refused_as_too_many_items() {
    let labels = (0..65)
        .map(|i| (format!("k{i}"), "x".to_string()))
        .collect();
    assert_eq!(
        index_outcome(
            &[],
            &[Call::Define {
                id: SERIES + 1,
                labels
            }]
        ),
        Err(m::LabelError::TooManyItems)
    );
}
