# Window fold fed by stored nodes: memory and cost by width

Q-12756 to Q-12760. A container run (4 cores of an x86-64 cloud machine at 2.3 GHz, rustc 1.100.0, release build), not
the target hardware. It decides whether the tree-backed source is built on this fold.

## Verdict: yes, for series that are not interval series, if wide seeds take nodes

The condition: the tree-backed source never lets a fold wider than 24 hours seed from readings without a bound. Such a
seed takes 0.11 s and a heap peak of 48 MB at 30 days, 1.6 s and 694 MB at 400 days, for one fold, and is repeated
after every incomplete answer.

| Bar (Q-12758, set before the run) | Figure | Met |
|---|---|---|
| The median evaluation at 30 days at most twice that at 24 hours | 2.6 µs against 1.9 µs | yes |
| The fold at 400 days at most 8 MiB | 6.0 MiB (`Fold::bytes`, 6,319,616 bytes at most); 5.0 MiB of heap after its seed | yes |
| `a_fold_fed_nodes_equals_the_models_window_at_every_step` green at 1,024 cases | green | yes |

The bar is on the median. The evaluation that crosses a minute, and the one after a late fact in the middle, still
grow with the width: about 0.3 ms at 30 days and 4 ms at 400 days.

## Method

```
cargo test --release --locked -p kvik --lib wfold::measure -- --ignored --nocapture --test-threads=1
```

A gauge with one reading every 5 s, evaluated once a second for 3,900 simulated seconds, so that minutes, quarters and
an hour are crossed. The source generates readings on demand and answers nodes folded beforehand, an hour at a time:
the figures are the fold's own cost, with no file read, no tree and no lock. Every aligned unit is answered, except in
the seeds from readings, where none is. Three runs; the table is the first. Bytes and heap were the same in all three.
The machine is shared and times are not steady: medians were 1.8 to 2.9 µs at 24 hours, 2.4 to 2.9 µs at 30 days and
2.1 to 4.0 µs at 400 days, and other times up to three quarters above the first run's. The first bar held in each. Heap
figures count the allocator, above what was held before the seed.

| Width | Units | `bytes()` after the seed, most | Seed with nodes: time, heap kept, peak | Seed from readings: the same |
|---|---|---|---|---|
| 24 h | 42 | 28 kB, 38 kB | 0.1 ms, 21 kB, 34 kB | 4.1 ms, 15 kB, 1.6 MB |
| 30 d | 738 | 485 kB, 494 kB | 0.7 ms, 331 kB, 567 kB | 111 ms, 260 kB, 48.1 MB |
| 400 d | 9,618 | 6.31 MB, 6.32 MB | 8.4 ms, 5.22 MB, 8.30 MB | 1.6 s, 3.39 MB, 694 MB |

| Width | Median | p99 | Longest | Median at a minute's crossing | After a late fact in an hour, node answered | Same, node declined |
|---|---|---|---|---|---|---|
| 24 h | 1.9 µs | 21.6 µs | 0.18 ms | 21.3 µs | 14.8 µs | 0.10 ms |
| 30 d | 2.6 µs | 0.31 ms | 0.81 ms | 0.31 ms | 0.31 ms | 0.43 ms |
| 400 d | 2.1 µs | 3.7 ms | 7.4 ms | 3.7 ms | 3.6 ms | 3.7 ms |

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
  reads the whole width, at the cost in the verdict, on top of the source's own reads.
- A seed from readings holds a unit for each minute of the width before it merges them: the peak above, which a budget
  over `bytes()` does not see. The room is given back once they are merged.
- A seed asks for each hour and, when it is declined, for its four quarters: up to 1.25 calls of `node` a quarter-hour,
  about 48,000 for 400 days (from the code, not measured). A source that takes a cut or a lock for each call pays that.
- An evaluation long after the last enters a minute unit for each minute between them, whatever the source answers
  (from the code, not measured).
