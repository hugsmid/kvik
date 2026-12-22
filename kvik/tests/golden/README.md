# Golden files of the `kvik` crate

Synthetic data only; read by the tests, never written by them.

`bucket-unsealed-claim.objects`: a whole backup bucket written before claims were sealed, so its object
`<store id>/claims/00000001` is 12 plain bytes. Kept as it was written; no test makes it again.

- Frame: for each object, in key order, a little-endian `u32` length and the key, then a `u32` length and the bytes.
- Key of the backup: 32 bytes of `07`. Store id: `01000000000000000200000000000000`. Test clock and in-memory bucket.
- Generation 0: `site/a/power` and `site/b/power` defined, then 10 readings of each (`i` and `-i` at second `i`),
  sealed every 5 seconds of readings. Its end is 0:22.
- A full restore, which claimed generation 1.
- Generation 1: 5 readings of `site/a/power` (`100 + i` at second `50 + i`). Its end is 1:5.
