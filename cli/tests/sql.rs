//! `kvik sql`: present only with the feature `sql` (the query design's §2.4).

mod common;

use common::Fixture;

fn run(f: &Fixture, args: &[&str]) -> (String, Result<(), kvik_cli::Error>) {
    let v: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    let mut out = Vec::new();
    let done = kvik_cli::run(&v, Some(f.dir.clone()), f.env.clone(), &mut out);
    (String::from_utf8(out).unwrap(), done)
}

const COUNT: &str = "SELECT series_name, count(*) AS n FROM facts \
                     WHERE series_name IN ('site/meter/watts', 'site/hall/mode') GROUP BY series_name ORDER BY series_name";

#[cfg(not(feature = "sql"))]
#[test]
fn the_default_build_has_no_sql_command() {
    let f = Fixture::new();
    let (out, done) = run(&f, &["sql", COUNT]);
    let e = done.unwrap_err();
    assert_eq!(e.exit_code(), 2);
    assert!(e.to_string().contains("feature `sql`"), "{e}");
    assert!(out.is_empty());
}

#[cfg(feature = "sql")]
#[test]
fn sql_writes_a_statement_s_rows_in_every_format() {
    let f = Fixture::new();
    let (table, done) = run(&f, &["sql", COUNT]);
    done.unwrap();
    insta::assert_snapshot!("sql_table", table);
    let (csv, done) = run(&f, &["sql", COUNT, "--format", "csv"]);
    done.unwrap();
    insta::assert_snapshot!("sql_csv", csv);
    let (jsonl, done) = run(&f, &["sql", COUNT, "--format", "jsonl"]);
    done.unwrap();
    insta::assert_snapshot!("sql_jsonl", jsonl);
}

#[cfg(feature = "sql")]
#[test]
fn sql_refuses_a_full_scan_and_a_bad_statement_as_usage() {
    let f = Fixture::new();
    for q in ["SELECT * FROM facts", "SELEKT 1"] {
        let (out, done) = run(&f, &["sql", q]);
        assert_eq!(done.unwrap_err().exit_code(), 2, "{q}");
        assert!(out.is_empty());
    }
    let (_, done) = run(&f, &["sql"]);
    assert_eq!(done.unwrap_err().exit_code(), 2);
}

#[cfg(feature = "sql")]
#[test]
fn sql_refuses_a_copy_and_writes_no_file() {
    let f = Fixture::new();
    let path = std::env::temp_dir().join(format!("kvik-cli-sql-copy-{}.csv", std::process::id()));
    let q = format!(
        "COPY (SELECT series_id FROM series) TO '{}' STORED AS CSV",
        path.display()
    );
    let (out, done) = run(&f, &["sql", &q]);
    let e = done.unwrap_err();
    assert_eq!(e.exit_code(), 2);
    assert!(e.to_string().contains("only queries run"), "{e}");
    assert!(out.is_empty());
    assert!(!path.exists());
}

#[cfg(feature = "sql")]
#[test]
fn sql_streams_every_batch_with_one_header() {
    let f = Fixture::new();
    let q = "SELECT series_id FROM series UNION ALL SELECT series_id FROM series";
    let (csv, done) = run(&f, &["sql", q, "--format", "csv"]);
    done.unwrap();
    let lines: Vec<&str> = csv.lines().collect();
    assert_eq!(
        lines.iter().filter(|l| **l == "series_id").count(),
        1,
        "{csv}"
    );
    assert!(lines.len() > 2, "{csv}");
}

#[cfg(feature = "sql")]
#[test]
fn sql_reports_a_failure_while_running_as_a_failure_not_usage() {
    let f = Fixture::new();
    let (_, done) = run(
        &f,
        &["sql", "SELECT 1 / (series_id - series_id) FROM series"],
    );
    let e = done.unwrap_err();
    assert!(matches!(e, kvik_cli::Error::Sql(_)), "{e}");
    assert_eq!(e.exit_code(), 1);
}

/// Spec §5.6, as `summary_over_unrecorded_damage_gives_the_facts_and_exits_with_the_loss` for `summary`.
#[cfg(feature = "sql")]
#[test]
fn sql_over_unrecorded_damage_gives_the_facts_and_exits_with_the_loss() {
    use kvik::{Reading, Value};

    let mut f = Fixture::new();
    f.shut();
    f.reopen();
    f.clock.advance(std::time::Duration::from_secs(4 * 3_600));
    let peak = 7_777.25;
    f.emit(&[Reading::new(f.ids[0], f.at(-3 * 3_600), Value::F64(peak))]);
    f.emit(&[Reading::new(f.ids[0], f.at(-2 * 3_600), Value::F64(5.0))]);
    f.store.as_ref().unwrap().settle().unwrap();
    f.shut();
    let tree = kvik::env::Fs::read_dir(&f.fs, &f.dir.join("tree")).unwrap();
    assert!(!tree.is_empty());
    // A window of less than a week is read from facts whatever the tree holds.
    let q = "SELECT value FROM window('site/meter/power', TIMESTAMP '2025-12-25T00:00:00Z', \
             TIMESTAMP '2026-01-02T00:00:00Z', 'max')";
    let (before, done) = run(&f, &["sql", q, "--format", "csv"]);
    done.unwrap();
    assert!(before.contains("7777.25"), "{before}");
    f.damage(peak);
    let (out, done) = run(&f, &["sql", q, "--format", "csv"]);
    assert!(!out.contains("7777.25") && out.contains("420"), "{out}");
    let e = done.unwrap_err().to_string();
    assert!(e.contains("data_lost corruption"), "{e}");
}
