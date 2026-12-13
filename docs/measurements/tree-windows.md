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
