# Read shapes S4 to S6, S10 and S11 at both compaction settings

**Indicative only: a container run, not the targets.** The query design's section 1 states these shapes as p99
budgets per hardware class; this table is one shared four-core cloud virtual machine, page cache warm, and is not
evidence for or against them. A run on the reference machine follows.

```sh
cargo run --release -p kvik --example chunk_cost -- --reads --dir <scratch dir> --series 38 --hours 26
```

## Method
- 38 gauges at 1 Hz, 26 hours ending a minute before the build, written an hour at a time in calls of 10,000 with a
  0.5 s seal interval, so about one sealed segment per hour; then one correction a minute (60) to series 0 over the
  hour two hours before the end. The readings carry wall-clock event times and the seal timer runs on wall time with a
  0.6 s pause per hour; the design's stepped clock is not used, as no existing rig has one for loads.
- With compaction on, the build waits up to 10 minutes for every row to be compacted and compaction lag to reach zero;
  the table reports rows not compacted and the lag at the end, as those rows are served by the log. The log is not
  released, so S11 does not show the cost of a released prefix (Q-9971).
- The store is shut down and a fresh reader (default configuration) reads series 0, so the log tail is empty and
  costs nothing here. Each shape: the first call on the reader, then the best and median of 20 more (5 for S5). Rows
  and corrected rows are checked equal on every call. S6 and S5 run again on a reader at the least cap (32 MiB).
- S4: the corrected hour, current view. S6: the last 24 h. S5: the whole 26 h, its rate in rows a second. S10: `at`
  at a different second each call. S11: the corrected hour as of the position, and as of the commit time, before the
  corrections (0 corrected rows).
- Re-reads: parts read again after their shelf was emptied, over every call of the row (Q-9970).
  `cargo bench -p kvik --bench read` also prints S4 and S10 on its year of uncompacted seals.

## Results (container, 17 Dec 2026)

| Shape | Rows | Corrected | First ms | Best ms | Median ms | Best rows/s | Re-reads |
|---|---:|---:|---:|---:|---:|---:|---:|
| S4 one hour, compaction off | 3600 | 60 | 5.764 | 2.144 | 2.212 | 1679328 | 0 |
| S6 last 24 h, compaction off | 86400 | 60 | 110.089 | 52.969 | 54.005 | 1631140 | 0 |
| S5 whole series, compaction off | 93600 | 60 | 64.347 | 56.110 | 59.774 | 1668154 | 0 |
| S10 at, compaction off | 1 | 0 | 2.398 | 0.994 | 2.225 | 1006 | 0 |
| S11 as-of position, compaction off | 3600 | 0 | 2.114 | 1.935 | 2.026 | 1860136 | 0 |
| S11 as-of time, compaction off | 3600 | 0 | 1.996 | 1.962 | 2.013 | 1835242 | 0 |
| S6 last 24 h at 32 MiB, compaction off | 86400 | 60 | 143.435 | 51.975 | 53.764 | 1662349 | 0 |
| S5 whole series at 32 MiB, compaction off | 93600 | 60 | 63.845 | 58.151 | 58.911 | 1609616 | 0 |
| rows compacted, compaction off | 0 | 0 | 0.000 | 0.000 | 0.000 | - | 0 |
| S4 one hour, compaction on | 3600 | 60 | 4.782 | 2.037 | 2.137 | 1767599 | 0 |
| S6 last 24 h, compaction on | 86400 | 60 | 98.567 | 31.998 | 35.278 | 2700130 | 0 |
| S5 whole series, compaction on | 93600 | 60 | 46.793 | 36.461 | 36.814 | 2567130 | 0 |
| S10 at, compaction on | 1 | 0 | 1.371 | 0.206 | 1.212 | 4863 | 0 |
| S11 as-of position, compaction on | 3600 | 0 | 2.410 | 2.119 | 2.237 | 1699172 | 0 |
| S11 as-of time, compaction on | 3600 | 0 | 2.243 | 2.140 | 2.197 | 1681968 | 0 |
| S6 last 24 h at 32 MiB, compaction on | 86400 | 60 | 137.698 | 32.020 | 35.401 | 2698319 | 0 |
| S5 whole series at 32 MiB, compaction on | 93600 | 60 | 42.412 | 33.770 | 34.280 | 2771732 | 0 |
| rows compacted, compaction on | 1915200 | 0 | 0.000 | 0.000 | 0.000 | - | 0 |
| rows not compacted, compaction on | 1641600 | 0 | 0.000 | 0.000 | 0.000 | - | 0 |
| compaction lag s, compaction on | 608 | 0 | 0.000 | 0.000 | 0.000 | - | 0 |

- Compaction did not settle in 10 minutes at this size: 1,641,600 rows (46%) were not compacted and lag was 608 s,
  so part of each compacted-arm read is served by the log, and the "on" rows understate compaction's effect. A
  first run of the same build settled fully (S4 0.26 ms best, S6 17 ms); the difference is not explained here.
- With what was compacted, S6 falls from 53 to 32 ms best and the one-series scan rate rises from about 1.7 M to
  2.7 M rows a second; S10 falls from 1.0 to 0.2 ms.
- S11 costs about S4 at both settings (as-of position 0.9× S4 off, 1.0× on), inside the design's "≤ 2 × S4". S4
  holds the 60 corrected rows and S11 none, so S11 reads the same hour without the corrections' later positions.
- Re-reads are zero on every row, at the default cap and at 32 MiB: one call on one reader empties no shelf. Re-reads
  under concurrent calls are measured with QE-3a (Q-9970).
