# kvik-cli

`kvik`, the command-line tool for a kvik store directory. Every command but `rebuild`, `record-lost` and `restore`
opens a reader, never the store: in the store directory it writes only its lease under `leases/`, released when it
ends, and without write access to `leases/` it refuses with the reason (spec §7 Readers). The lease takes the mode your
umask gives, so that a writer under another account can read it; it holds no readings. `rebuild` and `record-lost`
open the store as its writer, so they fail while another writer runs; `restore` writes a new store directory. In an
existing store the files these write follow the mode of its `STORE` file; what `restore` puts in a new directory is
private to your account, and needs a `chmod` where another account reads the store (`docs/api.md` Environment seams).

```text
kvik series  --store <dir> [pattern...]
kvik latest  --store <dir> [pattern...] [--live] [--for 10s]
kvik tail    --store <dir> [pattern...] [--since 10m|<t>] [--once] [--interval 200ms] [--for 10s]
kvik range   --store <dir> <series> --from <t> --to <t> [--view v] [--limit n]
kvik at      --store <dir> <series> <t> [--view v]
kvik summary --store <dir> [pattern...] --from <t> --to <t> [--points n | --every 15m | --calendar day|month] [--agg a]
kvik health  --store <dir>
kvik info    --store <dir>
kvik verify  --store <dir> [--quick] [--no-lease]
kvik rebuild --store <dir>
kvik record-lost --store <dir> <generation> <file_id> [--accept-unreadable] [--abandon-sources]
kvik lost-check  --store <dir> <generation> <file_id> [--abandon-sources]
kvik restore --store <dir> --bucket <name> --key-file <path> [--region <name>] [--endpoint <url>] [--store-id <id>] [--drill]
```

Every command takes `--format table|csv|jsonl` and `--zone <zone>` (times are UTC otherwise); `KVIK_STORE` stands in
for `--store`. An option's value is the next word; an empty one, or one that starts with `--`, is refused, so a
directory named that way is written `./--name`. A pattern has three `/`-separated segments, each a literal or `*`. A
tail opens at the newest durable position, or with `--since` at the facts committed at or after a time or that long
ago, and `--once` stops it once they are sent. `rebuild` recomputes the summary trees from the facts. `verify` checks
every file against the format specification (exit `0` clean, `1` warnings only, `2` errors, including a verify that
cannot list the store or write its lease, which reports that as an error row); `--quick` skips SHA-256 and cross-file
checks, and `--no-lease` makes no writes so it works on a read-only store. Beside a running writer, a file of `derived/`
that is replaced after the listing is checked in its newer form, and a status file or log directory root gone with no
newer one is an error. A temporary file is a warning only if it is still there once every file has been checked.

An invalid region or an interior sequence gap inside a sealed segment, such as a start leaves when it seals over a
recorded loss, passes when the log-scoped recorded losses (`0x23` without a file) of its generation cover all its
positions, merged where they touch or overlap: the row stays `ok` and its detail counts and lists the covered ranges,
unless the row already carries a warning or another detail, which it keeps (one detail per row). A region or gap they
leave a position of uncovered, or one after the segment's last batch, is an error; a gap between segments is held to
the same rule (format A.4, A.9; Q-10931, Q-10980, Q-10981, Q-11010, Q-11011, Q-11030). An open segment's regions and
gaps below the mark, and its torn tail when the mark lies inside it (a lost last batch, which also leaves the mark off
a commit boundary), pass on the same terms (Q-11533).

A sealed segment the manifest lists and the disk lacks is an error, unless recorded losses of cause 3 (lost in the
bucket) alone cover its whole range: the row is then `ok` with a detail that names it (Q-13548). It is `ok` too, missing
or with other bytes than the manifest lists, once live compacted files hold every position of it that recorded losses do
not name; with other bytes, also where recorded losses name them all. The detail then names the files or the losses, and
says what is wrong with the segment. A position held by neither leaves the error. Any other listed file that is missing
is an error.

An identical copy of a sealed segment under a further name is a warning whose detail starts `stray file:` and names the
original, and whether it is present or released (format A.12). The store passes over the copy and never deletes it. A
changed copy is an error. A copy of a compacted file, chunk index, tree file or registry file is a warning too
(Q-13695, Q-13696).

`record-lost` and `lost-check` are the way out of a damaged compacted file with no other source (spec §8): they call
`Store::record_file_lost` and `Store::lost_check` (`docs/api.md`) as the store's writer, so they fail while a writer
runs. `lost-check` runs as a reader, beside a live writer: it writes only its lease under `leases/`, and is a preview
that `record-lost` judges again under the writer (it cannot see the chunk job or the writer's hold, Q-9510). It shows what `record-lost` with the
same flags would do now, short of its device read-back and of whether the store can be written at all: the file it would record, or the refusal and the file that holds the range. With `--abandon-sources`
both list the local log segments and kept inputs the call gives up; a recorded file also shows its first and last
position and bytes. Run `lost-check --abandon-sources` first: the abandoned rows are gone for good. `record-lost` starts the store with default
configuration; abandoned segments are released under the owner's `log.release_after` after its next start. In a store
with a backup `record-lost` is refused, since a copy may still come and the command attaches no bucket: the application
records the loss after an attach (`LostRefusal::Backup` in `docs/api.md`, Q-13259). `lost-check` does not see this.

`restore` restores a store from its S3-compatible bucket into the store directory (`Store::restore_in`,
`docs/api.md` Restore); `--drill` makes it a drill, which claims and uploads nothing and opens read-only. The key file
holds the backup key as 32 bytes or 64 hexadecimal digits. See [Restore drill](#restore-drill). A program with a sink
of its own runs it through `kvik_cli::restore::run`.

`range`, `at` and `summary` are static reads. Times are RFC 3339 (`2026-01-01T00:00:00Z`) and a range is
`[from, to)`. `range` and `at` take one series (a name or alias, or a pattern matching exactly one) and `--view`:
`current` (default), `history`, `as-of:<generation:sequence>` or `as-of-time:<t>`. `range` streams its facts in
`t` order; with `--limit n` it stops after `n` and, when more follow, ends with a truncation line and exit `0`.
`summary` takes patterns and answers each series: by default at most 500 points (raw facts when few enough, else
buckets), `--every` buckets of one width aligned to UTC, or `--calendar` one window a local day or month in `--zone`,
else the site zone, with `--agg` `avg` (default), `sum`, `integral`, `min`, `max`, `count`, `increase`, `rate` or
`last`. After the rows each of them writes a source line: whether the store has compacted files or every fact was
read from the log. These lines start with `# ` in table and csv, and are `{"note": …, "text": …}` objects in jsonl.
A table from `range` is written a row at a time, so its columns are not aligned.

`--format jsonl` writes one JSON object per row, keyed by the column names below; an empty cell is `null`, a number
is a JSON number, and a non-finite `f64` is the string `"NaN"`, `"Infinity"` or `"-Infinity"` (csv and table write
`NaN`, `inf` and `-inf`). A decimal value is a number written exactly at its scale.

- `series`: `id`, `name`, `kind`, `unit`, `latest_t`, `facts`, `names`, `retired_at`.
- `latest`: `id`, `name`, `state` (`value`, `none` or `unknown`), `t`, `value`, `quality`, `stale`, `position`.
- `latest --live`: `cut`, `event` (`opened`, `updated`, `joined`, …), then the `latest` columns.
- `tail`: `cut`, `event`, `position`, `id`, `name`, `t`, `value`, `quality`.
- `range` and `at`: `position`, `id`, `name`, `t`, `value`, `quality`.
- `summary`: `id`, `name`, `from`, `to`, `count`, `min`, `max`, `mean`, `sum`, `increase`, `resets`, `coverage_s`,
  `flags` (an empty cell where the series' kind has no such figure); a raw fact is a row with `from` and `to` its `t`
  and `count` 1. With `--calendar`: `id`, `name`, `from`, `to`, `value`, `count`, `coverage_s`,
  `coverage_fraction`, `flags`.
- `health` and `info`: `section`, `item`, `value`. In `health`, a status file older than twice its interval, or with interval 0, shows `unknown (stale)` for level and pressure and keeps its age; a level the reader does not know shows `other` (format A.18). `read_only` is the last level of a store that a fault or a restore stopped, shown at any age. Where the file is out of date or absent, `status writer` says whether a writer holds the store: `running`, `none`, or `unknown` where the lock gives no answer. `status reason` rows are the store's own health reasons, as the writer last wrote them; `status partial true` means that the file's writer did not give them all.

## Restore drill

Test a backup with `--drill`. A full restore claims a new generation and so **retires the store it was taken from**,
even if the restore fails or its directory is discarded; keep it for when that store is gone.

```sh
export AWS_ACCESS_KEY_ID=<id>
export AWS_SECRET_ACCESS_KEY=<secret>
export AWS_SESSION_TOKEN=<token>                 # temporary credentials only

kvik restore --store <new empty dir> --bucket <name> --region <region> --key-file <path> --drill
#   add --endpoint https://<host>[:<port>] for a service other than AWS
kvik verify --store <new empty dir>
kvik series --store <new empty dir>
kvik range --store <new empty dir> <series> --from <t> --to <t>

rm -r <new empty dir>
```

This has been tested only against a local stand-in for object storage, not a real service; what is said of AWS here
follows its documentation.

`restore` prints what it restored: the end, the generations and the time of the last fact. Compare that time with the
one you expect. It also says when claimed generations without records or unreadable last-uploaded markers were passed
over, and when the bucket holds files that no record names.

The drill passes when `restore` and `verify` both exit `0`, the time is right and the rows read are those expected.
`restore` alone tells of files the bucket no longer holds, or holds damaged: it restores the rest, prints a `lost`
line for each range of positions and exits `1`, and `verify` then passes, as the loss is recorded. Losses the source
had recorded itself are in `kvik health`. After a disaster the
same commands without `--drill` bring the store back.

| Setting | Read from, first match wins | When absent |
|---|---|---|
| Access key id | `AWS_ACCESS_KEY_ID` | refused |
| Secret access key | `AWS_SECRET_ACCESS_KEY` | refused |
| Session token | `AWS_SESSION_TOKEN` | none is sent |
| Region | `--region`, `AWS_REGION`, `AWS_DEFAULT_REGION` | refused, also with an endpoint |
| Endpoint | `--endpoint`, `AWS_ENDPOINT_URL_S3`, `AWS_ENDPOINT_URL` | `https://s3.<region>.amazonaws.com` |

- An empty variable counts as absent. Credentials come from these variables only: no argument, profile or credential
  file is read, and no message shows the secret or the token.
- `--bucket` is a name or `s3://name`, with no key prefix.
- `--store-id` is 32 hexadecimal digits, for a bucket that holds more than one store: without it the restore ends with
  the ids it found. It is the first part of every object's key.
- An endpoint is `https://host[:port]`, addressed path-style (`https://host/bucket/key`). `http` is accepted only for a
  loopback host. Without an endpoint the bucket is part of the host name, unless its name holds a dot (Q-12986).
- Proxies named in the environment are not used: the host must be reachable directly.
- A drill lists and reads: it needs `s3:ListBucket` on the bucket and `s3:GetObject` on its objects. A full restore
  also needs `s3:PutObject`, for its probe of the bucket, its claim, its record and the marker after it. Neither
  deletes. Objects under an encryption key of your own also need the use of that key.
- A fault while the restore is being prepared ends it with exit `75` after a few attempts. One while files are being
  fetched is retried for as long as it lasts, and nothing is printed meanwhile (Q-12990); stop the command and run it
  again to resume. Each object must arrive within ten minutes, or it is fetched again without end: that takes about
  110 kB/s for a log segment of the default 64 MiB and about 1.8 MB/s for one of the largest, 1 GiB (Q-12988).
- A drill of a store that is still uploading can meet a record newer than its listing, which also exits `75`: run it
  again (`docs/api.md` A drill's store).

## Exit status

- `0`: done, including a reader that stopped reading (`kvik latest | head`).
- `1`: any other failure; the reason is on stderr. For `health`: the table was written and the store needs attention,
  by the tool's own read, by a status file no older than twice its interval whose level is not `ok`, by one of any age
  whose level is `read_only`, or because a writer holds the store while the file is older than that or absent: the
  writer has written no status since, as one that a fault stops does. stderr names the reasons. A store that no writer
  holds fails too where its file is out of date and no shutdown marked it: the store was killed, or dropped without a
  shutdown, or its shutdown could not write the file. stderr says that it stopped without a shutdown and when it last
  wrote, until a writer opens it again. So does one whose last status file does not read, as a power loss leaves it. A
  store that was shut down fails nothing, and neither does one last written by a version from before the mark, nor one
  without a status file, so check that the process runs where that matters. For up to twice its interval, two minutes,
  the file of a killed store still says what the store last said. `status partial` changes nothing; the
  level decides. A file with interval 0 fails nothing but by `read_only`, and a restore drill's store needs no file. A writer that starts over an old file
  fails until its first status file, about a second after it has opened. For `verify`: warnings only. For `restore`: the restore failed
  (`NoStore`, `WrongKey`, `NotEmpty` and the others of `docs/api.md` Restore); a restore cut short is resumed by
  running it again, but `NoStore`, `WrongKey` and `NotEmpty` need the bucket, key or directory changed first, as do
  `InService` (the directory holds a restored store that has been opened for writing since: nothing was changed) and
  `InsideStore` (it lies inside another store's directory: nothing was created), and
  refused credentials, a wrong region or a missing bucket need the setting the `next:` line names. Also a restore or
  drill that ended without every file of the backup: the `lost` lines on stdout name the positions, and running it
  again gives the same answer, for a full restore until its store is opened for writing.
- `2`: the command line or a query field is invalid; the usage or the field is on stderr. For `verify`: errors found.
  For `restore` also: a credential or the region is missing, or the bucket, endpoint or key file is unusable; nothing
  was contacted or written.
- `3`: `record-lost` was refused, or `lost-check` says it would be; nothing was recorded as lost (a
  read-back mismatch still marks the file damaged), and the refusal is on
  stdout and stderr.
- `75`: the read's cut expired because the store is starting or was reset: "run the command again"; or, for
  `restore`, another process holds the directory (another restore: wait for it or stop it; a store in use: leave it and
  give another directory) or the bucket could not be reached for now, and running it again resumes it. For a read, nothing was
  returned, and running it again is safe, except from `range`: the facts written before the error stand, the
  source line is not written, and the answer is partial.
