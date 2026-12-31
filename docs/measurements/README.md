# Measurements

Each file records its own machine, load and method; figures from different files are not comparable. Most were taken
in a shared 4-core virtual machine and are indicative only. The budgets are in
[`design.md`](../design.md#budgets-to-be-measured). A number at the start of a name is the roadmap item.

| File | What it measures |
|---|---|
| [2.1-chunk-encodings.md](2.1-chunk-encodings.md) | Size and scan speed of candidate chunk encodings against Parquet |
| [2.2-commit-latency.md](2.2-commit-latency.md) | Commit and sync latency, group commit, sync failure and a full disk, in the spike |
| [4.8-commit-latency.md](4.8-commit-latency.md) | Commit latency and throughput of the engine's log writer, with the method |
| [4.8-linux-nvme-2026-11-15-201128.md](4.8-linux-nvme-2026-11-15-201128.md) | The same on the Linux NVMe target: the run held to the delivery budget |
| [4.8-adaptive-sync-interval.md](4.8-adaptive-sync-interval.md) | The rows behind the default sync interval and its multiplier |
| [4.9-fault-trials.md](4.9-fault-trials.md) | What real file systems do after a failed sync and with no space left |
| [6.1-encodings.md](6.1-encodings.md) | Sizes of the engine's chunk encodings, checked against 2.1 |
| [6.2a2b-maintenance-gate.md](6.2a2b-maintenance-gate.md) | Ingest latency beside background work, and whether that work needs a thread of its own |
| [6.5-codec.md](6.5-codec.md) | Pure-Rust codecs against zstd for the compressed XOR fallback |
| [9.0e-latest-and-tail.md](9.0e-latest-and-tail.md) | Latest values and the tail on a year of sealed segments |
| [9.0h-bucket-reads.md](9.0h-bucket-reads.md) | Memory and time of chart, window and calendar reads against the store's age |
| [9.1a-sql.md](9.1a-sql.md) | Binary size, memory, crate count and licences of the SQL crate |
| [chunk-job-cost.md](chunk-job-cost.md) | What compaction costs ingest while it runs |
| [chunks-step2-reads.md](chunks-step2-reads.md) | Reads over newly compacted files, before merges |
| [chunks-step3-release.md](chunks-step3-release.md) | Store size a day with compacted log segments released |
| [chunks-step4-merges.md](chunks-step4-merges.md) | The reads of step 2 with hour and day merges on |
| [commit-times.md](commit-times.md) | The heap of a running store over 16 hours of batches |
| [fanout.md](fanout.md) | The cost of push delivery as subscribers are added |
| [fast-path.md](fast-path.md) | Provisional streams: scaling and reaction time before the sync |
| [gate-seed-cost.md](gate-seed-cost.md) | How long a gate's start holds an emit back, by window, cadence and hold |
| [gate-window-attach.md](gate-window-attach.md) | Time for a window gate's consumer to attach after a day away |
| [profiling-sweep-1-wins.md](profiling-sweep-1-wins.md) | Instructions and CPU before and after the first profiling sweep |
| [query-shapes.md](query-shapes.md) | Read shapes with compaction off, on and with segments released |
| [scrub-cost-container.md](scrub-cost-container.md) | The cost of the scheduled check of local files |
| [seeded-start.md](seeded-start.md) | Time to open a store again against its age |
| [series-reads.md](series-reads.md) | One chart read a series against one read of every series |
| [store-emit-throughput.md](store-emit-throughput.md) | Readings a second and CPU of `Store::emit` |
| [tree-71b-3-ingest-latency.md](tree-71b-3-ingest-latency.md) | Ingest latency before and after the commit path tracks what the summary tree must fold |
| [tree-parts.md](tree-parts.md) | Size of a stored summary node, and the cost to decode and merge one |
| [tree-reads.md](tree-reads.md) | Charts over one, two and ten years from the summary tree against facts, and beside a tree far behind |
| [tree-windows.md](tree-windows.md) | Windows from the summary tree against facts |
