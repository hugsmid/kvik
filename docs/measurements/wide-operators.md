# Funnel windows wider than 24 hours, over the stored tree

Roadmap 7.3; Q-12926 to Q-12932, Q-12757, Q-8116. What one evaluation of a funnel's operator costs over 30 and 400 days,
beside 24 hours, on a real store. A container run (4 cores of an x86-64 cloud machine at 2.1 GHz, rustc 1.100.0, release
build, a virtual disk), **not the target hardware**: read the figures against each other, not as budgets.

## Findings

- An ordinary evaluation, once a second, costs the same at every width: 2 to 4 µs.
- The one that crosses a minute costs 0.5 to 0.6 ms at 30 days against 0.3 to 0.4 ms at 24 hours, and 2.7 to 3.2 ms
  at 400 days. It comes once a minute, so nothing is built for it (Q-12757).
- A seed takes nodes, not facts: about 3 ms at 30 days and 30 ms at 400 days, with 3 reads of facts at any width. From
  readings it was 0.11 s and 1.6 s (`window-fold-nodes.md`).
- A shed fold makes that seed at every evaluation: 3 ms a second at 30 days, 30 ms a second at 400 days (Q-8116).
- A deferred evaluation reads no fact. It is 2 µs when the series is marked, and as much as a seed when the marks are in
  the newest days, since the older days' nodes are read before the bound is passed: 25 ms a second at 400 days while
  such a backfill lasts, for a fold not held (Q-12926).
- The dirty set's lock is held for about 0.6 ms at 400 days with the set full, 0.04 ms at 30 days. That is once a seed or
  a late fact, not once a unit: a 400-day seed makes 9,602 calls for nodes over one cut (Q-12932).

## Method

```
cargo test --release --locked -p kvik --lib wide_tests::measure -- --ignored --nocapture --test-threads=1
```

A store on disk with two gauges: a reading every 5 s for 31 days (535,680), and one every 60 s for 401 days (577,440).
The tree is settled before each part, and only the test steps it. The clock is the test's. One evaluation is the
average over the window, timed around the call a tick makes for each funnel; the tick's own work, the conditions and the
delivery are not in it. 1,200 evaluations are made a second apart, a reading arriving at the series' interval. The late
facts are 15, one before each evaluation, all in one quarter-hour 12 to 15 hours back, so that quarter-hour is read as
facts and the whole middle is merged again. Seeds and deferrals are the median of 9.

Three runs; the tables are the first. The other two were within a third of it, but for the ordinary evaluation at
400 days (2.8 and 2.9 µs). Bytes, units and calls were the same in all three.

## Tables

| Width, reading every | Median | p99 | Longest | Median at a minute's crossing | After a late fact | `window_bytes`, units |
|---|---|---|---|---|---|---|
| 24 h, 5 s | 3.3 µs | 0.34 ms | 1.4 ms | 0.35 ms | 0.91 ms | 37 kB, 56 |
| 30 d, 5 s | 3.4 µs | 0.50 ms | 1.4 ms | 0.51 ms | 1.2 ms | 485 kB, 738 |
| 30 d, 60 s | 1.7 µs | 0.44 ms | 0.84 ms | 0.45 ms | 0.59 ms | 484 kB, 738 |
| 400 d, 60 s | 4.3 µs | 3.1 ms | 3.7 ms | 3.2 ms | 3.2 ms | 6.3 MB, 9,632 |

The late-fact column was taken with the hour of the late fact read whole. A held fold now splits such an hour into its
quarters and reads one (Q-12926): four runs of each beside each other give the same at 24 hours and 30 days, within their
spread, and 3.6 to 4.8 ms against 3.2 to 3.7 ms at 400 days.

| Width, reading every | Seed, or an evaluation of a shed fold | Calls for nodes, for facts | First after a restart |
|---|---|---|---|
| 24 h, 5 s | 0.87 ms | 26, 3 | 33 ms |
| 30 d, 5 s | 3.1 ms | 722, 3 | 52 ms |
| 30 d, 60 s | 2.9 ms | 722, 3 | 53 ms |
| 400 d, 60 s | 31 ms | 9,602, 3 | 83 ms |

The first evaluation after a restart is made once the start's scan has ended, with the system told to forget the
store's files before the open. It opens the parts and reads the log for the window's edges; a third of the 400-day
figure and more is there at 24 hours too.

| Width, reading every | Deferred, the newest three days marked | Deferred, the series marked |
|---|---|---|
| 30 d, 5 s | 1.9 ms | 1.5 µs |
| 30 d, 60 s | 1.9 ms | 1.5 µs |
| 400 d, 60 s | 28 ms | 1.5 µs |

| Range asked of the dirty set | 30,000 quarter-hours marked: median, longest of 99 | 65,535 marked: the same |
|---|---|---|
| 24 h | 1.5 µs, 4.8 µs | 1.4 µs, 24 µs |
| 30 d | 42 µs, 73 µs | 44 µs, 99 µs |
| 400 d | 0.20 ms, 0.29 ms | 0.54 ms, 1.2 ms |

These time the whole call, all but a few instructions of which holds the lock. The marks were of seven series, 65,536
quarter-hours being the most the set holds before it folds them into days.

## Not measured

- The time from an open to the end of the start's scan, during which wide windows are deferred: it is the scan's, by the
  log above the root, and not this step's.
- A backfill as it runs, with the job, the commits and the evaluations beside each other.
- The target hardware (roadmap 10.1).
