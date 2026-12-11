# kvik-cli

`kvik`, the read-only command-line tool for a kvik store directory. It opens a reader, never the store: in the
store directory it writes only its lease under `leases/`, released when it ends. Without write access to `leases/`
it refuses with the reason (spec §7 Readers).

```text
kvik series  --store <dir> [pattern...]
kvik latest  --store <dir> [pattern...] [--live] [--for 10s]
kvik tail    --store <dir> [pattern...] [--interval 200ms] [--for 10s]
kvik health  --store <dir>
kvik info    --store <dir>
kvik verify  --store <dir> [--quick] [--no-lease]
```

Every command takes `--format table|csv|jsonl` and `--zone <zone>` (times are UTC otherwise); `KVIK_STORE` stands
in for `--store`. A pattern has three `/`-separated segments, each a literal or `*`. A tail opens at the newest
durable position; a tail from a time waits for the as-of time of roadmap 9.0f. `verify` checks every file against the
format specification (exit `0` clean, `1` warnings only, `2` errors, including a verify that cannot list the store or
write its lease, which reports that as an error row); `--quick` skips SHA-256 and cross-file checks,
and `--no-lease` makes no writes so it works on a read-only store.

`--format jsonl` writes one JSON object per row, keyed by the column names below; an empty cell is `null`, a number
is a JSON number, and a non-finite `f64` is the string `"NaN"`, `"Infinity"` or `"-Infinity"` (csv and table write
`NaN`, `inf` and `-inf`). A decimal value is a number written exactly at its scale.

- `series`: `id`, `name`, `kind`, `unit`, `latest_t`, `facts`, `names`, `retired_at`.
- `latest`: `id`, `name`, `state` (`value`, `none` or `unknown`), `t`, `value`, `quality`, `stale`, `position`.
- `latest --live`: `cut`, `event` (`opened`, `updated`, `joined`, …), then the `latest` columns.
- `tail`: `cut`, `event`, `position`, `id`, `name`, `t`, `value`, `quality`.
- `health` and `info`: `section`, `item`, `value`. In `health`, a status file older than twice its interval, or with interval 0, shows `unknown (stale)` for level and pressure and keeps its age; a level the reader does not know shows `other` (format A.18).

## Exit status

- `0`: done, including a reader that stopped reading (`kvik latest | head`).
- `1`: any other failure; the reason is on stderr. For `verify`: warnings only.
- `2`: the command line or a query field is invalid; the usage or the field is on stderr. For `verify`: errors found.
- `75`: the read's cut expired because the store is starting or was reset: "run the command again". Nothing was
  returned, and running it again is safe.
