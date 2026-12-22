# Window fold fed by stored nodes: memory and cost by width

Q-12756 to Q-12760. A container run (4 cores of an x86-64 cloud machine at 2.3 GHz, rustc 1.100.0, release build), not
the target hardware. It decides whether the tree-backed source is built on this fold.

## Verdict: yes, for series that are not interval series

| Bar (Q-12758, set before the run) | Figure | Met |
|---|---|---|
| The median evaluation at 30 days at most twice that at 24 hours | 1.9 µs against 1.8 µs | yes |
| The fold at 400 days at most 8 MiB | 6.0 MiB (`Fold::bytes`, 6,319,616 bytes at most); 5.0 MiB of heap after its seed | yes |
| `a_fold_fed_nodes_equals_the_models_window_at_every_step` green at 1,024 cases | green | yes |

The bar is on the median. The evaluation that crosses a minute, and the one after a late fact in the middle, still
grow with the width: 0.24 ms at 30 days and 4 ms at 400 days.

## Method

```
cargo test --release --locked -p kvik --lib wfold::measure -- --ignored --nocapture --test-threads=1
```

A gauge with one reading every 5 s, evaluated once a second for 3,900 simulated seconds, so that minutes, quarters and
an hour are crossed. The source generates readings on demand and answers nodes folded beforehand, an hour at a time:
the figures are the fold's own cost, with no file read, no tree and no lock. Every aligned unit is answered. Three runs;
the table is the first; in the others the median evaluation is within 0.4 µs and every other time of an evaluation
within a tenth. Heap figures count the allocator, above what was held before the seed.

| Width | Units | `bytes()` after the seed, most | Heap kept, peak at the seed | Seed with nodes | Seed from readings |
|---|---|---|---|---|---|
| 24 h | 42 | 28 kB, 38 kB | 21 kB, 34 kB | 0.1 ms | 3.5 ms |
| 30 d | 738 | 485 kB, 494 kB | 331 kB, 567 kB | 0.5 ms | 178 ms |
| 400 d | 9,618 | 6.31 MB, 6.32 MB | 5.22 MB, 8.30 MB | 10 ms | not run |

| Width | Median | p99 | Longest | Median at a minute's crossing | After a late fact in an hour, node answered | Same, node declined |
|---|---|---|---|---|---|---|
| 24 h | 1.8 µs | 18.7 µs | 0.15 ms | 20.7 µs | 14.6 µs | 0.10 ms |
| 30 d | 1.9 µs | 0.24 ms | 0.58 ms | 0.24 ms | 0.24 ms | 0.33 ms |
| 400 d | 2.3 µs | 3.9 ms | 8.2 ms | 3.9 ms | 3.8 ms | 3.8 ms |

One evaluation in 60 crosses a minute, so p99 is a crossing. After a late fact the time is the median of 21; a declined
node costs the reading of its hour, 720 readings, on top of the merge.

Before the merge of the middle was kept (Q-12757), the median was 12.9 µs at 24 hours, 208 µs at 30 days and 3.3 ms at
400 days, sixteen times the 24-hour figure at 30 days.

An interval series holds every reading of its window and asks for no node (Q-12759): 0.55 MB at 24 hours and 16.6 MB
at 30 days by `bytes()`, 0.74 MB and 23.6 MB of heap. The verdict does not cover it.

## What the tree-backed source must mind

- The seam wants the bare core node of the unit. A chart or window evaluation over stored nodes has edge stretches
  added from the reading before its start, and its `last` may be a held value; given as a middle unit it would count
  stretches twice.
- An incomplete readings answer drops the whole fold, and the next evaluation seeds again. With nodes declined that
  reads the whole width: 178 ms of fold time at 30 days here, on top of the source's own reads; 400 days was not run.
- A seed from readings holds a unit for each minute of the width before it merges them, and keeps that allocation:
  0.62 MB of heap at 24 hours and 19.7 MB at 30 days (peak 48.1 MB) where `bytes()` says 28 kB and 485 kB. The
  24-hour figure is so without nodes too. A budget over `bytes()` does not see it.
- An evaluation long after the last enters a minute unit for each minute between them, whatever the source answers
  (from the code, not measured).
