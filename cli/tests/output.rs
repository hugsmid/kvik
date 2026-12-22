//! The tool's output, pinned (the query design's section 6).

mod common;

use std::time::Duration;

use common::{Fixture, S, SEGMENT, T0, block_on};
use kvik::env::{Fs, OpenMode};
use kvik::{Kind, Reading, SeriesSpec, Timestamp, Value, ValueType};
use kvik_log::directory::series::SeriesDirectory;
use kvik_log::directory::status::{StatusFile, counter, flag, health, reason};
use kvik_log::directory::{self, Family, Frame};

#[test]
fn series_lists_names_kinds_units_aliases_and_latest_times() {
    let f = Fixture::new();
    insta::assert_snapshot!(f.run("series").unwrap());
    insta::assert_snapshot!(
        "series_pattern_csv",
        f.run("series site/hall/* --format csv").unwrap()
    );
}

#[test]
fn latest_shows_each_series_live_fact_at_one_cut_in_every_format() {
    let f = Fixture::new();
    insta::assert_snapshot!(f.run("latest").unwrap());
    insta::assert_snapshot!("latest_csv", f.run("latest --format csv").unwrap());
    insta::assert_snapshot!("latest_jsonl", f.run("latest --format jsonl").unwrap());
    insta::assert_snapshot!(
        "latest_zone",
        f.run("latest site/meter/* --zone Etc/GMT-2").unwrap()
    );
}

#[test]
fn latest_live_opens_with_the_static_answer() {
    let f = Fixture::new();
    insta::assert_snapshot!(f.run("latest --live --for 0ms --format csv").unwrap());
}

#[test]
fn tail_shows_facts_as_they_become_durable() {
    let mut f = Fixture::new();
    let env = f.env.clone();
    let dir = f.dir.clone();
    let run = std::thread::spawn(move || {
        let args: Vec<String> = "tail --format jsonl --interval 20ms --for 3s site/meter/*"
            .split_whitespace()
            .map(String::from)
            .collect();
        let mut out = Vec::new();
        kvik_cli::run(&args, Some(dir), env, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    });
    std::thread::sleep(Duration::from_millis(500));
    for k in 0..3 {
        f.emit(&[
            Reading::new(f.ids[0], f.at(0), Value::F64(430.0 + f64::from(k))),
            Reading::new(f.ids[3], f.at(0), Value::Text("not selected".into())),
        ]);
        f.clock.advance(Duration::from_millis(500));
        std::thread::sleep(Duration::from_millis(400));
    }
    let out = run.join().unwrap();
    let facts: Vec<String> = out
        .lines()
        .filter(|l| l.contains("\"event\":\"fact\""))
        .map(|l| l.split_once(',').map(|(_, rest)| rest.to_owned()).unwrap())
        .collect();
    insta::assert_snapshot!(facts.join("\n"));
    assert!(
        out.lines().next().unwrap().contains("\"event\":\"opened\""),
        "{out}"
    );
}

#[test]
fn tail_once_since_a_time_sends_the_facts_committed_after_it_then_stops() {
    let f = Fixture::new();
    insta::assert_snapshot!(
        f.run("tail --once --for 60s --since 2000-01-01T00:00:00Z --format csv site/meter/*")
            .unwrap()
    );
    let now = f.run("tail --once --for 60s --format csv").unwrap();
    assert!(!now.contains(",fact,"), "{now}");
    let later = f
        .run("tail --once --for 60s --since 2100-01-01T00:00:00Z --format csv")
        .unwrap();
    assert!(!later.contains(",fact,"), "{later}");
}

#[test]
fn tail_once_ends_when_the_last_read_of_its_catch_up_holds_no_selected_fact() {
    let mut f = Fixture::new();
    for (k, n) in [6_000, 6_000, 10].into_iter().enumerate() {
        let unselected: Vec<Reading> = (0..n)
            .map(|j| {
                Reading::new(
                    f.ids[3],
                    Timestamp(f.at(1 + k as i64).0 + j),
                    Value::Text("not selected".into()),
                )
            })
            .collect();
        f.emit(&unselected);
    }
    let started = std::time::Instant::now();
    let out = f
        .run("tail --once --for 60s --since 2000-01-01T00:00:00Z --format csv site/meter/*")
        .unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "ran {:?}",
        started.elapsed()
    );
    assert!(out.contains(",fact,"), "{out}");
}

/// Output without what the writer's own timing decides: its status file's content and size, and the bytes held.
fn steady(out: &str) -> String {
    assert!(
        out.lines()
            .any(|l| l.starts_with("status ") && l.contains(" health "))
            || out.lines().any(|l| l.contains("derived/*.stat")),
        "{out}"
    );
    out.lines()
        .filter(|l| {
            !l.starts_with("status ") && !l.contains("local_bytes") && !l.contains("*.stat")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn health_reports_position_losses_segments_leases_and_derived_files() {
    let mut f = Fixture::new();
    f.await_status();
    f.await_leases(3);
    f.await_segments();
    insta::assert_snapshot!("health_open", steady(&f.health()));
    f.shut();
    insta::assert_snapshot!("health_shut", steady(&f.health()));
}

#[test]
fn info_reports_the_descriptor_zone_tzdata_and_files_by_kind() {
    let mut f = Fixture::new();
    // A shutdown before the writer's start work is done writes no status file (A.18).
    f.await_status();
    f.await_segments();
    f.await_file("SCRUB");
    f.shut();
    insta::assert_snapshot!(steady(&f.run("info").unwrap()));
}

#[test]
fn a_store_that_is_not_there_is_an_error_not_an_empty_answer() {
    let f = Fixture::new();
    let v: Vec<String> = ["series", "--store", "elsewhere"].map(String::from).into();
    let mut out = Vec::new();
    let e = kvik_cli::run(&v, None, f.env.clone(), &mut out).unwrap_err();
    assert!(matches!(e, kvik_cli::Error::Open(_)), "{e}");
    assert!(out.is_empty());
}

/// `out` without the bytes held, which the writer's file sizes decide.
fn without_bytes(out: &str) -> String {
    out.lines()
        .filter(|l| !l.contains("local_bytes"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn a_loss_found_then_recorded_degrades_health_and_fails_static_answers_after_writing_them() {
    let mut f = Fixture::new();
    f.damage(1_204.25);
    f.await_status();
    f.await_segments();
    insta::assert_snapshot!("health_found_loss", steady(&unhealthy(&f, "data_lost")));
    for cmd in ["latest", "series"] {
        let (out, done) = f.run_both(cmd, f.env.clone());
        let e = done.unwrap_err();
        assert!(matches!(e, kvik_cli::Error::Losses(_)), "{e}");
        insta::assert_snapshot!(format!("{cmd}_with_a_loss"), format!("{out}\nerror: {e}"));
    }
    const SPAN: &str = "--from 2025-12-31T23:58:00Z --to 2026-01-01T00:00:01Z";
    for cmd in [
        format!("range site/meter/watts {SPAN}"),
        "at site/meter/watts 2026-01-01T00:00:00Z".to_owned(),
        format!("summary site/meter/* {SPAN} --every 1m"),
    ] {
        let (out, done) = f.run_both(&cmd, f.env.clone());
        let e = done.unwrap_err();
        assert!(matches!(e, kvik_cli::Error::Losses(_)), "{cmd}: {e}");
        assert!(
            out.lines().count() > 1,
            "{cmd}: the answer comes before the error\n{out}"
        );
    }
    // The store's own process finds it too; its next start records it (spec §3 Recovery rule 2).
    f.store.as_ref().unwrap().reader().snapshot().unwrap();
    f.shut();
    f.reopen();
    f.await_segments();
    f.shut();
    insta::assert_snapshot!("health_recorded_loss", steady(&unhealthy(&f, "data_lost")));
}

/// The table of a `health` that then fails with exit status 1, naming `why`.
fn unhealthy(f: &Fixture, why: &str) -> String {
    let (out, done) = f.run_both("health", f.env.clone());
    let e = done.unwrap_err();
    assert!(matches!(e, kvik_cli::Error::Unhealthy { .. }), "{e}");
    assert_eq!(e.exit_code(), 1);
    assert!(e.to_string().contains(why), "{e}");
    out
}

/// The `log bytes` figure of a `health` answer.
fn log_bytes(out: &str) -> u64 {
    let line = out
        .lines()
        .find(|l| l.starts_with("log") && l.contains(" bytes "))
        .unwrap();
    line.split_whitespace().last().unwrap().parse().unwrap()
}

#[test]
fn health_log_bytes_count_whole_segments_once_the_segment_created_ahead_is_filled() {
    let f = Fixture::with_held_fill();
    // No wait for the status file: `kvik-maint` creates the segment ahead before it writes derived files, so with the
    // fill held a status file may never come (Q-3402), which the exit status says (Q-13675).
    f.await_fill_held();
    let during = log_bytes(&f.run_both("health", f.env.clone()).0);
    f.release_fill();
    f.await_segments();
    let after = log_bytes(&f.run_both("health", f.env.clone()).0);
    assert!(during < after, "{during} {after}");
    assert!(
        (2 * SEGMENT..2 * SEGMENT + 65_536).contains(&after),
        "{after}"
    );
}

#[test]
fn health_shows_the_series_directory_and_every_status_field_at_a_fixed_clock() {
    let mut f = Fixture::with_seal_interval(Some(Duration::from_secs(1)));
    let id = f.store_id();
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while directory::generations(&f.fs, &f.dir, Family::Series).is_empty() {
        assert!(std::time::Instant::now() < deadline, "no series directory");
        std::thread::sleep(Duration::from_millis(50));
    }
    f.shut();
    // A first directory written before the fold reaches the sealed segment is rewritten once it does, so the latest
    // id is 1 or 2 by timing: the latest is pinned as id 1.
    let (frame, sdir) = directory::read_latest(&f.fs, &f.dir, Family::Series, |b| {
        SeriesDirectory::decode(b, &id)
    })
    .unwrap()
    .unwrap();
    directory::remove_family(&f.fs, &f.dir, Family::Series).unwrap();
    let frame = Frame {
        file_id: 1,
        ..frame
    };
    let bytes = sdir.encode(frame, id).unwrap();
    directory::write_file(&f.fs, &f.dir, Family::Series, 1, &bytes).unwrap();
    directory::remove_family(&f.fs, &f.dir, Family::Status).unwrap();
    let st = StatusFile {
        interval_ns: Some(60 * S as u64),
        health: health::DEGRADED,
        pressure: true,
        pressure_since: Some(T0 - 20 * S),
        reasons: vec![reason::DISK_LOW, reason::SEAL_BLOCKED],
        counters: vec![(counter::BATCHES, 7), (counter::DISK_FREE, 123_456)],
        ..StatusFile::default()
    };
    let frame = Frame {
        generation: 0,
        file_id: 40,
        written_at: T0 - 5 * S,
    };
    let bytes = st.encode(frame, id).unwrap();
    directory::write_file(&f.fs, &f.dir, Family::Status, 40, &bytes).unwrap();
    insta::assert_snapshot!(without_bytes(&unhealthy(
        &f,
        "status degraded, disk_low, seal_blocked"
    )));
}

#[test]
fn latest_live_writes_updates_new_series_and_retired_ones_under_one_header() {
    let mut f = Fixture::new();
    let env = f.env.clone();
    let dir = f.dir.clone();
    let run = std::thread::spawn(move || {
        let args: Vec<String> = "latest --live --format csv --interval 20ms --for 3s"
            .split_whitespace()
            .map(String::from)
            .collect();
        let mut out = Vec::new();
        kvik_cli::run(&args, Some(dir), env, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    });
    std::thread::sleep(Duration::from_millis(500));
    f.emit(&[Reading::new(f.ids[1], f.at(0), Value::F64(1_205.5))]);
    f.clock.advance(Duration::from_millis(500));
    std::thread::sleep(Duration::from_millis(400));
    let store = f.store.as_ref().unwrap();
    let extra = SeriesSpec::new(
        "site/meter/voltage",
        Kind::Gauge {
            value: ValueType::F64,
        },
        "V",
    );
    block_on(store.define_series(extra)).unwrap();
    f.clock.advance(Duration::from_millis(500));
    std::thread::sleep(Duration::from_millis(400));
    block_on(store.retire(f.ids[3], Timestamp(T0))).unwrap();
    f.clock.advance(Duration::from_millis(500));
    std::thread::sleep(Duration::from_millis(400));
    let out = run.join().unwrap();
    assert_eq!(
        out.lines().filter(|l| l.starts_with("cut,")).count(),
        1,
        "{out}"
    );
    let rows: Vec<&str> = out
        .lines()
        .filter(|l| !l.contains(",opened,"))
        .map(|l| l.split_once(',').unwrap().1)
        .collect();
    insta::assert_snapshot!(rows.join("\n"));
}

#[test]
fn info_takes_the_zone_in_force_from_the_newest_registry_file() {
    let mut f = Fixture::new();
    let store = f.store.as_ref().unwrap();
    block_on(store.set_site_zone(&kvik::ZoneName::new("Etc/GMT-2"), Timestamp(T0))).unwrap();
    f.shut();
    let out = f.run("info").unwrap();
    let zones: Vec<&str> = out.lines().filter(|l| l.contains("site_zone")).collect();
    insta::assert_snapshot!(zones.join("\n"));
}

/// Q-2900: a voided directory left on disk is shown as voided.
#[test]
fn health_shows_the_series_void_marker_beside_a_directory_left_on_disk() {
    let mut f = Fixture::with_seal_interval(Some(Duration::from_secs(1)));
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while directory::generations(&f.fs, &f.dir, Family::Series).is_empty() {
        assert!(std::time::Instant::now() < deadline, "no series directory");
        std::thread::sleep(Duration::from_millis(50));
    }
    f.shut();
    let voided = |out: &str| {
        out.lines()
            .any(|l| l.contains("series_directory") && l.contains("voided"))
    };
    assert!(!voided(&f.health()));
    let marker = f
        .dir
        .join(directory::DERIVED_DIR)
        .join(directory::SERIES_VOID);
    f.fs.open(&marker, OpenMode::CreateNew).unwrap();
    let out = f.health();
    assert!(voided(&out), "{out}");
    assert!(
        out.lines()
            .any(|l| l.contains("series_directory") && l.contains("through"))
    );
}

/// The `status` rows of a `health` answer after replacing the status file with one of the given shape.
fn status_rows_with(interval_ns: Option<u64>, health: u8, age_ns: i64) -> String {
    let (rows, done) = status_with(interval_ns, health, age_ns, 0);
    let fresh = interval_ns.is_some_and(|i| i128::from(age_ns) <= 2 * i128::from(i));
    // A file that says nothing about the writer fails nothing (Q-13227).
    assert_eq!(done.is_err(), fresh && health != health::OK, "{done:?}");
    rows
}

fn status_with(
    interval_ns: Option<u64>,
    health: u8,
    age_ns: i64,
    flags: u8,
) -> (String, Result<(), kvik_cli::Error>) {
    let f = shut_without_status();
    write_status(&f, interval_ns, health, age_ns, flags);
    status_rows(&f)
}

fn shut_without_status() -> Fixture {
    let mut f = Fixture::new();
    f.shut();
    directory::remove_family(&f.fs, &f.dir, Family::Status).unwrap();
    f
}

fn write_status(f: &Fixture, interval_ns: Option<u64>, health: u8, age_ns: i64, flags: u8) {
    let st = StatusFile {
        interval_ns,
        health,
        flags,
        pressure: true,
        pressure_since: Some(T0 - age_ns),
        ..StatusFile::default()
    };
    let frame = Frame {
        generation: 0,
        file_id: 40,
        written_at: T0 - age_ns,
    };
    let bytes = st.encode(frame, f.store_id()).unwrap();
    directory::write_file(&f.fs, &f.dir, Family::Status, 40, &bytes).unwrap();
}

fn status_rows(f: &Fixture) -> (String, Result<(), kvik_cli::Error>) {
    let (out, done) = f.run_both("health", f.env.clone());
    let rows: Vec<&str> = out.lines().filter(|l| l.starts_with("status ")).collect();
    (rows.join("\n"), done)
}

#[test]
fn a_partial_status_file_says_so_and_fails_nothing_by_itself() {
    let (rows, done) = status_with(Some(60 * S as u64), health::OK, 5 * S, flag::PARTIAL);
    assert!(done.is_ok(), "{done:?}");
    let partial = |rows: &str| {
        rows.lines()
            .any(|l| l.split_whitespace().eq(["status", "partial", "true"]))
    };
    assert!(partial(&rows), "{rows}");
    let (rows, _) = status_with(Some(60 * S as u64), health::OK, 5 * S, 0);
    assert!(!partial(&rows), "{rows}");
}

#[test]
fn a_partial_status_file_with_a_degraded_level_fails() {
    let (rows, done) = status_with(Some(60 * S as u64), health::DEGRADED, 5 * S, flag::PARTIAL);
    assert!(has(&rows, &["status", "partial", "true"]), "{rows}");
    let e = done.unwrap_err().to_string();
    assert!(e.contains("status degraded"), "{e}");
}

fn has(rows: &str, row: &[&str]) -> bool {
    rows.lines()
        .any(|l| l.split_whitespace().eq(row.iter().copied()))
}

/// Q-13674: a writer holds the store and has written no status since.
#[test]
fn a_stale_status_file_fails_while_a_writer_holds_the_store() {
    let f = shut_without_status();
    write_status(&f, Some(60 * S as u64), health::OK, 121 * S, 0);
    let held = kvik_log::store::lock_dir(&f.fs, &f.dir).unwrap();
    let (rows, done) = status_rows(&f);
    let e = done.unwrap_err().to_string();
    assert!(
        e.contains("a writer holds the store and has written no status for 121 s"),
        "{e}"
    );
    assert!(has(&rows, &["status", "writer", "running"]), "{rows}");
    drop(held);
    let (rows, done) = status_rows(&f);
    assert!(done.is_ok(), "{done:?}");
    assert!(has(&rows, &["status", "writer", "none"]), "{rows}");
}

#[test]
fn an_absent_status_file_fails_only_while_a_writer_holds_the_store() {
    let f = shut_without_status();
    let held = kvik_log::store::lock_dir(&f.fs, &f.dir).unwrap();
    let (rows, done) = status_rows(&f);
    let e = done.unwrap_err().to_string();
    assert!(
        e.contains("a writer holds the store and has written no status file"),
        "{e}"
    );
    assert!(has(&rows, &["status", "writer", "running"]), "{rows}");
    drop(held);
    let (rows, done) = status_rows(&f);
    assert!(done.is_ok(), "{done:?}");
    assert!(has(&rows, &["status", "writer", "none"]), "{rows}");
}

/// A file that says nothing of its own age, or a fresh one, asks nothing of the lock.
#[test]
fn a_held_lock_fails_nothing_beside_a_fresh_status_file_or_one_with_interval_zero() {
    for (interval, age) in [(Some(60 * S as u64), 120 * S), (None, 300 * S)] {
        let f = shut_without_status();
        write_status(&f, interval, health::OK, age, 0);
        let _held = kvik_log::store::lock_dir(&f.fs, &f.dir).unwrap();
        let (rows, done) = status_rows(&f);
        assert!(done.is_ok(), "{done:?}");
        assert!(!rows.contains("writer"), "{rows}");
    }
}

/// Q-13676: the last file of a store that turned read-only holds until a writer replaces it.
#[test]
fn a_read_only_status_file_fails_at_any_age_with_the_lock_free() {
    for (interval, age) in [
        (Some(60 * S as u64), 5 * S),
        (Some(60 * S as u64), 9_000 * S),
        (None, 5 * S),
    ] {
        let (rows, done) = status_with(interval, 3, age, 0);
        let e = done.unwrap_err().to_string();
        assert!(e.contains("status read_only"), "{e}");
        assert!(has(&rows, &["status", "health", "read_only"]), "{rows}");
    }
}

#[test]
fn an_unknown_health_level_prints_other() {
    insta::assert_snapshot!(status_rows_with(Some(60 * S as u64), 9, 5 * S));
}

#[test]
fn a_status_file_older_than_twice_its_interval_shows_no_level() {
    insta::assert_snapshot!(status_rows_with(
        Some(60 * S as u64),
        health::CRITICAL,
        121 * S
    ));
}

#[test]
fn a_status_file_exactly_twice_its_interval_old_still_shows_its_level() {
    let rows = status_rows_with(Some(60 * S as u64), health::CRITICAL, 120 * S);
    assert!(
        rows.contains("health                            critical"),
        "{rows}"
    );
    assert!(
        rows.contains("pressure                          true"),
        "{rows}"
    );
}

#[test]
fn a_status_file_with_interval_zero_shows_no_level() {
    insta::assert_snapshot!(status_rows_with(None, health::CRITICAL, 5 * S));
}

#[test]
fn a_fresh_status_file_shows_its_level() {
    insta::assert_snapshot!(status_rows_with(
        Some(60 * S as u64),
        health::DEGRADED,
        5 * S
    ));
}

#[test]
fn cut_expired_has_a_retry_message() {
    let e = kvik_cli::Error::Query(kvik::QueryError::CutExpired);
    assert_eq!(
        e.to_string(),
        "the store is starting or was reset; run the command again"
    );
}

#[test]
fn exit_codes_map_each_error_class() {
    use kvik_cli::Error;
    let broken = || std::io::Error::from(std::io::ErrorKind::BrokenPipe);
    let invalid = kvik::QueryError::Invalid {
        reason: "empty".into(),
    };
    assert_eq!(Error::Query(kvik::QueryError::CutExpired).exit_code(), 75);
    assert_eq!(Error::Usage("x".into()).exit_code(), 2);
    assert_eq!(Error::Query(invalid).exit_code(), 2);
    assert_eq!(Error::Output(broken()).exit_code(), 0);
    assert_eq!(Error::Output(std::io::Error::other("x")).exit_code(), 1);
    assert_eq!(Error::Closed("idle".into()).exit_code(), 1);
}
