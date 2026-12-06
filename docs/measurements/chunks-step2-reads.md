# Chunk track step 2: reads over L0 files

Container figures (4 cores), release build, in-memory file system; not a benchmark machine. Load: 38 gauges, one
reading a minute each, a batch a minute, a segment an hour, one compaction run a day, on a stepped clock. This
departs from the design's load (section 8: 5-minute seals, about 288 file pairs a day): it gives about 2 files a
day, so it understates the per-file cost
(`kvik/src/durable/read/chunk_source/cost.rs`, run by hand as its header says). Each read three times: median and
spread (max − min) in ms. "Log reads" counts the reader's log lookups in the last repetition. Both readers skip the
tree (`no_tree`), so charts take the fact path.

| days | source | read | median ms | spread ms | rows | log reads |
|---|---|---|---|---|---|---|
| 1 | chunks (2 files) + tail | one series, a day, raw | 0.5 | 2.6 | 1440 | 1 |
| 1 | chunks (2 files) + tail | full read | 14.4 | 1.8 | 54720 | 14 |
| 1 | chunks (2 files) + tail | dashboard, a day at 15 min | 21.7 | 1.0 | 38 | 41 |
| 1 | log alone | one series, a day, raw | 1.7 | 1.7 | 1440 | 1 |
| 1 | log alone | full read | 7.1 | 0.3 | 54720 | 14 |
| 1 | log alone | dashboard, a day at 15 min | 14.9 | 0.1 | 38 | 41 |
| 7 | chunks (14 files) + tail | one series, a day, raw | 0.8 | 3.3 | 1440 | 1 |
| 7 | chunks (14 files) + tail | full read | 121.6 | 36.3 | 383040 | 23 |
| 7 | chunks (14 files) + tail | dashboard, a day at 15 min | 23.2 | 0.5 | 38 | 3 |
| 7 | log alone | one series, a day, raw | 1.7 | 2.2 | 1440 | 1 |
| 7 | log alone | full read | 70.7 | 11.1 | 383040 | 23 |
| 7 | log alone | dashboard, a day at 15 min | 22.3 | 2.2 | 38 | 3 |

After the heap merge of per-series runs and carried blocks (Q-4052), same load, 7 days, one run:

| days | source | read | median ms | spread ms | rows | log reads |
|---|---|---|---|---|---|---|
| 7 | chunks (14 files) + tail | one series, a day, raw | 0.6 | 3.2 | 1440 | 1 |
| 7 | chunks (14 files) + tail | full read | 95.9 | 40.7 | 383040 | 23 |
| 7 | chunks (14 files) + tail | dashboard, a day at 15 min | 18.1 | 0.3 | 38 | 3 |
| 7 | log alone | one series, a day, raw | 1.7 | 2.0 | 1440 | 1 |
| 7 | log alone | full read | 61.3 | 5.5 | 383040 | 23 |
| 7 | log alone | dashboard, a day at 15 min | 25.9 | 1.4 | 38 | 3 |

The full read went from 121.6 to 95.9 ms, about 1.6 times the log's (Q-4134 asks for 1.5 warm at 30 days with
merges). A first version that cloned each carried block was slower (223 ms); blocks are now moved into the carry.

- 30 days: not run. The process was killed during the load (SIGKILL; inferred to be memory, with the whole store
  in the in-memory file system and other builds on the machine). It is to be run on a benchmark machine with a real file system (Q-4048).
- One series a day reads about 2–3× faster from chunks; the full read is about 1.7–2× slower. Profiled at 7 days
  (measured): 63.6 ms of 90.9 in the chunk source, of which block decode 30.1, the pass's sort 21.5,
  row conversion 8.9, index 2.7 and opening files 0.3; 604,200 rows decoded for 380,760 kept, since parts that
  split a block decode it twice. Reopening files is not the cost. The fixes are in Q-4052.
- Log reads do not fall for the full read and dashboard: the passes still run a lookup for the tail above C(g) in
  each part, which finds nothing (inferred). The one-series read is 1 lookup on both sides.
- The read's effect on write and reaction tails: not run (needs the write-and-react example, not yet written).
