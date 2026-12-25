# Chunk track step 3: store size a day with the release on

Container figures (4 cores), release build, in-memory file system; not a benchmark machine. Load as in
`chunks-step4-merges.md` (one reading a minute per series, a segment an hour, a run every two hours, hour and day
merges at each day's end); small is 38 series, bulk 400. The executor runs once a day on the stepped clock with
`log.release_after` 7 days and the grace hour met. Run by hand:
`KVIK_RELEASE_DAYS=30 cargo test --release -p kvik --lib release_cost -- --ignored --nocapture`.

**Result: release works from day 9.** Up to day 7 every segment waits on the hold, as it should; day 8 waits on one
lease round; from day 9 one segment is freed a day, 22 by day 30 in both shapes, and the log is 3% under the
unreleased figure at day 30. The rate is the harness's, not the job's: it steps the executor once a day and returns at
the first `Held`, and each unlink waits one lease round. The bounded-log shape is therefore not shown (Q-9561).
Retired merge inputs are not removed either (C4c1), so `data` also grows.

| shape | day | log KiB | data KiB | store KiB | segments released | awaiting KiB |
|---|---|---|---|---|---|---|
| small | 1 | 9500 | 277 | 10199 | 0 | 1304 |
| small | 7 | 17604 | 2077 | 22258 | 0 | 9408 |
| small | 8 | 18954 | 2384 | 24273 | 0 | 10757 |
| small | 9 | 20238 | 2691 | 26223 | 1 | 12042 |
| small | 14 | 26706 | 4226 | 36016 | 6 | 18510 |
| small | 30 | 47401 | 9136 | 67248 | 22 | 39205 |
| bulk | 1 | 19725 | 2744 | 26759 | 0 | 11528 |
| bulk | 7 | 90136 | 20486 | 136882 | 0 | 81940 |
| bulk | 8 | 101870 | 23469 | 155285 | 0 | 93674 |
| bulk | 9 | 112835 | 26458 | 172871 | 1 | 104639 |
| bulk | 14 | 169063 | 41399 | 261814 | 6 | 160867 |
| bulk | 30 | 349025 | 87378 | 545886 | 22 | 340829 |

## Time to open after 90 days of released segments

Container figures as above. 38 series with a reading an hour, a segment a day for 90 days, every sealed segment but the
highest released, day merges on; beside them, quiet series with one reading each, spread over the first 80 days and so
in compacted files only. A start is seeded (from the series directory a clean stop wrote) or from the log (the
directories removed, as a power loss may leave them). Before is the base of Q-13618's fix, after its head; 11 opens a
row, two runs of each build in turn, median (least–most) in ms. Run by hand:
`cargo test --release -p kvik --lib release_start_time -- --ignored --nocapture`.

| quiet series | start | before, run 1 | before, run 2 | after, run 1 | after, run 2 |
|---:|---|---:|---:|---:|---:|
| 0 | seeded | 65 (52–72) | 57 (54–78) | 51 (47–83) | 62 (55–69) |
| 0 | from the log | 74 (65–95) | 72 (63–94) | 63 (57–72) | 57 (55–63) |
| 100 | seeded | 70 (59–87) | 68 (59–72) | 63 (55–67) | 53 (49–64) |
| 100 | from the log | 65 (64–67) | 80 (78–84) | 67 (64–72) | 61 (59–63) |
| 10,000 | seeded | 137 (123–176) | 128 (117–142) | 160 (144–180) | 163 (141–210) |
| 10,000 | from the log | 163 (132–181) | 154 (139–181) | 325 (294–334) | 282 (276–339) |

The seeded rows at 10,000 differ, though a seeded start does nothing more than before. Run at the same time, 61 opens
a row, the two builds agree there:

| quiet series | start | before, run 1 | before, run 2 | after, run 1 | after, run 2 |
|---:|---|---:|---:|---:|---:|
| 10,000 | seeded | 181 (133–271) | 173 (142–230) | 179 (138–269) | 175 (149–220) |
| 10,000 | from the log | 176 (156–238) | 191 (169–272) | 320 (241–489) | 324 (263–402) |

**Result.** Seeded starts, and starts from the log with up to 100 quiet series, are within noise of the base. A start
from the log with 10,000 quiet series takes about 130 to 160 ms longer, 100 to 135 ms of it the read of their newest
rows. Those reads are grouped by file already: what is left is one data block decoded a series, about 11 µs each, so
the cost grows with the number of quiet series. The in-memory file system hides the cost of cold storage.
