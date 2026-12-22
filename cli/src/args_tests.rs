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
    let a = parse("latest --store s --live --format csv a/*/c --interval 50ms --for 2s").unwrap();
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
    for (line, want) in [
        ("series --frob", "unknown option \"--frob\""),
        (
            "restore --endpoint=https://hush-hush",
            "option \"--endpoint\" is written with \"=\": give an option's value as the next word",
        ),
        (
            "restore --secret-access-key=hush=hush",
            "option \"--secret-access-key\" is written with \"=\": give an option's value as the next word",
        ),
    ] {
        let e = parse(line).unwrap_err();
        assert_eq!(e.to_string(), want);
        assert_eq!(e.exit_code(), 2);
    }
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

#[test]
fn an_option_without_its_value_never_takes_the_next_option_or_an_empty_word() {
    let read = "a/b/c --from 2026-01-01T00:00:00Z --to 2026-01-02T00:00:00Z";
    let restore = "restore --store s --bucket b --key-file k --region r";
    for (line, options) in [
        (
            restore.to_owned(),
            &[
                "--store",
                "--bucket",
                "--region",
                "--endpoint",
                "--key-file",
            ][..],
        ),
        (
            "tail --store s".to_owned(),
            &["--since", "--interval", "--for", "--zone", "--format"],
        ),
        (
            format!("range --store s {read}"),
            &["--from", "--to", "--view", "--limit"],
        ),
        (
            format!("summary --store s {read}"),
            &["--points", "--every", "--calendar", "--agg"],
        ),
    ] {
        for option in options {
            for value in [Some("--drill"), Some("--"), Some(""), None] {
                let mut words: Vec<String> = line.split(' ').map(String::from).collect();
                words.push((*option).to_owned());
                words.extend(value.map(String::from));
                let e = Args::parse(&words, None).unwrap_err();
                assert_eq!(
                    e.to_string(),
                    format!("{option} needs a value"),
                    "{value:?}"
                );
                assert_eq!(e.exit_code(), 2);
            }
        }
    }
}

#[test]
fn a_store_directory_that_starts_with_dashes_is_given_as_a_path() {
    let a = parse("info --store ./--drill").unwrap();
    assert_eq!(a.store, PathBuf::from("./--drill"));
}

#[test]
fn store_id_is_an_option_of_restore_alone_and_takes_32_hexadecimal_digits() {
    let restore = "restore --store s --bucket b --key-file k";
    let given = |args: &str| match parse(args).unwrap().command {
        Command::Restore { store_id, .. } => store_id,
        other => panic!("{other:?}"),
    };
    assert_eq!(given(restore), None);
    let mut id = [0xab; 16];
    id[0] = 0x01;
    let digits = format!("01{}", "aB".repeat(15));
    assert_eq!(given(&format!("{restore} --store-id {digits}")), Some(id));
    let long = format!("{digits}00");
    let odd = format!("+1{}", "ab".repeat(15));
    for bad in ["x", &digits[..30], &long, &odd] {
        let e = parse(&format!("{restore} --store-id {bad}")).unwrap_err();
        assert_eq!(e.to_string(), "--store-id takes 32 hexadecimal digits");
        assert_eq!(e.exit_code(), 2);
    }
    let e = parse(&format!("health --store s --store-id {digits}")).unwrap_err();
    assert_eq!(e.to_string(), "--store-id is an option of restore");
}
