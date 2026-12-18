# Read shapes S4 to S6, S10 and S11 with compaction off, on and released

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
  the table reports rows not compacted and the lag at the end, as those rows are served by the log.
- Released: compaction on with `log.release_after` at 100 ms on a manual engine clock. After the wait above the
  store is shut down and reopened once (the registry seed, Q-10196), the clock is stepped 10 h and then 2 h after
  each 61 s pause (release retries a held segment after 60 s of process time, and lease expiry counts from the
  writer's first look; Q-9971), until every hour segment is released, a read-back keeps its cache or 10 minutes pass.
  Its "rows compacted" and lag are from before the reopen; compaction continues after it, and "segments released" is
  the count at the end. A platform that cannot drop a file's cached pages releases nothing (spec §7 Release, Q-4331):
  its first device read-back keeps the cache, which holds for the process run (Q-4531), so the arm stops there and
  "read-backs with the cache kept" says so.
- The store is shut down and a fresh reader (default configuration) reads series 0, so the log tail is empty and
  costs nothing here. Each shape: the first call on the reader, then the best and median of 20 more (5 for S5). Rows
  and corrected rows are checked equal on every call. S6 and S5 run again on a reader at the least cap (32 MiB),
  opened after the first reader's shapes. With `--before-open <command>` the command (a page-cache drop on a cold
  pass) runs before each of the two opens, after the store is shut down; only the first call of S4 and of S6 at 32 MiB
  then starts cold, and every later first call, best and median is warm.
- S4: the corrected hour, current view. S6: the last 24 h. S5: the whole 26 h, its rate in rows a second. S10: `at`
  at a different second each call. S11: the corrected hour as of the position, and as of the commit time, before the
  corrections (0 corrected rows).
- Re-reads: parts read again after their shelf was emptied, over every call of the row (Q-9970).
  `cargo bench -p kvik --bench read` also prints S4 and S10 on its year of uncompacted seals.

## Results (container, 17 Dec 2026, one run of all three arms)

| Shape | Rows | Corrected | First ms | Best ms | Median ms | Best rows/s | Re-reads |
|---|---:|---:|---:|---:|---:|---:|---:|
| S4 one hour, compaction off | 3600 | 60 | 5.050 | 2.035 | 2.117 | 1768964 | 0 |
| S6 last 24 h, compaction off | 86400 | 60 | 93.264 | 51.675 | 52.428 | 1671998 | 0 |
| S5 whole series, compaction off | 93600 | 60 | 60.840 | 56.639 | 56.703 | 1652560 | 0 |
| S10 at, compaction off | 1 | 0 | 2.488 | 0.961 | 2.191 | 1041 | 0 |
| S11 as-of position, compaction off | 3600 | 0 | 2.129 | 1.943 | 1.967 | 1853022 | 0 |
| S11 as-of time, compaction off | 3600 | 0 | 2.006 | 1.973 | 2.003 | 1824214 | 0 |
| S6 last 24 h at 32 MiB, compaction off | 86400 | 60 | 137.614 | 51.302 | 51.952 | 1684148 | 0 |
| S5 whole series at 32 MiB, compaction off | 93600 | 60 | 65.068 | 58.298 | 58.744 | 1605533 | 0 |
| rows compacted, compaction off | 0 | 0 | 0.000 | 0.000 | 0.000 | - | 0 |
| S4 one hour, compaction on | 3600 | 60 | 7.747 | 2.198 | 2.299 | 1638169 | 0 |
| S6 last 24 h, compaction on | 86400 | 60 | 135.747 | 33.486 | 34.705 | 2580216 | 0 |
| S5 whole series, compaction on | 93600 | 60 | 49.226 | 35.728 | 37.675 | 2619789 | 0 |
| S10 at, compaction on | 1 | 0 | 0.908 | 0.236 | 0.667 | 4240 | 0 |
| S11 as-of position, compaction on | 3600 | 0 | 2.185 | 1.959 | 1.992 | 1837795 | 0 |
| S11 as-of time, compaction on | 3600 | 0 | 2.073 | 1.976 | 2.006 | 1821835 | 0 |
| S6 last 24 h at 32 MiB, compaction on | 86400 | 60 | 127.344 | 33.130 | 35.212 | 2607923 | 0 |
| S5 whole series at 32 MiB, compaction on | 93600 | 60 | 46.557 | 39.084 | 39.465 | 2394840 | 0 |
| rows compacted, compaction on | 1915200 | 0 | 0.000 | 0.000 | 0.000 | - | 0 |
| rows not compacted, compaction on | 1641600 | 0 | 0.000 | 0.000 | 0.000 | - | 0 |
| compaction lag s, compaction on | 608 | 0 | 0.000 | 0.000 | 0.000 | - | 0 |
| S4 one hour, compaction released | 3600 | 60 | 1.608 | 0.201 | 0.239 | 17933378 | 0 |
| S6 last 24 h, compaction released | 86400 | 60 | 20.426 | 15.994 | 19.199 | 5402041 | 0 |
| S5 whole series, compaction released | 93600 | 60 | 19.446 | 18.162 | 20.656 | 5153481 | 0 |
| S10 at, compaction released | 1 | 0 | 0.807 | 0.312 | 0.830 | 3203 | 0 |
| S11 as-of position, compaction released | 3600 | 0 | 0.646 | 0.477 | 0.723 | 7547961 | 0 |
| S11 as-of time, compaction released | 3600 | 0 | 0.904 | 0.523 | 0.570 | 6877802 | 0 |
| S6 last 24 h at 32 MiB, compaction released | 86400 | 60 | 23.990 | 20.137 | 21.658 | 4290529 | 0 |
| S5 whole series at 32 MiB, compaction released | 93600 | 60 | 26.055 | 23.543 | 26.651 | 3975741 | 0 |
| rows compacted, compaction released | 1915200 | 0 | 0.000 | 0.000 | 0.000 | - | 0 |
| rows not compacted, compaction released | 1641600 | 0 | 0.000 | 0.000 | 0.000 | - | 0 |
| compaction lag s, compaction released | 1 | 0 | 0.000 | 0.000 | 0.000 | - | 0 |
| segments released, compaction released | 32 | 0 | 0.000 | 0.000 | 0.000 | - | 0 |

- Compaction did not settle in 10 minutes at this size, in either compacted arm before its shutdown: 1,641,600
  rows (46%) were not compacted and lag was 608 s, so part of each "on" read is served by the log and those rows
  understate compaction's effect. The released arm's store kept compacting after its reopen: 32 segments were
  released, every hour segment among them, so its reads are served by compacted files.
- On: S6 falls from 52 to 33 ms best against off and the one-series scan rate rises from about 1.7 M to 2.6 M rows
  a second; S10 falls from 1.0 to 0.2 ms. Released: S4 0.20 ms, S6 16 ms, about 5 M rows a second.
- S11 costs about S4 off and on (as-of position 0.95× S4 off, 0.89× on), inside the design's "≤ 2 × S4". Over the
  released prefix S11 is 0.48 ms by position and 0.52 ms by time, 2.4× and 2.6× S4 there: below every off or on
  figure, but above the ratio, as each call opens the compacted files (`last_committed`). S4 holds the 60 corrected
  rows and S11 none, so S11 reads the same hour without the corrections' later positions.
- Re-reads are zero on every row, at the default cap and at 32 MiB: one call on one reader empties no shelf. Re-reads
  under concurrent calls are measured with QE-3a (Q-9970).
