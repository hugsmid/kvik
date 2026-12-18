# kvik-sql

SQL over a kvik store (roadmap 9.1a; the query design's §2.4): no SQL in the engine, an optional crate on
DataFusion 56 with its default features off ([`model/OPEN-QUESTIONS.md`](../model/OPEN-QUESTIONS.md) Q-11160).
Binary size, memory, crate count and licences: [`docs/measurements/9.1a-sql.md`](../docs/measurements/9.1a-sql.md).

```rust
let sql = kvik_sql::Sql::new(kvik_sql::SqlOptions::default())?;
let answer = sql.query(&reader, "SELECT count(*) FROM facts WHERE series_id = 1")?;
```

## Tables and functions

| Name | Rows | Pushed down |
|---|---|---|
| `series` | each series not retired: id, display name, every name, kind, unit, latest `t`, fact count | `series_id` (exact), `series_name` (narrowing) |
| `facts`; `facts_as_of(generation, sequence)`, `facts_as_of_time(t)`, `facts_history()` | each fact of the view: the export's columns with one value column per value type (Q-11162) | `series_id` `=`, `IN` and `OR` of them, `t` comparisons and `BETWEEN` (exact); `series_name` (narrowing); a limit when every predicate is exact |
| `latest` | one row per series: its live state (`value`, `none` or `unknown`), staleness and fact | as `series` |
| `buckets(series, from, to, points)` | the native chart call: one row per bucket, or per raw fact (`raw`) | every argument |
| `window(series, from, to, aggregate [, state])` | the native window over `[from, to)`, coverage and flags included | every argument |

A series argument is an id or any of its names; a time is a timestamp or integer nanoseconds. Aggregates: `avg`,
`sum`, `integral`, `min`, `max`, `count`, `increase`, `rate`, `last`, `time_in_state` (Q-11169).

- **One snapshot and one slot per statement.** Every table of a statement reads the cut of one
  `Reader::statement`, which took one query slot before its cut and holds it to the statement's end (Q-11161).
- **Refused on site.** A `facts` read with no series predicate and no time range is `SqlError::FullScan`, before
  anything is read (Q-11165); heavy analytics belong on the exported copy.
- **What layering loses.** An aggregate over `facts` scans raw rows in floating point; the exact, coverage-carrying
  answers are `buckets` and `window`. Value predicates are not pushed (Q-11166). Retired series are not members
  (Q-11164).
- **One thread.** `Sql` runs each statement on a current-thread runtime of its own, one partition, with reads on
  the polling thread (Q-11167), and an operator pool of `SqlOptions::memory_pool` (64 MiB) beside the reader's cap
  (Q-11168). `register(&ctx, snapshot)` adds the tables to a caller's own `SessionContext` instead; a scan then
  holds a worker of that runtime while it reads.

## Push-down

`SqlStats` (from `Sql::run`, `Sql::query` or `Registered::stats`) counts what a statement read: `facts_read`, the
facts the native streams yielded; `native_calls`; and each `Scan` as pushed down, with its series, range and limit.
A statement whose predicates are all pushed reads exactly the facts it returns.

## The tool

`kvik sql "<statement>" [--format table|csv|jsonl]` is built only with the tool's feature `sql`
(`cargo build -p kvik-cli --features sql`); the default build links no SQL engine. A refused or malformed statement
exits 2.

```sh
cargo test -p kvik-sql
cargo test -p kvik-cli --features sql --test sql
```
