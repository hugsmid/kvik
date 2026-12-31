# Restore drill

A backup is worth what a restore from it gives. A drill runs the whole restore, from the bucket to answered reads,
into an empty directory, and changes nothing in the bucket (`spec.md` §8 Restore drill; `api.md` Backup and restore).

**A run against a real bucket costs money** (requests, and every byte of log downloaded) and is started by the
operator, never by a build or a test. The tests drill against an in-memory bucket (`kvik/tests/restore_drill.rs`).

## What a drill touches

- **The bucket: reads only.** It lists, asks for and downloads objects. It does not probe, claims no generation and
  uploads nothing, so it supersedes nothing: the store it was taken from goes on running and backing up.
- **The drill directory.** It writes the store there. That store opens read-only for good: it takes no ingest, no
  consumer and no backup. Remove the directory when the drill is over.
- **The source store: nothing.** Comparing reads opens a reader on the source's directory, which writes a lease file
  as every reader does.

A drill does not show that the bucket still accepts uploads (`attach_backup` and a full restore probe that), nor that
the compacted files in the bucket are good (a restore installs log segments only and compacts again). Consumer cursors
are not backed up.

**A full restore is not a drill.** `RestoreMode::Full` claims the next generation in the bucket, and that retires the
store it was taken from: the store turns read-only at its next record upload or attach. This holds also when the
restore fails after its claim, or its directory is thrown away. A claim is never withdrawn. Never test a backup with a
full restore.

## What it needs

- **The bucket's settings**: endpoint, region, name, addressing style, and credentials. Credentials that may only list
  and read are enough. The bucket itself must have versioning or object lock, create an object only where its key is
  absent, and check and report SHA-256.
- **The key**: the 32 bytes given to `attach_backup`. Take it from where a disaster would leave it, not from the
  running application: a key kept only on the machine being backed up is what a drill is there to find.
- **Free disk** for every log segment the bucket holds. The engine never deletes from the bucket, so on a store that
  releases its log this can be many times the source's directory.
- **An empty directory**, best on another machine.
- **A source that has uploaded.** Compaction must be on: with `compaction.enabled` off nothing is listed for upload
  and `attach_backup` refuses (Q-10520).

A drill may run beside the live store. If the bucket's listings lag longer than the time between two record uploads it
never passes; drill then from a copy of the store's objects made while the store uploads nothing (Q-612).

## Running it

First note, from the running application, `store.stats().backup`: `backed_up_through`, `queued_files` and
`queued_records` (1 at rest, Q-10521), and `store.health()`.

`kvik restore --drill` runs one from the command line; [`cli/README.md`](../cli/README.md) Restore drill has the
commands. [`kvik/examples/drill.rs`](../kvik/examples/drill.rs) is a drill through the API that also compares reads. It
takes the empty directory and, to compare reads, the source store's directory. Its sink counts what it reads and
refuses every `put`.

```sh
export DRILL_ENDPOINT=... DRILL_REGION=... DRILL_BUCKET=...
export DRILL_ACCESS_KEY=... DRILL_SECRET_KEY=...
export DRILL_KEY_FILE=...    # a file of the key's 32 bytes
cargo run --release -p kvik --example drill -- <empty directory> [<source store>]
```

The program compares facts. If you add calendar reads to it, give the time zone of the source store in place of
`Etc/UTC` first. If the source's directory is gone or on another machine, leave it out, open the drill's directory with
the application, and compare figures it knows, such as the last value of a few series and a day's aggregate.

## What to record

| Figure | Where from |
|---|---|
| Date, engine version, size and count of the bucket's objects | the operator |
| `backed_up_through`, `queued_files`, `queued_records`, health, before the drill | the running application |
| Restored end | the drill's output, equal to `stats().restore.report.restored_end` |
| Restore time and whole drill time | the output |
| Objects and bytes read, stats and listings, and what they cost | the output; the bucket's bill |
| Losses and health of the drill's store, and the source's losses | the output |
| Facts compared, or the reads compared by hand and their answers | the output |
| Every refusal and every call made again | the output |

## What a pass is

All of:

1. The restore returned `Ok`, with the key taken from where a disaster would leave it.
2. The restored end is at or above the `backed_up_through` noted before the drill.
3. The drill's store opened with `drill: true` and lists no loss the source does not list. A file
   that could not be fetched whole is recorded lost and the restore still returns `Ok`, so this must be looked at.
4. Every read compared is equal.
5. The source's health is as before, and its `backed_up_through` moves on after its next seal.
6. The time taken is one the operator can live with after a disaster.

What the source acknowledged above `backed_up_through` is not in the bucket; a disaster loses it. A
`backed_up_through` that is old is a finding about the source, whatever the drill says.

## What to do on each refusal

| Answer | Meaning | Do |
|---|---|---|
| `Sink(Transient)`, `Sink(Busy)` | A fault that may pass, or a listing that lags behind the uploads | Call again on the same directory (Q-12790). If the text names the connection from the first call on, stop and check the endpoint. If it never passes, drill from a paused copy |
| `Sink(Failed)` and other `Sink` errors | The credentials or the bucket name are wrong, or an object is not what the bucket reports | Read the text; correct the settings and call again |
| `NoStore` | No store in this bucket | Check the bucket's name; check that the source ever attached |
| `SeveralStores` | More than one store's objects in the bucket | Each store needs its own bucket; copy one store's objects (one id prefix) to an empty bucket and drill from that |
| `WrongKey` | The bucket was sealed with another key | Find the key. Without it nothing in the bucket can be read: if the source still runs, treat this as having no backup |
| `NotEmpty` | The directory holds files and no restore | Use an empty directory |
| `Locked` | Another call holds the directory | Wait for it, or stop it |
| `RestoreFailed` | A file, or a directory another mode of restore began | Read the reason; run the drill again into an empty directory. If it fails on the same file, treat it as damage in the bucket |
| `BrokenChain`, `Marker` | Records the bucket should hold are missing or do not agree | A retry gives the same answer. Keep the bucket as it is, look at its object versions for a deletion, and treat the backup as failed |
| `Io` | The local disk | Make room or correct the directory, then call again: the restore goes on where it stopped |
| `OpenError::Corrupt`, `OpenError::Io` at the open | The drill's own files are damaged | Run the drill again into an empty directory |
| `RestoreUnfinished` at the open | The restore was cut short | Call the restore again |

A full restore can also answer `Refused` (the bucket fails the probe) and `Superseded` (another restore claimed a
higher generation).

## When the backup itself is refused

What a drill finds is often about the source. These are the states `attach_backup` or health report there.

- **Attach before ingest after every start.** That a store was superseded is not written down in its directory. After
  a restart it takes ingest until `attach_backup` reads the claims, answers `Superseded` and turns it read-only again;
  what it took in between is in no backup of the restored store and is lost to it (Q-10243).
- **`Superseded`**: a full restore claimed a higher generation. The store is retired; go on with the restored one.
- **A bucket that is gone or holds another history** (`Refused(BackupMissing)`, or uploads stopped as diverged). The
  store cannot start a backup afresh, neither in an empty bucket nor in this one. The ways out are a full restore from
  the bucket, if it is there, which loses the local tail that was not uploaded, or an export and re-ingest into a new
  store with a new bucket (Q-10412). The local store still answers reads; export before anything else.
- **`Refused(ReleasedLog)`**: the store released log before it had any backup, and those positions can no longer reach
  a bucket as log. Export and re-ingest into a new store that attaches from its first day; or, on a store not yet
  there, set `log.release_after` to `None` until a backup is attached (Q-10240).
- **`NotSupportedYet`**: compaction is off. Turn `compaction.enabled` on and attach again (Q-10520).
- **`Refused(NoConditionalWrites)`, `Refused(NoChecksums)`**: the bucket cannot hold a backup; there is no weaker
  mode. A drill does not probe the bucket, so there a missing checksum is `Sink(ChecksumMissing)`, naming the object.
- **`Refused(OtherStore)`, `Refused(WrongKey)`**: the bucket belongs to another store, or to another key.
