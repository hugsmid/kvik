# What a gate's start costs the writer

Q-13449. A `watch` judges the look-back of its gate's hold (twice the hold, 24 hours at most) before it returns. The
writer took no other call meanwhile; now it does. The first section is the present state. The rest is the change before
it, which made the judging itself cheap: there each figure is the longest `emit` of a second thread that emits
throughout one `watch`, in milliseconds, **before → after** that change, but in the table of thirty gates; the time of
the `watch` itself is 0.1 to 0.4 ms more. The gate is an average over its window against one level.

Method: `kvik/tests/gate_seed_measure.rs` (`--release`, `--ignored --nocapture --test-threads=1`), the least of three
runs, one run where it is long. A shared 4-core virtual machine, 16 GB; so read a difference of a millisecond or two as
none. The least is given because the machine's noise only adds; the largest is under the next heading. About 3 ms of
every figure is the commit of the watch entry itself, which a gate over an empty series pays too. "-" was not run; the
runs before the change were cut short where one row took minutes.

What that change did: a window's history is read in blocks, each fact once; a seed reads the look-back's facts once
and lays them over the history as of the look-back's start; the merge of a window's middle is kept from one evaluation
to the next; a seed folds a whole hour into one node; and the gate goes on with the fold its seed leaves, rather than
seed the window again. Every decision, hold and level is as before.

## With the start judged off the writer's lock

The `watch` commits its entry under the writer's lock and judges the gate beside it. "Emit held back" is the longest
`emit` of the second thread over the whole row, whatever the hold; the other columns are the time of the `watch` itself,
all in milliseconds. An `emit` waits for the commit of the watch entry (about 3 ms) and for the result to be put in
place. The aim was 20 ms at most for windows to 30 days, holds to 12 hours and cadences from a second to an hour: the
most is 6.5 ms, and 5.2 ms for a year and ten years. Those are the least of three runs. The grids were run again for the
largest of the three over every row: 9.0 ms over 25 hours of readings or none, 8.0 ms over 30 days of them, 3.3 ms on
the disk (cadence of a minute, and holds of none, 1 h and 12 h, there and for what follows), and 8.1 ms for a year and
ten years.

Over 25 hours of readings, one a minute:

| Window | Cadence | Emit held back | No hold | Hold 10 min | Hold 30 min | Hold 1 h | Hold 6 h | Hold 12 h |
|---|---|---|---|---|---|---|---|---|
| 15 min | 1 s | 3.0 | 4.2 | 6.3 | 10.0 | 15.3 | 70.4 | 136 |
| 15 min | 1 min | 2.9 | 4.2 | 4.6 | 4.3 | 4.7 | 6.2 | 8.4 |
| 15 min | 1 h | 2.8 | 4.1 | 4.1 | 4.3 | 4.3 | 5.4 | 7.1 |
| 1 h | 1 s | 3.5 | 4.4 | 6.4 | 10.3 | 16.0 | 73.1 | 142 |
| 1 h | 1 min | 3.4 | 5.1 | 5.2 | 5.4 | 5.5 | 7.9 | 11.4 |
| 1 h | 1 h | 3.5 | 5.0 | 5.1 | 5.5 | 5.1 | 7.4 | 9.6 |
| 1 day | 1 s | 3.6 | 5.6 | 7.5 | 11.8 | 18.8 | 83.6 | 113 |
| 1 day | 1 min | 3.5 | 6.0 | 6.0 | 6.1 | 6.6 | 9.1 | 10.4 |
| 1 day | 1 h | 3.6 | 6.0 | 6.5 | 6.8 | 6.7 | 7.9 | 8.8 |
| 7 days | 1 s | 3.9 | 6.0 | 7.2 | 9.3 | 12.2 | 41.1 | 66.7 |
| 7 days | 1 min | 3.8 | 6.6 | 6.4 | 6.5 | 6.9 | 8.0 | 9.4 |
| 7 days | 1 h | 3.8 | 6.5 | 6.4 | 6.7 | 6.6 | 7.3 | 8.3 |
| 30 days | 1 s | 4.2 | 6.8 | 7.6 | 9.7 | 13.0 | 42.1 | 67.7 |
| 30 days | 1 min | 4.2 | 7.2 | 7.4 | 7.4 | 7.5 | 8.7 | 10.4 |
| 30 days | 1 h | 4.3 | 7.2 | 7.5 | 7.4 | 7.5 | 8.3 | 9.9 |

Over an empty series the longest `emit` was 6.5 ms and the longest `watch` 51.4 ms.

Over 30 days of readings, one a minute:

| Window | Cadence | Emit held back | No hold | Hold 10 min | Hold 30 min | Hold 1 h | Hold 6 h | Hold 12 h |
|---|---|---|---|---|---|---|---|---|
| 15 min | 1 s | 3.0 | 7.5 | 9.3 | 12.9 | 18.6 | 74.2 | 140 |
| 15 min | 1 min | 3.1 | 7.3 | 7.3 | 7.7 | 7.7 | 9.9 | 12.4 |
| 15 min | 1 h | 3.0 | 7.3 | 7.1 | 7.4 | 7.6 | 8.8 | 10.7 |
| 1 h | 1 s | 3.5 | 7.5 | 9.7 | 13.4 | 19.7 | 76.9 | 150 |
| 1 h | 1 min | 3.4 | 8.0 | 7.8 | 8.5 | 8.5 | 11.9 | 15.1 |
| 1 h | 1 h | 3.6 | 8.3 | 8.3 | 8.6 | 8.4 | 10.7 | 13.4 |
| 1 day | 1 s | 3.6 | 9.0 | 11.2 | 15.3 | 21.8 | 82.5 | 159 |
| 1 day | 1 min | 4.0 | 9.3 | 9.6 | 9.6 | 10.4 | 12.6 | 16.4 |
| 1 day | 1 h | 3.8 | 9.0 | 9.6 | 10.1 | 9.5 | 11.6 | 14.3 |
| 7 days | 1 s | 4.1 | 10.4 | 13.6 | 17.3 | 23.9 | 88.5 | 169 |
| 7 days | 1 min | 4.0 | 10.6 | 10.9 | 11.5 | 11.6 | 14.3 | 18.4 |
| 7 days | 1 h | 4.2 | 11.2 | 11.4 | 11.4 | 12.2 | 14.1 | 16.5 |
| 30 days | 1 s | 4.6 | 17.2 | 19.4 | 24.5 | 31.4 | 104 | 191 |
| 30 days | 1 min | 4.4 | 16.8 | 17.3 | 16.6 | 17.1 | 20.5 | 24.0 |
| 30 days | 1 h | 4.7 | 16.9 | 18.0 | 17.8 | 17.7 | 19.1 | 22.1 |

The same on a disk, sealed, and the history in chunks. On a cold page cache a `watch` with a window and a hold of an
hour took 14.2 ms and held an `emit` back for 4.3 ms.

| Window | Cadence | Emit held back | No hold | Hold 1 h | Hold 12 h |
|---|---|---|---|---|---|
| 15 min | 1 min | 2.1 | 7.8 | 6.8 | 12.2 |
| 1 h | 1 min | 1.8 | 6.8 | 7.6 | 14.3 |
| 1 day | 1 min | 2.0 | 8.0 | 8.0 | 13.9 |
| 7 days | 1 min | 1.9 | 8.7 | 10.0 | 16.5 |
| 30 days | 1 min | 1.9 | 14.4 | 15.6 | 21.1 |

A year and ten years, over 25 hours of readings, then over 365 days of them:

| Window | Cadence | Emit held back | No hold | Hold 1 h | Hold 12 h |
|---|---|---|---|---|---|
| 365 days | 1 min | 3.0 | 8.1 | 8.2 | 11.4 |
| 3,650 days | 1 min | 4.9 | 40.0 | 43.0 | 46.7 |

| Window | Cadence | Emit held back | No hold | Hold 1 h | Hold 12 h |
|---|---|---|---|---|---|
| 1 h | 1 min | 3.0 | 42.6 | 43.1 | 48.7 |
| 365 days | 1 min | 3.0 | 130 | 130 | 136 |
| 3,650 days | 1 min | 5.2 | 175 | 180 | 186 |

Thirty gates, a window of an hour, a hold of an hour, a cadence of a minute, over 25 hours of readings, one run each,
the consumer an hour away. "Start" is from the consumer's take to its first delivery. On the disk the first watches read
a cold page cache, and the emits held back longest were not looked into.

| Store | Series | Path | Thirty watches | Emit held back by them | Start | Emit held back by it |
|---|---|---|---|---|---|---|
| in memory | 30 | replay | 186 | 3.7 | 209 | 3.6 |
| in memory | 30 | reseed | 190 | 3.0 | 91 | 3.8 |
| in memory | 1 | replay | 116 | 2.5 | 12 | 0.8 |
| in memory | 1 | reseed | 117 | 2.4 | 22 | 0.8 |
| on a disk, cold | 30 | replay | 194 | 14.4 | 238 | 3.8 |
| on a disk, cold | 30 | reseed | 185 | 8.4 | 95 | 3.7 |
| on a disk, cold | 1 | replay | 112 | 16.2 | 13 | 1.0 |
| on a disk, cold | 1 | reseed | 123 | 12.7 | 23 | 0.8 |

After a longer time away, in memory, a reading a minute in each series: the range of three runs. An hour and 6 hours keep
the aims of 20 ms and a second; 23 hours with thirty series keep neither by replay, and not the 20 ms by reseed.

| Series | Path | Away | Facts since | Start | Emit held back by it |
|---|---|---|---|---|---|
| 30 | replay | 1 h | 1,800 | 206 to 224 | 3.6 to 4.5 |
| 30 | replay | 6 h | 10,800 | 926 to 937 | 8.1 |
| 30 | replay | 23 h | 41,400 | 3,490 to 3,593 | 25.1 to 30.6 |
| 30 | reseed | 1 h | 1,800 | 94 to 95 | 3.9 to 4.1 |
| 30 | reseed | 6 h | 10,800 | 107 to 112 | 8.2 to 8.5 |
| 30 | reseed | 23 h | 41,400 | 156 to 172 | 23.3 to 24.8 |
| 1 | replay | 1 h | 60 | 13 to 18 | 0.9 to 1.4 |
| 1 | replay | 6 h | 360 | 56 | 1.0 to 1.2 |
| 1 | replay | 23 h | 1,380 | 210 to 218 | 2.1 to 2.4 |
| 1 | reseed | 1 h | 60 | 23 | 0.9 |
| 1 | reseed | 6 h | 360 | 23 to 25 | 1.1 to 1.3 |
| 1 | reseed | 23 h | 1,380 | 26 to 27 | 2.0 to 2.7 |

What is left grows with the facts since the checkpoint (Q-13806):

- **The emit held back.** By replay the take reads those facts back and collects them under the deliverer's lock before
  its job begins: 28 ms of one call at 41,400 facts, and the first `next` then held it for 15 ms to catch the consumer
  up. By reseed the take collects nothing, and that catch-up is the whole of it: 26 ms (one run, each call that held the
  lock timed). The catch-up is every consumer's, with gates or without.
- **The start.** Off the lock, a tick replayed reads the last hour of its window again, because a block of readings is
  kept for one position: about one read and 60 facts for each fact replayed (counted, 42,180 reads for 41,400 facts),
  85 µs each.

`conditions.replay_max` bounds the replay: 24 hours and 1,000,000 facts by default. At that many facts the figures above
give over a minute to the first delivery and an `emit` held back for more than half a second (extrapolated, not run).

Two starts are still judged under the lock (Q-13804), measured apart, the least of three runs: a gate on a value with a
hold of 12 hours held an `emit` back for 3.6 ms over a reading a minute and 56 ms over one a second; the definition of a
series that joins an `Each` gate with a cadence of a second and a hold of 12 hours, 44 ms.

## Under the lock: windows to 30 days over 25 hours of readings, one a minute

| Window | Cadence | No hold | Hold 10 min | Hold 30 min | Hold 1 h | Hold 6 h | Hold 12 h |
|---|---|---|---|---|---|---|---|
| 15 min | 1 s | 6.3 → 4.1 | 17.2 → 6.2 | 28.7 → 9.7 | 37.7 → 15.0 | 206 → 68.3 | 428 → 134 |
| 15 min | 1 min | 5.6 → 4.4 | 10.5 → 4.4 | 12.0 → 4.3 | 11.1 → 4.5 | 14.0 → 6.3 | 18.9 → 8.9 |
| 15 min | 1 h | 5.8 → 4.0 | 10.6 → 4.2 | 9.4 → 4.3 | 9.6 → 4.3 | 11.3 → 5.5 | 17.6 → 6.8 |
| 1 h | 1 s | 6.9 → 4.1 | 46.8 → 6.6 | 116 → 10.1 | 233 → 15.8 | 1,365 → 73.6 | 2,106 → 140 |
| 1 h | 1 min | 6.7 → 4.9 | 38.3 → 5.0 | 102 → 4.7 | 178 → 5.2 | 873 → 8.2 | 1,253 → 10.7 |
| 1 h | 1 h | 6.9 → 4.9 | 37.3 → 4.7 | 97.8 → 4.9 | 207 → 5.0 | 991 → 6.6 | 1,644 → 9.4 |
| 1 day | 1 s | 14.5 → 5.4 | 77.1 → 7.8 | 152 → 11.9 | 313 → 18.6 | 1,763 → 81.8 | 2,458 → 110 |
| 1 day | 1 min | 14.6 → 5.3 | 45.9 → 6.0 | 116 → 6.1 | 261 → 6.5 | 997 → 8.9 | 1,525 → 9.7 |
| 1 day | 1 h | 12.7 → 6.0 | 55.5 → 3.8 | 105 → 6.3 | 216 → 6.1 | 1,044 → 8.0 | 1,691 → 8.4 |
| 7 days | 1 s | 42.4 → 5.9 | 152 → 6.9 | 278 → 8.7 | 523 → 11.9 | 2,729 → 41.7 | 4,314 → 66.7 |
| 7 days | 1 min | 48.9 → 6.4 | 110 → 6.0 | 166 → 6.7 | 254 → 6.6 | 985 → 8.0 | 1,423 → 9.8 |
| 7 days | 1 h | 44.4 → 6.3 | 112 → 6.9 | 182 → 6.4 | 243 → 6.5 | 1,108 → 7.6 | 1,742 → 8.6 |
| 30 days | 1 s | 150 → 6.4 | 511 → 7.8 | 699 → 9.4 | 1,054 → 13.6 | 5,102 → 42.1 | 12,197 → 66.6 |
| 30 days | 1 min | 110 → 7.0 | 241 → 7.0 | 297 → 6.9 | 369 → 6.9 | 882 → 8.6 | 1,229 → 10.3 |
| 30 days | 1 h | 113 → 7.0 | 239 → 7.5 | 282 → 7.2 | 351 → 7.5 | 1,013 → 8.0 | 1,224 → 8.9 |

## The same over an empty series

| Window | Cadence | No hold | Hold 10 min | Hold 30 min | Hold 1 h | Hold 6 h | Hold 12 h |
|---|---|---|---|---|---|---|---|
| 15 min | 1 s | 6.0 → 4.2 | 6.7 → 4.8 | 11.9 → 6.0 | 16.2 → 7.6 | 71.0 → 25.1 | 127 → 44.3 |
| 15 min | 1 min | 5.6 → 4.8 | 5.5 → 5.5 | 5.0 → 4.7 | 6.0 → 5.2 | 7.1 → 5.2 | 8.2 → 6.0 |
| 15 min | 1 h | 5.5 → 4.4 | 5.8 → 4.5 | 5.1 → 4.6 | 5.2 → 4.3 | 5.2 → 4.5 | 6.0 → 4.6 |
| 1 h | 1 s | 5.2 → 4.5 | 10.1 → 5.1 | 20.2 → 6.5 | 29.9 → 8.2 | 142 → 26.5 | 312 → 45.3 |
| 1 h | 1 min | 6.6 → 5.1 | 6.5 → 5.1 | 6.6 → 5.1 | 6.9 → 5.1 | 9.9 → 6.3 | 14.4 → 7.1 |
| 1 h | 1 h | 6.3 → 5.1 | 6.6 → 5.1 | 6.7 → 5.0 | 7.0 → 4.9 | 5.8 → 4.9 | 7.4 → 5.4 |
| 1 day | 1 s | 6.9 → 5.3 | 15.4 → 5.8 | 26.8 → 7.5 | 55.3 → 9.0 | 274 → 26.8 | 553 → 48.2 |
| 1 day | 1 min | 7.6 → 5.2 | 8.8 → 5.4 | 8.8 → 5.9 | 9.5 → 6.0 | 15.4 → 6.4 | 19.4 → 6.1 |
| 1 day | 1 h | 7.9 → 5.6 | 8.2 → 5.5 | 8.8 → 5.5 | 8.2 → 6.2 | 8.6 → 6.0 | 8.9 → 6.7 |
| 7 days | 1 s | 10.4 → 5.6 | 40.5 → 6.7 | 99.4 → 7.2 | 182 → 10.3 | 1,188 → 27.8 | 2,275 → 49.2 |
| 7 days | 1 min | 10.7 → 5.8 | 12.2 → 6.3 | 15.0 → 6.5 | 17.0 → 6.1 | 32.2 → 6.9 | 54.2 → 7.9 |
| 7 days | 1 h | 10.3 → 5.9 | 13.1 → 6.4 | 12.5 → 5.9 | 12.6 → 6.0 | 14.0 → 7.2 | 15.4 → 7.1 |
| 30 days | 1 s | 20.1 → 6.5 | 132 → 7.7 | 344 → 8.4 | 660 → 10.4 | - → 29.3 | - → 50.8 |
| 30 days | 1 min | 12.4 → 6.2 | 21.5 → 7.1 | 23.1 → 6.8 | 28.0 → 6.8 | 74.8 → 7.8 | 135 → 9.2 |
| 30 days | 1 h | 12.9 → 6.9 | 19.3 → 7.3 | 19.6 → 6.5 | 19.6 → 7.4 | 24.2 → 7.2 | 26.7 → 7.6 |

## Over 30 days of readings, one a minute

Before, a window's seed read each of its days through to the end of the history, so its cost grew with the square of
the window.

| Window | Cadence | No hold | Hold 10 min | Hold 30 min | Hold 1 h | Hold 6 h | Hold 12 h |
|---|---|---|---|---|---|---|---|
| 15 min | 1 s | 6.4 → 6.2 | - → 8.3 | - → 12.3 | 34.7 → 19.7 | - → 70.8 | 281 → 138 |
| 15 min | 1 min | 7.2 → 6.3 | - → 6.1 | - → 6.6 | 13.4 → 7.4 | - → 8.7 | 24.2 → 11.4 |
| 15 min | 1 h | 6.5 → 6.8 | - → 6.1 | - → 6.9 | 12.1 → 6.9 | - → 7.8 | 18.5 → 10.5 |
| 1 h | 1 s | 8.1 → 6.1 | - → 8.5 | - → 12.0 | 577 → 17.6 | - → 73.6 | 5,064 → 141 |
| 1 h | 1 min | 6.7 → 6.7 | - → 7.0 | - → 7.0 | 337 → 7.9 | - → 10.6 | 3,562 → 14.1 |
| 1 h | 1 h | 8.3 → 6.8 | - → 7.1 | - → 7.0 | 323 → 7.5 | - → 10.1 | 3,364 → 12.8 |
| 1 day | 1 s | 15.0 → 7.9 | - → 10.1 | - → 13.7 | 456 → 19.8 | - → 78.9 | 4,934 → 152 |
| 1 day | 1 min | 14.5 → 7.5 | - → 8.1 | - → 8.0 | 392 → 8.4 | - → 11.1 | 3,958 → 14.6 |
| 1 day | 1 h | 15.9 → 8.2 | - → 8.3 | - → 9.4 | 382 → 8.2 | - → 10.4 | 4,733 → 13.0 |
| 7 days | 1 s | 131 → 9.0 | - → 11.3 | - → 16.4 | 1,620 → 22.1 | - → 87.8 | 12,554 → 162 |
| 7 days | 1 min | 127 → 9.5 | - → 9.5 | - → 9.9 | 934 → 10.2 | - → 12.7 | 8,490 → 17.9 |
| 7 days | 1 h | 151 → 10.0 | - → 10.1 | - → 9.6 | 1,111 → 9.7 | - → 12.3 | 9,454 → 15.2 |
| 30 days | 1 s | 1,728 → 14.9 | - → 17.7 | - → 22.9 | 6,656 → 29.8 | - → 100 | 42,735 → 185 |
| 30 days | 1 min | 1,848 → 14.6 | - → 14.9 | - → 15.3 | 6,506 → 15.7 | - → 18.8 | 26,534 → 22.6 |
| 30 days | 1 h | 1,697 → 15.3 | - → 15.6 | - → 15.8 | 5,282 → 15.3 | - → 17.5 | 28,191 → 19.8 |

## Over 30 days of readings on a disk

Sealed, and the history in chunks. A `watch` with a window and a hold of an hour on a cold page cache: 396 → 14.5 ms.

| Window | Cadence | No hold | Hold 1 h | Hold 12 h |
|---|---|---|---|---|
| 15 min | 1 min | 8.1 → 5.3 | 13.7 → 7.1 | 25.7 → 12.0 |
| 1 h | 1 min | 5.4 → 4.9 | 371 → 5.6 | 4,367 → 13.4 |
| 1 day | 1 min | 14.0 → 8.2 | 420 → 8.8 | 4,308 → 13.5 |
| 7 days | 1 min | 130 → 8.9 | 910 → 8.9 | 7,814 → 15.8 |
| 30 days | 1 min | 1,876 → 14.3 | 5,293 → 15.3 | 26,316 → 21.3 |

## A year and ten years

Over an empty series, then over 25 hours of readings:

| Window | Cadence | No hold | Hold 1 h | Hold 12 h |
|---|---|---|---|---|
| 365 days | 1 min | 100 → 5.9 | 323 → 6.4 | 1,804 → 9.3 |
| 3,650 days | 1 min | 972 → 38.5 | 4,597 → 37.7 | 26,512 → 44.5 |

| Window | Cadence | No hold | Hold 1 h | Hold 12 h |
|---|---|---|---|---|
| 365 days | 1 min | 1,315 → 8.6 | 2,891 → 9.0 | 5,791 → 11.8 |
| 3,650 days | 1 min | 13,238 → 41.2 | - → 45.1 | - → 47.9 |

Over 365 days of readings, one a minute. Before, the 365-day window with no hold had not finished when its run was
stopped after 15 minutes, loading included.

| Window | Cadence | No hold | Hold 1 h | Hold 12 h |
|---|---|---|---|---|
| 1 h | 1 min | 24.8 → 23.5 | 2,451 → 24.4 | - → 31.2 |
| 365 days | 1 min | - → 115 | - → 113 | - → 126 |
| 3,650 days | 1 min | - → 171 | - → 168 | - → 171 |

## Thirty gates

A window of an hour, a hold of an hour, a cadence of a minute, over 25 hours of readings. "Thirty
watches" is the time of all of them, one after another; an `emit` can come between two. "Start" is the longest `emit`
from the consumer's take to its first delivery. One run each.

| Store | Series | Path | Thirty watches, ms | Start, ms |
|---|---|---|---|---|
| in memory | 30 | replay | 10,516 → 157 | 6,726 → 202 |
| in memory | 30 | reseed | 12,359 → 162 | 12,574 → 90 |
| in memory | 1 | replay | 7,024 → 124 | 133 → 11 |
| in memory | 1 | reseed | 6,673 → 136 | 7,960 → 22 |
| on a disk, cold | 30 | replay | 7,897 → 177 | 4,070 → 233 |
| on a disk, cold | 30 | reseed | 7,723 → 207 | 8,977 → 98 |
| on a disk, cold | 1 | replay | 4,380 → 135 | 100 → 13 |
| on a disk, cold | 1 | reseed | 4,294 → 110 | 4,293 → 24 |

## Where the time went

No sampling profiler was at hand: the split is from timers in the code and counts of its reads.

- **Before.** Q-13449 first put the cost of a hold down to each replayed fact marking its unit of the window for a new
  read. Mostly it is not that but the head: each time the window's start enters a minute of an hour already merged, that
  hour's readings are read again, as of the last fact applied, so no read served the next one. Each took the facts of a
  day or more, about 1 ms for 1,500, once for each minute of the look-back that has a fact. A window of 15 minutes or
  less keeps its readings and has no such read, which is why its rows were low (inferred from the rows and the time of a
  read, not counted).
- **After**, 30 days of readings and a window as long: about 3 ms of commit and 3 ms reading the log, timed on a build
  shortly before the last one; the rest of the 15 ms with no hold is mostly folding the window (inferred). Each fact of
  the look-back adds about 5 µs (8 ms at 1,440 of them, inferred from the rows). A tick takes about 1.5 to 2 µs over
  readings (inferred from the rows at a cadence of a second).

## What was above 20 ms under the lock

- a cadence of a second with a hold of 6 hours or more, at every width: 25 to 185 ms, the look-back's 43,200 and 86,400
  ticks;
- a cadence of a second over a full history: a hold of an hour with a window of 7 days (22 ms) or 30 (30 ms), and of half
  an hour with one of 30 days (23 ms);
- a cadence of a minute, a full window of 30 days and a hold of 12 hours: 23 ms, 21 ms on the disk;
- beyond that range, a full window of a year: 113 to 126 ms, and of ten years over it: 168 to 171 ms; any gate over a
  year of readings: 24 to 31 ms; a window of ten years over little or nothing: 38 to 48 ms.

Judged off the lock, these are the time of the `watch`, not of an `emit`.
