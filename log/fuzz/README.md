# kvik-log fuzz targets

A [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) workspace of its own, excluded from the main workspace, so
stable CI never builds it. It needs a nightly toolchain:

```sh
cargo install cargo-fuzz
cd log/fuzz
mkdir -p corpus/segment && cp ../tests/golden/*.open ../tests/golden/*.kvl ../tests/golden/*.mark corpus/segment/
cargo +nightly fuzz run segment
mkdir -p corpus/derived && cp ../tests/golden-derived/*.root ../tests/golden-derived/*.grp \
    ../tests/golden-derived/*.sdir ../tests/golden-derived/*.stat corpus/derived/
cargo +nightly fuzz run derived
cargo +nightly fuzz run label
cargo +nightly fuzz run control
```

| Target | Feeds arbitrary bytes to |
|---|---|
| `segment` | `kvik_log::fuzz::decode_all`: the segment reader to the end and up to several marks, the content of every batch it accepts, the file header, the mark slots, the start's manifest reader and each body decoder (facts and entries included, plain and canonical); it also checks that batches and regions are ordered, disjoint and below the limit, and that each read keeps the scan bound |
| `derived` | `kvik_log::fuzz::decode_derived`: the log directory's root and group, the series directory and the status file (`format.md` A.18); whatever decodes must encode to bytes that decode to the same value |
| `label` | `kvik_log::fuzz::decode_label`: the fields of one label change (A.6 type 10) to the keeping decoder and to `check`, whose verdicts must agree; whatever decodes must encode canonically |
| `control` | `kvik_log::fuzz::decode_control`: the cursor file with its gate checkpoint (A.15) and the store descriptor (A.12), as a whole file and as the body of a valid block; whatever decodes must encode to bytes that decode to the same value |

Its `Cargo.lock` is committed, so `libfuzzer-sys` is pinned.

The same entry functions run on stable in `tests/fuzz_inputs.rs` over random bytes and mutated golden files, so the
code path is exercised in CI. The libFuzzer macro needs `unsafe` attributes, so this crate does not forbid unsafe
code; the library it calls does.
