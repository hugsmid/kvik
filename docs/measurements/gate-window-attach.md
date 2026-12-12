# Gate window: attach after 24 h down

Q-8153. One `Each` window gate (60 s average, 1 s cadence) over 256 gauge series, one reading a minute each for
24 h while the consumer is away; seconds from its take to its first delivery.

| Build | Path taken | Attach to first delivery |
|---|---|---|
| release, 4 cores, warm files | resync (the span is past the replay bound): every instance seeded at the head | 0.09 s |

The first delivery is the resume's resync, so this measures the seed of 256 window folds, not a replay of 24 h of
ticks. Every instance reported `Unknown` there (the gauge's staleness leaves the minute window below its coverage);
the run checks speed, not values. Measured with `kvik/tests/gate_window_measure.rs` (`--ignored --nocapture`).

Warm files are the intended case: an attach follows a consumer's absence within a running store, whose files are
resident. A cold-cache row was not measured.
