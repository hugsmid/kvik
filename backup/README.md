# kvik-backup

Backup and restore for the kvik time-series store (`docs/spec.md` §8 Deep, Encryption, Generations, Restore): what is
uploaded, under which keys and in which order, and how a store is put back from its bucket. The object layout is
`docs/format.md` A.17.

- `envelope` seals each file or record before upload: authenticated chunks of 64 KiB (XChaCha20-Poly1305) behind a
  header with the version, the algorithm and a check value of the key, so that a wrong key is told apart from damage.
- `keys` is the only place an object key is built or parsed.
- `upload` is the upload driver: `STORE` first, then each file, then each manifest record whose files are all copied,
  in epoch order. A file counts as copied only once the bucket has reported its size and SHA-256.
- `marker` is the last-uploaded marker, against which a restore checks the records it read; `uploaded` is the uploaded
  form of a manifest record and the chain of epochs it names.
- `plan` decides what a restore installs from the records it read; `restore` is the driver that installs it into a new
  directory. A drill uploads nothing.
- `fetch` and `repair` bring a damaged local file back from its verified copy.
- `port` is the manifest as the upload driver sees it.

The drivers own no thread, clock or sleep: the caller passes the time and acts on a returned retry delay. The store
runs them behind `Store::attach_backup`, on its `kvik-backup` thread, and `Store::restore`. The bucket is any
`BackupSink` of [`kvik-sink-api`](../sinkapi/); [`kvik-sink`](../sink/) has one for S3-compatible storage. Partial
restore is not built. Not published.

The feature `test-support` adds `fake`: an in-memory sink, a test envelope, a direct manifest port and scripted
drivers. Tests cover the envelope, its golden files (`tests/golden/`), uploads and restores over generated histories
and injected faults; the fuzz target is in [`fuzz/`](fuzz/).

```sh
cargo test -p kvik-backup
```
