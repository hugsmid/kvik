# Kept stores, format v1

Whole stores written by earlier versions of kvik, which later versions must keep opening (`docs/format.md` A.3).
**A release adds a directory; no directory here is ever changed or removed.** [`../kept_store.rs`](../kept_store.rs)
holds the SHA-256 of each store's two lists. On a copy in memory it checks every file, verifies the store, reads
every fact as a reader and as the writer, resumes the consumer, adds readings and opens the store again. It never
writes here, and no environment variable changes what it does.

| Directory | Written by |
|---|---|
| `v1-2026-12` | Version 0.1.0, before the release of 1.0. Taken from a running store, without a clean shutdown |

Each store holds eight series of six kinds (gauges, a counter, a boolean and a named state, text, amounts over an
interval, and a versioned gauge), corrections, an alias, a site zone changed after creation, a consumer that stopped
part-way with a route and a gate, three sealed segments with their compacted files, a summary tree, and a segment in
use with facts. Nothing was released, so every compacted fact is also in the log.

## How a store is held

| File | Holds |
|---|---|
| `store/` | The store's files, each without the zeros at its end. The two unsealed segments are 4 and 16 MiB of almost only zeros, so this is what keeps a store small |
| `FILES` | `dir <path>` for each directory with a file in it, then `file <true length> <SHA-256> <path>` for each file. The hash is of the bytes as held here; the test adds the zeros back up to the true length |
| `facts.txt` | Every fact in the current and history views, then two aggregates over each of four days, as the store that wrote them gave them |

## Adding a store

From the release's commit:

```bash
cargo run -p kvik-cli --example keep_store -- cli/tests/kept/v1-<year>-<month>
```

The directory must not exist. The example takes the store's files at a moment when `kvik verify` finds only `ok` rows
and a second reader sees the same facts, then prints the clock and the two hashes. Add them to `KEPT` in the test, and
a row to the table above. Sealing and compaction follow real time, so the hash of `FILES` differs between two makes
from one commit; that is not a format change. The kept files together stay under 1 MiB. Single kept files are in
[`kvik/tests/kept`](../../../kvik/tests/kept/README.md).
