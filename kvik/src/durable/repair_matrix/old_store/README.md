# Stores with a loss under two identities

Made from synthetic data by the self-repair matrix's own base store at commit `974a4948d`, the last to give a lost
file's record the file's own first position as its identity (Q-13109). In each, the two files of the base's fourth run
were damaged, found by the check and passed to `record_file_lost`, a quarter day of the store's clock after each call:

- `upper_first.bin`: the file over positions 14 to 18, then the one over 13 to 17.
- `lower_first.bin`: the other order. The second call answered `OutcomeUnknown` there, though it recorded the file lost.

The store then shut down. A pack holds its `MANIFEST`, `STORE`, `data/`, `log/` and `registry/`, 15 files, without
`derived/`, `leases/`, `LOCK` and `SCRUB`, which a start does without. Per file, integers little-endian: name length `u32`, name, file length
`u64`, stored length `u64`, stored bytes; the bytes past the stored length are zeros.

Never made again: they stand for stores written before the change.
