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
  `Reader::statement`, a guard that took one query slot before its cut and gives it up when dropped, whatever clones
  of its snapshot the engine still holds (Q-11161, Q-11280). `Sql::run` drops it before it returns, on every path.
- **Queries only.** `Sql::run` plans the statement and refuses anything but a query (`SELECT`, `WITH`, `VALUES`,
  `EXPLAIN`) before it runs: DDL, DML, `COPY`, `SET`, `CREATE EXTERNAL TABLE`, prepared statements are
  `SqlError::NotAQuery`, and no table reads a file (Q-11281). `register` leaves this to the caller's context.
- **Shallow statements.** A statement of more than `SqlOptions::max_operators` (1,024) operators and keywords is
  `SqlError::TooComplex` before it is parsed: the engine plans an expression by recursion, and planning time grows with
  the square of its depth (1,024 terms plan in about a second). Each statement runs on a thread of its own with a stack
  sized to that limit, so the caller's stack does not matter (Q-11282, Q-11350). Tables and queries are held to the
  same limit after parsing and before planning: the planner's memory grows with the square of a join list, and 5,000
  tables joined by commas exhausted it (Q-11421). So are its grouping sets, to `SqlOptions::max_grouping_sets` (4,096,
  a `CUBE` of 12 columns): `CUBE`, `ROLLUP` and `GROUPING SETS` multiply within a `GROUP BY` and add up across the
  statement, and more are `SqlError::TooManyGroupingSets` (Q-13044).
- **Deadline and cancel.** `SqlOptions::deadline` ends a statement with `SqlError::DeadlinePassed`; the time counts
  from the call, the wait for a slot included. `Sql::run_with` takes a `Cancel`, a handle that any thread may cancel,
  and ends with `SqlError::Cancelled`. **The default sets no deadline**: an application that runs its users' SQL sets
  one (Q-13160). Both are checked before each batch of every operator and before each native call, not inside them: a
  statement stops once the operator at work has made its batch (Q-13161). A join with a condition beyond equality
  compares a whole batch with every row of its other side first: at the default 8,192 rows a batch, about 13 s against
  a million rows and up to about two minutes against as many as the pool holds; a smaller `SqlOptions::batch_rows`
  stops sooner. Batches handed over before it stopped stay handed over, and its slot is given up before the call
  returns.
- **Refused on site.** A `facts` read with no series predicate and no time range is `SqlError::FullScan`, before
  anything is read (Q-11165); heavy analytics belong on the exported copy.
- **What layering loses.** An aggregate over `facts` scans raw rows in floating point; the exact, coverage-carrying
  answers are `buckets` and `window`. Value predicates are not pushed (Q-11166). Retired series are not members
  (Q-11164).
- **One thread.** `Sql` runs each statement on one thread and current-thread runtime of its own, both gone when it
  returns, one partition, with reads on the polling thread (Q-11167); the calling thread blocks and is handed each
  batch. The operator pool of `SqlOptions::memory_pool` (64 MiB) sits beside the reader's cap and bounds the engine's
  operators, not the answer: `Sql::run` hands batches over as they come, `Sql::query` gathers them all (Q-11168). A
  sort, grouping or join above the pool fails the statement (`SqlError::Engine`); no temporary file is ever written
  (Q-13045).
  `register(&ctx, statement.snapshot().clone())` adds the tables to a caller's own `SessionContext` instead; the
  caller keeps the guard, and a scan holds a worker of that runtime while it reads.

## Push-down

`SqlStats` (from `Sql::run`, `Sql::query` or `Registered::stats`) counts what a statement read: `facts_read`, the
facts the native streams yielded; `native_calls`; and each `Scan` as pushed down, with its series, range and limit.
A statement whose predicates are all pushed reads exactly the facts it returns. `t <=` the largest timestamp bounds
nothing, so with no series predicate it is still a full scan. A cast of `series_id` is pushed only to a type that holds
every id (`BIGINT`, `INT UNSIGNED`, `BIGINT UNSIGNED`). `SqlStats::admission` is the statement's own slot.

## The tool

`kvik sql "<statement>" [--format table|csv|jsonl]` is built only with the tool's feature `sql`
(`cargo build -p kvik-cli --features sql`); the default build links no SQL engine. It writes each batch as it
arrives, a table's columns sized per batch, and holds no whole answer (Q-11283). A refused or malformed statement
exits 2.

The `sql` tool is about 117 MB larger than the default one with the default release profile. For a small device, a
size-optimised build is about 55 MB in all, for scans about a quarter slower (measured in
[`docs/measurements/9.1a-sql.md`](../docs/measurements/9.1a-sql.md), Q-11285):

```sh
CARGO_PROFILE_RELEASE_OPT_LEVEL=s CARGO_PROFILE_RELEASE_LTO=thin CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1 \
  cargo build --release --locked -p kvik-cli --features sql
```

```sh
cargo test -p kvik-sql
cargo test -p kvik-cli --features sql --test sql
```
