# Chunk track step 3: store size a day with the release on

Container figures (4 cores), release build, in-memory file system; not a benchmark machine. Load as in
`chunks-step4-merges.md` (one reading a minute per series, a segment an hour, a run every two hours, hour and day
merges at each day's end); small is 38 series, bulk 400. The executor runs once a day on the stepped clock with
`log.release_after` 7 days and the grace hour met. Run by hand:
`KVIK_RELEASE_DAYS=30 cargo test --release -p kvik --lib release_cost -- --ignored --nocapture`.

**Result: nothing is released in 30 days.** Up to day 7 every segment waits on the hold, as it should. From day 8
the unlink is held by a live reader lease that names manifest epoch 1: the harness keeps a reader open whose lease
is refreshed but whose epoch never advances. X-6 holds as designed, but it means one idle long-lived reader stops
every release and the log grows without bound (Q-4465). Retired merge inputs are not removed either (C4c1), so
`data` also grows. The figures below are therefore the store with the release blocked; the released shape is owed
once Q-4465 is settled.

| shape | day | log KiB | data KiB | store KiB | segments released | awaiting KiB |
|---|---|---|---|---|---|---|
| small | 1 | 9500 | 277 | 10199 | 0 | 1304 |
| small | 7 | 17604 | 2075 | 22257 | 0 | 9408 |
| small | 8 | 18954 | 2381 | 24271 | 0 | 10758 |
| small | 14 | 27053 | 4223 | 36360 | 0 | 18857 |
| small | 30 | 48650 | 9134 | 68490 | 0 | 40454 |
| bulk | 1 | 19725 | 2744 | 26759 | 0 | 11529 |
| bulk | 7 | 90137 | 20483 | 136147 | 0 | 81941 |
| bulk | 8 | 101871 | 23466 | 155284 | 0 | 93675 |
| bulk | 14 | 172280 | 41395 | 265027 | 0 | 164083 |
| bulk | 30 | 360066 | 87365 | 556950 | 0 | 351870 |
