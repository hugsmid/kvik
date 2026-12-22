# kvik

The public Rust interface of the kvik store, as settled at gate 3.3 in [`docs/api.md`](../docs/api.md) and governed by
the [specification](../docs/spec.md). Two backends stand behind it, chosen with `StoreConfig::backend` and
`ReaderConfig::backend`.

## Backends

> [!NOTE]
> **Migration.** The default is now the durable backend. Choose `Backend::Model` explicitly
> (`StoreConfig::backend`, and `ReaderConfig::backend` for its readers) for in-memory use. The `model-backend`
> feature is empty and deprecated; it goes in the next release.

**Durable (`Backend::Durable`, the default).** The log engine of [`kvik-log`](../log/): `Store::open` runs the log's
start (recovery, `spec.md` §3), rebuilds the series registry from the kept log and starts the `kvik-writer` and
`kvik-maint` threads; every write is committed to the log and acknowledged only once it is durable; a `Reader`, in
the same process or another, reads up to the durable mark. It supports series definitions (defining again, aliases,
retirement, a change of retention class, site-zone and tzdata entries), writing (`emit`, `emit_with`, `try_emit`
with every outcome the model backend gives) and reading facts in every view, the fact at a time, the interval of a
fixed-length interval series and series lookup, with `refresh`, health, statistics and losses, and live state,
windows, chart buckets and calendar results computed from the kept facts (roadmap 5.4). Differential property tests
compare its outcomes, facts, live state and window, bucket and calendar results with the model backend's. Some of
the read path is the model's own code, so those tests cannot catch a fault in it, which only the model's own tests
cover: the node arithmetic and aggregates (`kvik_model::summary`), calendar spans (`kvik_model::calendar`), and the
rules in `src/rules.rs` (a window's result from its node, refused aggregates, window spans, bucket steps, spans and
contents). What is the durable backend's own is which facts are read, from the log, for each call. Every start rebuilds the registry from the kept
log and writes the registry file (`format.md` A.16) again where it does not match; clean shutdown writes it too.
Consumers (roadmap 5.2): routing changes are log entries (`format.md` A.6 type 5) and the routing table is rebuilt
from the log at every start; fact funnels by ids, name pattern or all; condition funnels, with or without a rolling operator,
evaluated as the model evaluates them (an operator's window is at most 24 hours on this backend, wider is
`ConsumerError::NotSupportedYet`, Q-8112); bounded queues that fall back to reading the log when full; latches and the
cursor in a cursor file per consumer (`format.md` A.15), written at most once a second, at once when a confirmation
changes a latch or confirms a resync carrying `forget_above`, and at clean shutdown, never above the synced mark; resume after a restart with a replay and a resync carrying each
funnel's state, pausing at every reset point (a recovery entry, a lost range) for a resync carrying `forget_above`;
`emits` with the cycle check, and `Consumer::try_emit`. Cursor files are a source of F at every start, and the
recovery entry names the consumers whose cursor file is missing or unreadable. Delivery runs on the calling thread
and on a `kvik-deliver` thread, never on the writer's. Windowed operators in funnels and window inputs of gates are
evaluated by a fold per series and width, within `limits.window_memory` (`docs/api.md` Consuming). What the model backend lacks is listed below.

**Model (`Backend::Model`).** The executable [reference model](../model/): exact, slow and entirely in memory. Nothing
is written to disk: `Store::open` only uses the directory as a name, and every store lives in the memory of the
current process. Within one process, opening the same directory again after `Store::shutdown` (or after dropping the
last `Store` clone, which acts as a crash) restarts the store as it was left, so restarts, catch-up, replay and
resyncs can be exercised in tests. `Reader::open` finds a store opened in the same process. It has no threads: its
calls complete at once, except `Consumer::next`, which waits for a delivery, and `Store::emit`, which waits under
back-pressure. Timers (window expiry, held-for and stale-for conditions, scheduled values taking effect) advance only
when the store is called: before every emit and delivery poll, and on `Store::tick`, which is temporary and goes when
the engine runs its own timers. A waiting call is woken by the next emit, routing change, confirmation or tick.

Only std types appear in signatures. The optional feature `jiff` adds conversions between the interface's time types
and jiff 0.2's; the default feature `bundled-tzdb` embeds the time-zone database (the model backend embeds it in any
case).

## Example

```sh
cargo run -p kvik --example quickstart
```

[`examples/quickstart.rs`](examples/quickstart.rs) opens a store, defines a gauge and a counter, emits readings,
receives and confirms a threshold condition's transition, and queries a rolling window and a calendar day; it runs on the model backend.

## Coverage

What the model backend supports, each with a test in [`tests/`](tests/) or the crate's unit tests. The tests in
[`tests/api.rs`](tests/api.rs) run on both backends wherever the durable backend supports the feature, and check
that it says so where it does not; [`tests/durable.rs`](tests/durable.rs) covers durability (acknowledged readings
after a power loss), a reader in another handle, the registry and its file after crashes and damage, ids never
assigned twice, orphaned facts, writers on several threads, a store on the system environment, and the differential
test of the durable backend against the model; [`tests/consumers.rs`](tests/consumers.rs) covers consumers on the
durable backend: routes, cursors and latches over restarts, reset points after power losses, `emits` and cycles, a
differential test of deliveries against the model backend over clean restarts and a property test of the crash
rules.

| Area | Supported |
|---|---|
| Opening | `Store::open` with `create_if_missing`, one writer per directory (`OpenError::Locked`), configuration checked against its limits, site-zone check and `set_site_zone`, restart; `Reader::open(ReaderConfig)`, `refresh`, readers after the writer shuts down; `Store` clones and `shutdown(&self)` |
| Environment | `Clock` (with `Monotonic`), `Fs`, `BootId`, `TzSource`/`TzRelease` and `Entropy` seams, each with a production and a test implementation; the backend uses the clock only |
| Series | gauge, counter, boolean and named state, text, fixed-length interval series with a phase, versioned series; defining again, `Conflict` naming the differing field, `alias`, `retire`, `series` by id or name, a change of retention class. Other definition fields (record on change, counter rules, lateness bound, timing) are passed to the model unchanged |
| Writing | `emit`, `emit_with` (`Intent::Revise`), `try_emit` returning a `Pending`; one `Outcome` per reading (recorded with its position and `outranked`, duplicate, refused); `Value::Absent` (of any supplied quality, which the duplicate rule keeps) and non-finite values recorded without a value; back-pressure as `Wait` (unsynchronised clock for host-stamped readings, critical disk), named in `stats().ingest.waiting` and health while it lasts; `EmitError::TooLarge` over the call limits |
| Consuming | consumers by name; funnels by ids, name pattern (re-routed on definition and alias) or all; `unroute`; threshold, on-change, held-for and stale-for conditions, with or without a rolling operator; `next`, `try_next`, `confirm`; the `replayed`, `future` and `outranked` flags; overflow and catch-up; a consumer taken again replays then resyncs; resyncs in parts of at most 256 funnel states, confirmed by the last part, with nothing delivered until then; condition deliveries on the timer; `Consumer::try_emit` |
| Reading | live state with staleness; rolling, relative, absolute and calendar windows in the site zone or a named zone; calendar day and month results; facts in the current, as-of (position or time) and history views, as a `Facts` iterator; the fact at a time (`Reader::at`), also for a versioned or forecast series; chart buckets (automatic and fixed steps) whose min and max are over readings only while the mean can come from a carried-in value; the interval containing a time; a snapshot of live state, series and losses at one cut; live sessions of `Latest` and `Tail` queries |
| Health | `Health` with `Reason`s and a `Fault`; `Stats` (ingest, log, disk, clock jumps); `series_stats`; `losses`, `acknowledge_losses`, `acknowledge_manifest_rebuild` |

## Differences from `docs/api.md`

Not supported by either backend (the durable backend refuses the same definitions and calls as the model, with the
same errors):

- **Decimal series** (`ValueType::Decimal`, `ValueType::decimal()`), so also `raise_scale`, the excess-precision
  policy, `set_excess_precision` and `Refusal::ExcessPrecision`: defining one, raising a scale or changing a policy
  returns `DefineError::NotSupportedYet`. The reference model has
  no exact decimal values, and storing decimals as `f64` would not give the exact sums the specification promises.
  `Value::Decimal` on an `f64` series is refused `WrongType`; `Outcome::Recorded.rounded`, `Outcome::Recorded.out_of_range` and the
  `rounded` fact flag are never set, and the `out_of_range` count stays 0.
- **Calendar-length interval series** (a local day or month, with a day start): `DefineError::NotSupportedYet`.
- **Parameter changes** other than the retention class: `DefineError::NotSupportedYet`.
- **Partial restore** (`RestoreMode::Partial`): `BackupError::NotSupportedYet`, on both backends. Backup from the
  store (`Store::attach_backup`) is built on the durable backend with `compaction.enabled` on; the model backend, and
  a store with it off, answer `NotSupportedYet`. `Store::export_set_aside` is built on the durable backend and
  returns nothing on the model backend. `Store::restore` with `Full` or `Drill` is built: it is an associated function that writes a durable store
  directory, so the model backend has no restore of its own. `Store::rebuild(Rebuild::Derived)` is built on the
  durable backend and a no-op on the model backend.
- `SystemTz` reports the embedded tzdata as the release `"embedded"`; `StdFs::free_space` returns `Unsupported` on
  Windows; `SystemBootId` is `None` outside Linux (the durable backend then syncs the mark at every commit).

Model backend:

- **A new consumer starting at a position or a time**, and **a consumer that emits** (`emits` other than
  `Select::None`): `ConsumerError::NotSupportedYet`. `Consumer::try_emit` therefore refuses every reading
  `NotDeclared`, and `RouteCycle` is never returned.
- **A funnel with an operator but no condition**, and a held-for condition over an operator:
  `ConsumerError::NotSupportedYet`.
- **A condition funnel over several series**: it must select exactly one, and a name pattern in it is resolved once,
  when routed, so `docs/api.md`'s `plant/*/power` condition example is refused (`ConsumerError::Route`) unless
  exactly one series matches.
- `export_orphaned` (`QueryError::NotAvailable`): the model has no orphaned facts.
- Never produced: the `Unknown` live and condition states, `approximate_edges`, `displaced`, a trigger's value and
  coverage, `forget_above`, the `ResetPoint` and `GenerationChanged` resync causes, `PossibleLoss`, `ManifestRebuilt` (provisional or not), `LossCause::Unknown`, `loss_identities_rebuilt`, `WriteError::NotFinal`,
  `Outcome::Recorded.unchecked` and `duplicates_unchecked` (the model's detail is always local),
  `SealBlocked`, `Wait::QueueFull` (a call never exceeds the queue, which is empty between calls), commit latency and
  time waited, `orphaned_facts`, `scale_raises`, `interval_displaced`, and `evaluations_unknown` and
  `transitions_not_delivered`, which are not reported at all.
- The seams other than the clock are not used: it writes no files, takes no lock file and computes calendars with
  the reference model's embedded tzdata rather than through `Env::tz`.
- `DiskStats.free` and the disk marks (`limits.disk_low`, `limits.disk_critical`) are measured against the reference
  model's simulated disk of 1 TiB, not a real file system; `IngestStats.syncs` is 0, as nothing is synced.

- **`ReaderState.stamp`** is always the zero stamp: the model has no resets. The durable backend gives the mark's.

- **Gates** are judged by `kvik_model::gate::judge` over the log: a decimal set member is compared as its `f64`, a
  named-state member on a gate whose series has no named states (every `each` gate) is `NotSupportedYet`, and after
  a restart every transition after the last confirmed one comes again flagged `replayed`, with no replay bound
  (Q-1583).

Durable backend:

- **Gates** are judged live on the commit clock; a window cadence below 1 s is refused `NotSupportedYet` (Q-8153). The
  cursor file holds the gate cursor and a checkpoint; a start replays the transitions after the gate cursor, flagged
  `replayed`, and reseeds instead beyond `conditions.replay_max`, without a cursor file or after a reset point
  (Q-1583, Q-2080, Q-2082).

- **Every start kind:** a new consumer starts after the position before `start` with no resync; one whose cursor
  file was unreadable at the start (a missing file of a consumer never routed starts it as new on the durable
  backend; the model does not model that, Q-1620) is first sent a resync of the added cause `ResyncCause::NoCursor`
  carrying each funnel's state, whose `forget_above` is that position (spec §4 Resync, Q-131); nothing further is
  delivered until it is confirmed. An unknown saved point is `ConsumerError::UnknownPoint`.
- **Cursor files are written at most once a second** (spec §4 Consumer state), and at once when a confirmation
  changes a latch: after a crash a consumer may resume from an earlier fact confirmation, but a confirmed latch is
  kept. The model backend keeps the cursor and the latches durable at once.
- `Consumer::route` with a funnel already in force returns its id and writes nothing, on both backends (Q-91 (c)).
- Condition delivery sequences start at 1 at every start (spec §4 Order), on both backends; a trigger's `value` and
  `coverage` are `None`, as on the model backend.
- A consumer's own `try_emit` refuses a reading on a series outside its `emits` with `Refusal::NotDeclared`, and
  emits the others without waiting.

- `Reader::facts` collects a query's facts before it returns, as the model backend does, rather than streaming
  block by block.
- Live state, windows, chart buckets and calendar results are evaluated from the kept facts at every call, in the
  model's exact arithmetic. Calendar results
  take local days from the time-zone rules the model embeds, not from the release `Env::tz` reports (Q-93 (c)).
- Live staleness of an observed series is measured on the monotonic clock since its last refreshing commit in the
  writer's process, taken when the log acknowledges the call, after the covering sync, whether or not the caller
  waits for it; a reader process, and a writer before its first such commit after opening, measure `now` less the
  `received_at` of the live-state fact, as the model backend does after a restart (Q-16, Q-140). With the system clock
  set back across the restart the backends differ: this one starts `now` again from the system clock, so the series
  reads fresh until that clock has passed the receipt by more than S; the model backend keeps its `now`, so its age
  goes on from there (Q-12981).
- The log's timers (group commit, mark sync, sealing) run on the process's monotonic clock, not on `Env::clock`,
  whose wall clock stamps `received_at`: a manual clock that stands still would otherwise hold a sync back.
- A call that defines, aliases, retires or changes a series waits for its mark sync on the calling thread, holding
  the decision lock, so no later outcome depends on an entry that is not yet durable.
- `acknowledge_losses` holds acknowledgements in memory until the store closes: the manifest's acknowledgement
  record is not written yet. `losses()` reads the manifest's lost-range records and every recovery entry of the kept
  log.
- Per-series counts of recorded, late and future facts are rebuilt from the log at every open; duplicates,
  refusals, `outranked_on_arrival` and `absent_supplied` count since the store was opened. Clock jumps are not
  counted.
- Not produced: `Wait::UnsyncedClock` in `stats().ingest.waiting` and health (the call waits, and `waits` counts
  it), `ManifestRebuilt`, `loss_identities_rebuilt`, `WriteError::NotFinal`, `Outcome::Recorded.unchecked` and
  `duplicates_unchecked` (all detail is local), the `Unknown` condition state, `scale_raises`,
  `interval_displaced`, `counter_regressions` and `SeriesStats.orphaned_facts` (orphaned facts are left out of every
  view and returned by `export_orphaned`, but not counted yet).

Different from `docs/api.md`:

- **`CounterRules::reset_ceiling` must be a whole number of parts per million**, on both backends: the log keeps it
  so (`format.md` A.6), and a ceiling it cannot keep exactly is refused at definition (Q-142).
- **Every seam trait requires `fmt::Debug`** besides `Send + Sync`, so that `Env` can be printed.
- `Funnel` and `Reading` are plain structs, as `docs/api.md` builds them literally; every other configuration or
  result struct is `#[non_exhaustive]`, built with `new`, the setters, or `default()` and field assignment.
- **Errors**: the backend adds `NotSupportedYet` to `DefineError`, `ConsumerError::NotSupportedYet`,
  `QueryError::Invalid` (a malformed query) and `QueryError::Closed`. `ConsumerError` carries the funnel-compilation
  errors (`Route`, `Pattern` with its `PatternError`, `RouteCycle`) and `UnknownPoint`, and `DefineError::RouteCycle` refuses an alias that closes a cycle; `BackupError`
  stands in for the backup errors that roadmap 8.2 settles.
- **`Health::Closed`** after the writer shuts down, and **`Reason::ClockSkew`** (spec §9 row 5).
- **`Backend`**, `StoreConfig::backend` and `ReaderConfig::backend` choose the backend.
- **`Live::Value` carries a `LiveValue`** (the fact and whether it is stale), where `docs/api.md` shows the fact alone
  "with staleness".
- **`ConditionState::Value`** holds an on-change condition's last value; **`FunnelState.transition`** says whether a
  resync's condition state differs from the latch.
- **`Reader::buckets` returns `ChartData`**: raw facts when the range is short enough, else buckets, where
  `docs/api.md` shows `Vec<Bucket>` and also says raw facts. `Resolution::Auto` takes the finest of 1 minute,
  15 minutes and multiples of 15 minutes that fits `max_points`, counted from the
  UTC-aligned start.
- `Start::Position` takes a `SavedPoint` (spec §7 Readers), judged by the durable backend at registration and
  `NotSupportedYet` on the model backend; `Reader::check` returns a `PointCheck` (`docs/api.md`).
- **`Reader::interval`** returns the interval that contains `t`, whether or not `t` is its start.
- **`Consumer::next`** ends with `None` on any error, not only after a shutdown; `try_next` returns the error.
- `BackupSink` takes `Arc<[u8]>` and returns `Vec<u8>` where `docs/api.md` showed `Bytes` (std types only, by the
  stable-shapes principle); its futures are boxed (`SinkFuture`) so that `dyn BackupSink` works, it fails with
  `SinkError`, and `list` returns one page (`ListPage`) at a time. `Verified` (made only by `Verified::check`) is
  the proof of a copy in the deep tier.
- **Added**: `Store::tick` (temporary), `Store::now`, `Store::is_durable`, `Store::consumer_stats`,
  `Consumer::try_next`, `Consumer::unroute`, `Consumer::routes`, `Reader::series`, `Ack::recorded`, `Start::Time`,
  `Trigger.cause`, `DeliveryFlags.outranked`, `WindowResult.count` and `coverage_fraction`,
  `ResultFlags.summary_stale` and `rate_flagged`, `Resolution::Step`, `SeriesStats.latest_t` and
  `counter_regressions`, `IngestStats.waits`, and `Limits.consumer_queue` and `max_consumers` (keys of later
  sections that the backend needs).

Name patterns in a funnel's selection and in `emits` have three segments, each a literal or a whole-segment `*`;
both backends refuse any other pattern with `ConsumerError::Pattern` (spec §4 Funnel, Q-88).
