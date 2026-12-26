# kvik-files fuzz target

A [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) workspace of its own, excluded from the main workspace, so
stable CI never builds it. It needs a nightly toolchain:

```sh
cargo install cargo-fuzz
cd files/fuzz
mkdir -p corpus/manifest && cp ../tests/golden/*.manifest corpus/manifest/
cargo +nightly fuzz run manifest
cargo +nightly fuzz run cold_records
```

| Target | Feeds arbitrary bytes to |
|---|---|
| `manifest` | `kvik_files::fuzz::decode_all`: the manifest reader (valid records on both sides of each corrupt one, the torn tail), every record decoder, with the typed views of `0x29` and `0x2B`, and the file description; it checks that records and corrupt spans tile the file with rising epochs, and that every valid record encodes canonically and reads back as itself |
| `cold_records` | `kvik_files::fuzz::cold_records`: the `0x27`, `0x29` and `0x2A` decoders, then the bytes as steps over five files (copy to cold, move to cold or hot, release, retire, TIER GONE, carried or not) folded into a catalogue; a refused record must change nothing and an accepted move must leave each file where the record says |

The same entry functions run on stable in `tests/fuzz_inputs.rs` over random bytes and mutated golden and generated
manifests, so the code path is exercised in CI. The libFuzzer macro needs `unsafe` attributes, so this crate does not
forbid unsafe code; the library it calls does. Its `Cargo.lock` is committed, so `libfuzzer-sys` is pinned.
