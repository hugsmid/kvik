# Tree parts: entry sizes and the cost of a decode and merge

What a stored node costs in a tree part (`format-tree.md` T.8 to T.11) and what a reader pays to decode a node and
merge it into a running result: the step 1 measurements of the 7.1b design, whose risk was a decode and merge above
about 1 µs.

## Method

- `cargo run --release -p kvik-tree --example fold_cost`: one gauge read every 5 s at 0.01 resolution, a UTC day of
  it (17,280 readings); the 1,440 minute nodes folded, then merged up the levels of `LEVELS` (15 minutes, 2 hours,
  1 day), all four runs in one day part.
- Bytes an entry: the part with one level's run, less the same part with no runs, divided by the run's entries; so
  it counts the entry fields, the nodes block heads and framing, and the directory records.
- Decode and merge: the encoded 15-minute nodes of the day (T.2 bytes, as a part holds them), each decoded with every
  check of T.6 and merged left to right into a running node; 200 rounds of the 96 nodes. Merge alone: the same over the
  decoded nodes.
- Whole-part decode: `Part::decode` of the day part, every check of T.11 including the comparison with a re-encoding,
  per entry.
- Machine: 4 cores, 16 GB, a shared cloud VM. Three runs; the figures are the middle one, the others within 3 %.

## Results

| Level | Entries a day | Bytes an entry in a part | of which node bytes |
|---|---:|---:|---:|
| 1 minute | 1,440 | 92.2 | 85.9 |
| 15 minutes | 96 | 96.2 | 88.9 |
| 2 hours | 12 | 109.3 | 92.0 |
| 1 day | 1 | 248.0 | 93.0 |

| Operation | Cost |
|---|---:|
| decode and merge of a 15-minute gauge node | 0.30 µs |
| of which merge | 0.17 µs |
| whole-part decode, every check | 0.73 µs an entry |
| fold | 0.08 µs a reading |

## What it means

- Entry overhead is about 6 to 8 B a node in a long run, as the design assumed (7 B). The day level's 248 B is one
  entry alone in its run, paying a block head and a directory record; in a 52-week part its run holds 364 entries
  and the overhead falls to that of the other levels.
- A series-year of the 5 s gauge: 3.4 MB at 15 minutes, 0.5 MB for both roll-ups, 48 MB at 1 minute (Q-1420).
- Both roll-ups add 15 to 17 % to a series-day's part: 16.9 % in a single-day part, where the day entry is alone in
  its run and pays a block head and a directory record; nearer 15 % in week and longer parts.
- A decode and merge costs 0.30 µs, below the 1 µs at which the plan changes. A year chart of 37 series from
  15-minute nodes alone would take about 0.39 s (37 × 35,040 merges); with the roll-ups, one node a day plus the edges,
  about 5 ms. The roll-ups (Q-1421) still turn a year from 35,040 merges into about 400, but they are no longer what
  keeps such a chart under a second.
- Node bytes stay T.2 verbatim (Q-1426): stripping the start (8 B) and width (6 B) would save about 14 B of the 96,
  15 %, at the price of a node form that differs from a chunk summary's.

## Late data over a settled period

What a trickle of late data costs in rewritten bytes (design tree-71b A1.3, Q-12766): one part over a settled day,
week, 13 or 52 weeks, then 132 checkpoints of late data over it, every merge due run after each.

- `cargo test --release -p kvik-tree --lib measure_bytes_rewritten_per_late_day -- --ignored --nocapture`, on an
  in-memory file system; the bytes do not depend on the machine.
- The base: 4 gauge series read every 15 minutes, both roll-ups, no minute level. Late: a whole day of 15-minute
  readings, another day each checkpoint (the days come round again once all are used; over a day part it is always
  that day); the same with a reading a minute, so the minute level is written too; one quarter-hour, another day each
  time; the same whole day each time. All 4 series late, or one.
- Rewritten: the bytes of every merge's output, over the 132 checkpoints; for the whole-day shapes that is the bytes a
  late day. The late parts themselves are not counted. Peak parts: the most live parts in the period at rest, after
  the merges due, which is what a read of it may open.

Before: a merged period was merged again once more than four parts overlaid it. After: above 32 parts, or above four
of at least an eighth of the base's bytes. "No floor" is the eighth without the floor of four, run once and not built.
All figures are measured, in a release build.

| Period | Late each checkpoint | Series late | Base, kB | Merges (of the base) before | after | Rewritten a checkpoint before, kB | after | Before / after | Eighth, no floor, kB | Peak parts before | after |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| day | a day | 4 | 27 | 66 (16) | 66 (16) | 19 | 19 | 1.0 | 37 | 5 | 5 |
| day | a day | 1 | 27 | 66 (16) | 66 (16) | 7 | 7 | 1.0 | 29 | 5 | 5 |
| day | a day, minutes | 4 | 27 | 66 (16) | 66 (16) | 264 | 264 | 1.0 | 526 | 5 | 5 |
| day | a day, minutes | 1 | 27 | 66 (16) | 66 (16) | 68 | 68 | 1.0 | 151 | 5 | 5 |
| day | a quarter-hour | 4 | 27 | 66 (16) | 66 (16) | 5 | 5 | 1.0 | 17 | 5 | 5 |
| day | a quarter-hour | 1 | 27 | 66 (16) | 66 (16) | 4 | 4 | 1.0 | 5 | 5 | 5 |
| day | the same day | 4 | 27 | 66 (16) | 66 (16) | 19 | 19 | 1.0 | 37 | 5 | 5 |
| day | the same day | 1 | 27 | 66 (16) | 66 (16) | 7 | 7 | 1.0 | 29 | 5 | 5 |
| week | a day | 4 | 178 | 26 (26) | 26 (26) | 49 | 49 | 1.0 | 249 | 5 | 5 |
| week | a day | 1 | 178 | 26 (26) | 26 (26) | 39 | 39 | 1.0 | 65 | 5 | 5 |
| week | a day, minutes | 4 | 178 | 26 (26) | 26 (26) | 711 | 711 | 1.0 | 3,567 | 5 | 5 |
| week | a day, minutes | 1 | 178 | 26 (26) | 26 (26) | 203 | 203 | 1.0 | 900 | 5 | 5 |
| week | a quarter-hour | 4 | 178 | 26 (26) | 64 (9) | 37 | 14 | 2.6 | 14 | 5 | 8 |
| week | a quarter-hour | 1 | 178 | 26 (26) | 66 (3) | 35 | 5 | 7.7 | 5 | 5 | 23 |
| week | the same day | 4 | 178 | 66 (16) | 66 (16) | 37 | 37 | 1.0 | 189 | 5 | 5 |
| week | the same day | 1 | 178 | 66 (16) | 66 (16) | 26 | 26 | 1.0 | 48 | 5 | 5 |
| 13 weeks | a day | 4 | 2,327 | 26 (26) | 12 (12) | 581 | 265 | 2.2 | 265 | 5 | 12 |
| 13 weeks | a day | 1 | 2,327 | 26 (26) | 4 (4) | 489 | 76 | 6.4 | 76 | 5 | 33 |
| 13 weeks | a day, minutes | 4 | 2,327 | 26 (26) | 26 (26) | 1,574 | 1,574 | 1.0 | 2,844 | 5 | 5 |
| 13 weeks | a day, minutes | 1 | 2,327 | 26 (26) | 25 (25) | 737 | 703 | 1.0 | 748 | 5 | 6 |
| 13 weeks | a quarter-hour | 4 | 2,327 | 26 (26) | 4 (4) | 460 | 71 | 6.5 | 71 | 5 | 33 |
| 13 weeks | a quarter-hour | 1 | 2,327 | 26 (26) | 4 (4) | 459 | 71 | 6.5 | 71 | 5 | 33 |
| 13 weeks | the same day | 4 | 2,327 | 66 (16) | 66 (9) | 297 | 175 | 1.7 | 175 | 5 | 9 |
| 13 weeks | the same day | 1 | 2,327 | 66 (16) | 66 (2) | 286 | 40 | 7.2 | 40 | 5 | 32 |
| 52 weeks | a day | 4 | 9,363 | 26 (26) | 4 (4) | 1,979 | 309 | 6.4 | 309 | 5 | 33 |
| 52 weeks | a day | 1 | 9,363 | 26 (26) | 4 (4) | 1,878 | 290 | 6.5 | 290 | 5 | 33 |
| 52 weeks | a day, minutes | 4 | 9,363 | 26 (26) | 26 (26) | 2,244 | 2,244 | 1.0 | 2,646 | 5 | 5 |
| 52 weeks | a day, minutes | 1 | 9,363 | 26 (26) | 10 (10) | 1,944 | 749 | 2.6 | 749 | 5 | 14 |
| 52 weeks | a quarter-hour | 4 | 9,363 | 26 (26) | 4 (4) | 1,846 | 284 | 6.5 | 284 | 5 | 33 |
| 52 weeks | a quarter-hour | 1 | 9,363 | 26 (26) | 4 (4) | 1,845 | 284 | 6.5 | 284 | 5 | 33 |
| 52 weeks | the same day | 4 | 9,363 | 66 (16) | 66 (2) | 1,150 | 160 | 7.2 | 160 | 5 | 32 |
| 52 weeks | the same day | 1 | 9,363 | 66 (16) | 66 (2) | 1,139 | 146 | 7.8 | 146 | 5 | 33 |

- A late day of all four series costs 2.2 times fewer rewritten bytes over 13 weeks and 6.4 times fewer over 52 weeks.
  There the count of 32 comes before the eighth: 33 / 5 is 6.6.
- Over a day and a week a whole late day costs what it did: the floor of four decides. Without the floor a week part is
  rewritten five times as much, since a late day is a seventh of it.
- Late days that hold the minute level gain nothing when all four series are late: five of them are over an eighth of
  a 52-week part, whose own minutes are long dropped.
- The price is parts at rest: up to 33 in a settled period, base included, against 5.
