# torn-stores

Crash and corruption corpus for kvik's open and recovery. Test tooling only; it is not a workspace member and
changes nothing in the kvik tree.

Each case builds a store through kvik's public API on the in-memory file system (`kvik::env::MemFs`), damages it,
opens it as a reader process (on an independent copy) and then as the writer, and compares facts, reported losses and
the error against the outcome `docs/spec.md` requires. Every case runs in its own process with a 120 s limit, so a
panic or hang is a finding, not a harness crash.

- Small store: 10 batches, one open segment. Medium: 60 batches; the first 30 across timed-sealed segments, the rest
  in the open segment. Both are written in two runs with a clean shutdown between them, so `log/MARK` from the
  midpoint serves as a stale mark.
- One batch = one emit of one text fact `F-nnnnn`; the series' definition is the first batch.
- `CLASSES.md`: damage classes, the outcome required and its clause.

```sh
cargo build --release
../../target/release/torn-stores run out            # every case; out/summary.txt, out/results.tsv, out/repros/
../../target/release/torn-stores run out flip_mark  # one class
../../target/release/torn-stores one "small 10 trunc_mid 2 7 0 sameboot"
```

A case is `<size> <batches> <class> <p0> <p1> <p2> <sameboot|newboot>`; `newboot` changes the boot identity before
the opens. Mismatches are grouped by class and message, shrunk to the smallest store that still mismatches, and
written to `repros/NNN/` (`case.txt`, `verdict.txt`, `run.sh`).
