# The scheduled check's cost (container run)

**A container run, not the target device**: a 4-core cloud container on a virtual disk, one run, 17 December.
Harness: `measure_the_check_on_a_real_file_system` in `kvik/src/durable/scrub/tests/measure.rs` (ignored; release
build, `KVIK_SCRUB_DIR` an empty directory). It writes 32 files of 64 MiB (2 GiB) of pseudo-random bytes, drops their
cached pages, stores a `SCRUB` whose pass began two days before so every file is overdue, and steps the check under
the share's governor at the defaults (0.25 of a core, 8 MiB/s). A second thread reads 64 KiB at random offsets of the
same files every 5 ms, for 60 s from dropped caches, once alone and once beside the check.

| Measure | Value |
|---|---|
| Bytes read | 2,112 MiB (33 files: the next pass began at once and read its first file) |
| Elapsed | 269.6 s |
| Read rate | 7.83 MiB/s (the share's 8 MiB/s) |
| CPU of the check's thread | 0.0134 of a core (I-C: under a tenth) |
| Range reads alone, 60 s | n 11,218; p50 207 µs; p99 774 µs |
| Range reads beside the check, 60 s | n 11,317; p50 179 µs; p99 629 µs |

Reading: the check holds the share's rate and costs about 1% of a core for SHA-256. On this disk the range reads
show no cost beside it (the difference is within run-to-run noise; the run was not repeated). Risk R1 of the design
(a cache drop slowing a read of an old file) is not shown here: the reads here are of files the check also drops,
and the virtual disk is fast. A repeat on the target device's storage is owed before the period is settled
(Q-10251).
