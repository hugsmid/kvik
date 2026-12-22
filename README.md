<h1>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/banner-dark.svg">
    <img src="docs/assets/banner.svg" width="100%" alt="kvik: durable time series for devices, in one Rust library">
  </picture>
</h1>

[![CI](https://github.com/hugsmid/kvik/actions/workflows/ci.yml/badge.svg)](https://github.com/hugsmid/kvik/actions/workflows/ci.yml)

**An embedded time-series store for device and sensor data, in Rust: a durable ordered log, push delivery and
summaries for charts in one library, with no database service.**

kvik sits inside the application that talks to the devices. Readings go into a checksummed, append-only log and are
synced to disk before they are acknowledged. The same library then pushes them to in-process consumers, evaluates
conditions on them, keeps per-series summaries for charts over long ranges, and lets other processes read the files
directly. Code that cannot wait for the disk can ask for readings as they arrive, marked as not yet saved. kvik is
meant for home and building automation, energy monitoring, small industrial or laboratory installations and edge
devices.

> [!IMPORTANT]
> **Status: in development, not released. The file format and the interface may still change.**
>
> - **Works today**, on the durable store: defining series; writing, with acknowledgement after the sync; recovery
>   after a crash or power loss; reading facts (stored readings), live state, windows, chart buckets and calendar days, in the writer
>   or in another process; consumers with conditions and durable cursors; the summary tree; a [command-line tool](cli/); a
>   [Parquet export](docs/export.md); and [SQL](sql/) as an optional crate.
> - **Built but off by default:** compaction of sealed log segments into per-series chunk files
>   (`compaction.enabled`). With it on, a compacted log segment is removed after `log.release_after`, 7 days by
>   default (`None` keeps every segment); its readings stay in the chunk files. `Store::attach_backup` can then
>   upload the store to object storage.
> - **Built, tested only against a local stand-in for object storage:** that backup, and restore from it into an
>   empty directory, in full or as a read-only drill (`Store::restore`, or
>   [`kvik restore`](cli/README.md#restore-drill) from the command line).
> - **Not built yet:** moving files between storage tiers, labels in the public interface, durability levels chosen
>   per series, and what else the roadmap lists [after 1.0](docs/roadmap.md#after-10). [`kvik/README.md`](kvik/README.md) lists
>   what each backend supports.
>
> 40 of 56 [roadmap](docs/roadmap.md) items are ticked, including 4 of 9 gates (reviews of the whole design so far). The
> [specification](docs/spec.md) is at v0.2, with a slow, exact [reference model](model/) that the store is tested
> against.

## Principles

<table>
  <tr>
    <td width="50%" valign="top">
      <picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/icon-durable-dark.svg"><img src="docs/assets/icon-durable.svg" width="40" height="40" alt=""></picture><br>
      <b>On disk first, by default</b><br>
      A reading is synced to disk before it is acknowledged, summarised, read or delivered. The fast path is the one exception.
    </td>
    <td width="50%" valign="top">
      <picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/icon-push-dark.svg"><img src="docs/assets/icon-push.svg" width="40" height="40" alt=""></picture><br>
      <b>Fast path, if you ask for it</b><br>
      A <a href="docs/api.md#provisional-streams-q-1109">provisional stream</a> hands over a reading before the sync, marked as such, then says whether it was saved or withdrawn.
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/icon-history-dark.svg"><img src="docs/assets/icon-history.svg" width="40" height="40" alt=""></picture><br>
      <b>Readings are never edited or purged</b><br>
      A correction is a new fact; the old one stays as a revision. Log files go only once chunk files hold all their readings.
    </td>
    <td width="50%" valign="top">
      <picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/icon-losses-dark.svg"><img src="docs/assets/icon-losses.svg" width="40" height="40" alt=""></picture><br>
      <b>Damage is reported, not hidden</b><br>
      Checksums find damaged data. kvik reports which range was lost and keeps the rest readable.
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/icon-drilldown-dark.svg"><img src="docs/assets/icon-drilldown.svg" width="40" height="40" alt=""></picture><br>
      <b>Charts from years to seconds</b><br>
      Stored summaries answer long ranges without reading every fact, and each result says how much of its range had data.
    </td>
    <td width="50%" valign="top">
      <picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/icon-embedded-dark.svg"><img src="docs/assets/icon-embedded.svg" width="40" height="40" alt=""></picture><br>
      <b>A library, not a service</b><br>
      One writer process, any number of reader processes, and no server to run.
    </td>
  </tr>
</table>

The rules behind these are in [spec §1](docs/spec.md#1-principles).

## A first look

kvik is not on crates.io and needs Rust 1.100 or later. From an empty directory:

```bash
rustup toolchain install 1.100.0
cargo new kvik-tour
cd kvik-tour
rustup override set 1.100.0
cargo add kvik --git https://github.com/hugsmid/kvik
cargo add pollster                            # a small executor; any other will do
```

Put this in `src/main.rs`:

```rust
use std::time::Duration;

use kvik::{
    Aggregate, Kind, Reader, ReaderConfig, Reading, SeriesSpec, Store, StoreConfig, Value,
    ValueType, Window,
};

async fn tour(dir: &std::path::Path) -> Result<(), Box<dyn std::error::Error>> {
    let store = Store::open(StoreConfig::new(dir, "Etc/UTC").create_if_missing(true)).await?;

    let kind = Kind::Gauge { value: ValueType::F64 };
    let temperature = store
        .define_series(SeriesSpec::new("plant/line-1/temperature", kind, "°C"))
        .await?;

    // Resolves only once the batch is synced to disk and the durable mark has moved.
    let ack = store
        .emit(&[Reading::new(temperature, store.now(), Value::F64(21.5))])
        .await?;
    assert_eq!(ack.refused().count(), 0);

    // Read-only and without a lock: this could as well be another process.
    let reader = Reader::open(ReaderConfig::new(dir))?;
    let window = Window::rolling(Duration::from_secs(600));
    let avg = reader.window(temperature, window, Aggregate::Avg)?;
    println!("ten-minute average: {:?} °C", avg.number());

    store.shutdown().await?;
    Ok(())
}
```

```rust,ignore
fn main() -> Result<(), Box<dyn std::error::Error>> {
    pollster::block_on(tour("store".as_ref()))
}
```

`cargo run` then writes one reading to a store in `store/` and prints its average. A new store takes about 129 MiB on
disk, because two log segments are created at 64 MiB; `log.segment_size` lowers it (16 MiB at least).

The futures need no particular async runtime. The first block is compiled with the `kvik` crate's documentation tests;
[`kvik/examples/quickstart.rs`](kvik/examples/quickstart.rs) is a longer tour with a consumer and a condition,
in memory, and [`docs/api.md`](docs/api.md) describes the whole interface. To run the longer tour, from a directory
without a clone of kvik:

```bash
git clone https://github.com/hugsmid/kvik
cd kvik
cargo run -p kvik --example quickstart
```

## How it works

```mermaid
flowchart TB
    A["Adapters (devices, APIs)"] -->|emit| I["Ingest: validate, stamp, de-duplicate"]
    I --> L[("Log: batches, checksummed")]
    I -.->|"before the sync, only if asked for"| P["Provisional streams: accepted, then durable or withdrawn"]
    L -->|"sync, then move the durable mark"| M{{"Durable mark"}}
    M --> T["Summary tree and live state"]
    M --> D["Delivery to consumers"]
    M --> R["Readers, also in other processes"]
    T --> R
    L -.->|"sealed segments (off by default)"| K["Compaction into per-series chunks"]
    K -.-> R
```

Each batch is one commit and one sync; while a sync is in flight, new readings form the next batch. The durable mark
is the position up to which the log is known to be on disk. Only once it covers a batch do the summary tree and live
state update and consumers receive it; provisional streams alone do not wait. A consumer keeps a durable cursor, so
after a restart it goes on after the last delivery it confirmed. One that falls behind catches up from the log
without blocking the writer or other consumers; if the log it needs is gone, it receives a `resync` with the present
state. Readers open the same files without a
lock and see everything up to the durable mark. [`docs/design.md`](docs/design.md) gives the design and
[`docs/format.md`](docs/format.md) the bytes.

## Measured so far

| What | Result | Where and how |
|---|---|---|
| Commit acknowledged after its sync, 10 series at 1 Hz, default settings | p50 2.3–2.5 ms, p99 2.7–2.8 ms over three runs | Consumer NVMe, ext4, Linux; [4.8 on the NVMe target](docs/measurements/4.8-linux-nvme-2026-11-15-201128.md) |
| Opening a 7-day store again (37 series, 512 MiB) | 0.40–0.44 s | Warm page cache, shared 4-core virtual machine; [seeded start](docs/measurements/seeded-start.md) |
| A year chart of one gauge from the summary tree | 18 ms warm and 83 ms on the first read, against 75 ms and 101 ms from facts | One reading a minute, same machine class; [tree reads](docs/measurements/tree-reads.md) |
| Chunk encoding against Parquet, synthetic per-second data | 8–14 % smaller than Parquet with ALP for decimal readings stored as `f64`, about 1 % as scaled `i64`; 23 % larger than a Parquet dictionary on one converted-value shape | [2.1 chunk encodings](docs/measurements/2.1-chunk-encodings.md) |

These are single machines and synthetic loads, not comparisons with other stores: the
[comparative benchmarks](docs/benchmarks.md) are a plan and have not been run. All recorded measurements are in
[`docs/measurements/`](docs/measurements/); the budgets they are held to are in
[`docs/design.md`](docs/design.md#budgets-to-be-measured).

## Who it is for

These are the uses kvik is designed for. It has not been proven in them yet.

- **Automations and alarms that must survive a restart.** Conditions (levels with a separate clear level, hold times,
  staleness) are evaluated by the store. One that became true while a consumer was down, and still holds, is delivered
  when the consumer resumes. What came and went in that time is replayed, for up to 24 hours and 1,000,000 facts by
  default, and flagged `replayed`, so a consumer can tell history from live data.
- **Unattended, power-fragile edge sites.** There is no database service to install or keep alive, and recovery
  after a power loss is automatic and reports a truncated tail as `possible_loss` and a corrupt
  range as `data_lost`.
- **Data that needs a complete change history**, such as metering or production records: every fact and every
  correction is kept, and the store answers as-of reads. kvik makes no claim of regulatory compliance.
- **Energy data.** Fixed-length interval series hold amounts per period, scheduled values take effect at their
  time, and forecast series keep every issue with its issue time.

**Not planned for v1:** a network server, SQL in the engine (the optional crate [`kvik-sql`](sql/README.md) provides
it), multiple writers, clustering, conditions over several series, or any form of deletion
([`docs/api.md`](docs/api.md#not-in-v1)). An application built on kvik adds its own device protocols, user accounts
and access control.

## Repository map

| Path | Contents |
|---|---|
| [`docs/`](docs/) | [What each document is for](docs/README.md), and what to read first |
| [`docs/spec.md`](docs/spec.md) | The specification (v0.2): the rules an implementation must follow |
| [`docs/api.md`](docs/api.md), [`docs/format.md`](docs/format.md) | The public interface and the byte-level format |
| [`docs/roadmap.md`](docs/roadmap.md), [`docs/design.md`](docs/design.md) | Status by item; design direction and budgets |
| [`docs/measurements/`](docs/measurements/) | Recorded measurements |
| [`kvik/`](kvik/) | `kvik`: the public interface, on the durable store (the default) and on the in-memory model |
| [`model/`](model/) | `kvik-model`: the slow, exact reference model, with property tests; [open questions](model/OPEN-QUESTIONS.md) |
| [`log/`](log/) | `kvik-log`: the on-disk log, commit path, recovery and the second-process reader |
| [`tree/`](tree/) | `kvik-tree`: summary-tree nodes, parts and their byte layout |
| [`chunk/`](chunk/), [`files/`](files/) | `kvik-chunk`: column encodings and compacted chunk files; `kvik-files`: the manifest and file catalogue |
| [`cli/`](cli/) | `kvik-cli`: the command-line tool: reading, `health`, `info` and `verify`, the writer's `rebuild` and `record-lost`, and `restore` |
| [`export/`](export/) | `kvik-export`: Parquet export of a series' facts |
| [`sql/`](sql/) | `kvik-sql`: SQL tables and functions over a store, an optional crate |
| [`sinkapi/`](sinkapi/), [`sink/`](sink/), [`backup/`](backup/) | The backup sink trait, an S3-compatible sink with an in-memory fake, and the backup and restore drivers behind `Store::attach_backup` and `Store::restore` |
| [`spikes/`](spikes/) | The encoding and commit spikes behind the first measurements; not part of the engine |
| [`scripts/`](scripts/) | The comment check, benchmark runs and the fault trials that need root |
| [`tools/`](tools/) | [`torn-stores`](tools/torn-stores/): a crash and corruption corpus for opening and recovery, run by hand |

## Running the checks

```bash
git clone https://github.com/hugsmid/kvik     # unless you have a clone
cd kvik
cargo fmt --all --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked                           # the default crates
cargo run -p kvik --example quickstart        # a tour of the interface, on the in-memory model
```

CI runs the tests on Linux, macOS and Windows. The deep property tests run with up to 10,000 random cases each on
every change and up to 40,000 nightly. See [CONTRIBUTING.md](CONTRIBUTING.md) for how changes are made and
[SECURITY.md](SECURITY.md) for reporting vulnerabilities.

## Licence
kvik is source-available under the [PolyForm Noncommercial License 1.0.0](LICENSE.md). It is free for personal,
hobby, research, education and other non-commercial use, as the licence defines. Commercial use needs a separate
commercial licence: open an issue on this repository to ask. Everything published before the licence changed on
14 November 2026, including tag v0.2, was released under MIT OR Apache-2.0 and remains available under those terms.
