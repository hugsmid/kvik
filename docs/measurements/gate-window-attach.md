# Gate window: attach after 24 h down

Q-8153. One `Each` window gate (60 s average, 1 s cadence) over 256 gauge series, one reading a minute each for
24 h while the consumer is away; seconds from its take to its first delivery.

| Build | Path taken | Attach to first delivery |
|---|---|---|
| release, 4 cores, warm files | resync at the end of the catch-up, in the run that watched | 0.17 to 0.18 s, three runs |

The consumer is taken again in the same run, so its gates were judged with each `emit` while it was away and the take
neither replays nor seeds them: the time is that of the catch-up from its cursor. Judging a gate's start off the
writer's lock (Q-13449) did not move it: the build before gave 0.16 to 0.19 s. Every instance reported `Unknown` there
(the gauge's staleness leaves the minute window below its coverage); the run checks speed, not values. Measured with
`kvik/tests/gate_window_measure.rs` (`--ignored --nocapture`). A first figure, 0.09 s, was taken on an earlier build
and is not comparable.

A take in a new run, by replay and by reseed, is in [gate-seed-cost.md](gate-seed-cost.md) for thirty gates, on a cold
page cache too.
