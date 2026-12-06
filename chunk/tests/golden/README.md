# Golden block bodies, format v1

Small block bodies (`docs/format-chunk.md`) that guard the encodings against accidental change (`docs/format.md`
A.3). They are hand-built, deterministically, by [`../golden.rs`](../golden.rs) from synthetic rows (no recorded
data). The test checks that each file decodes to the rows it was built from, is canonical, and, except for the
compressed XOR payload (`docs/format-chunk.md` C.8, C.10), is byte for byte what the encoder writes now. Regenerate only after a deliberate
format change: `KVIK_BLESS_GOLDEN=1 cargo test -p kvik-chunk --test golden`.

| File | Shows |
|---|---|
| `decimal.blk` | 300 `f64` readings at 0.01 resolution: scaled decimal (encoding 3) with exceptions for −0.0, 0.1 + 0.2, a NaN with a payload and a signalling NaN |
| `xor.blk` | 40 `f64` values with random signs and 20 random mantissa bits: XOR (encoding 4) |
| `xor-zstd.blk` | 2,000 `f64` values from five non-decimal readings, each held for two rows: XOR compressed with zstd (encoding 5) |
| `scaled-i64.blk` | A decimal counter at scale 3, raised to 4 from row 50, two rows flagged `rounded`: value delta, scale run-length |
| `state.blk` | State indexes 0, 3 and 65,535 in long runs: value run-length |
| `bool.blk` | A bool switching every 97 rows |
| `text.blk` | Texts, two empty, two with multi-byte UTF-8, and one row without a value |
| `versioned.blk` | Two issues of a 15-minute forecast: flag bit 6 and `changed_at` on every row; `t` and `changed_at` in scaled delta (encoding 6) |
| `versioned-delta.blk` | The same rows as written before encoding 6, `t` and `changed_at` in delta: valid, not canonical (Q-3610) |
| `gappy.blk` | Host-stamped `t` with nanosecond jitter, `host_time` on every row, a suspect run, rows without a value, a `late` row |
| `mixed-types.blk` | Rows of all five value types in one block: value plain |
| `generations.blk` | Positions in generation 1, then in generation 2 from sequence 1 |
| `full.blk` | 4,096 rows: a full block |
| `unknown-ignorable.blk` | Five rows and an unknown ignorable column `0x90`: read, skipped, not canonical |
| `unknown-critical.blk` | Five rows and an unknown critical column `0x12`: a version refusal |

Scaled delta (encoding 6, `docs/format-chunk.md` C.5a), built by [`../divisor_golden.rs`](../divisor_golden.rs)
(`KVIK_BLESS_GOLDEN=1 cargo test -p kvik-chunk --test divisor_golden`):

| File | Shows |
|---|---|
| `divisor-millisecond.blk` | 300 one-second stamps with ±100 ms jitter in whole milliseconds: divisor 10^6 in every frame |
| `divisor-mixed-frame.blk` | The same with one stamp 123 ns off: divisor 1 in that frame only |
| `divisor-limit.blk` | The same with a jump of 2^62: divisor 1 in that frame, though every difference there is a multiple of 64 |
| `divisor-tie.blk` | A `sequence` whose scaled delta is exactly as long as its delta: delta stays |
| `divisor-changed-at.blk` | `changed_at` stepping back a minute with millisecond jitter: negative quotients, divisor 10^6 |
| `divisor-two-frames.blk` | A frame in milliseconds, then one in whole seconds: divisors 10^6 and 10^9 |
| `divisor-proper.blk` | Hand-built: `divisor-millisecond.blk` with divisor 5 × 10^5 in every frame: valid, not canonical |
| `divisor-zero.blk` | Hand-built: divisor 0: invalid |
