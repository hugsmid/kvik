# Catch-up after an outage

How fast consumers take the readings of an outage, what sets the rate, and what one change to the deliverer's timers
gives (Q-12886, Q-12887). Every figure is measured unless marked inferred.

## Method

- `cargo run --release -p kvik --example catch_up -- --dir <scratch> [options]`: 38 series at 1 Hz for 600 s, 22,800
  readings. 20 consumers take overlapping sets of 1 to 12 series, 37,200 deliveries, and confirm each before the next.
  - **Sent** (`--mode sent`): the consumers are registered, then 8 callers send the readings, one a call, each waiting
    for its acknowledgement. This is an outage whose readings a source kept and sends again.
  - **In the log** (`--mode log`): the readings are in the log before the open, and the consumers drain it from their
    cursors, with no call sent. Timed from the end of the open.
- Live latency: `--example fanout -- --live '' --consumers 20 --seed ''`, the reaction from a reading's timestamp to
  its delivery over 30 s.
- Machine: 4 cores, 16 GB, a VM, nothing else running, one cell at a time. Medians of three runs a build, the builds
  alternated, unless stated. Before: the parent commit with the example copied in. After: this change.
- **This disk syncs in about 0.1 ms, so the default sync interval sits at its floor of 2 ms.** The interval is eight
  times the sync time (`docs/spec.md` §3 Group commit): a device that syncs in 0.93 ms gets 7.4 ms.
  `--interval-us 7400` stands for that device; at the default this machine hides most of the time such a device takes.

## Results

| backlog | options | before s | after s | readings/s before | after | deliveries/s before | after |
|---|---|---:|---:|---:|---:|---:|---:|
| sent | default (2 ms) | 5.72 | 5.76 | 3,985 | 3,961 | 6,501 | 6,462 |
| sent | `--interval-us 7400` | 21.10 | 21.10 | 1,081 | 1,081 | 1,763 | 1,763 |
| sent | `7400`, `--callers 32` | 5.28 | 5.28 | 4,322 | 4,322 | 7,051 | 7,052 |
| sent | `7400`, `--per-call 100` | 0.53 | 0.23 | 43,434 | 98,891 | 70,867 | 161,349 |
| sent | `--interval-us 0` (budget off) | 2.05 | 1.20 | 11,126 | 18,951 | 18,153 | 30,919 |
| in the log | 600 s | 0.45 | 0.26 | 50,514 | 86,640 | 82,417 | 141,360 |
| in the log | 3,600 s | 3.63 | 2.12 | 37,695 | 64,451 | 61,502 | 105,156 |
| in the log | 14,400 s | 24.07 | 17.96 | 22,732 | 30,476 | 37,089 | 49,724 |
| in the log | 3,600 s, 1 consumer (n = 9) | 0.16 | 0.18 | 852,149 | 745,357 | 269,100 | 235,376 |

| live, 20 consumers (n = 5) | before | after |
|---|---:|---:|
| reaction p50 ms (range) | 0.87 (0.79–0.99) | 0.79 (0.74–0.82) |
| reaction p99 ms (range) | 3.33 (2.84–4.49) | 3.29 (2.92–4.18) |
| process CPU % | 2.77 | 2.53 |

The runs of a log drain vary: 3.36–4.12 s before and 2.06–2.71 s after at 3,600 s, with no overlap. The ranges of the
single consumer overlap (0.150–0.217 s before, 0.150–0.200 s after): no difference shown. With the budget off they
nearly do (1.71–2.42 s before, 1.10–1.71 s after).

## A backlog sent after a restart is paced by the sync budget

- At 7.4 ms the writer waited for the budget 19.5 of 21.1 s (92 %), over 2,850 batches of 8 readings. **With no
  consumer at all it takes the same 21.10 s** (96 % waiting; before, n = 3). At the default of 2 ms the wait is 80 %.
- The rate is callers × readings a call ÷ interval: 8 ÷ 7.4 ms = 1,081/s, 32 ÷ 7.4 ms = 4,324/s, 8 ÷ 2 ms = 4,000/s,
  each within 1 % of the measured rate. Neither the deliveries, their wakes nor the confirmations are in it.
- So three times the rate is not to be had in delivery. Only these move it, against 1,081 readings/s before:

| what changes | gain before | what it costs |
|---|---:|---|
| 100 readings a call | 40× | nothing: 29 batch syncs for 2,850 |
| 32 calls in flight for 8 | 4.0× | a quarter of the batch syncs |
| the interval, 7.4 to 2 ms | 3.7× | the bound on batch syncs a second rises as much, for every load |
| no budget | 10× | no bound on batch syncs; 10,895 for the same readings |

The first two are the caller's, and `docs/api.md` Writing says so. The others change a bound on the wear of the
device and are left as they are (Q-12886).

## A backlog in the log is limited by the deliverer's lock

Consumer threads' time in `perf` (`cpu-clock`, frame pointers), share of samples whose stack holds each part; one
run a cell, parts overlap:

| part | 3,600 s before | after | 14,400 s before | after |
|---|---:|---:|---:|---:|
| waiting for a lock and waking its waiters | 47 % | 49 % | 34 % | 29 % |
| `catch_up`: walking the log's records for one consumer | 21 % | 28 % | 43 % | 55 % |
| of it, reading records from the log again | 1 % | 1 % | 14 % | 19 % |
| timers (`tick`) | 11 % | 0.3 % | 8 % | 0.4 % |

- **Changed: the timers visit only consumers with conditions.** Every poll runs them, and they copied the name of
  every consumer and looked each up, under the lock all consumers share. None of the 20 has a condition. 1.7× at 600
  and 3,600 s, 1.3× at 14,400 s.
- **Tried and dropped: one hold of the lock a call instead of two**, taking the wakers to wake in the call's own hold.
  At 3,600 s, medians of three alternated runs, in deliveries/s: before 53,950; this alone 52,513; the timers alone
  93,473; both 76,146. No gain.
- **What limits it now.** 20 consumers share one lock, so together they take 105,000 deliveries a second where one
  alone takes 235,000; and each walks every record of the log for its own few (Q-12887).
- **Longer backlogs are slower a delivery.** `limits.delivery_memory` keeps about 225,000 records at its default
  (three quarters of 64 MiB at 224 bytes): 600 and 3,600 s fit, the 547,200 of 14,400 s do not, and consumers read the
  part before it from the log again, a chunk at a time, each dropping the others' (Q-12556; inferred from the profile
  and the code).

## Memory peak of a fast bulk build

The peak of a bulk build was once seen to rise by about half when ingest became faster, and readings in flight were
the supposed cause. Tested with a local variant of `emit_throughput`: a day of the 38 series, 3.28 million readings,
default sync interval, no consumer; peak resident memory from `VmHWM`; three runs a cell, alternated.
The variant adds to the committed example options for `limits.ingest_queue` and `limits.ingest_queue_bytes`, a cap on
the callers' rate, and `VmHWM` read at the end.

| callers × readings a call | `limits` | peak MiB, median (range) | readings/s, median |
|---|---|---:|---:|
| 1 × 10,000 | default (64 MiB, 65,536 readings) | 161 (160–216) | 1.83 M |
| 1 × 10,000 | `ingest_queue_bytes` 8 MiB, the least | 146 (136–191) | 1.74 M |
| 8 × 8,000 | default | 223 (176–232) | 1.94 M |
| 8 × 8,000 | `ingest_queue_bytes` 8 MiB | 173 (163–196) | 1.66 M |
| 8 × 8,000 | `ingest_queue` 8,000: one call at a time | 230 (171–267) | 1.67 M |
| 8 × 8,000 | default, callers held to 400,000 readings/s | 170 (155–184) | 0.40 M |

- **Bytes in flight are not the cause.** The log of the whole day is at most 129 MiB, so 41 bytes a reading, and
  `limits.ingest_queue` admits at most 65,536 readings: 2.6 MiB. The 8 MiB bound is never reached with readings of
  this size, so the lower medians beside it are run-to-run spread (inferred).
- Holding one call in flight instead of eight did not lower the peak.
- A slower feed had the lower peak, 170 against 223 MiB, with ranges that touch: the peak may follow the rate, but
  three runs do not settle it.
- Both bounds exist already; no new one and no lower default would have helped.
