# Golden files, derived files, format v1

Small v1 derived files (`docs/format.md` A.18) that guard their layout against accidental change. They are
hand-built: each body is laid out field by field from the A.18 tables in
[`../directory_golden.rs`](../directory_golden.rs), independently of the encoders, under the A.1 header and A.2
block framing. The store id is `01 02 … 10`, generation 0, written at 2026-01-01T00:10:00Z.

The tests check that each file equals the layout, decodes to what it shows, and encodes back to the same bytes.
Regenerate only after a deliberate format change: `KVIK_BLESS_GOLDEN=1 cargo test -p kvik-log --test directory_golden`.

| File | Shows |
|---|---|
| `logdir.root` | A root (kind 15, file id 5): manifest epoch 4 ending at offset 312 (record CRC32C `0x12345678`), through position 90, two segments in one group, reset stamp (12, `0x5eed`), no C(E), one lost range (20 to 22 in segment 1), no quarantined or compacted files, no restored ends |
| `logdir.grp` | Group 0 (kind 15, file id 3): segment 1 (positions 1 to 40, with entries) and segment 2 (41 to 90); the root names its body's CRC32C |
| `logdir-labels.grp` | The same group with segment 1's flags byte `0x05`: bit 0 `has_entries` and bit 2 `has_labels` (a hint copied from A.8) |
| `series.sdir` | A series directory (kind 16, file id 2) through position 95, one lost position at or below it, judged at 00:10:01, complete over released log (flag bit 0), in 120-byte records: series 1 with an `f64` candidate and start counts (2 late, none future, last received 00:09:51); series 7 orphaned, with an unsure text candidate and a pending fact with more after it, and no start counts |
| `series-v1.sdir` | The same directory as a v1 writer wrote it (96-byte records, no start counts, no body flag): kept to show an old store is read as before |
| `status.stat` | A status file (kind 17, file id 9): 60 s interval, degraded (disk low) and partial, pressure clear, no slots, two counters, no mark of the stop, as a writer from before the mark left it |
| `status-clean.stat` | The same file with byte 23 at 2: the last file of a clean stop |
