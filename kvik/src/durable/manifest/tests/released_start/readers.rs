//! Readers against a released prefix, each against the executor (reader cuts 3.5, RC-14, RC-17, RC-18).

use super::executor::{appender, compacted, everything, later, present, releaser, step};
use super::*;
use crate::durable::read::view::View;
use crate::durable::reader::DurableReader;
use crate::durable::release_executor::Did;
use crate::error::QueryError;
use kvik_log::reader::{
    LogReader, ReaderConfig as LogReaderConfig, ReaderError, Wanted, WantedAt, Within,
};

fn log_reader(r: &Rig, id: u8) -> LogReader {
    LogReader::open(LogReaderConfig::new(
        &r.dir,
        r.config.env.fs.clone(),
        Arc::new(kvik_log::writer::SystemClock::default()),
        r.config.env.boot.current(),
        [id; 16],
    ))
    .unwrap()
}

/// Steps the executor until it rests.
fn release_all(r: &Rig) -> Vec<Did> {
    let (mut a, mut rel, at) = (appender(r), releaser(), later(r));
    let mut out = Vec::new();
    for _ in 0..10_000 {
        let d = step(&mut rel, &mut a, r, &at, &BTreeSet::new()).unwrap();
        match d {
            Did::Read => {}
            Did::Nothing | Did::Held(_) => {
                out.push(d);
                return out;
            }
            d => out.push(d),
        }
    }
    panic!("no end: {out:?}")
}

#[test]
fn a_released_segment_met_by_the_tailing_pass_is_released_and_reaches_no_latch() {
    let (r, _, descs, _) = compacted("rc18-tailing");
    let mut log = log_reader(&r, 0x18);
    let (u, more) = log.refresh_some(1).unwrap();
    assert!(more && !u.events.is_empty());
    // Stopped past its lease's hour: the lease no longer holds the unlink.
    r.fs.remove_file(log.lease_path()).unwrap();
    let did = release_all(&r);
    assert!(!present(&r, &descs[0]), "{did:?}");
    let got = log.refresh();
    assert!(
        matches!(got, Err(ReaderError::Released { file_id, .. }) if file_id == descs[0].file_id),
        "{got:?}"
    );
}

fn drop_leases(r: &Rig) {
    let leases = r.dir.join(kvik_log::store::LEASES_DIR);
    for e in r.fs.read_dir(&leases).unwrap() {
        r.fs.remove_file(&leases.join(&e.name)).unwrap();
    }
}

#[test]
fn a_stalled_cut_whose_segment_was_released_ends_with_cut_expired_and_reports_no_loss() {
    let (r, w, id) = sealed_store("rc18-stalled-cut", 3);
    let names = sealed_names(&r);
    let descs: Vec<_> = names.iter().map(|n| describe(&r, w.store_id, n)).collect();
    // The lowest segment's facts: positions 1 to 3, event times 0 and 1.
    let wanted: Vec<_> = (1..=3)
        .flat_map(|sequence| {
            [0, 1].map(|t| kvik_log::reader::WantedAt {
                series_id: id.0,
                t,
                position: kvik_log::writer::Position {
                    generation: 0,
                    sequence,
                },
            })
        })
        .collect();
    let store_id = kvik_log::store::read_descriptor(&r.fs, &r.dir)
        .unwrap()
        .store_id;
    let hour = Duration::from_secs(3_600);
    let reader = DurableReader::open(&r.dir, &r.config.env, hour, hour).unwrap();
    reader.refresh().unwrap();
    // Older than the compaction, so it reads the log for the positions the release takes.
    let cut = reader.snapshot().unwrap();
    let before = reader.lookup_at(&cut, &wanted).unwrap();
    assert!(!before.is_empty());
    compact_and_release(&r, &w, 2, false);
    w.shutdown().unwrap();
    drop(w);
    let compacted = durable_reader(&r);
    compacted.refresh().unwrap();
    let served = compacted.snapshot().unwrap();
    // Stopped past its lease's hour: the lease no longer holds the unlink.
    drop_leases(&r);
    let did = release_all(&r);
    assert!(!present(&r, &descs[0]), "{did:?}");
    let got = reader.lookup_at(&cut, &wanted);
    assert!(matches!(got, Err(QueryError::CutExpired)), "{got:?}");
    // The prefix's last position, the second segment's only one: still in the prefix.
    let last = [kvik_log::reader::WantedAt {
        series_id: id.0,
        t: 0,
        position: kvik_log::writer::Position {
            generation: 0,
            sequence: 4,
        },
    }];
    let got = reader.lookup_at(&cut, &last);
    assert!(matches!(got, Err(QueryError::CutExpired)), "{got:?}");
    // Q-12874: a cut that knows the compacted files reads these positions from them.
    assert_eq!(compacted.lookup_at(&served, &wanted).unwrap(), before);
    reader.find_losses().unwrap();
    assert_eq!(lost_count(&r, &store_id), 0);
}

fn durable_reader(r: &Rig) -> DurableReader {
    let hour = Duration::from_secs(3_600);
    DurableReader::open(&r.dir, &r.config.env, hour, hour).unwrap()
}

#[test]
fn a_cut_older_than_the_residence_record_holds_the_unlink() {
    let (r, _, descs, _) = compacted("rc14-cut-holds");
    let reader = durable_reader(&r);
    reader.refresh().unwrap();
    let _cut = reader.snapshot().unwrap();
    let did = release_all(&r);
    assert!(matches!(did.last(), Some(Did::Held(_))), "{did:?}");
    assert!(present(&r, &descs[0]) && present(&r, &descs[1]), "{did:?}");
}

#[test]
fn a_reader_whose_position_is_in_a_released_prefix_gets_released_not_a_gap() {
    let (r, _, descs, _) = compacted("rc14-position-in-prefix");
    let store_id = kvik_log::store::read_descriptor(&r.fs, &r.dir)
        .unwrap()
        .store_id;
    let mut log = log_reader(&r, 0x14);
    log.refresh_some(1).unwrap();
    drop_leases(&r);
    release_all(&r);
    assert!(!present(&r, &descs[0]));
    let got = log.refresh();
    assert!(matches!(got, Err(ReaderError::Released { .. })), "{got:?}");
    log.restart();
    let u = log.refresh().unwrap();
    assert!(
        !u.events
            .iter()
            .any(|e| matches!(e, kvik_log::reader::ReadEvent::Corruption { .. }))
    );
    assert_eq!(lost_count(&r, &store_id), 0);
}

#[test]
fn every_reader_kind_reads_the_same_rows_across_a_release() {
    let (r, id, descs, before) = compacted("rc14-every-kind");
    let durable = durable_reader(&r);
    durable.refresh().unwrap();
    let mut log = log_reader(&r, 0x15);
    let read_before = log.refresh().unwrap().events.len();
    drop(log);
    drop(durable);
    release_all(&r);
    assert!(!present(&r, &descs[0]) && !present(&r, &descs[1]));
    assert_eq!(everything(&r, id), before);
    let durable = durable_reader(&r);
    durable.refresh().unwrap();
    durable.find_losses().unwrap();
    let mut log = log_reader(&r, 0x16);
    let u = log.refresh().unwrap();
    assert!(
        !u.events
            .iter()
            .any(|e| matches!(e, kvik_log::reader::ReadEvent::Corruption { .. }))
    );
    assert!(u.events.len() < read_before && !u.events.is_empty());
}

/// Every read a view answers from the log, each `true` if it was answered; none but `CutExpired` may end one. An
/// answer holds the lowest segment's facts, or its last position.
fn answers(reader: &DurableReader, v: &View, id: SeriesId, low: &FileDescription) -> [bool; 6] {
    let (first, last) = low.range.unwrap();
    let position = kvik_log::writer::Position {
        generation: first.0,
        sequence: last.1,
    };
    let all = [Wanted {
        series_id: id.0,
        from: i64::MIN,
        to: i64::MAX,
    }];
    let end = |e| match e {
        QueryError::CutExpired => false,
        e => panic!("{e:?}"),
    };
    let holds = |got: Result<Vec<kvik_log::reader::FoundFact>, QueryError>| match got {
        Ok(facts) => {
            assert!(facts.iter().any(|f| f.position <= position), "{facts:?}");
            true
        }
        Err(e) => end(e),
    };
    let within = Within::default();
    let at = crate::durable::reader::facts::at_view(reader, v, id, Timestamp(0), view());
    let key = [0, 1].map(|t| WantedAt {
        series_id: id.0,
        t,
        position,
    });
    [
        holds(reader.lookup(v, &all)),
        holds(
            reader
                .lookup_within(v, &all, within)
                .map(|(f, _)| f.unwrap()),
        ),
        holds(reader.log_within(v, &all, within).map(|(f, _)| f.unwrap())),
        at.map_or_else(end, |f| {
            assert_eq!(f.unwrap().t, Timestamp(0));
            true
        }),
        reader.lookup_at(v, &key).map_or_else(end, |f| {
            assert!(!f.is_empty());
            true
        }),
        // Before anything was committed: in what was released, for all the kept log says.
        reader.position_at(v, 0).map_or_else(end, |p| {
            assert_eq!(p, kvik_log::writer::Position::default());
            true
        }),
    ]
}

fn view() -> crate::read::View {
    crate::read::View::Current
}

/// A view taken before its segments were compacted, whose lease went; `newer` views then meet the release first, on
/// the same lookups' reader; `built`: that reader held its summary before the release.
fn old_view(name: &str, built: bool, newer: bool) {
    let (r, w, id) = sealed_store(name, 3);
    let reader = durable_reader(&r);
    let old = reader.snapshot().unwrap();
    let low = describe(&r, w.store_id, &sealed_names(&r)[0]);
    if built {
        assert_eq!(answers(&reader, &old, id, &low), [true; 6]);
    }
    let gone = compact_and_release(&r, &w, 2, true);
    unlink(&r, &gone);
    if newer {
        let v = reader.snapshot().unwrap();
        assert!(v.cut().epoch > old.cut().epoch);
        let all = [Wanted {
            series_id: id.0,
            from: i64::MIN,
            to: i64::MAX,
        }];
        assert!(reader.lookup(&v, &all).unwrap().len() >= 6);
        assert_eq!(
            reader.position_at(&v, 0).unwrap(),
            kvik_log::writer::Position::default()
        );
    }
    for _ in 0..2 {
        assert_eq!(answers(&reader, &old, id, &low), [false; 6]);
    }
    w.shutdown().unwrap();
}

/// Q-12937: not even once a later lookup has let the released segments go, and whatever the reader knew of them.
#[test]
fn a_view_older_than_a_release_expires_and_is_never_answered_without_the_released_segments() {
    old_view("old-view", true, false);
    old_view("old-view-after-a-newer", true, true);
    old_view("old-view-first-lookup", false, false);
    old_view("old-view-first-lookup-after-a-newer", false, true);
}

/// A reader meets a segment named released before it had it in its summary: a view that knows of the release is
/// answered by one lookup more, and by one alone from then on (Q-12837).
#[test]
fn a_released_prefix_leaves_the_spans_and_the_caller_looks_up_again() {
    let all = |id: SeriesId| {
        [Wanted {
            series_id: id.0,
            from: i64::MIN,
            to: i64::MAX,
        }]
    };
    type Reads = fn(&DurableReader, &View, &[Wanted]) -> usize;
    let reads: [Reads; 4] = [
        |r, v, all| r.lookup(v, all).unwrap().len(),
        |r, v, all| {
            let got = r.lookup_within(v, all, Within::default()).unwrap().0;
            got.unwrap().len()
        },
        // The log alone: what is above the release.
        |r, v, all| {
            let got = r.log_within(v, all, Within::default()).unwrap().0;
            got.unwrap().len() + 3
        },
        |r, v, _| {
            let at = r.position_at(v, i64::MAX).unwrap();
            assert_eq!(at, v.cut().durable);
            8
        },
    ];
    for (k, read) in reads.into_iter().enumerate() {
        let (r, w, id) = sealed_store(&format!("looks-up-again-{k}"), 1);
        let reader = durable_reader(&r);
        let v = reader.snapshot().unwrap();
        assert_eq!(reader.lookup(&v, &all(id)).unwrap().len(), 2);
        drop(v);
        for k in 1..4 {
            seal_one(&r, &w, id, k);
        }
        let gone = compact_and_release(&r, &w, 2, true);
        unlink(&r, &gone);
        let v = reader.snapshot().unwrap();
        let mut taken = [2, 1].map(|most| {
            let before = reader.lookups();
            let facts = read(&reader, &v, &all(id));
            (facts, reader.lookups() - before, most)
        });
        taken.sort_unstable();
        assert_eq!(taken, [(8, 1, 1), (8, 2, 2)], "read {k}");
        w.shutdown().unwrap();
    }
}
