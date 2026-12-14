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
