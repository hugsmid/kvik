# Tree windows (budget S8, `TREE_MIN`)

`kvik/examples/tree_reads.rs --shape years --years N --merge --windows --runs 3`: one gauge at a reading a minute,
merged up the ladder; `window_of` with `Aggregate::Avg`, one series, a window ending a quarter of a minute off the
minutes. Warm best of 15 calls, in ms, page cache dropped before each run, on a 4-core box. "Facts" is the base
before the tree path (commit `bf0b77d1`, which added `--windows`); "tree" is the same example with `TREE_MIN`
set to zero in a scratch build, so every window goes through the tree. The example has no switch for it.

| Window | 1 y facts | 1 y tree | 2 y facts | 2 y tree | 10 y facts | 10 y tree |
|---|---|---|---|---|---|---|
| 5 min | 0.22 | 0.78 | 0.34 | 1.64 | 0.23 | 7.63 |
| 30 min | 0.21 | 0.87 | 0.34 | 1.74 | 0.23 | 7.53 |
| 1 h | 0.23 | 0.88 | 0.35 | 1.79 | 0.24 | 7.56 |
| 2 h | 0.22 | 0.88 | 0.36 | 1.66 | 0.24 | 7.65 |
| 6 h | 0.25 | 0.87 | 0.37 | 1.64 | 0.26 | 7.59 |
| 1 day | 0.36 | 0.92 | 0.49 | 1.65 | 0.38 | 7.86 |
| 30 days | 6.35 | 1.02 | 6.45 | 1.69 | 6.29 | 8.21 |

- S8 (30 days, warm, at most 5 ms; within 2× at ten years): 1.0 ms at one year, 1.8 ms at two, 8.1 ms at ten. Met
  as written; at ten years the facts are faster (Q-8601).
- `TREE_MIN` is 7 days: the facts cost about 0.21 ms a day of window, the tree a floor of 0.9 ms (one year) to
  1.7 ms (two years), so they cross at five to nine days (Q-8600).
- The tree's floor is the root load in `tree_at`, called on every window: it lists the directory and reads, checks and
  decodes the newest root, which grows with the store's age (13 kB at one year, 26 kB at two, 127 kB at ten).
  `spans` itself costs about 0.1 ms or less at every age. Caching the decoded root is a separate item (Q-8601); the
  table is measured again after it.

## After the root is cached

The reader keeps the decoded root and reads a root file again only when a newer one is listed; one directory listing
per call remains. Same example and method; "facts" is the build as committed (`TREE_MIN` 7 days, so its 30-day row
already goes through the tree), "tree" the scratch build with `TREE_MIN` zero. Cold is the first call after the page
cache is dropped and the reader opened (the 5-minute row's cold figure includes the reader's first refresh).

| Window | 1 y facts | 1 y tree | 2 y facts | 2 y tree | 10 y facts | 10 y tree |
|---|---|---|---|---|---|---|
| 5 min | 0.17 | 0.67 | 0.27 | 1.24 | 0.18 | 7.04 |
| 30 min | 0.17 | 0.77 | 0.27 | 1.41 | 0.19 | 6.85 |
| 1 h | 0.17 | 0.77 | 0.28 | 1.44 | 0.19 | 6.85 |
| 2 h | 0.18 | 0.79 | 0.28 | 1.43 | 0.19 | 6.81 |
| 6 h | 0.20 | 0.80 | 0.30 | 1.45 | 0.22 | 6.87 |
| 1 day | 0.30 | 0.80 | 0.41 | 1.42 | 0.32 | 6.93 |
| 30 days (tree) | 0.82 | 0.88 | 1.45 | 1.41 | 7.58 | 7.05 |

Cold, 30 days through the tree: 1.4 ms at one year, 2.0 ms at two, 7.8 ms at ten.

- S8 (30 days, warm, at most 5 ms; within 2× at ten years): 0.9, 1.4 and 7.0 ms. Met as written.
- The floor fell by about a tenth (0.9 to 0.8 ms at one year, 1.7 to 1.4 at two, 7.6 to 6.9 at ten): the root decode
  was not most of it. The rest still grows with the store's age; each window also builds two narrowed copies of the
  root (`without`, then `within`) in `TreeAt`, which is the next suspect, not profiled here (Q-8760).
- Facts cost about 0.13 ms a day of window at one year and two, so they cross the tree's floor at about five days at
  one year and nine at two. `TREE_MIN` stays 7 days (Q-8600, Q-8761).

## Where the floor goes (Q-8760)

Callgrind (instruction counts; the box has no sampling profiler) on the ten-year store with `TREE_MIN` zero in a
scratch build, collecting only inside `Reader::window_of`: 42 calls (seven windows, a first and five warm each), about
24 M instructions a call.

| Part | Share |
|---|---|
| Listing the tree directory in `at_cut` (`newest_root_from`): `StdFs::read_dir` of 7,877 entries and its sort by name | 75% |
| Log tail past the root's checkpoint (`nodes::fetch`, `LogReader::lookup_planned`) | 15% |
| Everything else: root copies in `TreeAt` (`without`, `within`), part opens, `spans` | 10% |

The directory held 7,877 entries at ten years, but the newest root lists 17 live parts and 7,857 retired ones: the
example's offline `merge` retires the day parts and nothing unlinked them (a running writer unlinks them `GRACE`
after it first sees them retired). So the floor's growth is retired parts left on disk, not the store's age; with them
unlinked the listing is tens of entries (below). The root copies are not the cost. Kernel time in `getdents` is not
in the count and adds to the listing. Whether a real store's tree directory accumulates retired parts as the example
did is open (Q-8841).

## After the listing is held (Q-8760)

The reader serves the root it holds, while it fits the cut, for `LIST_EVERY` (1 s) before listing the directory again.
Same example and method, best of three runs; "facts" is the build as committed (`TREE_MIN` 7 days, so its 30-day row
goes through the tree), "tree" the scratch build with `TREE_MIN` zero. The example's warm calls fall within one second
of each other, so they list once. A call after a quiet second lists again: see below.

| Window | 1 y facts | 1 y tree | 2 y facts | 2 y tree | 10 y facts | 10 y tree |
|---|---|---|---|---|---|---|
| 5 min | 0.17 | 0.09 | 0.28 | 0.21 | 0.18 | 0.10 |
| 30 min | 0.17 | 0.17 | 0.28 | 0.40 | 0.18 | 0.20 |
| 1 h | 0.17 | 0.17 | 0.28 | 0.42 | 0.19 | 0.19 |
| 2 h | 0.18 | 0.17 | 0.29 | 0.29 | 0.19 | 0.20 |
| 6 h | 0.20 | 0.18 | 0.31 | 0.28 | 0.21 | 0.20 |
| 1 day | 0.30 | 0.18 | 0.41 | 0.29 | 0.32 | 0.20 |
| 30 days (tree) | 0.25 | 0.25 | 0.31 | 0.47 | 0.28 | 0.27 |

After a quiet second (`--quiet-ms 1100`, a sleep before every call, so none is served from the held root), ten years,
best of three runs, the build as committed (`TREE_MIN` 7 days, so only the 30-day row is the tree). The example now
unlinks the retired parts after its merge, as a writer past `GRACE` would: 0.75 ms at 30 days (0.41 to 0.51 ms for
the fact-path rows, which list too). In review, with `TREE_MIN` zero, the tree path after a quiet second was 0.55 to
0.83 ms median at every length. Left on disk (the example's earlier
behaviour, measured in review), the tree path cost 10 to 13 ms, because each lists 7,877 entries. The hold helps
bursts of reads; a dashboard reading less than once a second pays the listing on every call, which on a store with
live parts only is tens of entries.

Cold, 30 days through the tree (page cache dropped, reader opened, first call): 0.8 to 1.4 ms at one year, 1.1 to
1.2 ms at two, 0.9 to 2.8 ms at ten.

- S8 (30 days, warm, at most 5 ms; within 2× at ten years): 0.25, 0.31 and 0.28 ms. Met, at ten years included.
- The floor is gone: a tree window costs 0.1 to 0.5 ms at every age and length. Facts and tree meet between 30 min and
  2 h at every age and the tree is ahead from 6 h, well under a day. Proposed `TREE_MIN`: 2 h (Q-8791).

## Calendar results (budget S9, Q-1425)

`kvik/examples/tree_reads.rs --shape years --years N --merge --calendar --runs 3`: one gauge at a reading a minute,
merged up the ladder; `window` with `Aggregate::Avg` over `CalendarWindow::Month(-k)` for k = 1 to 12, in the site
zone (UTC), timed as one set. Warm best of 15 sets, in ms; three runs, page cache dropped before each. "Tree" is the
build as committed (a month is past `TREE_MIN`, so every month goes through the tree); "facts" a scratch build with
`TREE_MIN` at `i64::MAX`. Both give the same results. Cold is the first set after the cache is dropped and the reader
opened. "Quiet" sleeps 1.1 s before every set, so the first month of each lists the tree directory again.

| Year of months | 1 y facts | 1 y tree | 2 y facts | 2 y tree | 10 y facts | 10 y tree |
|---|---|---|---|---|---|---|
| Warm | 61 to 67 | 0.44 | 64 to 77 | 0.42 to 0.44 | 67 to 78 | 0.42 to 0.53 |
| Warm, quiet | 68 to 74 | 0.70 to 0.88 | 66 to 82 | 0.77 to 0.81 | 66 to 78 | 0.93 to 1.08 |
| Cold | 79 to 98 | 3.7 to 8.1 | 117 to 136 | 4.8 to 19 | 117 to 141 | 4.7 to 7.4 |

- S9 (a year of monthly results, one series, warm, at most 50 ms): 0.44, 0.44 and 0.53 ms through the tree. Met at
  every age, with about a hundredfold to spare; the fact path misses it (61 to 78 ms).
- Stored calendar nodes are not needed: from `cover` a month costs about 0.04 ms warm. Q-1425 is confirmed on its
  default (Q-8860).
- `TREE_MIN` stays 7 days: S9 has nothing to say below a month (Q-8791 unchanged).

## Retired parts in a running store's tree directory (Q-8841)

Who unlinks (code): only the writer. A publish unlinks parts retired at least `GRACE` (1 h, monotonic) earlier; a
writer's open unlinks only the parts neither kept root lists, retired entries included. A retired part a kept root
lists survives the open and waits a full `GRACE` from that open. A reader never unlinks.

Listing size after the example's build, a writer ingesting one gauge for N years at full speed and shut down cleanly,
before the offline merge: 787 entries at one year, 1,574 at two, 7,871 at ten (about 2.15 a day of event time). The
build runs in minutes of process time, so no retirement reached `GRACE` before the shutdown; a writer ingesting in real
time retires a day's parts a day and unlinks them an hour later, so its directory holds the live parts plus about an
hour of retirements.

- A store only read after its writer stops keeps what the writer left: at most the last hour's retirements of a
  real-time writer, but everything of an offline or catch-up job shorter than `GRACE` (as here). Readers list it
  after each quiet second (`LIST_EVERY`), so such a store pays the large listing measured above.
- A store reopened more often than `GRACE` that publishes nothing never unlinks parts a kept root lists as retired:
  each open restarts their grace clock (pinned by `reopening_within_the_grace_time_keeps_a_listed_retired_part_until_a_publish_after_it`;
  Q-8861).
