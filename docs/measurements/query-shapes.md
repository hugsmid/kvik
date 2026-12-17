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
  hour two hours before the end. With compaction on, the build waits until at least 90% of rows are compacted.
- The store is shut down and a fresh reader (default configuration) reads series 0. Each shape: the first call on the
  reader, then the best and median of 20 more (5 for S5). Rows and corrected rows are checked equal on every call.
- S4: the corrected hour, current view. S6: the last 24 h. S5: the whole 26 h, its rate in rows a second. S10: `at`
  at a different second each call. S11: the corrected hour as of the position, and as of the commit time, before the
  corrections (0 corrected rows); whether the log under that time was released is not checked (Q-9971).
- The pass re-read counter of the design's QE-9a row is not built here (Q-9970). `cargo bench -p kvik --bench read`
  also prints S4 and S10 on its year of uncompacted seals.

## Results (container, 17 Dec 2026)

| Shape | Rows | Corrected | First ms | Best ms | Median ms | Best rows/s |
|---|---:|---:|---:|---:|---:|---:|
| S4 one hour, compaction off | 3600 | 60 | 6.720 | 2.652 | 2.831 | 1357489 |
| S6 last 24 h, compaction off | 86400 | 60 | 132.666 | 68.127 | 78.061 | 1268227 |
| S5 whole series, compaction off | 93600 | 60 | 91.478 | 87.320 | 92.400 | 1071923 |
| S10 at, compaction off | 1 | 0 | 3.191 | 2.728 | 6.257 | 367 |
| S11 as-of position, compaction off | 3600 | 0 | 5.994 | 2.947 | 5.941 | 1221557 |
| S11 as-of time, compaction off | 3600 | 0 | 2.820 | 2.837 | 3.520 | 1268915 |
| rows compacted, compaction off | 0 | 0 | - | - | - | - |
| S4 one hour, compaction on | 3600 | 60 | 2.742 | 0.260 | 0.282 | 13844556 |
| S6 last 24 h, compaction on | 86400 | 60 | 18.471 | 17.243 | 20.006 | 5010873 |
| S5 whole series, compaction on | 93600 | 60 | 21.847 | 18.397 | 19.642 | 5087788 |
| S10 at, compaction on | 1 | 0 | 1.050 | 0.235 | 0.531 | 4261 |
| S11 as-of position, compaction on | 3600 | 0 | 0.739 | 0.396 | 0.462 | 9084165 |
| S11 as-of time, compaction on | 3600 | 0 | 0.646 | 0.450 | 0.513 | 8002436 |
| rows compacted, compaction on | 3556860 | 0 | - | - | - | - |

- Compaction cuts S4 about tenfold (2.65 to 0.26 ms best), S6 about fourfold (68 to 17 ms) and raises the one-series
  scan rate from about 1.1 M to 5.1 M rows a second; S10 falls from 2.7 to 0.24 ms.
- S11 costs about S4 at both settings (as-of position 1.1× S4 off, 1.5× on), inside the design's "≤ 2 × S4".
