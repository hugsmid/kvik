# The first upload of a large store (Q-12793)

`kvik/tests/backup_attach_measure.rs`: `attach_backup` on a store of many sealed segments and no backup yet, from the
call to rest. The upload thread works out its queue from the whole catalogue at every step and reads the whole
manifest whenever a record was added (Q-10345), so the claim under test is that a first upload is quadratic in files.
**Container figures** (4 cores, shared virtual machine, Linux), release build, one run a size.

Setup: real files, the system clock, one series, four readings a call. The store is built with compaction off and a 1
ms seal interval, shut down, opened with compaction on (default `run_bytes`), `log.release_after` unset and the scrub
off, and settled before the attach, so the figures are the upload's. The page cache is dropped just before the attach;
the store's own state is warm. The bucket is the S3 sink's in-memory one, in the same process. Rest is `queued_files`
0, `queued_records` at most 1 and `backed_up_through` at or past the last sealed position, unchanged for 12 s; the
times are to the start of those 12 s.

| Sealed segments | Compacted files | Wall s | CPU s | of it upload thread s | sink threads s | attach call ms | resident before / peak MiB | MB uploaded | objects | put | head | get | list |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 201 | 4 | 0.4 | 0.32 | 0.14 | 0.16 | 3 | 24 / 26 | 0.2 | 653 | 655 | 2,002 | 1 | 3 |
| 1,001 | 2 | 3.2 | 2.55 | 1.68 | 0.83 | 2 | 25 / 33 | 0.8 | 3,039 | 3,041 | 9,156 | 1 | 3 |
| 2,501 | 9 | 16.6 | 14.14 | 11.59 | 2.47 | 3 | 32 / 50 | 2.0 | 7,600 | 7,602 | 22,859 | 1 | 3 |
| 5,001 | 6 | 79.9 | 74.27 | 67.90 | 5.91 | 5 | 34 / 69 | 4.1 | 15,063 | 15,064 | 45,231 | 1 | 3 |
| 10,001 | 11 | 373.5 | 357.18 | 342.83 | 12.57 | 5 | 61 / 127 | 8.1 | 30,104 | 30,105 | 90,367 | 1 | 3 |

CPU is user and system time of the whole process, the bucket and the polling every 50 ms included (1.5 s at 10,001);
the thread columns run on through the 12 s. Compacted files are extra queue entries. "MB uploaded" is
`uploaded_bytes`, the files; records and markers are the other objects. Peak memory holds the bucket's objects (13 MB
at 10,001).

Measured:

- **10,001 segments reach rest in 6.2 minutes, on 6.0 minutes of CPU**, within the hour set as the bar for 1.0.
  Verdict: accept it for 1.0 (Q-12793, provisional).
- The growth is at least quadratic: from 5,001 to 10,001 segments the upload thread's CPU grows 5.0 times, from 2,501
  to 5,001 5.9 times. The sink's grows with the files.
- The cost of a file falls as the queue empties: at 10,001, 517 files went up in the first 30 s and about 1,200 in
  each 30 s near the end. The last 40 s send records alone.
- Each file is about three objects (the file, its record, a marker) and nine `HEAD` requests, on a bucket with no
  fault.
- The attach call itself is 2 to 5 ms at every size; no retries.
- Every sealed segment had its object in the bucket and `backed_up_through` covered the last sealed position: the test
  asserts both.

Inferred, not run:

- At the growth of the last doubling the hour of CPU is reached near 27,000 segments: about three months of seals at
  the default 300 s, on a store that kept its log and had no backup. A store attached from its first day never has
  such a queue.
- The segments here are about 800 bytes. Larger ones add encryption, hashing and transfer in proportion to their
  bytes, on top of these figures.

Found beside it: `Store::settle` over the same backlog is quadratic or worse, and took far longer than the upload
(Q-12794). Its time, less the 5 s of quiet the test waits for:

| Sealed segments | 201 | 1,001 | 2,501 | 5,001 | 10,001 |
|---|---:|---:|---:|---:|---:|
| Settle s | 0.1 | 0.7 | 78 | 249 | 1,711 |

One thread was busy throughout. The last figure includes a few seconds of stack sampling.

Not run: a real bucket (a request's latency times some 120,000 requests would lead the wall time there), segments of a
real store's size, repeated runs, a cold start of the process at the attach, a reference machine, any platform but
Linux.

## Repeating it

```sh
KVIK_ATTACH_SEGMENTS=10000 KVIK_ATTACH_BEFORE='sync; echo 3 > /proc/sys/vm/drop_caches' \
    cargo test --release --locked -p kvik --test backup_attach_measure -- --ignored --nocapture > attach.txt
```

About 40 minutes at 10,000, most of it the settle; 20 s at 200. Dropping the page cache needs root; without
`KVIK_ATTACH_BEFORE` the cache is warm. Progress lines are printed as it goes, so a run cut short still shows how far
it came. The store is built in the temporary directory and removed.
