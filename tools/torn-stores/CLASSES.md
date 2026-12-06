# Damage classes and required outcomes

Positions are sequences; "all" means every fact batch of the base. Readers never recover; a reader's losses are
reported unrecorded. Unless stated, the reader expectation equals the writer's.

| Class | Damage | Writer: required outcome | Reader | Clause |
|---|---|---|---|---|
| `trunc_end` | open segment truncated at the end of its last batch (the mark's offset) | opens, all, no loss | same | §3 Recovery |
| `trunc_boundary` | open segment truncated at the start of its k-th last fact batch | opens; batches before the cut survive; `data_lost` from the cut batch's first position to the mark's last | same | §3 rule 2 (invalid region below a valid mark); format A.2 |
| `trunc_mid` | as above, cut inside the batch (header, body or commit) | as `trunc_boundary` | same | §3 rule 2 |
| `torn_partial` | prefix of the last batch's bytes written after it (beyond the mark) | opens, all, `possible_loss` | all, no loss | §3 rule 1 (non-zero byte beyond the mark is a reset point) / rule 3; §11 Health |
| `torn_zero` | zeros beyond the mark | opens, all, no loss | all, no loss | §3 rules 1/3; §11 (empty tail) |
| `torn_stale` | non-zero random bytes beyond the mark (reused block) | opens, all, `possible_loss` | all, no loss | §3 rules 1/3; §11 |
| `flip_batch` | one bit in a fact batch: block header (type, flags, length, CRCs), body, commit block; padding excluded | opens; all but that batch; one `data_lost` over its positions (`last` unchecked for a sealed segment's last batch, Q-937) | same | §3 rule 2; format A.2, A.7 |
| `flip_seg_header` | one bit in a segment's 64-byte header (open or sealed) | **spec-gap**: no outcome for a failed `header_crc32c` | spec-gap | format A.1 |
| `flip_mark` | one bit in the newer slot (or the older) | older slot rules: nothing beyond it -> all, no loss; same boot and two or more batches beyond it or a sealed segment above it -> stale, all, `possible_loss`; same boot and one batch beyond -> that batch truncated, `possible_loss`; new boot -> **spec-gap** (all kept) | facts up to the surviving slot, no loss | §3 rule 1, rule 3; format A.10; §11 |
| `mark_both`, `mark_missing` | both slots invalid / file removed | opens, all, `possible_loss` (mark not readable) | refuses `MarkUnreadable` | §3 Recovery; format A.10 Read; §11 |
| `mark_stale` | the midpoint `log/MARK` written back | as `flip_mark` with the old mark | facts up to the old mark | §3 rule 1; §11 |
| `flip_registry`, `flip_derived`, `flip_descriptor`, `flip_manifest` | one bit in that file | **spec-gap** | spec-gap | no clause sets a writer start's outcome |
| `registry_missing`, `derived_missing` | file removed | **spec-gap** | spec-gap | §3 rule 3 reads them for F; no clause for absence |
| `seg_dup`, `seg_swap` | a sealed segment copied under a new id / two sealed segments' names swapped | **spec-gap** | spec-gap | §3, format A.4, A.12 |

Spec-gap cases still check three invariants: no panic or hang, no fact the base did not write, and no fact missing
without a reported loss or a refusal (§1, §3 rule 2).

Not covered (harness-limit): cursor files (no consumer cursors are written by the durable backend at this head),
flagged batches (no series at the `written` level), the manifest when the base writes none, and the 8 MiB resync
window.
