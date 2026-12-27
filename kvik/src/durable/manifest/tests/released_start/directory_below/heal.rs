//! A series directory of a build from before `complete` (`format.md` A.18 Released log, Q-13619), and the last arrival
//! of a released fact that may have been outranked (Q-13823).

use kvik_log::directory::Frame;

use super::super::executor_loss::compact;
use super::*;
use crate::durable::keys::chunks::ChunkFacts;

const T: i64 = NOW - 1_000 * HOUR_NS;

fn store_id(r: &Rig) -> [u8; 16] {
    kvik_log::store::read_descriptor(&r.fs, &r.dir)
        .unwrap()
        .store_id
}

fn newest(r: &Rig) -> (Frame, SeriesDirectory) {
    let id = store_id(r);
    kvik_log::directory::read_latest(&r.fs, &r.dir, Family::Series, |b| {
        SeriesDirectory::decode(b, &id)
    })
    .unwrap()
    .expect("a series directory")
}

/// Puts `d` in the place of every series directory there is.
fn replace(r: &Rig, (frame, d): (Frame, &SeriesDirectory)) {
    drop_directory(r);
    let bytes = d.encode(frame, store_id(r)).unwrap();
    kvik_log::directory::write_file(&r.fs, &r.dir, Family::Series, frame.file_id, &bytes).unwrap();
}

/// The newest directory as an earlier build writes it after a start from the log: without the entries of `lacks`.
fn as_an_earlier_build(r: &Rig, lacks: &[SeriesId]) {
    let (frame, mut d) = newest(r);
    d.complete = false;
    d.entries
        .retain(|e| !lacks.iter().any(|id| id.0 == e.series_id));
    replace(r, (frame, &d));
}

fn high(name: &str) -> (Rig, SeriesId) {
    let (r, w, ids) = three_sealed(
        name,
        Kind::Gauge {
            value: ValueType::F64,
        },
        Timing::Observed,
        &[(false, &|q| vec![real(q, 0, 70.0)], NONE)],
    );
    let gone = compact_and_release(&r, &w, 2, true);
    w.shutdown().unwrap();
    drop(w);
    unlink(&r, &gone);
    unseeded_start(&r);
    (r, ids[0])
}

/// The triggers a condition routed now sends within `wait`, one at least.
fn triggers(r: &Rig, id: SeriesId, condition: Condition, wait: Duration) -> Vec<ConditionState> {
    let s = block_on(Store::open(r.config.clone())).unwrap();
    let name = format!("c{}", r.clock.wall().0);
    let mut c = block_on(s.consumer(&name, Start::Now, Select::None)).unwrap();
    let funnel = Funnel {
        condition: Some(condition),
        ..Funnel::facts(Select::Ids(vec![id]))
    };
    block_on(c.route(funnel)).unwrap();
    let (mut out, mut looks) = (Vec::new(), 0);
    let deadline = Instant::now() + Duration::from_secs(60);
    // The clock stands once `wait` has passed.
    while looks < 50 || out.is_empty() && Instant::now() < deadline {
        if looks < 50 {
            r.clock.advance(wait / 50);
        }
        looks += 1;
        std::thread::sleep(Duration::from_millis(5));
        while let Some(d) = c.try_next().unwrap() {
            if let DeliveryKind::Trigger(t) = d.kind {
                out.push(t.state);
            }
        }
    }
    drop(c);
    block_on(s.shutdown()).unwrap();
    out
}

const SOON: Duration = Duration::from_secs(5);

/// The later turns are a downgrade: the earlier build wrote its own file over the complete one.
#[test]
fn an_earlier_builds_directory_over_a_released_log_is_passed_over_once() {
    let (r, id) = high("heal-released");
    let whole = entry(&r, id).unwrap();
    for turn in 0..3 {
        as_an_earlier_build(&r, &[id]);
        assert!(!start_and_stop(&r), "turn {turn}");
        assert_eq!(entry(&r, id), Some(whole), "turn {turn}");
        assert!(newest(&r).1.complete, "turn {turn}");
        assert!(start_and_stop(&r), "turn {turn}: once");
    }
}

#[test]
fn a_condition_on_a_released_reading_fires_at_the_first_start_over_an_earlier_builds_directory() {
    let (r, id) = high("heal-fires");
    as_an_earlier_build(&r, &[id]);
    for turn in 0..2 {
        assert_eq!(
            triggers(&r, id, Condition::above(50.0), SOON),
            [ConditionState::True],
            "turn {turn}"
        );
    }
}

#[test]
fn an_earlier_builds_directory_is_continued_while_the_log_has_released_nothing() {
    let (r, w, _) = three_sealed("heal-kept", Kind::Text, Timing::Observed, &[]);
    w.shutdown().unwrap();
    drop(w);
    unseeded_start(&r);
    as_an_earlier_build(&r, &[]);
    assert!(start_and_stop(&r));
}

/// The records a rebuild keeps do not say what was released before it.
#[test]
fn an_earlier_builds_directory_beside_a_rebuilt_manifest_is_passed_over() {
    let (r, w, _) = three_sealed("heal-rebuilt", Kind::Text, Timing::Observed, &[]);
    w.shutdown().unwrap();
    drop(w);
    unseeded_start(&r);
    let mut a = appender(&r);
    a.append(Body::Empty, 6).unwrap();
    a.append(Body::Empty, 7).unwrap();
    drop(a);
    let bytes = manifest_bytes(&r.fs, &r.dir);
    let records = read_manifest(&bytes, &store_id(&r)).unwrap().records;
    let middle = records[records.len() - 2].offset as usize;
    r.fs.poke(&r.dir.join(MANIFEST), middle + 20, b"\xff\xff");
    assert!(start_and_stop(&r), "a complete one is continued");
    as_an_earlier_build(&r, &[]);
    assert!(!start_and_stop(&r));
    assert!(start_and_stop(&r), "once");
}

/// Of the directories that a power loss or an earlier build leaves, the one that stands may end below the release.
#[test]
fn a_complete_directory_is_continued_from_the_last_released_position_on_and_not_below_it() {
    let (r, w, ids) = three_sealed(
        "heal-behind",
        Kind::Text,
        Timing::Observed,
        &[(
            false,
            &|q| vec![text(q, T, "OLD"), text(q, T + 1, "HIGH")],
            NONE,
        )],
    );
    let gone = compact_and_release(&r, &w, 2, true);
    w.shutdown().unwrap();
    drop(w);
    unlink(&r, &gone);
    unseeded_start(&r);
    let whole = entry(&r, ids[0]).unwrap();
    let (frame, mut d) = newest(&r);
    d.entries.clear();
    let end = gone[1].range.unwrap().1;
    // What the start leaves of the entry taken out says whether it continued the directory.
    for (end, left) in [
        (gone[0].range.unwrap().0, Some(whole)),
        ((end.0, end.1 - 1), Some(whole)),
        (end, None),
    ] {
        d.through = LogPos {
            generation: end.0,
            sequence: end.1,
        };
        replace(&r, (frame, &d));
        start_and_stop(&r);
        assert_eq!(entry(&r, ids[0]), left, "{end:?}");
    }
}

#[test]
fn a_reader_uses_an_earlier_builds_directory_over_a_released_log() {
    let (r, id) = high("heal-reader");
    let want = latest_answers(&r, id).map(|a| format!("{a:?}"));
    as_an_earlier_build(&r, &[]);
    assert_eq!(latest_answers(&r, id).map(|a| format!("{a:?}")), want);
}

/// The state of each stale-for condition of consumer `c` in the resync that ends its resume.
fn resumed(r: &Rig) -> Vec<Option<ConditionState>> {
    let s = block_on(Store::open(r.config.clone())).unwrap();
    let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    let mut out = None;
    until("the resync that ends the resume", || {
        r.clock.advance(Duration::from_millis(10));
        while let Some(d) = c.try_next().unwrap() {
            if let DeliveryKind::Resync(p) = d.kind
                && p.last
            {
                out = Some(p.funnels.iter().map(|f| f.condition.clone()).collect());
            }
        }
        out.is_some()
    });
    drop(c);
    block_on(s.shutdown()).unwrap();
    out.unwrap()
}

/// Q-13823. The last arrival is weeks old at each start, whichever file it is known from.
#[test]
fn a_stale_for_condition_on_a_released_series_resumes_as_stale_after_any_start() {
    let observed: Rows<'_> = &|q| vec![text(q, T, "ONE")];
    let one: Rows<'_> = &|q| vec![text(q, T, "ONE").changed_at(7)];
    let outranked: Rows<'_> = &|q| {
        vec![
            text(q, T, "HIGH").changed_at(9),
            text(q, T, "LOW").changed_at(7),
        ]
    };
    let (r, ids) = released(
        "heal-arrival",
        &[
            (false, observed, NONE),
            (true, one, NONE),
            (true, outranked, NONE),
        ],
    );
    let s = block_on(Store::open(r.config.clone())).unwrap();
    let c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    for id in &ids {
        let funnel = Funnel {
            condition: Some(Condition::stale_for(Duration::from_secs(3_600))),
            ..Funnel::facts(Select::Ids(vec![*id]))
        };
        block_on(c.route(funnel)).unwrap();
    }
    drop(c);
    block_on(s.shutdown()).unwrap();
    r.clock.advance(Duration::from_secs(90 * 24 * 3_600));
    let stale = vec![Some(ConditionState::True); 3];
    let mut wrong = Vec::new();
    for start in ["from the log", "seeded", "from the log over a directory"] {
        match start {
            "from the log" => drop_directory(&r),
            "seeded" => {
                // The start before may have stopped before it wrote its directory.
                start_and_stop(&r);
                assert!(start_and_stop(&r));
            }
            _ => crate::durable::seed::WHOLE.set(true),
        }
        let got = resumed(&r);
        crate::durable::seed::WHOLE.set(false);
        if got != stale {
            wrong.push(format!("{start}: {got:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Q-13823. The rows of each series lie weeks apart, so in parts of their own.
#[test]
fn the_last_arrival_is_that_of_the_last_released_fact_by_position_that_was_not_outranked() {
    let row = |q, weeks: i64, c: u64| text(q, T - weeks * 7 * 24 * HOUR_NS, "V").changed_at(c);
    let early: Rows<'_> = &|q| vec![row(q, 0, 9), row(q, 20, 5), row(q, 0, 7), row(q, 0, 8)];
    let late: Rows<'_> = &|q| vec![row(q, 20, 9), row(q, 0, 5), row(q, 20, 7), row(q, 20, 8)];
    let first: Rows<'_> = &|q| vec![row(q, 0, 9), row(q, 0, 7), row(q, 0, 8)];
    let quiet = [(true, early, NONE), (true, late, NONE), (true, first, NONE)];
    let (r, ids) = released("heal-last-arrival", &quiet);
    let all = Timestamp(i64::MIN)..Timestamp(i64::MAX);
    let want: Vec<_> = ids
        .iter()
        .zip([1, 1, 0])
        .map(|(id, k)| {
            let facts = reader(&r).facts(*id, all.clone(), View::History).unwrap();
            let mut at: Vec<_> = facts
                .map(|f| f.map(|f| (f.position, f.received_at.0)).unwrap())
                .collect();
            at.sort_unstable();
            Some(at[k].1)
        })
        .collect();
    for seeded in [false, true] {
        if !seeded {
            drop_directory(&r);
        }
        let w = Writer::open(&r.config).unwrap();
        assert_eq!(lock(&w.counters).start_seeded, seeded);
        let hub = w.hub.as_ref().unwrap();
        let got: Vec<_> = hub.run_quiet(|d, ctx| {
            let of = |id: &SeriesId| d.last_arrival_of(id.0, ctx);
            ids.iter().map(of).collect()
        });
        assert_eq!(got, want, "seeded: {seeded}");
        until("the start's directory", || {
            r.clock.advance(Duration::from_millis(100));
            directories(&r) > 0
        });
        w.shutdown().unwrap();
    }
}

/// Each series' facts fall in two weeks and in two runs whose parts of a week overlap.
#[test]
fn the_last_arrival_through_any_position_is_what_a_scan_of_the_facts_finds() {
    let row = |q: SeriesId, k: u64| {
        // The bits of a multiplicative hash stand for a generator.
        let h = (u64::from(q.0) * 64 + k).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 32;
        let weeks = if h & 1 == 0 { 0 } else { 20 };
        let t = T - weeks * 7 * 24 * HOUR_NS + (h >> 1 & 1) as i64;
        text(q, t, "V").changed_at(h >> 3 & 7)
    };
    let low: Rows<'_> = &|q| (0..7).map(|k| row(q, k)).collect();
    let third: Rows<'_> = &|q| (7..12).map(|k| row(q, k)).collect();
    let quiet = [(true, low, third); 8];
    let (r, w, ids) = three_sealed("heal-runs", Kind::Text, Timing::Observed, &quiet);
    let segs: Vec<_> = sealed_names(&r)
        .iter()
        .map(|n| describe(&r, w.store_id, n))
        .collect();
    let latch = w.latch.clone();
    w.shutdown().unwrap();
    drop(w);
    let mut a = appender(&r);
    a.append(Body::Sealed(segs.clone()), 10).unwrap();
    for (seg, n) in segs.iter().zip(0..) {
        compact(&r, &mut a, seg, n);
    }
    drop(a);
    let chunks = ChunkFacts::new(r.config.env.fs.clone(), r.dir.clone(), store_id(&r), latch);
    let all = Timestamp(i64::MIN)..Timestamp(i64::MAX);
    let mut outranked_last = 0;
    for id in ids {
        let mut facts: Vec<_> = reader(&r)
            .facts(id, all.clone(), View::History)
            .unwrap()
            .map(Result::unwrap)
            .collect();
        facts.sort_unstable_by_key(|f| f.position);
        assert_eq!(facts.len(), 12);
        let mut want = None;
        for (k, f) in facts.iter().enumerate() {
            let earlier = facts[..k].iter().filter(|g| g.t == f.t);
            if earlier.map(|g| g.changed_at).max() <= Some(f.changed_at) {
                want = Some(f.received_at.0);
            } else {
                outranked_last += 1;
            }
            let through = LogPos {
                generation: f.position.generation,
                sequence: f.position.sequence,
            };
            assert_eq!(chunks.last_arrival(id.0, through), want, "{id:?} at {k}");
        }
        assert_eq!(
            chunks.last_arrival(id.0, crate::durable::derived::END),
            want
        );
    }
    assert!(outranked_last > 20, "{outranked_last}");
}

/// The residence record did not survive (`released_start`'s `..._with_the_residence_record_lost`); the start sees the
/// release by the segments that are gone.
#[test]
fn an_earlier_builds_directory_over_a_release_whose_record_is_gone_is_passed_over_once() {
    let (r, w, ids) = three_sealed(
        "heal-unrecorded",
        Kind::Gauge {
            value: ValueType::F64,
        },
        Timing::Observed,
        &[(false, &|q| vec![real(q, 0, 70.0)], NONE)],
    );
    let gone = compact_and_release(&r, &w, 2, false);
    w.shutdown().unwrap();
    drop(w);
    unlink(&r, &gone);
    unseeded_start(&r);
    let id = ids[0];
    let whole = entry(&r, id).unwrap();
    as_an_earlier_build(&r, &[id]);
    assert!(!start_and_stop(&r));
    assert_eq!(entry(&r, id), Some(whole));
    assert!(newest(&r).1.complete);
    assert!(start_and_stop(&r), "once");
    assert_eq!(
        triggers(&r, id, Condition::above(50.0), SOON),
        [ConditionState::True]
    );
}
