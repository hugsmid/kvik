//! Golden outputs of each statement form, the same on both backends.

mod common;

use common::{BACKENDS, fixture, lit, render};

fn statements(f: &common::Fixture) -> Vec<(&'static str, String)> {
    let (p, d) = (f.power.0, f.door.0);
    vec![
        ("series", "SELECT * FROM series ORDER BY series_id".into()),
        (
            "facts",
            format!(
                "SELECT * FROM facts WHERE t >= {} AND t < {} ORDER BY series_id, t, sequence",
                lit(0),
                lit(25)
            ),
        ),
        (
            "facts_aggregate",
            "SELECT series_id, count(*) AS n, min(value) AS lo, max(value) AS hi \
             FROM facts WHERE series_id IN (1, 2) GROUP BY series_id ORDER BY series_id"
                .into(),
        ),
        (
            "facts_as_of",
            format!(
                "SELECT series_id, t, sequence, value FROM facts_as_of({}, {}) WHERE series_id = {p} ORDER BY t",
                f.first.generation, f.first.sequence
            ),
        ),
        (
            "facts_as_of_time",
            format!(
                "SELECT series_id, t, sequence, value FROM facts_as_of_time(TIMESTAMP '{}') \
                 WHERE series_id = {p} ORDER BY t",
                jiff::Timestamp::from_nanosecond(f.between.0.into()).unwrap()
            ),
        ),
        (
            "facts_history",
            format!(
                "SELECT series_id, t, sequence, value, revise FROM facts_history() \
                 WHERE series_name = 'site/a/power' AND t < {} ORDER BY t, sequence",
                lit(10)
            ),
        ),
        ("latest", "SELECT * FROM latest ORDER BY series_id".into()),
        (
            "buckets",
            format!("SELECT * FROM buckets({p}, {}, {}, 4)", lit(0), lit(60)),
        ),
        (
            "buckets_raw",
            format!(
                "SELECT series_id, raw, \"from\", value FROM buckets('site/a/power', {}, {}, 100)",
                lit(0),
                lit(30)
            ),
        ),
        (
            "window",
            format!("SELECT * FROM window({p}, {}, {}, 'avg')", lit(0), lit(60)),
        ),
        (
            "window_time_in_state",
            format!(
                "SELECT series_id, value, count, coverage_s FROM window({d}, {}, {}, 'time_in_state', true)",
                lit(0),
                lit(60)
            ),
        ),
        (
            "join",
            format!(
                "SELECT s.series_name, w.value FROM series s \
                 JOIN window({p}, {}, {}, 'max') w ON s.series_id = w.series_id",
                lit(0),
                lit(60)
            ),
        ),
    ]
}

#[test]
fn every_statement_form_renders_the_same_golden_table_on_both_backends() {
    let mut seen: Vec<Vec<(&'static str, String)>> = Vec::new();
    for backend in BACKENDS {
        let f = fixture(backend, "golden");
        let r = f.store.reader();
        seen.push(
            statements(&f)
                .into_iter()
                .map(|(name, q)| (name, render(&r, &q)))
                .collect(),
        );
    }
    for ((name, model), (_, durable)) in seen[0].iter().zip(&seen[1]) {
        assert_eq!(model, durable, "{name}");
        insta::assert_snapshot!(*name, model);
    }
}
