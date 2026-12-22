# Kept files, format v1

Single files of format version 1 that later versions of kvik must keep reading (`docs/format.md` A.3, A.11). **A file
here is never changed or removed**: a new format gets a new file, and the old one stays.
[`../kept_files.rs`](../kept_files.rs) holds each file's SHA-256 and the values it is written from, checks that the
current code decodes and encodes it to the same bytes, and fails on any other file here. It never writes, and no
environment variable changes what it does.

| File | Shows |
|---|---|
| `store.descriptor` | The `STORE` file (A.12) of a store with a site zone, a tzdata version and the software field |
| `consumer.cur` | A consumer's cursor file (A.15): a state with two latches, a reset and a gate cursor; a checkpoint; a later state |
| `reader.lease` | A reader's lease (A.15) with the highest epoch it has read |
| `last-uploaded.marker` | A last-uploaded marker (A.17) before encryption |
| `uploaded-record.bin` | A publish record as uploaded (A.17) before encryption: its predecessor's epoch, then the record |

To add a file, write its case in the test with an empty hash and run
`cargo test -p kvik --test kept_files`: the failure prints the bytes in hexadecimal and their SHA-256. A whole kept
store is in [`cli/tests/kept`](../../../cli/tests/kept/README.md).
