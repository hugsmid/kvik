# Chunk track step 4: step 2's read lines with the hour and day merges on

Container figures (4 cores), release build, in-memory file system, warm; not a benchmark machine. Load as in
`chunks-step2-reads.md` (38 gauges, one reading a minute each, a segment an hour), but with a run every two hours
(`KVIK_COST_HOURLY=1`), so a day holds twelve L0 files. "Merged" is the same store after every partition's
files were merged to an hour file and then to a day file. Run by hand:
`KVIK_COST_HOURLY=1 KVIK_COST_DAYS=1,7 cargo test --release -p kvik --lib -- --ignored --nocapture cost_report`.
Each read three times: median and spread (max − min) in ms.

| days | source | read | median ms | spread ms | rows | log reads |
|---|---|---|---|---|---|---|
| 1 | chunks (13 files) + tail | one series, a day, raw | 0.6 | 2.4 | 1440 | 1 |
| 1 | chunks (13 files) + tail | full read | 13.3 | 3.7 | 54720 | 14 |
| 1 | chunks (13 files) + tail | dashboard, a day at 15 min | 22.0 | 0.6 | 38 | 41 |
| 1 | log alone | one series, a day, raw | 1.6 | 1.4 | 1440 | 1 |
| 1 | log alone | full read | 6.5 | 0.3 | 54720 | 14 |
| 1 | log alone | dashboard, a day at 15 min | 13.2 | 0.3 | 38 | 41 |
| 1 | merged chunks (2 files) + tail | one series, a day, raw | 0.4 | 2.4 | 1440 | 1 |
| 1 | merged chunks (2 files) + tail | full read | 10.4 | 1.4 | 54720 | 14 |
| 1 | merged chunks (2 files) + tail | dashboard, a day at 15 min | 17.1 | 0.9 | 38 | 41 |
| 7 | chunks (91 files) + tail | one series, a day, raw | 1.0 | 3.8 | 1440 | 1 |
| 7 | chunks (91 files) + tail | full read | 132.6 | 65.2 | 383040 | 23 |
| 7 | chunks (91 files) + tail | dashboard, a day at 15 min | 20.4 | 1.7 | 38 | 3 |
| 7 | log alone | one series, a day, raw | 1.8 | 2.4 | 1440 | 1 |
| 7 | log alone | full read | 52.2 | 9.3 | 383040 | 23 |
| 7 | log alone | dashboard, a day at 15 min | 16.0 | 1.9 | 38 | 3 |
| 7 | merged chunks (8 files) + tail | one series, a day, raw | 0.6 | 3.3 | 1440 | 1 |
| 7 | merged chunks (8 files) + tail | full read | 79.7 | 59.6 | 383040 | 23 |
| 7 | merged chunks (8 files) + tail | dashboard, a day at 15 min | 19.5 | 4.1 | 38 | 3 |

Reading: merges cut the files a week reads from 91 to 8. Three reads a line, with spreads up to three quarters of the
median, make the size of the gain indicative only: the full read falls by roughly 40 % and stays roughly 1.5 times
the log's, and the dashboard stays slower than the log; Q-4134's gate (30 days, warm and cold) is not met by these
figures, so `compaction.enabled` stays off by default. Not measured here: 30 days, cold cache, a merge's step time and peak memory (Q-4250).
