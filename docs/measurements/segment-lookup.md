# Reads of a few segments in a store of many

An hour of one series, or its fact at a time, needs about twelve sealed segments however long the store has run. A
reader used to list `log/` and look at the index of every segment at each such read. It now keeps a summary of the
sealed segments and opens only those that may hold what is asked for (Q-12936 to Q-12941). Measured with
[`kvik/examples/segment_lookup.rs`](../../kvik/examples/segment_lookup.rs):

```sh
cargo run --release -p kvik --example segment_lookup -- --dir <scratch dir> --seals 105120
cargo run --release -p kvik --example segment_lookup -- --dir <scratch dir> --seals 1000
```

## Method
- 400 gauges, one reading of each in every segment, written in one call; event time and the store's wall clock advance
  300 s a segment, so 105,120 segments are a year at the default seal interval, 2.2 GB. Nothing is compacted. Syncs are
  left out while building.
- *One hour* is `facts` over the hour that ends with a segment, twelve facts. *At* is `at` 150 s after a segment.
  *Recent* is the last segment, *middle* and *old* are hours from the middle and from the start of the store on, another
  at each run; the small store has about 23 of them each way, so its runs come back to hours read before.
- *Warm*: the page cache holds the whole log, 50 runs on one reader that has read before. *Cold*: the page cache
  dropped before each of 10 runs, on the same reader. *First read*: the first of a new process, whose reader has taken
  its view, 10 runs each way. *After a seal*: the first read after one more segment was sealed.
- Before is `01361147`, the same program on the same stores. Each run of the program adds 60 segments to its store, so
  the small one held 1,060 to 1,240 and the large one 105,130 to 105,251.
- Machine: a shared cloud container with four cores at 2.1 GHz, 16 GB of memory and a virtual disk.

Medians, the worst run in brackets, in milliseconds.

## 105,120 segments

| Read | Warm, before | Warm | Cold, before | Cold |
|---|---:|---:|---:|---:|
| one hour, recent | 1,586 (2,060) | 1.39 (1.92) | 17,018 (18,660) | 16.01 (19.42) |
| one hour, middle | 1,779 (1,843) | 2.10 (3.23) | 16,374 (18,294) | 22.78 (26.54) |
| one hour, old | 1,863 (2,095) | 1.96 (2.18) | 18,507 (19,903) | 18.72 (20.82) |
| at, recent | 1,724 (2,040) | 0.23 (0.72) | 19,587 (22,069) | 4.86 (5.96) |
| at, middle | 1,541 (1,960) | 0.89 (2.26) | 19,084 (21,044) | 10.31 (15.29) |
| at, old | 1,847 (2,018) | 0.78 (1.59) | 19,176 (20,968) | 10.18 (12.35) |
| first read | 2,084 (2,564) | 2,100 (2,381) | 19,521 (22,008) | 18,028 (18,801) |
| after a seal | 1,485 (1,936) | 2.56 (3.84) | 19,512 (21,010) | 18.34 (30.11) |

## 1,000 segments

| Read | Warm, before | Warm | Cold, before | Cold |
|---|---:|---:|---:|---:|
| one hour, recent | 7.81 (14.86) | 0.20 (0.32) | 57.75 (68.90) | 6.25 (16.82) |
| one hour, middle | 7.03 (10.68) | 0.66 (0.95) | 63.74 (116) | 6.53 (7.32) |
| one hour, old | 7.35 (11.22) | 0.51 (0.72) | 67.05 (76.77) | 6.97 (8.40) |
| at, recent | 6.38 (7.88) | 0.15 (0.47) | 68.62 (79.20) | 4.39 (8.32) |
| at, middle | 8.44 (11.39) | 0.53 (0.74) | 70.29 (128) | 5.91 (10.51) |
| at, old | 7.52 (10.15) | 0.60 (0.72) | 62.82 (71.06) | 5.60 (8.68) |
| first read | 22.95 (24.82) | 24.07 (25.40) | 183 (217) | 190 (219) |
| after a seal | 9.06 (10.15) | 0.88 (2.57) | 73.08 (85.79) | 7.09 (8.28) |

## Reading them
- The warm budget for an hour of one series and for a fact at a time is a median of 5 ms. All six figures at 105,120
  segments are within it, the slowest at 2.1 ms.
- The columns headed *before* are of `01361147`. All others, warm, cold and the rows of the first read, are of
  `f19d45a9`. The warm runs alone were made again, after `e14b29c8`, on a store built anew: 1.31, 2.04 and 2.71 ms for an
  hour (recent, middle, old; the worst run 7.69 ms) and 0.33, 0.57 and 0.52 ms for `at`.
- The whole program again at `c04810cf`, on a store built anew of 105,120 segments, medians for recent, middle and old: an
  hour 1.14, 1.46 and 1.44 ms warm and 13.0, 11.1 and 11.3 ms cold, `at` 0.21, 0.50 and 0.52 ms warm and 4.6, 4.1 and
  4.3 ms cold. The first read took 1.7 s warm and 13.9 s cold and added 9.1 to 10.9 MB, most often 9.3 MB; the first after
  a seal took 2.5 ms warm and 14.0 ms cold.
- Something still grows with the store. A trace of the system calls shows that each `facts` looks at every file of
  `derived/`, about 630 here, most of them one per 256 segments. Its share of the time was not measured.
- The first read of a reader is not within the budgets (Q-12697): it reads every index once, about 2 s warm and 14 to 18 s cold for
  a year, as before. A reader that stays open pays it once.
- The summary took 3.5 MB for a year of 400 series and 73 kB for 1,000 segments. It counts towards the lookups' share of
  the reader's memory, beside 3.9 MB of segment indexes and position maps kept there. The first read added at
  most 11 MB of resident memory to the process, and 1.04 GB before.
- An hour whose pages are not in the page cache costs more than the warm figures: the old hours of the large store took
  a median of 5.4 ms when read soon after the page cache had been dropped, 2.0 ms with it filled.

## A compacted store with a live tail
A store that compacts and keeps its log holds most segments below what the compacted files cover. A read asks the log
only above that, and the first one of a new reader used to open every kept segment for it. It now begins at the newest
sealed segment at or below the lower bound (Q-13723) and lists the log by name, without a metadata read a file.

- Store: 38 series, one reading a minute for ten days: 547,200 facts, 5,601 sealed segments, a segment every two to
  three minutes, 12.6 MB of log, all of it compacted. *With a tail*: the same store with two more sealed segments and an
  unsealed one above what the compacted files cover, five readings of each series in each.
- Cold: the page cache of the container dropped, a new reader opened, its first read timed. Eight runs a pass, four
  passes, before and after in turn. Before is `10333654`. The host's own cache could not be dropped.
- Warm: the same read once more on the same reader.
- The loading program is not in this repository.

Median of the four passes' medians, the lowest and highest of them in brackets, in milliseconds.

| Cold read | No tail, before | No tail | Tail, before | Tail |
|---|---:|---:|---:|---:|
| one series, a day, raw | 69.6 (49.3 to 71.8) | 59.3 (49.1 to 67.9) | 539 (536 to 572) | 80.4 (57.3 to 87.7) |
| one series, a day at 15 min | 247 (234 to 282) | 254 (223 to 256) | 584 (570 to 622) | 259 (210 to 275) |
| `at`, noon of that day | 67.5 (39.6 to 69.5) | 56.3 (49.7 to 66.1) | 525 (518 to 547) | 71.1 (52.2 to 76.8) |

| Warm read | No tail, before | No tail | Tail, before | Tail |
|---|---:|---:|---:|---:|
| one series, a day, raw | 0.77 | 0.66 | 3.33 | 0.84 |
| one series, a day at 15 min | 1.52 | 1.58 | 3.95 | 1.59 |
| `at`, noon of that day | 0.11 | 0.10 | 0.21 | 0.16 |

System calls on files of `log/` in one cold raw read with a tail:

| | Before | After |
|---|---:|---:|
| opens | 6,095 | 50 |
| reads | 23,115 | 48 |
| metadata reads | 11,440 | 13 |

- With a tail the raw day takes 1.17, 1.48, 1.31 and 1.22 times what it takes without, pass by pass. Without the
  listing by name it took 1.6 to 2.2 times: the metadata of 5,600 files was most of what was left.
- An estimate no longer counts the compacted facts (Q-13725), so an `at` no longer narrows its first span by them. It
  is not slower here, cold or warm.
- The 15-minute chart opens about 1,600 segments with or without a tail, before and after. They are most likely
  those above the tree's checkpoint, read to know which buckets changed, which is not a lookup's work; not looked into.
- The first read of each shape opens the same segments at 1,000 and at 10,000 kept below what the compacted files
  cover: 10 opens of 5 segments for the facts of one series, 19 of 5 for a chart, 12 of 6 for four series.

## Limits
Nothing here was measured again after those runs; the reader has changed since. One container and one virtual disk; no
run on dedicated hardware. One shape of store: a series that is silent for most of the segments, facts that arrive late
and compacted stores of more than ten days were not measured. `at` still searches back from the time asked for in
doubling spans, so a series silent for long before it costs more than here.
