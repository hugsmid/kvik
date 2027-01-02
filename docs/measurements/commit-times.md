# Memory of a running store against the batches it takes

A store holds the commit times of its newest 16,384 batches (Q-13912); it held those of every batch before. This
file shows that the heap of a running store no longer grows with its batches, and what the change costs. Every figure
is measured unless marked inferred.

## Method

- The home workload W0: 37 series, a reading a second each, one reading a batch, so 133,200 batches an hour. W0x2 has
  74 series and twice the batches.
- **Counted size.** `sixteen_hours_of_batches_hold_under_one_mebibyte` (`kvik/src/durable/index/tests.rs`) gives an index
  16 hours of batches and counts its nodes; the index starts again at hour 8, from the whole log and from a seed. Freed at
  the end, it gave back what was counted and 368 bytes more, by an allocator counter.
- **Heap.** `kvik/tests/commit_times_memory.rs`, in a release build with `KVIK_COMMIT_TIMES_HOURS=16` and
  `--include-ignored`: a durable store with default limits on real files, its syncs left out, on a clock moved on by each
  call, 160 times as fast as real time. An allocator counter is read once a store minute. Judged from hour 4 to 16: the
  lowest reading in the last quarter of that time less the lowest in the first, over the hours between them.
- The log's timers run on real time, so the seal interval and the mark's are divided by 160: a segment holds five store
  minutes. The summary tree's timer cannot be set, so the test makes the checkpoint itself with `Store::settle` every 15
  store minutes.
- The table below was measured so. The test has since taken, for each of the two quarters, the median of the lowest readings
  between two checkpoints: over the 3 hours the default run judges, one low reading of 2.4 MiB would have moved the result by
  1 MiB an hour.
- Machine: a shared virtual machine with 4 cores and 16 GB. One run a cell for memory.

## Results

The commit times take at most 447,488 bytes (0.43 MiB) at either rate, over 16 hours and either start.

| Shape | W0: lowest heap, hours 4 / 16, MiB | growth, MiB an hour | W0x2: hours 4 / 16 | growth |
|---|---:|---:|---:|---:|
| a consumer that confirms each reading | 14.0 / 14.3 | 0.018 | 22.7 / 23.0 | 0.052 |
| a consumer that never takes a delivery | 92.9 / 93.4 | 0.038 | 98.1 / 98.4 | 0.059 |
| a gate's transition taken at minute 1 and never confirmed | 92.1 / 93.2 | 0.072 | 97.4 / 98.5 | 0.058 |
| started again at hour 8 from the seed (hours 10 to 16) | 14.0 / 19.8 | −0.010 | 22.7 / 23.6 | 0.007 |
| started again at hour 8 from the whole log (hours 10 to 16) | 13.8 / 19.9 | 0.111 | 22.5 / 27.2 | 0.011 |

- The highest reading of each of those hours lay 3 to 8 MiB above its lowest: segment buffers and checkpoints.
- A consumer that is down fills `limits.delivery_memory` in about two hours at W0 and one at W0x2, and then stays level. The
  records of one reading a batch take about 79 MiB for the 64 MiB counted; they took the same before the change.
- After the start at hour 8 the heap is up to 6 MiB higher, and level from there.
- **Before the change**, over 4 hours at W0 (400 times as fast as real time, a quarter of the
  delivery memory): 3.25, 3.26 and 3.29 MiB an hour for the first three shapes, judged from hour 1,
  against 0.042, −0.015 and 0.088 after it. With the trimming taken out of the change the same test fails, at 3.25, 3.24
  and 3.30.

## Speed

The age of a cursor below the batches held (`Store::consumer_stats`) took 43 to 48 ms after each change of the cursor, which
reads the log with no lock held, and about 1.5 µs when asked again for the same cursor; it was an index lookup before. Release
build, warm page cache.

The change against the commit before it, release builds, alternated; median (lowest to highest). **Inconclusive** against a
bar of 3 %: the times spread by more than that. Instruction counts, which leave out waits and the kernel, differ by 1.2 %
at most.

| | runs | before | after | difference |
|---|---:|---:|---:|---:|
| Instructions, 40,000 commits of one reading, no consumer (`emit_throughput`) | 7, 8 | 2.02 G (2.00 to 2.27) | 2.05 G (2.03 to 2.28) | +1.2 % |
| Instructions, 66,600 commits, each reading delivered and confirmed | 2 | 36.10 G (36.08 to 36.11) | 36.10 G (35.92 to 36.27) | 0.0 % |
| Commits a second, back to back (`emit_throughput`, 60,000 calls) | 12 | 10,560 (8,345 to 10,850) | 10,374 (9,088 to 11,248) | −1.8 % |
| Commit at 250 a second, median, µs (`benches/emit.rs`) | 20 | 481 (379 to 598) | 479 (408 to 588) | −0.5 % |
| 532,800 commits, each reading delivered and confirmed, s | 7 | 46.0 (41.1 to 46.7) | 46.2 (45.6 to 47.9) | +0.4 % |
| Reaction, 20 consumers, p50, ms (`examples/fanout.rs`) | 8 | 1.00 (0.93 to 1.07) | 1.00 (0.91 to 1.12) | 0.0 % |
| Reaction, p99, ms | 8 | 1.80 (1.60 to 2.23) | 1.74 (1.55 to 1.98) | −3.3 % |

A new consumer's take with `Start::Time`, on a store of 16 hours of W0, and the longest `Store::tick` made beside it,
which waits for the deliverer's lock; the medians of two rounds of seven, in ms:

| Start | take, before | after | longest `tick`, before | after |
|---|---:|---:|---:|---:|
| 16 h back | 13.7, 12.2 | 8.2, 6.8 | 13.6, 12.2 | 0.8, 1.3 |
| 8 h back | 6.5, 6.5 | 6.8, 6.6 | 6.2, 6.5 | 0.7, 1.2 |
| 1 min back | 1.2, 1.1 | 0.9, 1.2 | 1.1, 1.0 | 0.7, 1.0 |

The take that reads the log holds up other consumers no longer than one that starts now; the lock was held for the whole
take before. The page cache was warm; a cold one was not measured.
