//! The command line (the query design's section 6; Q-1050, Q-1051).

use std::path::PathBuf;
use std::time::Duration;

use kvik::{Position, Timestamp, View};

use crate::Error;

/// Output format.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Format {
    /// Aligned columns.
    #[default]
    Table,
    /// Comma-separated values with a header line.
    Csv,
    /// One JSON object a line.
    Jsonl,
}

/// A command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    /// `kvik series [pattern…]`.
    Series,
    /// `kvik latest [pattern…] [--live]`.
    Latest {
        /// Then updates as they become durable.
        live: bool,
    },
    /// `kvik tail [pattern…] [--since <duration|t>] [--once]`.
    Tail {
        /// Facts committed after this; from the newest durable position when `None`.
        since: Option<Since>,
        /// Stop once the facts durable when the tail opened are sent.
        once: bool,
    },
    /// `kvik range <series> --from --to [--view v] [--limit n]`: facts, streamed.
    Range,
    /// `kvik at <series> <t> [--view v]`: the fact in force at `t`.
    At {
        /// The time asked about.
        t: Timestamp,
    },
    /// `kvik summary <series…> --from --to [--points n | --every d | --calendar day|month] [--agg a]`.
    Summary,
    /// `kvik sql <statement>` (feature `sql`): one SQL statement at one snapshot (`kvik-sql`).
    Sql,
    /// `kvik health`.
    Health,
    /// `kvik info`.
    Info,
    /// `kvik rebuild`: opens the store as its writer and recomputes the summary trees from the facts.
    Rebuild,
    /// `kvik verify [--quick] [--no-lease]`.
    Verify {
        /// Skip SHA-256 checksums and cross-file checks.
        quick: bool,
        /// Do not write a temporary lease under `leases/`.
        no_lease: bool,
    },
    /// `kvik record-lost <generation> <file_id> [--accept-unreadable] [--abandon-sources]`: as the store's writer,
    /// `Store::record_file_lost` (spec §8).
    RecordLost(kvik::RecordLost),
    /// `kvik restore --bucket <name> --key-file <path> [--region <name>] [--endpoint <url>] [--drill]`:
    /// `Store::restore` into the store directory (`docs/api.md` Restore, Q-10262).
    Restore {
        /// The bucket to restore from, a bare name or `s3://name`.
        bucket: String,
        /// The bucket's region, when given.
        region: Option<String>,
        /// The object store's endpoint, when given.
        endpoint: Option<String>,
        /// The file holding the backup key.
        key_file: PathBuf,
        /// A drill: read-only, claims and uploads nothing.
        drill: bool,
    },
    /// `kvik lost-check <generation> <file_id> [--abandon-sources]`: as a reader, `Reader::lost_check`;
    /// writes nothing outside `leases/` (Q-9341).
    LostCheck {
        /// The file asked about.
        file: kvik::CompactedFile,
        /// Preview the abandoning form.
        abandon_sources: bool,
    },
}

const NO_FILE: kvik::CompactedFile = kvik::CompactedFile {
    generation: 0,
    file_id: 0,
};

/// How `summary` divides its range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    /// Raw facts when few enough, else buckets of 1 minute, 15 minutes or a multiple of 15 minutes.
    Points(usize),
    /// Buckets of a fixed width, aligned to UTC.
    Every(Duration),
    /// Local days or months, each a calendar window.
    Calendar(Period),
}

/// A calendar period of `summary --calendar`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Period {
    /// Local days.
    Day,
    /// Local months.
    Month,
}

/// The points `summary` asks for when no shape is given.
pub const DEFAULT_POINTS: usize = 500;

/// The options of the static reads `range`, `at` and `summary`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Read {
    /// Start of the range, inclusive.
    pub from: Option<Timestamp>,
    /// End of the range, exclusive.
    pub to: Option<Timestamp>,
    /// The view of `range` and `at`.
    pub view: View,
    /// `range` stops after this many rows and says so.
    pub limit: Option<u64>,
    /// The shape of `summary`; [`Shape::Points`] of [`DEFAULT_POINTS`] when `None`.
    pub shape: Option<Shape>,
    /// The aggregate of `summary --calendar` by name; `avg` when `None`.
    pub agg: Option<String>,
}

/// Where `tail --since` starts: commit time at or after a time, or a duration before now (Q-10784).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Since {
    /// This long before the tail opens.
    Ago(Duration),
    /// An RFC 3339 time.
    At(Timestamp),
}

/// A parsed command line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Args {
    /// The command.
    pub command: Command,
    /// The store directory.
    pub store: PathBuf,
    /// Series name patterns: three `/`-separated segments, each a literal or `*`; none selects every series.
    pub patterns: Vec<String>,
    /// Output format.
    pub format: Format,
    /// The zone times are shown in; UTC when `None`.
    pub zone: Option<String>,
    /// How often a live command looks for new data (default 200 ms, at least 20 ms).
    pub interval: Duration,
    /// A live command stops after this long; it runs until stopped when `None`.
    pub run_for: Option<Duration>,
    /// Options of `range`, `at` and `summary`.
    pub read: Read,
    /// Reads the sealed log past the series directories however much there is (`--scan`; slow).
    pub scan: bool,
}

/// The usage text.
pub const USAGE: &str = "\
usage: kvik <command> --store <dir> [options] [pattern...]

commands:
  series [pattern...]          names, ids, kinds, units and latest times
  latest [pattern...] [--live] the live-state fact of each series, one cut; --live: then its updates
  tail [pattern...] [--since <duration|t>] [--once]
                               facts as they become durable, with resets, gaps and lag; --since: from the
                               facts committed at or after that time, or that long ago; --once: stop once they are sent
  range <series> --from <t> --to <t> [--view v] [--limit n]
                               facts with t in [from, to), streamed
  at <series> <t> [--view v]   the fact in force at t
  summary [pattern...] --from <t> --to <t> [--points n | --every <duration> | --calendar day|month] [--agg a]
                               buckets, or a calendar window a day or month, of each series
  sql <statement>              one SQL query at one cut, streamed (builds with the feature sql only)
  health                       losses, position, segments, leases, derived files, the writer's status
  info                         store descriptor, zone and tzdata, files by kind
  verify [--quick] [--no-lease] check every file against the format specification
  rebuild                      as the store's writer, recompute the summary trees from the facts
  record-lost <generation> <file_id> [--accept-unreadable] [--abandon-sources]
                               as the store's writer, record a damaged compacted file with no other source as lost
  lost-check <generation> <file_id> [--abandon-sources]
                               as a reader, preview what record-lost would do now; writes only its lease
  restore --bucket <name> --key-file <path> [--region <name>] [--endpoint <url>] [--drill]
                               restore a store from its bucket into the store directory; --drill: read-only;
                               credentials come from AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY and, for
                               temporary ones, AWS_SESSION_TOKEN

options:
  --store <dir>                the store directory (or KVIK_STORE)
  --format table|csv|jsonl     output format (default table)
  --zone <zone>                show times in this zone (default UTC)
  --interval <duration>        live commands: how often to look for new data (default 200ms)
  --for <duration>             live commands: stop after this long
  --from <t>, --to <t>         RFC 3339 times, such as 2026-01-01T00:00:00Z
  --view <view>                current (default), history, as-of:<generation:sequence> or as-of-time:<t>
  --limit <n>                  range: stop after n facts and say so
  --points <n>                 summary: at most n points (default 500)
  --every <duration>           summary: buckets of this width
  --calendar day|month         summary: one calendar window a local day or month (in --zone, else the site zone)
  --agg <aggregate>            summary --calendar: avg (default), sum, integral, min, max, count, increase, rate, last
  --scan                       read past the series directories, however much log that is (slow; for a
                               store whose writer is down)
  --quick                      verify: skip SHA-256 and cross-file checks
  --no-lease                   verify: make no writes (works on a read-only store)
  --accept-unreadable          record-lost: take a read-back that fails with an IO error as damage
  --abandon-sources            record-lost, lost-check: give up rows only local segments or kept inputs still hold
  --bucket <name>              restore: the bucket, as name or s3://name
  --region <name>              restore: its region (or AWS_REGION, AWS_DEFAULT_REGION)
  --endpoint <url>             restore: an S3-compatible service, https://host[:port]
                               (or AWS_ENDPOINT_URL_S3, AWS_ENDPOINT_URL; default: AWS in the region)
  --key-file <path>            restore: the backup key, 32 bytes or 64 hexadecimal digits
  --drill                      restore: a drill, read-only, claiming and uploading nothing
";

fn usage(what: impl Into<String>) -> Error {
    Error::Usage(what.into())
}

/// A duration such as `200ms`, `10s`, `10m` or `1h`.
pub fn duration(s: &str) -> Result<Duration, Error> {
    let at = s
        .find(|c: char| !c.is_ascii_digit())
        .ok_or_else(|| usage(format!("duration {s:?} needs a unit (ms, s, m, h)")))?;
    let (n, unit) = s.split_at(at);
    let n: u64 = n
        .parse()
        .map_err(|_| usage(format!("duration {s:?} is not a number")))?;
    let ms = match unit {
        "ms" => Some(n),
        "s" => n.checked_mul(1_000),
        "m" => n.checked_mul(60_000),
        "h" => n.checked_mul(3_600_000),
        _ => return Err(usage(format!("duration {s:?} has an unknown unit"))),
    };
    ms.map(Duration::from_millis)
        .ok_or_else(|| usage(format!("duration {s:?} is too long")))
}

/// An RFC 3339 time.
pub fn time(s: &str) -> Result<Timestamp, Error> {
    let t: jiff::Timestamp = s.parse().map_err(|e| usage(format!("time {s:?}: {e}")))?;
    i64::try_from(t.as_nanosecond())
        .map(Timestamp)
        .map_err(|_| usage(format!("time {s:?} is out of range")))
}

/// A view: `current`, `history`, `as-of:<generation:sequence>` or `as-of-time:<t>`.
pub fn view(s: &str) -> Result<View, Error> {
    if let Some(p) = s.strip_prefix("as-of:") {
        let bad = || usage(format!("view {s:?}: a position is generation:sequence"));
        let (g, q) = p.split_once(':').ok_or_else(bad)?;
        return Ok(View::AsOf(Position {
            generation: g.parse().map_err(|_| bad())?,
            sequence: q.parse().map_err(|_| bad())?,
        }));
    }
    if let Some(t) = s.strip_prefix("as-of-time:") {
        return Ok(View::AsOfTime(time(t)?));
    }
    match s {
        "current" => Ok(View::Current),
        "history" => Ok(View::History),
        _ => Err(usage(format!("unknown view {s:?}"))),
    }
}

fn count(name: &str, s: &str) -> Result<u64, Error> {
    s.parse()
        .map_err(|_| usage(format!("{name} {s:?} is not a whole number")))
}

fn filled(name: &str, s: String) -> Result<String, Error> {
    if s.is_empty() {
        return Err(usage(format!("{name} needs a value")));
    }
    Ok(s)
}

impl Args {
    /// Parses `args` (without the program name); `store` is the directory used when `--store` is not given.
    pub fn parse(args: &[String], store: Option<PathBuf>) -> Result<Args, Error> {
        let mut it = args.iter();
        let command = match it.next().map(String::as_str) {
            Some("series") => Command::Series,
            Some("latest") => Command::Latest { live: false },
            Some("tail") => Command::Tail {
                since: None,
                once: false,
            },
            Some("range") => Command::Range,
            Some("at") => Command::At { t: Timestamp(0) },
            Some("summary") => Command::Summary,
            Some("sql") => Command::Sql,
            Some("health") => Command::Health,
            Some("info") => Command::Info,
            Some("rebuild") => Command::Rebuild,
            Some("verify") => Command::Verify {
                quick: false,
                no_lease: false,
            },
            Some("record-lost") => Command::RecordLost(kvik::RecordLost {
                file: NO_FILE,
                accept_unreadable: false,
                abandon_sources: false,
            }),
            Some("restore") => Command::Restore {
                bucket: String::new(),
                region: None,
                endpoint: None,
                key_file: PathBuf::new(),
                drill: false,
            },
            Some("lost-check") => Command::LostCheck {
                file: NO_FILE,
                abandon_sources: false,
            },
            Some(other) => return Err(usage(format!("unknown command {other:?}"))),
            None => return Err(usage("no command")),
        };
        let mut a = Args {
            command,
            store: PathBuf::new(),
            patterns: Vec::new(),
            format: Format::Table,
            zone: None,
            interval: Duration::from_millis(200),
            run_for: None,
            read: Read {
                from: None,
                to: None,
                view: View::Current,
                limit: None,
                shape: None,
                agg: None,
            },
            scan: false,
        };
        let mut viewed = false;
        let mut shapes = 0;
        let mut store = store;
        while let Some(arg) = it.next() {
            let mut value = |name: &str| {
                it.next()
                    .cloned()
                    .ok_or_else(|| usage(format!("{name} needs a value")))
            };
            match arg.as_str() {
                "--store" => store = Some(PathBuf::from(value("--store")?)),
                "--format" => {
                    a.format = match value("--format")?.as_str() {
                        "table" => Format::Table,
                        "csv" => Format::Csv,
                        "jsonl" => Format::Jsonl,
                        other => return Err(usage(format!("unknown format {other:?}"))),
                    }
                }
                "--zone" => a.zone = Some(value("--zone")?),
                "--interval" => a.interval = duration(&value("--interval")?)?,
                "--for" => a.run_for = Some(duration(&value("--for")?)?),
                "--from" => a.read.from = Some(time(&value("--from")?)?),
                "--to" => a.read.to = Some(time(&value("--to")?)?),
                "--view" => {
                    a.read.view = view(&value("--view")?)?;
                    viewed = true;
                }
                "--limit" => a.read.limit = Some(count("--limit", &value("--limit")?)?),
                "--points" => {
                    let n = count("--points", &value("--points")?)?;
                    let n = usize::try_from(n)
                        .ok()
                        .filter(|n| *n > 0)
                        .ok_or_else(|| usage("--points must be at least 1"))?;
                    a.read.shape = Some(Shape::Points(n));
                    shapes += 1;
                }
                "--every" => {
                    let d = duration(&value("--every")?)?;
                    if d.is_zero() {
                        return Err(usage("--every must be longer than zero"));
                    }
                    a.read.shape = Some(Shape::Every(d));
                    shapes += 1;
                }
                "--calendar" => {
                    let p = match value("--calendar")?.as_str() {
                        "day" => Period::Day,
                        "month" => Period::Month,
                        other => return Err(usage(format!("unknown calendar period {other:?}"))),
                    };
                    a.read.shape = Some(Shape::Calendar(p));
                    shapes += 1;
                }
                "--agg" => {
                    let name = value("--agg")?;
                    aggregate(Some(&name))?;
                    a.read.agg = Some(name);
                }
                "--bucket" | "--region" | "--endpoint" | "--key-file" | "--drill" => {
                    let Command::Restore {
                        bucket,
                        region,
                        endpoint,
                        key_file,
                        drill,
                    } = &mut a.command
                    else {
                        return Err(usage(format!("{arg} is an option of restore")));
                    };
                    match arg.as_str() {
                        "--bucket" => *bucket = value("--bucket")?,
                        "--region" => *region = Some(filled("--region", value("--region")?)?),
                        "--endpoint" => {
                            *endpoint = Some(filled("--endpoint", value("--endpoint")?)?);
                        }
                        "--key-file" => *key_file = PathBuf::from(value("--key-file")?),
                        _ => *drill = true,
                    }
                }
                "--live" => match &mut a.command {
                    Command::Latest { live } => *live = true,
                    _ => return Err(usage("--live is an option of latest")),
                },
                "--scan" => match &a.command {
                    Command::Verify { .. } | Command::Rebuild | Command::RecordLost(_) => {
                        return Err(usage("--scan is an option of the commands that read"));
                    }
                    _ => a.scan = true,
                },
                "--quick" => match &mut a.command {
                    Command::Verify { quick, .. } => *quick = true,
                    _ => return Err(usage("--quick is an option of verify")),
                },
                "--no-lease" => match &mut a.command {
                    Command::Verify { no_lease, .. } => *no_lease = true,
                    _ => return Err(usage("--no-lease is an option of verify")),
                },
                "--accept-unreadable" => match &mut a.command {
                    Command::RecordLost(r) => r.accept_unreadable = true,
                    _ => return Err(usage("--accept-unreadable is an option of record-lost")),
                },
                "--abandon-sources" => match &mut a.command {
                    Command::RecordLost(r) => r.abandon_sources = true,
                    Command::LostCheck {
                        abandon_sources, ..
                    } => *abandon_sources = true,
                    _ => {
                        return Err(usage(
                            "--abandon-sources is an option of record-lost and lost-check",
                        ));
                    }
                },
                "--since" => {
                    let v = value("--since")?;
                    let at = match duration(&v) {
                        Ok(d) => Since::Ago(d),
                        Err(_) => Since::At(time(&v).map_err(|_| {
                            usage(format!(
                                "--since {v:?} is neither a duration nor an RFC 3339 time"
                            ))
                        })?),
                    };
                    match &mut a.command {
                        Command::Tail { since, .. } => *since = Some(at),
                        _ => return Err(usage("--since is an option of tail")),
                    }
                }
                "--once" => match &mut a.command {
                    Command::Tail { once, .. } => *once = true,
                    _ => return Err(usage("--once is an option of tail")),
                },
                s if s.starts_with("--") => {
                    // The value may be a secret.
                    let name = s.split('=').next().unwrap_or_default();
                    return Err(usage(format!("unknown option {name:?}")));
                }
                p => a.patterns.push(p.to_owned()),
            }
        }
        a.store =
            store.ok_or_else(|| usage("no store directory: give --store or set KVIK_STORE"))?;
        let live = matches!(
            a.command,
            Command::Tail { .. } | Command::Latest { live: true }
        );
        if !live && a.run_for.is_some() {
            return Err(usage("--for is an option of the live commands"));
        }
        if a.interval < Duration::from_millis(20) {
            return Err(usage("--interval must be at least 20ms"));
        }
        if matches!(
            a.command,
            Command::Health
                | Command::Info
                | Command::Verify { .. }
                | Command::Rebuild
                | Command::Restore { .. }
        ) && !a.patterns.is_empty()
        {
            return Err(usage(
                "health, info, verify, rebuild and restore take no pattern",
            ));
        }
        if let Command::Restore {
            bucket, key_file, ..
        } = &a.command
        {
            if bucket.is_empty() {
                return Err(usage("restore needs --bucket"));
            }
            if key_file.as_os_str().is_empty() {
                return Err(usage("restore needs --key-file"));
            }
        }
        a.check_read(viewed, shapes)?;
        Ok(a)
    }

    fn check_read(&mut self, viewed: bool, shapes: usize) -> Result<(), Error> {
        let r = &self.read;
        let ranged = matches!(self.command, Command::Range | Command::Summary);
        if !ranged && (r.from.is_some() || r.to.is_some()) {
            return Err(usage("--from and --to are options of range and summary"));
        }
        if viewed && !matches!(self.command, Command::Range | Command::At { .. }) {
            return Err(usage("--view is an option of range and at"));
        }
        if r.limit.is_some() && self.command != Command::Range {
            return Err(usage("--limit is an option of range"));
        }
        if shapes > 0 && self.command != Command::Summary {
            return Err(usage(
                "--points, --every and --calendar are options of summary",
            ));
        }
        if shapes > 1 {
            return Err(usage("give one of --points, --every and --calendar"));
        }
        if r.agg.is_some() && !matches!(r.shape, Some(Shape::Calendar(_))) {
            return Err(usage("--agg is an option of summary --calendar"));
        }
        if ranged {
            match (r.from, r.to) {
                (Some(f), Some(t)) if f < t => {}
                (Some(_), Some(_)) => return Err(usage("--from must be before --to")),
                _ => return Err(usage("range and summary need --from and --to")),
            }
        }
        match self.command {
            Command::Range if self.patterns.len() != 1 => Err(usage("range takes one series")),
            Command::Sql if self.patterns.len() != 1 => Err(usage("sql takes one statement")),
            Command::At { .. } => {
                let [_, t] = self.patterns.as_slice() else {
                    return Err(usage("at takes a series and a time"));
                };
                self.command = Command::At { t: time(t)? };
                self.patterns.truncate(1);
                Ok(())
            }
            Command::RecordLost(ref mut r) => {
                r.file = file(&self.patterns)?;
                self.patterns.clear();
                Ok(())
            }
            Command::LostCheck {
                file: ref mut f, ..
            } => {
                *f = file(&self.patterns)?;
                self.patterns.clear();
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

/// The `<generation> <file_id>` of `record-lost` and `lost-check`.
fn file(words: &[String]) -> Result<kvik::CompactedFile, Error> {
    let [g, f] = words else {
        return Err(usage(
            "record-lost and lost-check take a generation and a file id",
        ));
    };
    Ok(kvik::CompactedFile {
        generation: g
            .parse()
            .map_err(|_| usage(format!("generation {g:?} is not a whole number")))?,
        file_id: f
            .parse()
            .map_err(|_| usage(format!("file id {f:?} is not a whole number")))?,
    })
}

/// The aggregate of `summary --calendar` by name; `avg` when `None` (Q-8452: checked when parsed).
pub(crate) fn aggregate(name: Option<&str>) -> Result<kvik::Aggregate, crate::Error> {
    use kvik::Aggregate as A;
    Ok(match name.unwrap_or("avg") {
        "avg" => A::Avg,
        "sum" => A::Sum,
        "integral" => A::Integral,
        "min" => A::Min,
        "max" => A::Max,
        "count" => A::Count,
        "increase" => A::Increase,
        "rate" => A::Rate,
        "last" => A::Last,
        other => return Err(crate::Error::Usage(format!("unknown aggregate {other:?}"))),
    })
}
#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> Result<Args, Error> {
        let v: Vec<String> = s.split_whitespace().map(String::from).collect();
        Args::parse(&v, None)
    }

    #[test]
    fn record_lost_and_lost_check_take_the_file_and_each_flag_into_their_own_field() {
        let f = kvik::CompactedFile {
            generation: 1,
            file_id: 2,
        };
        let rec = |a, b| {
            Command::RecordLost(kvik::RecordLost {
                file: f,
                accept_unreadable: a,
                abandon_sources: b,
            })
        };
        for (line, want) in [
            ("record-lost 1 2", rec(false, false)),
            ("record-lost 1 2 --accept-unreadable", rec(true, false)),
            ("record-lost 1 2 --abandon-sources", rec(false, true)),
            (
                "lost-check 1 2",
                Command::LostCheck {
                    file: f,
                    abandon_sources: false,
                },
            ),
            (
                "lost-check 1 2 --abandon-sources",
                Command::LostCheck {
                    file: f,
                    abandon_sources: true,
                },
            ),
        ] {
            let a = parse(&format!("{line} --store s")).unwrap();
            assert_eq!((a.command, a.patterns.len()), (want, 0), "{line}");
        }
    }

    #[test]
    fn scan_is_off_unless_given_and_on_with_the_flag() {
        assert!(!parse("series --store s").unwrap().scan);
        assert!(parse("series --store s --scan").unwrap().scan);
        for cmd in ["verify", "rebuild"] {
            assert!(parse(&format!("{cmd} --store s --scan")).is_err(), "{cmd}");
        }
    }

    #[test]
    fn durations_take_a_unit_and_refuse_an_overflow() {
        assert_eq!(duration("200ms").unwrap(), Duration::from_millis(200));
        assert_eq!(duration("10m").unwrap(), Duration::from_secs(600));
        assert_eq!(duration("1h").unwrap(), Duration::from_secs(3_600));
        for bad in ["10", "ms", "5d", "99999999999999999999h"] {
            assert!(duration(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_command_line_parses_its_options_and_patterns() {
        let a =
            parse("latest --store s --live --format csv a/*/c --interval 50ms --for 2s").unwrap();
        assert_eq!(a.command, Command::Latest { live: true });
        assert_eq!(a.patterns, ["a/*/c"]);
        assert_eq!(a.format, Format::Csv);
        assert_eq!(a.interval, Duration::from_millis(50));
        assert_eq!(a.run_for, Some(Duration::from_secs(2)));
        let k = Args::parse(&["info".into()], Some("k".into())).unwrap();
        assert_eq!(k.store, PathBuf::from("k"));
        let v = parse("verify --store s --quick --no-lease --format jsonl").unwrap();
        assert_eq!(
            v.command,
            Command::Verify {
                quick: true,
                no_lease: true,
            }
        );
        assert_eq!(v.format, Format::Jsonl);
    }

    #[test]
    fn options_out_of_place_are_refused() {
        for bad in [
            "series",
            "series --store s --live",
            "health --store s x/y/z",
            "verify --store s x/y/z",
            "series --store s --quick",
            "info --store s --no-lease",
            "series --store s --for 1s",
            "tail --store s --since",
            "tail --store s --since soon",
            "latest --store s --since 10m",
            "latest --store s --live --once",
            "range --store s a/b/c --from 2026-01-01T00:00:00Z --to 2026-01-01T00:00:00Z",
            "summary --store s a/b/c --from 2026-01-01T00:00:00Z --to 2026-01-02T00:00:00Z --calendar day --agg frob",
            "tail --store s --interval 10ms",
            "latest --store s --format xml",
            "frob --store s",
            "range --store s a/b/c --from 2026-01-01T00:00:00Z",
            "range --store s a/b/c b/c/d --from 2026-01-01T00:00:00Z --to 2026-01-02T00:00:00Z",
            "range --store s a/b/c --from 2026-01-02T00:00:00Z --to 2026-01-01T00:00:00Z",
            "range --store s a/b/c --from 2026-01-01 --to 2026-01-02T00:00:00Z",
            "range --store s a/b/c --from 2026-01-01T00:00:00Z --to 2026-01-02T00:00:00Z --points 5",
            "range --store s a/b/c --from 2026-01-01T00:00:00Z --to 2026-01-02T00:00:00Z --live",
            "range --store s a/b/c --from 2026-01-01T00:00:00Z --to 2026-01-02T00:00:00Z --view as-of:1",
            "at --store s a/b/c",
            "at --store s a/b/c 2026-01-01T00:00:00Z --limit 3",
            "at --store s a/b/c 2026-01-01T00:00:00Z --from 2026-01-01T00:00:00Z",
            "summary --store s a/b/c --from 2026-01-01T00:00:00Z --to 2026-01-02T00:00:00Z --view history",
            "summary --store s a/b/c --from 2026-01-01T00:00:00Z --to 2026-01-02T00:00:00Z --points 5 --every 1m",
            "summary --store s a/b/c --from 2026-01-01T00:00:00Z --to 2026-01-02T00:00:00Z --points 0",
            "summary --store s a/b/c --from 2026-01-01T00:00:00Z --to 2026-01-02T00:00:00Z --every 0s",
            "summary --store s a/b/c --from 2026-01-01T00:00:00Z --to 2026-01-02T00:00:00Z --agg sum",
            "summary --store s a/b/c --from 2026-01-01T00:00:00Z --to 2026-01-02T00:00:00Z --calendar week",
            "series --store s --from 2026-01-01T00:00:00Z",
        ] {
            assert!(matches!(parse(bad), Err(Error::Usage(_))), "{bad}");
        }
    }

    #[test]
    fn tail_since_takes_a_duration_or_a_time_and_once_a_flag() {
        let tail = |a: Args| match a.command {
            Command::Tail { since, once } => (since, once),
            other => panic!("{other:?}"),
        };
        assert_eq!(
            tail(parse("tail --store s --since 10m").unwrap()),
            (Some(Since::Ago(Duration::from_secs(600))), false)
        );
        assert_eq!(
            tail(parse("tail --store s --once --since 2026-01-01T00:00:00Z").unwrap()),
            (Some(Since::At(time("2026-01-01T00:00:00Z").unwrap())), true)
        );
        assert_eq!(tail(parse("tail --store s").unwrap()), (None, false));
    }

    #[test]
    fn an_empty_range_is_refused_as_from_not_before_to() {
        let Err(Error::Usage(m)) =
            parse("range --store s a/b/c --from 2026-01-01T00:00:00Z --to 2026-01-01T00:00:00Z")
        else {
            panic!();
        };
        assert_eq!(m, "--from must be before --to");
    }

    #[test]
    fn range_at_and_summary_parse_their_times_views_and_shapes() {
        let r = parse(
            "range --store s a/b/c --from 2026-01-01T00:00:00Z --to 2026-01-01T00:00:01Z --view history --limit 7",
        )
        .unwrap();
        assert_eq!(r.command, Command::Range);
        assert_eq!(r.read.from, Some(Timestamp(1_767_225_600_000_000_000)));
        assert_eq!(r.read.to, Some(Timestamp(1_767_225_601_000_000_000)));
        assert_eq!(r.read.view, View::History);
        assert_eq!(r.read.limit, Some(7));
        let a = parse("at --store s a/b/c 2026-01-01T00:00:00Z --view as-of:3:9").unwrap();
        assert_eq!(
            a.command,
            Command::At {
                t: Timestamp(1_767_225_600_000_000_000)
            }
        );
        assert_eq!(a.patterns, ["a/b/c"]);
        assert_eq!(
            a.read.view,
            View::AsOf(Position {
                generation: 3,
                sequence: 9
            })
        );
        let s = parse(
            "summary --store s a/*/c x/y/z --from 2026-01-01T00:00:00Z --to 2026-02-01T00:00:00Z --calendar month --agg max",
        )
        .unwrap();
        assert_eq!(s.read.shape, Some(Shape::Calendar(Period::Month)));
        assert_eq!(s.read.agg.as_deref(), Some("max"));
        assert_eq!(s.patterns.len(), 2);
        assert_eq!(view("current").unwrap(), View::Current);
        assert_eq!(view("history").unwrap(), View::History);
        assert_eq!(
            view("as-of-time:2026-01-01T00:00:00Z").unwrap(),
            View::AsOfTime(Timestamp(1_767_225_600_000_000_000))
        );
    }

    #[test]
    fn an_unknown_option_is_named_without_its_value() {
        let e = parse("restore --secret-access-key=hush-hush").unwrap_err();
        assert_eq!(e.to_string(), "unknown option \"--secret-access-key\"");
        assert_eq!(e.exit_code(), 2);
    }

    #[test]
    fn region_and_endpoint_are_options_of_restore_alone_and_not_empty() {
        let restore = "restore --store s --bucket b --key-file k";
        let a = parse(&format!("{restore} --region r --endpoint https://o.test")).unwrap();
        let Command::Restore {
            region, endpoint, ..
        } = a.command
        else {
            panic!("not a restore");
        };
        assert_eq!(region.as_deref(), Some("r"));
        assert_eq!(endpoint.as_deref(), Some("https://o.test"));
        for option in ["--region", "--endpoint"] {
            let e = parse(&format!("health --store s {option} x")).unwrap_err();
            assert!(e.to_string().contains("option of restore"), "{e}");
            assert_eq!(e.exit_code(), 2);
            let mut empty: Vec<String> = restore.split(' ').map(String::from).collect();
            empty.extend([option.to_owned(), String::new()]);
            let e = Args::parse(&empty, None).unwrap_err();
            assert_eq!(e.to_string(), format!("{option} needs a value"));
            assert_eq!(e.exit_code(), 2);
        }
    }
}
