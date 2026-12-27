//! `range`, `at` and `summary`, pinned (the query design's section 6; A1.6 QE-2).

mod common;

use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use common::{Fixture, T0, block_on};
use kvik::env::{Env, Fs, ManualClock, MemFs};
use kvik::{
    CompactionConfig, Kind, Reading, SeriesSpec, Store, StoreConfig, Timestamp, Value, ValueType,
};

const SPAN: &str = "--from 2025-12-31T23:58:00Z --to 2026-01-01T00:00:01Z";

#[test]
fn range_streams_the_facts_of_one_series_in_every_format() {
    let f = Fixture::new();
    let cmd = format!("range site/meter/power {SPAN}");
    insta::assert_snapshot!(f.run(&cmd).unwrap());
    insta::assert_snapshot!("range_csv", f.run(&format!("{cmd} --format csv")).unwrap());
    insta::assert_snapshot!(
        "range_jsonl",
        f.run(&format!("{cmd} --format jsonl")).unwrap()
    );
    insta::assert_snapshot!(
        "range_history_zone",
        f.run(&format!("{cmd} --view history --zone Etc/GMT-2"))
            .unwrap()
    );
}

#[test]
fn a_range_cut_by_its_limit_exits_zero_with_a_truncation_line() {
    let f = Fixture::new();
    let cmd = format!("range site/meter/power {SPAN}");
    let cut = f.run(&format!("{cmd} --limit 1")).unwrap();
    insta::assert_snapshot!(cut);
    let jsonl = f.run(&format!("{cmd} --limit 1 --format jsonl")).unwrap();
    assert!(jsonl.ends_with(
        "{\"note\":\"truncated\",\"text\":\"truncated: the first 1 of the range's facts (--limit 1); more follow\"}\n"
    ), "{jsonl}");
    let whole = f.run(&format!("{cmd} --limit 2")).unwrap();
    assert!(!whole.contains("truncated"), "{whole}");
    assert_eq!(whole, f.run(&cmd).unwrap());
}

#[test]
fn range_and_at_answer_in_the_view_asked_for() {
    let f = Fixture::new();
    let store = f.store.as_ref().unwrap();
    block_on(store.emit_with(
        &[Reading::new(f.ids[0], f.at(-60), Value::F64(500.0))],
        kvik::Intent::Revise,
    ))
    .unwrap();
    let cmd = format!("range site/meter/power {SPAN} --format csv");
    let current = f.run(&cmd).unwrap();
    let history = f.run(&format!("{cmd} --view history")).unwrap();
    let before = f.run(&format!("{cmd} --view as-of:0:9")).unwrap();
    assert_eq!(current, f.run(&format!("{cmd} --view current")).unwrap());
    assert!(
        current.contains(",500,") && !current.contains(",412.5,"),
        "{current}"
    );
    assert!(
        history.contains(",500,") && history.contains(",412.5,"),
        "{history}"
    );
    assert!(
        !before.contains(",500,") && before.contains(",412.5,"),
        "{before}"
    );
    let at = "at site/meter/power 2025-12-31T23:59:30Z --format csv";
    assert!(f.run(at).unwrap().contains(",500,"));
    assert!(
        f.run(&format!("{at} --view as-of:0:9"))
            .unwrap()
            .contains(",412.5,")
    );
}

#[test]
fn range_and_at_need_exactly_one_series() {
    let f = Fixture::new();
    for cmd in [
        format!("range site/meter/* {SPAN}"),
        format!("range no/such/series {SPAN}"),
        "at site/*/* 2026-01-01T00:00:00Z".to_owned(),
    ] {
        assert!(
            matches!(f.run(&cmd), Err(kvik_cli::Error::Usage(_))),
            "{cmd}"
        );
    }
}

#[test]
fn at_shows_the_fact_in_force_or_none() {
    let f = Fixture::new();
    insta::assert_snapshot!(
        "at_jsonl",
        f.run("at site/meter/watts 2026-01-01T00:00:00Z --format jsonl")
            .unwrap()
    );
    insta::assert_snapshot!(f.run("at site/meter/watts 2025-12-31T23:59:30Z").unwrap());
    insta::assert_snapshot!(
        "at_before_any_fact",
        f.run("at site/meter/power 2025-12-31T00:00:00Z --format csv")
            .unwrap()
    );
}

#[test]
fn summary_gives_buckets_points_and_calendar_windows_of_several_series() {
    let f = Fixture::new();
    insta::assert_snapshot!(
        "summary_every",
        f.run(&format!("summary site/meter/* {SPAN} --every 1m"))
            .unwrap()
    );
    insta::assert_snapshot!(
        "summary_points_csv",
        f.run(&format!("summary site/meter/* {SPAN} --format csv"))
            .unwrap()
    );
    insta::assert_snapshot!(
        "summary_calendar_zone",
        f.run("summary site/meter/* --from 2025-12-31T00:00:00Z --to 2026-01-01T12:00:00Z --calendar day --agg count --zone Etc/GMT-2")
            .unwrap()
    );
    insta::assert_snapshot!(
        "summary_calendar_jsonl",
        f.run("summary site/meter/* --from 2025-12-31T00:00:00Z --to 2026-01-01T00:00:01Z --calendar day --agg max --format jsonl")
            .unwrap()
    );
}

#[test]
fn a_calendar_day_past_the_time_range_is_an_error() {
    let e = Fixture::new()
        .run("summary site/meter/power --from 2262-04-10T00:00:00Z --to 2262-04-11T12:00:00Z --calendar day --zone Etc/UTC")
        .unwrap_err();
    assert!(e.to_string().contains("outside the time range"), "{e}");
}

fn kvc(fs: &MemFs, dir: &Path) -> usize {
    fs.read_dir(&dir.join("data"))
        .map(|v| v.iter().filter(|e| e.name.ends_with(".kvc")).count())
        .unwrap_or(0)
}

/// A store a real writer compacted at least once, and the env it lives in.
fn compacted_store() -> (Env, PathBuf) {
    let clock = ManualClock::new(Timestamp(T0));
    let fs = MemFs::new();
    let mut env = Env::test(clock.clone());
    env.fs = std::sync::Arc::new(fs.clone());
    let dir = PathBuf::from("store");
    let mut config = StoreConfig::new(&dir, "Etc/UTC")
        .create_if_missing(true)
        .tree(kvik::TreeConfig::default().enabled(false))
        .compaction(CompactionConfig::default().enabled(true).run_bytes(1))
        .env(env.clone());
    config.log.seal_interval = Duration::from_secs(1);
    let store = block_on(Store::open(config)).unwrap();
    let id = block_on(store.define_series(SeriesSpec::new(
        "site/meter/power",
        Kind::Gauge {
            value: ValueType::F64,
        },
        "W",
    )))
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut i = 0i64;
    while kvc(&fs, &dir) == 0 {
        assert!(Instant::now() < deadline, "no compacted file");
        block_on(store.emit(&[Reading::new(
            id,
            Timestamp(clock.wall().0),
            Value::F64(i as f64),
        )]))
        .unwrap();
        clock.advance(Duration::from_secs(2));
        let _ = store.tick();
        thread::sleep(Duration::from_millis(20));
        i += 1;
    }
    block_on(store.shutdown()).unwrap();
    (env, dir)
}

#[test]
fn the_source_line_tells_a_log_only_store_from_a_compacted_one() {
    let f = Fixture::new();
    let log = f.run(&format!("range site/meter/power {SPAN}")).unwrap();
    insta::assert_snapshot!(
        "source_log_only",
        log.lines()
            .filter(|l| l.starts_with('#'))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let (env, dir) = compacted_store();
    let args: Vec<String> = "range site/meter/power --from 2026-01-01T00:00:00Z --to 2026-01-02T00:00:00Z --format jsonl"
        .split_whitespace()
        .map(String::from)
        .collect();
    let mut out = Vec::new();
    kvik_cli::run(&args, Some(dir), env, &mut out).unwrap();
    let out = String::from_utf8(out).unwrap();
    assert!(
        out.lines().filter(|l| l.contains("\"t\":")).count() > 0,
        "{out}"
    );
    let note: Vec<&str> = out.lines().filter(|l| l.contains("\"note\"")).collect();
    // The count of compacted files depends on how far the writer got by shutdown.
    let shape: Vec<String> = note
        .iter()
        .map(|l| l.split(" (").next().unwrap().to_owned())
        .collect();
    insta::assert_snapshot!("source_compacted", shape.join("\n"));
}

#[test]
fn summary_buckets_carry_sum_increase_and_resets_so_a_counter_has_an_answer() {
    let f = Fixture::new();
    let out = f
        .run(&format!(
            "summary site/meter/energy {SPAN} --every 1m --format csv"
        ))
        .unwrap();
    let mut lines = out.lines();
    let head: Vec<&str> = lines.next().unwrap().split(',').collect();
    let col = |n: &str| {
        head.iter()
            .position(|h| *h == n)
            .unwrap_or_else(|| panic!("no {n} column"))
    };
    let (inc, resets) = (col("increase"), col("resets"));
    col("sum");
    let full: Vec<&str> = lines.nth(1).unwrap().split(',').collect();
    assert!(!full[inc].is_empty() || !full[resets].is_empty(), "{out}");
}

/// Spec §5.6: the tool finds the damage as it reads the log, so its values are the facts' and not a stored node's.
#[test]
fn summary_over_unrecorded_damage_gives_the_facts_and_exits_with_the_loss() {
    let mut f = Fixture::new();
    f.shut();
    f.reopen();
    f.clock.advance(Duration::from_secs(4 * 3_600));
    let peak = 7_777.25;
    f.emit(&[Reading::new(f.ids[0], f.at(-3 * 3_600), Value::F64(peak))]);
    f.emit(&[Reading::new(f.ids[0], f.at(-2 * 3_600), Value::F64(5.0))]);
    f.store.as_ref().unwrap().settle().unwrap();
    f.shut();
    let tree = kvik::env::Fs::read_dir(&f.fs, &f.dir.join("tree")).unwrap();
    assert!(!tree.is_empty());
    let args = "summary site/meter/power --from 2026-01-01T00:00:00Z --to 2026-01-01T03:00:00Z \
                --every 1h --format csv";
    let before = f.run(args).unwrap();
    assert!(before.contains("7777.25"), "{before}");
    f.damage(peak);
    let (out, done) = f.run_both(args, f.env.clone());
    assert!(!out.contains("7777.25") && out.contains(",5,"), "{out}");
    let e = done.unwrap_err().to_string();
    assert!(e.contains("data_lost corruption"), "{e}");
}
