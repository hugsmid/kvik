# Tree reads: charts from stored nodes (7.1b step 5, budget S7)

Chart reads (`buckets_of`, `Resolution::Auto { max_points: 2_000 }`) served by the summary tree against the fact
path they replace, at one, two and ten years. Measured with
[`kvik/examples/tree_reads.rs`](../../kvik/examples/tree_reads.rs):

```sh
cargo run --release -p kvik --example tree_reads -- --dir <scratch> --shape years --years 10 [--merge]
cargo run --release -p kvik --example tree_reads -- --dir <scratch> --shape day37 --days 1
```

## Method

- `years`: one gauge with a reading every 60 s (so it stores the 15-minute level, not the 1-minute one), event time
  ending at the build's wall clock; 0.5, 1.1 and 5.3 million facts. `day37`: 37 series (gauges, counters, states) at
  a reading a second for one day, 3.2 million facts. Built once on the local disk, log only (no compaction); the
  writer is shut down with its reader open, so that the clean shutdown checkpoints every quarter-hour.
- `--merge` then runs the tree's merge planner to the end (day parts with their 2-hour and 1-day roll-ups, then
  weeks, 13 and 52 weeks), as the writer's scheduled merges will (step 4). A year is then 6 parts, ten years 15;
  unmerged, one delta part a day (365 and 3,650).
- Each chart on a fresh `Reader` in the measuring process (the second-process case; no writer runs): its open and
  first refresh, the first chart (cold reader, warm page cache), then the best of three more (one at ten years
  before). Bytes read are the process's `rchar`; peak is its `VmHWM`, the whole process, not a per-query count.
- Before is the base commit of this step (587c7ce), the same example with `--merge` left out, on the same stores.
  After is this step's head (unmerged figures from 6f344af, the commit of this step before facts were read in one pass
  for all series). Machine: shared cloud virtual machine, four cores, 15 GB. Single runs; two runs of one build
  differed by up to 25 % on first reads and 10 % warm.

## Results

One gauge, `years` (milliseconds; first read / warm; MB read by the first and by a warm read):

| Store | Chart | Before | After, unmerged | After, merged |
|---|---|---:|---:|---:|
| 1 year | year | 101 / 75 (24.5 / 13.8) | 99 / 32 (14.4 / 0.6) | 83 / 18 (14.5 / 0.3) |
| | week | 24 / 2.4 | 30 / 2.8 | 24 / 2.3 |
| 2 years | two years | 192 / 170 (49.4 / 27.6) | 169 / 65 (28.7 / 0.5) | 185 / 38 (29.1 / 0.3) |
| | year | 141 / 87 | 101 / 27 | 117 / 23 |
| | week | 49 / 2.6 | 52 / 3.0 | 55 / 3.2 |
| 10 years | ten years | 1,146 / 957 (241 / 131) | 887 / 259 (143 / 0.7) | 894 / 181 (145 / 0.3) |
| | two years | 313 / 219 | 187 / 52 | 279 / 48 |
| | year | 187 / 102 | 132 / 30 | 183 / 32 |
| | week | 111 / 3.2 | 97 / 6.5 | 107 / 12.9 |

Every first read also pays the reader's open and refresh (17 to 120 ms, the same before and after) and the facts of
the chart's edges, which open the reader's fact index over the whole log (11, 22 and 40 MB of the first read's bytes
above). Day and ten-minute charts took the fact path in both builds (a step under 15 minutes); since Q-2071 was settled,
whole-minute steps read the stored minute level (below). Peak memory after: 40, 72 and 236 MiB merged (unmerged ten years: 1,023 MiB, every
day part decoded whole); before: 26, 49 and 82 MiB.

37 series, one day at a second (`day37`), every series in one `buckets_of` call:

| Chart | Before | After |
|---|---:|---:|
| year | 718 / 520 ms (156 / 87 MB) | 304 / 77 ms (74 / 0.8 MB) |
| week | 715 / 464 ms (153 / 83 MB) | 246 / 30 ms (74 / 0.8 MB) |

## What it means

- Before, every long chart read the whole log each time: warm reads grew with the log (957 ms and 131 MB for ten
  years, 520 ms for a 37-series year chart of one day). After, a warm chart reads under 1 MB whatever the age; its
  time is the tree's.
- S7 desktop-class (≤ 50 ms warm, ≤ 150 ms cold): met at one and two years (18 to 48 ms warm); missed at ten years
  (181 ms warm merged, 894 ms first). Minimal class (≤ 200 ms warm, ≤ 1 s cold): met at every age measured here.
- The ten-year warm time is not the merges (the roll-ups make about 40 a bucket, 80,000 a chart, about 14 ms at the
  measured 0.17 µs): it is forming the series' visible entries over the whole range, about 400,000 keys, every call.
  Looking entries up in the parts directly, or keeping the visible entries per root, removes it (Q-2074). The nested
  ladder of Q-1424 would cut merges, which are not the cost, so it stays unbuilt.
- The first read is dominated by the fact index the edges open (a whole-log read, the fact path's own cost, Q-1000)
  and by decoding parts whole (Q-2072). Charts ending at now always have a partial last bucket, so the edges are
  always read; compaction's chunks (6.2b) take the whole-log term away.
- Merging matters for memory more than time: ten unmerged years decode 3,650 parts on the first ten-year chart.

## Day charts at a one-minute step (Q-2071)

`day37`, the last 24 h at `Auto { max_points: 1_500 }` (a one-minute step), on one store whose tree was
checkpointed by `Store::settle` (the example's clock stepping left no tree part within 90 minutes on this base: the
catch-up cap). Base: the fact path for steps under 15 minutes; head: minute nodes inside covered, clean
quarter-hours. Same sitting, binaries alternated, three repetitions of first read and best of three warm; ranges
over the repetitions (milliseconds; MB read):

| Chart | Base, warm | Head, warm | Base, first | Head, first |
|---|---:|---:|---:|---:|
| 1 series | 69 to 88 (67.6) | 2.8 to 4.4 (0.4) | 229 to 325 (138) | 174 to 216 (71) |
| 37 series, a call each | 2,829 to 3,040 (2,502) | 87 to 91 (18.5) | 2,913 to 3,416 (2,572) | 277 to 306 (89) |
| 37 series, one call | 428 to 519 (94.7) | 76 to 102 (7.7) | 592 to 791 (165) | 279 to 330 (78) |

Targets (one series ≤ 10 ms warm; every series a call each ≤ 400 ms) are met. Year and week charts (steps on the
quarter-hours, path unchanged) read the same bytes before and after. Their warm times varied more between runs
than between builds: run with no day charts, the year chart was 62 to 115 ms warm on base and 87 to 96 ms on
head, and the process peak 64 MiB on base and 50 MiB on head.

## A tree many small segments behind (Q-13735)

A reader's stretch was bounded by 2^20 positions only. At a reading a minute that is weeks of log in thousands of
sealed segments, all of which a new reader opened before its first chart. A tree with more than 64 sealed segments
above its checkpoint is now passed over.

- Store: 38 gauges, a reading a minute for 10 days, a segment about every 5 minutes, compaction on and the log kept:
  4,937 sealed segments. The tree was on for the first day and off for the rest, so 4,573 of them lie above its checkpoint.
  "No tree" is a copy with the files under `tree/` removed.
- Read: one `buckets_of` call for the last day of every series on a new `Reader`, timed from after its open. The guest's
  page cache was dropped before each open, in the same way for every row; the host's cannot be. Median of 8, two rounds,
  the builds and stores in turn, in one container with four cores. The program is not in the repository.
- Before is the commit this change is based on.

| Chart | Tree | Before, ms | After, ms |
|---|---|---:|---:|
| a day at 15 min | 4,573 segments behind | 431, 405 | 63, 63 |
| | none | 68, 65 | 66, 67 |
| a day at 10 min | 4,573 segments behind | 462, 418 | 79, 72 |
| | none | 71, 70 | 72, 71 |

With the stale tree a chart now takes 0.95 to 1.10 times as long as with none; before, 6.0 to 6.5 times. The second read
of a reader is much the same in every row (28 to 39 ms): once read, the stretch was kept.
