# Security policy

kvik is in development and has no released version. What follows is what the code in this repository does.

## Crafted files
Every file of a store is read as untrusted input, and a reader's work on a file is bounded whatever its bytes
(`docs/format.md` A, common rules: scan bound). For a file of L bytes, about 2L bytes are checksummed and 16 block
headers are read per 8 bytes. Candidates read in full and rejected may check at most 16 MiB of body per window (8 MiB
in a log segment, 16 MiB in the manifest); past that the rest of the window is passed as damaged, and reported with
the damage around it. Each kept body is checked once, so the body checks of a crafted log segment cost a start up to
about 0.8 s at 64 MiB, and those of a crafted manifest up to about 0.15 s per 16 MiB, priced at the dearest rate
measured on a shared 4-core cloud machine, whatever its bodies hold (Q-870). The header walk is bounded in reads
(Q-873): once damage is found a block header's checksum is taken at most twice per 8 bytes, once by the chain ends and
once by a torn tail's commit search, and each block's header is read at most eight times. Its time is measured, not
proven: the dearest crafted 64 MiB log segments built cost a start about 0.25 to 0.61 s, and a crafted manifest about
0.2 to 0.3 s per 16 MiB for its header walk, on the same machine; the cost grows linearly with `log.segment_size` and
with the number of crafted files a start reads. What is promised against the 1 s restart budget, whether a file
reaches the store directory or a bucket the store reads from, is that measured figure per file at the default
`log.segment_size` of 64 MiB, not a bound in seconds (Q-970). A store with a larger segment size logs a warning when it
is given a bucket, since a crafted file in a bucket others can write then costs a start that many times more. The fuzz
targets of the log segment and the manifest check these counts. Working memory, beyond the file and the read's results,
is bounded by about two windows. The derived files are judged in one pass over their entries, and a reader looks by
name for a limited number of segments no listing has (Q-13042, Q-13159). Write access to the store directory can still
destroy or alter data.

## The store directory
The files of a store are not encrypted. On Unix a new store's files are created 0600 and its directories 0700, so only
its own account reads them, unless the application sets `Env::shared_files`, which leaves the modes to the umask. In a
store that exists new files follow the mode of its `STORE` file, so a store whose `STORE` others can read stays readable
to them (`docs/api.md` Environment seams says how to make it private). On Windows new files take the access rules of
their directory.

SQL (`kvik-sql`) is for callers you trust: a statement cannot write, but it runs as long as it needs unless the
application sets `SqlOptions::deadline` or stops it through a `Cancel`.

## The backup bucket
The bucket is not trusted with the data, and is trusted to keep it.

- **Contents are encrypted and authenticated** under the application's key (`docs/format.md` A.17). Without the key an
  object cannot be read, and one that was altered, cut short or put under another key does not open: a restore refuses
  it, records the file as lost, or passes over a last-uploaded marker, and says so.
- **What stays visible** to whoever can list the bucket: the names of the objects, and so the store id, generations and
  record numbers; their sizes, times and count.
- **Freshness is not authenticated.** Each object proves that the store wrote it, not that it is the latest. A bucket
  put back to an earlier state is a whole and valid backup of that state, and a restore restores it. Only versioning
  or object lock on the bucket keeps the later objects. A restore reports the time of the last fact it restored
  (`RestoreReport::last_commit`, printed by `kvik restore`): compare it with the time you expect.
- **Credentials.** The engine never deletes an object. Give the store a credential that may list, read and create
  objects and may not delete them or change the bucket's settings, and keep a separate one for administration.
- **Other objects in the bucket.** kvik never overwrites or removes an object. One it did not write, under a key it
  uses or under another store id, can stop uploads, or have an attach or a restore refused. The reason is in the
  store's health or in the error, and the way out is to remove that object with the administration credential.

## Reporting a vulnerability
Please report suspected vulnerabilities privately through GitHub's private vulnerability reporting: open the
repository's **Security** tab and choose **Report a vulnerability**. Do not open a public issue.

Include what you found, how to reproduce it, and the impact you expect. We aim to acknowledge reports within seven
days.
