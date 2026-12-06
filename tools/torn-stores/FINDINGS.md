# Findings: torn and damaged stores

Base: train-12 plus fixes at 0b4faa65. Run: `torn-stores run out` (2,176 cases, 2,122 damaged stores, 54 skipped
where a class does not fit the store). Side verdicts: 3,890 pass, 354 spec-gap, **0 mismatches**, so `repros/` is
empty. `SUMMARY.txt` and `results.tsv.gz` hold the run. Classes and clauses: `CLASSES.md`.

Every class with a required outcome matched on both the writer and a reader: truncation at every boundary and mid
batch, partial, zero and stale tails on the same and a new boot, a bit flip at every covered byte kind of every fact
batch, a damaged newer or older mark slot, both slots, a missing mark and a stale mark.

1. **spec-gap — segment header checksum.** A bit flip anywhere in a log segment's 64-byte header (open or sealed,
   `flip_seg_header`) opens with every fact and no loss on writer and reader. format.md A.1 defines
   `header_crc32c` but no outcome when it fails for a log segment; it is not clear whether ignoring it is intended.
   Repro: `one "medium 60 flip_seg_header 1 0 0 sameboot"`. Recommended default: refuse as `Corrupt` for a sealed
   segment's header, as the manifest does.
2. **spec-gap — duplicated sealed segment.** A sealed segment copied under a higher file id (`seg_dup`): the writer
   opens with every fact but reports `data_lost` from position 5 to the mark's last (61); a reader reports nothing.
   No clause covers it, and a loss naming positions that still read is inconsistent with §3 rule 2's meaning of a
   lost range. Repro: `one "medium 60 seg_dup 0 0 0 sameboot"`.
3. **spec-gap — swapped segment names.** Two sealed segments' names swapped (`seg_swap`): both opens succeed, then
   every query fails with `UnsupportedFormat` naming the segment. Refusing at open, or a `data_lost`, would each be
   defensible; the spec says neither (format A.4, A.12). Repro: `one "medium 60 seg_swap 0 0 0 sameboot"`.
4. **spec-gap — older readable mark on a new boot.** Newer slot damaged or the midpoint mark written back, then a
   new boot: the writer keeps every batch (as rule 3 requires) and reports no loss. §11 lists `possible_loss` for a
   "stale" mark, but staleness is defined only by rule 1's same-boot test. Repro:
   `one "small 10 mark_stale 0 0 0 newboot"`.
5. **spec-gap — manifest, registry and derived files.** A header bit flip in the manifest refuses both opens with
   `Corrupt` (11 of 16 offsets); flips later in it, any flip in the registry or derived files, and a removed registry
   or derived root file all open with every fact and no loss. No clause sets a start's outcome for these; all three
   invariants held.
6. **harness-limit.** Not exercised: the store descriptor (not found by name: 32 skips), cursor files (no consumer
   in the base), flagged batches (no series at the `written` level, so rule 1's kept-flagged path and the
   written-level `possible_loss` are untested), sealed-segment classes on the small store (it has none), and the
   8 MiB resync window.

## Rulings applied

The harness also runs as `kvik/tests/torn_stores/` (fixed sample of 200 cases on `MemFs`, the full sweep behind
`--ignored`); its expectations below follow the rulings.

1. **Segment header checksum: not done.** For an `.open` segment format.md A.4 already says what to do (rewrite the
   header from the name; the row for a header that is invalid with a complete batch). For a sealed segment the
   ruling sends a failed header checksum to self-repair, which has no implementation for sealed log segments in the
   base (no quarantine, no copy, no rebuild record). Q-4161 (lead): build the sealed-segment self-repair path
   (§8 Corrupt block) as its own item; until then, recommended provisional default: a sealed segment whose header
   fails its checksum is handled as an unlisted segment that fails its checks (`segment_damaged`), and the harness
   keeps the class as a spec gap.
2. **Duplicated sealed segment: done, except the health warning.** Writer and reader both set an identical copy
   aside at open (`kvik_log::sealed_check`); every fact reads and neither reports a loss. A copy whose bytes differ
   from the segment its header names refuses the open as misnamed. Q-4162 (lead): the health warning for a set-aside
   duplicate needs a new health reason in `api.md` Health; recommended default `segment_duplicate { file_id }`,
   degraded, cleared when the file is removed. A differing copy should go to §8 Corrupt block once Q-4161 exists.
3. **Swapped segment names: done.** Both opens refuse with `OpenError::Misnamed`, naming the file, the field
   (`file_id` or `generation`) and both values. The name holds no `base_sequence`, so `base_sequence` is not compared.
4. **Stale mark on a new boot: text done.** spec §3 Recovery rule 1 now defines it. Q-4160: the code reports
   `possible_loss` for `medium 60 mark_stale 0 0 0 newboot` already, so no disagreement was found; the small store
   has no sealed segment, so the definition does not apply there and the class stays a gap.
5. Out of scope (queue item 004).
