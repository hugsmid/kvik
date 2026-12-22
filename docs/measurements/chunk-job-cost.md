# The chunk job's cost, step 1 (chunk track design section 8)

`kvik/examples/chunk_cost.rs`, the real-time arm only: the W0 home shape (38 series at 1 Hz, one reading a call),
`compaction.enabled` off and then on, fresh stores. **Container figures** (4 cores, shared, in-memory page cache),
one repetition of 120 s with a seal every 10 s instead of 300 s, so that a short arm sees runs; a run on a reference machine (three
repetitions of 30 minutes at 300 s seals) replaces them. Percentiles follow Q-3612: p99.9 needs 10,000 calls.

| Job | Calls | p50 ms | p99 ms | max ms | CPU (core) | job work/wall | log MiB/day | job read MiB/day | job written MiB/day | added | runs | facts | longest step ms | creation waits n/max ms | seal waits n/max ms |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| off | 4,561 | 1.42 | 5.90 | 63.96 | 0.023 | 0 | 576.3 | 0 | 0 | 0% | 0 | 0 | 0 | 14/0.19 | 12/94.40 |
| on | 4,561 | 1.25 | 10.26 | 74.71 | 0.025 | 0.0010 | 576.3 | 1,434.1 | 101.2 | 17.6% | 12 | 4,555 | 2.2 | 14/0.26 | 12/100.05 |

Measured here:

- The job worked 0.1% of wall time; process CPU 0.025 of a core against 0.023 off (within one run's noise).
- The job's bytes are counted by a wrapper around the file system the job alone uses (runs, read-back, renames);
  manifest records are not counted (Q-4083). Written bytes are exactly the chunk files' bytes (S-1). At 10 s seals each run is small, so framing dominates:
  101 MiB a day, 17.6% of the log. At 300 s seals the design expects about 10 MiB a day (inferred, not run here).
- The job read 2.5 times its log volume, not yet broken down by cause: each run reads its inputs in the census and once a pass, then reads its
  outputs back. A run on a reference machine says whether it holds at 300 s seals.
- Seal waits on maintenance reach 94–100 ms in both arms, so they are the tree job's or the seal's own, not the chunk
  job's (its longest step was 2.2 ms). Creation waits stay under 0.3 ms.
- The tail of calls that overlap a step is not split out yet (Q-4083); a 120 s arm has too few calls for p99.9.

One run over one default-size segment (`one_default_segments_run_cost` in `kvik/src/durable/compact/tests/cost.rs`: a
synthetic 67.6 MB segment, 33,173 batches, 3.08 million facts, 235 series, 32 MiB `maintenance.memory`; release
profile, one repetition on the same class of container) takes 40.8 s of CPU in 103 passes, 37.1 s of it collecting
rows.

Not run: the stepped-clock and catch-up arms, 76 series, the reaction tail. These come with the steps that need them
or a run on a reference machine.
