//! A sealed segment from before a restore damaged to its end, trailer included: every reader of the store reports what
//! it lost, once (`spec.md` §3 Recovery rule 2, Q-13337 (b)).

use std::collections::BTreeSet;
use std::sync::OnceLock;
use std::time::Instant;

use proptest::prelude::*;

use super::*;
use crate::consume::{DeliveryKind, Funnel, ResyncCause, Select, Start};
use crate::durable::loss::Finder;
use crate::health::{Health, LossReport, Reason};
use crate::{Reader, ReaderConfig};

const MID: &str = "middle";

fn segment_path(file: (u32, u64)) -> PathBuf {
    let name = format!("{:08x}-{:016x}.kvl", file.0, file.1);
    Path::new(DST).join(kvik_log::store::LOG_DIR).join(name)
}

fn overwrite(r: &Rig, file: (u32, u64), from: u64, fill: u8) {
    let path = segment_path(file);
    let len = r.fs.read(&path).unwrap().len();
    r.fs.poke(&path, from as usize, &vec![fill; len - from as usize]);
}

/// Damages `segment` from its batch `k` to the file's end: the positions lost with it, and the file.
fn damage_from(r: &Rig, segment: &[Held], k: usize, fill: u8) -> (Position, Position, u64) {
    let b = segment[k];
    overwrite(r, (b.first.generation, b.file_id), b.offset, fill);
    (b.first, segment.last().unwrap().last, b.file_id)
}

fn data_lost((from, to, file): (Position, Position, u64)) -> Lost {
    (LossKind::DataLost, Some(from), Some(to), Some(file))
}

fn range((from, to, _): (Position, Position, u64)) -> impl Iterator<Item = Position> {
    (from.sequence..=to.sequence).map(move |q| Position::new(from.generation, q))
}

fn copy(whole: &Rig) -> Rig {
    Rig {
        fs: whole.fs.snapshot(),
        clock: whole.clock.clone(),
        envs: whole.envs.clone(),
    }
}

/// The facts of `ids` in `DST` while its log is whole.
fn whole_facts(r: &Rig, ids: [SeriesId; 2]) -> Vec<Position> {
    let s = r.open(DST).unwrap();
    let held = positions(&s, ids);
    shut(s);
    held
}

fn without(held: &[Position], lost: &[(Position, Position, u64)]) -> Vec<Position> {
    let gone: BTreeSet<Position> = lost.iter().flat_map(|&l| range(l)).collect();
    held.iter().filter(|p| !gone.contains(p)).copied().collect()
}

#[test]
fn the_lost_end_of_a_segment_from_before_a_restore_is_reported_at_a_start() {
    for new in [1, 60] {
        let whole = Rig::new();
        let (ids, end) = restored(&whole, new);
        let held = whole_facts(&whole, ids);
        for (i, segment) in long(&whole, end).iter().enumerate() {
            for (back, fill) in [(3, 0xff), (1, 0xff), (2, 0)] {
                let case = format!("{new} new facts, segment {i}, last {back}, fill {fill}");
                let r = copy(&whole);
                let gone = damage_from(&r, segment, segment.len() - back, fill);
                for start in 0..2 {
                    let s = r.open(DST).unwrap();
                    assert_eq!(lost(&s), [data_lost(gone)], "{case}, start {start}");
                    assert_eq!(positions(&s, ids), without(&held, &[gone]), "{case}");
                    let losses = s.losses();
                    assert_eq!(losses.len(), 1, "{case}: after a read: {losses:?}");
                    assert!(!losses[0].recorded, "{case}");
                    shut(s);
                }
            }
        }
    }
}

/// `DST` restored from `MID`, itself restored from the source and written since: the two series and the ends of the
/// two older generations.
fn twice_restored(r: &Rig) -> ([SeriesId; 2], [Position; 2]) {
    let ids = long_segments(r, |_, _| {});
    let sink = Arc::new(MemSink::new());
    r.upload(SRC, &sink);
    let first = r.restore(MID, sink.clone()).unwrap();
    let mut config = r.config(MID);
    config.log.seal_interval = Duration::from_millis(900);
    let s = block_on(Store::open(config)).unwrap();
    for i in 0..20 {
        ids.iter().for_each(|&id| emit(&s, id, 1_000 + i, i as f64));
        if (i + 1) % 10 == 0 {
            r.seal(&s, MID);
        }
    }
    shut(s);
    r.upload(MID, &sink);
    let second = r.restore(DST, sink).unwrap();
    assert!(second.generation > first.generation);
    let s = r.open(DST).unwrap();
    (0..5).for_each(|k| emit(&s, ids[0], 2_000 + k, 1.0));
    shut(s);
    (ids, [first, second])
}

#[test]
fn the_lost_end_is_reported_with_two_restores() {
    let whole = Rig::new();
    let (ids, ends) = twice_restored(&whole);
    let held = whole_facts(&whole, ids);
    let old = ends.map(|end| long(&whole, end));
    // One older generation at a time, then both.
    for hit in [&[0][..], &[1], &[0, 1]] {
        for i in [0, 1] {
            let r = copy(&whole);
            let gone: Vec<_> = hit
                .iter()
                .map(|&g| damage_from(&r, &old[g][i], old[g][i].len() - 2, 0xff))
                .collect();
            let want: Vec<Lost> = gone.iter().map(|&g| data_lost(g)).collect();
            let s = r.open(DST).unwrap();
            assert_eq!(lost(&s), want, "generations {hit:?}, segment {i}");
            assert_eq!(positions(&s, ids), without(&held, &gone));
            assert_eq!(lost(&s), want, "generations {hit:?}, segment {i}");
            shut(s);
        }
    }
}

#[test]
fn two_adjacent_damaged_segments_from_before_a_restore_are_one_loss_and_no_position_is_missed() {
    // On a busy machine the seal timer may cut the source's segments short of what the cases take.
    let (whole, ids, a, b) = (0..20)
        .find_map(|_| {
            let whole = Rig::new();
            let (ids, end) = restored(&whole, 4);
            let all = by_segment(&whole, end.generation);
            let pair = all.windows(2).find(|w| w.iter().all(|s| s.len() >= 4))?;
            let (a, b) = (pair[0].clone(), pair[1].clone());
            Some((whole, ids, a, b))
        })
        .expect("two adjacent segments of four batches");
    let held = whole_facts(&whole, ids);
    let (first, last) = (b[0], b.last().unwrap().last);
    let file = (first.first.generation, first.file_id);
    // Whether the second's header is damaged, from where it is damaged to its end, and the last position lost.
    for (header, from, to) in [
        (true, None, a.last().unwrap().last),
        (false, Some(first.offset), last),
        (true, Some(b[2].offset), a.last().unwrap().last),
        (true, Some(0), last),
    ] {
        let case = format!("header {header}, from {from:?}");
        let r = copy(&whole);
        let gone = damage_from(&r, &a, a.len() - 2, 0xff);
        if header {
            r.fs.poke(&segment_path(file), 0, &[0xff; 64]);
        }
        if let Some(from) = from {
            overwrite(&r, file, from, 0xff);
        }
        let mut lost_now = vec![(gone.0, to)];
        if from == Some(b[2].offset) {
            lost_now.push((b[2].first, last));
        }
        let s = r.open(DST).unwrap();
        for when in ["at the open", "after a query"] {
            let got: Vec<_> = s
                .losses()
                .iter()
                .map(|l| (l.first.unwrap(), l.last.unwrap()))
                .collect();
            assert_eq!(got, lost_now, "{case}, {when}");
            let lost: Vec<_> = lost_now.iter().map(|&(x, z)| (x, z, 0)).collect();
            assert_eq!(positions(&s, ids), without(&held, &lost), "{case}, {when}");
        }
        shut(s);
    }
}

fn reasons(s: &Store) -> Vec<Reason> {
    match s.health() {
        Health::Ok | Health::Closed => Vec::new(),
        Health::Degraded { reasons } | Health::ReadOnly { reasons, .. } => reasons,
    }
}

type Ends = (Option<Position>, Option<Position>);

/// What health says of data lost or unreadable: the ranges, then the damaged regions no range records.
fn loss_reasons(s: &Store) -> (Vec<Ends>, u64) {
    let (mut ranges, mut unread) = (Vec::new(), 0);
    for reason in reasons(s) {
        match reason {
            Reason::DataLost(l) => ranges.push((l.first, l.last)),
            Reason::LocalDataUnreadable { regions, .. } => unread += regions,
            Reason::LossesUnknown { error } => panic!("{error}"),
            _ => {}
        }
    }
    (ranges, unread)
}

#[test]
fn health_counts_the_lost_end_once() {
    let whole = Rig::new();
    let (ids, end) = restored(&whole, 4);
    for segment in long(&whole, end) {
        // Damage inside the segment, which an older generation always reported, counts alike.
        for inside in [false, true] {
            let r = copy(&whole);
            let (from, to) = if inside {
                let hit = in_segment(&segment, Place::Middle);
                damage(&r, hit);
                (hit[0].first, hit[1].last)
            } else {
                let (from, to, _) = damage_from(&r, &segment, segment.len() - 2, 0xff);
                (from, to)
            };
            let s = r.open(DST).unwrap();
            let once = |when: &str| {
                // One region the start passed over that no record holds (Q-755, Q-13338).
                let want = (vec![(Some(from), Some(to))], 1);
                assert_eq!(loss_reasons(&s), want, "{when}, inside {inside}");
                assert_eq!(s.writer().unwrap().latch.found_segments().len(), 1);
                assert_eq!(s.stats().delivery.regions_unread, 0, "{when}");
            };
            once("at the open");
            s.losses();
            once("after losses");
            positions(&s, ids);
            once("after a query");
            shut(s);
        }
    }
}

fn read_by(rd: &Reader, ids: [SeriesId; 2]) -> Result<Vec<Position>, crate::QueryError> {
    let mut v = Vec::new();
    for id in ids {
        let facts = rd.facts(id, Timestamp(0)..Timestamp(i64::MAX / 2), View::History)?;
        for f in facts {
            v.push(f?.position);
        }
    }
    v.sort();
    Ok(v)
}

fn ends(l: &[LossReport]) -> Vec<Lost> {
    l.iter()
        .map(|l| (l.kind, l.first, l.last, l.file_id))
        .collect()
}

#[test]
fn a_reader_process_reports_the_lost_end_and_answers_no_query_over_it_as_whole() {
    let whole = Rig::new();
    let (ids, end) = restored(&whole, 4);
    let held = whole_facts(&whole, ids);
    for segment in long(&whole, end) {
        for before in [false, true] {
            let r = copy(&whole);
            let open = || Reader::open(ReaderConfig::new(DST).env(r.env())).unwrap();
            let early = before.then(|| {
                let (s, rd) = (r.open(DST).unwrap(), open());
                assert_eq!(read_by(&rd, ids).unwrap(), held);
                assert_eq!(ends(&rd.losses()), []);
                (s, rd)
            });
            let gone = damage_from(&r, &segment, segment.len() - 2, 0xff);
            let (s, rd) = early.unwrap_or_else(|| (r.open(DST).unwrap(), open()));
            let case = format!("read before the damage: {before}");
            assert_eq!(
                read_by(&rd, ids).unwrap(),
                without(&held, &[gone]),
                "{case}"
            );
            assert_eq!(ends(&rd.losses()), [data_lost(gone)], "{case}");
            emit(&s, ids[0], 9_000, 1.0);
            assert_eq!(
                read_by(&rd, ids).unwrap().len(),
                without(&held, &[gone]).len() + 1
            );
            assert_eq!(ends(&rd.losses()), [data_lost(gone)], "{case}");
            drop(rd);
            shut(s);
            let s = r.open(DST).unwrap();
            assert_eq!(lost(&s), [data_lost(gone)], "{case}: the start");
            shut(s);
        }
    }
}

/// `DST` opened so that a consumer behind reads the log in small chunks, and no job compacts or examines a segment.
fn open_in_chunks(r: &Rig) -> Store {
    let mut config = r.config(DST);
    config.chunk_job = false;
    config.limits.consumer_queue = 4;
    config.env.delivery_records = Some(8);
    block_on(Store::open(config)).unwrap()
}

/// `restored`, from a source with a consumer of both series that took nothing.
fn with_consumer(r: &Rig, new: i64) -> ([SeriesId; 2], Position) {
    restored_with(r, new, |s, ids| {
        let c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
        block_on(c.route(Funnel::facts(Select::Ids(ids.to_vec())))).unwrap();
    })
}

/// Takes and confirms up to `most` facts of consumer `c`: their positions and the causes of the resyncs between.
fn take(s: &Store, start: Start, most: usize) -> (Vec<Position>, Vec<ResyncCause>) {
    let mut c = block_on(s.consumer("c", start, Select::None)).unwrap();
    let (mut facts, mut causes) = (Vec::new(), Vec::new());
    while facts.len() < most
        && let Some(d) = c.try_next().unwrap()
    {
        match &d.kind {
            DeliveryKind::Fact(f) => facts.push(f.position),
            DeliveryKind::Resync(p) => causes.push(p.cause),
            _ => {}
        }
        block_on(c.confirm(d.id)).unwrap();
    }
    (facts, causes)
}

fn unreported(s: &Store) -> u64 {
    let w = s.writer().unwrap();
    let hub = w.hub.as_ref().unwrap();
    hub.regions_unreported(&w.latch)
}

#[test]
fn a_consumer_behind_the_lost_end_gets_every_kept_fact_once_and_the_loss_is_reported() {
    let whole = Rig::new();
    let (ids, end) = with_consumer(&whole, 12);
    let held = whole_facts(&whole, ids);
    for (i, segment) in long(&whole, end).iter().enumerate() {
        let k = segment.len() - 6;
        // From the start, and with the consumer's next position inside what is then lost.
        for seen in [
            0,
            held.iter()
                .position(|p| *p == segment[k + 2].first)
                .unwrap(),
        ] {
            let case = format!("segment {i}, {seen} taken before");
            let r = copy(&whole);
            if seen > 0 {
                let s = open_in_chunks(&r);
                let (facts, _) = take(&s, Start::Time(Timestamp(0)), seen);
                assert_eq!(facts, held[..seen], "{case}");
                shut(s);
            }
            let gone = damage_from(&r, segment, k, 0xff);
            let s = open_in_chunks(&r);
            let (facts, causes) = take(&s, Start::Time(Timestamp(0)), usize::MAX);
            assert_eq!(facts, without(&held[seen..], &[gone]), "{case}");
            assert!(
                !causes.contains(&ResyncCause::CursorBehindLog),
                "{case}: {causes:?}"
            );
            assert_eq!(lost(&s), [data_lost(gone)], "{case}");
            assert_eq!(
                s.writer().unwrap().latch.found_segments(),
                [gone.2],
                "{case}"
            );
            assert_eq!(unreported(&s), 0, "{case}");
            assert_eq!(
                loss_reasons(&s),
                (vec![(Some(gone.0), Some(gone.1))], 1),
                "{case}"
            );
            let d = s.stats().delivery;
            assert_eq!((d.refresh_errors, d.regions_unread), (0, 0), "{case}");
            shut(s);
        }
    }
}

#[test]
fn a_consumer_behind_meets_a_lost_end_no_scanning_reader_has_reported() {
    let whole = Rig::new();
    let (ids, end) = with_consumer(&whole, 12);
    let held = whole_facts(&whole, ids);
    for segment in long(&whole, end) {
        let r = copy(&whole);
        let s = open_in_chunks(&r);
        s.writer().unwrap().wait_scan();
        let gone = damage_from(&r, &segment, segment.len() - 6, 0xff);
        let (facts, causes) = take(&s, Start::Time(Timestamp(0)), usize::MAX);
        assert_eq!(facts, without(&held, &[gone]));
        assert!(
            !causes.contains(&ResyncCause::CursorBehindLog),
            "{causes:?}"
        );
        assert_eq!(s.stats().delivery.regions_unread, 1);
        assert_eq!(unreported(&s), 1);
        assert_eq!(loss_reasons(&s), (vec![], 1));
        // The start had read the segment: only a query meets the damage in this run (Q-928).
        assert_eq!(lost(&s), []);
        assert_eq!(positions(&s, ids), without(&held, &[gone]));
        assert_eq!(lost(&s), [data_lost(gone)]);
        // The query's region has the span of the consumer's, so it is counted no longer (Q-929).
        assert_eq!(unreported(&s), 0);
        assert_eq!(loss_reasons(&s), (vec![(Some(gone.0), Some(gone.1))], 0));
        shut(s);
    }
}

/// The files `DST`'s manifest holds quarantined.
fn quarantined(r: &Rig) -> Vec<u64> {
    let id = read_descriptor(&r.fs, Path::new(DST)).unwrap().store_id;
    let bytes =
        r.fs.read(&Path::new(DST).join(kvik_files::MANIFEST))
            .unwrap();
    kvik_files::image::read(&bytes, &id)
        .unwrap()
        .records
        .iter()
        .filter_map(|p| kvik_files::quarantine::Quarantine::from_body(&p.record.body))
        .map(|q| q.unwrap().file.file_id)
        .collect()
}

/// The log scan of repair names no region in a torn tail: the hash alone finds the segment damaged, and it is
/// quarantined, its loss not withdrawn (`spec.md` §8 Corrupt block).
#[test]
fn a_segment_with_a_lost_end_is_examined_and_not_withdrawn() {
    let whole = Rig::new();
    let (_, end) = restored(&whole, 4);
    for segment in long(&whole, end) {
        let r = copy(&whole);
        let gone = damage_from(&r, &segment, segment.len() - 2, 0xff);
        let s = r.open(DST).unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        while quarantined(&r).is_empty() {
            assert!(Instant::now() < deadline, "never quarantined");
            r.clock.advance(Duration::from_secs(1));
            s.tick().unwrap();
            settle(&s);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(quarantined(&r), [gone.2]);
        assert_eq!(s.writer().unwrap().latch.found_segments(), [gone.2]);
        assert_eq!(lost(&s), [data_lost(gone)]);
        shut(s);
    }
}

#[test]
fn a_recorded_lost_end_stays_one_recorded_loss() {
    let whole = Rig::new();
    let (ids, end) = restored(&whole, 4);
    let held = whole_facts(&whole, ids);
    for segment in long(&whole, end) {
        let r = copy(&whole);
        let gone = damage_from(&r, &segment, segment.len() - 2, 0xff);
        record_lost(&r, gone.0, gone.1, end.generation + 1);
        for _ in 0..2 {
            let s = r.open(DST).unwrap();
            assert_eq!(positions(&s, ids), without(&held, &[gone]));
            assert_eq!(lost(&s), [data_lost(gone)]);
            assert!(s.losses()[0].recorded);
            assert_eq!(loss_reasons(&s), (vec![(Some(gone.0), Some(gone.1))], 0));
            shut(s);
        }
    }
}

#[test]
fn a_torn_tail_of_the_current_generation_of_a_restored_store_is_recovered_as_before() {
    let r = Rig::new();
    let (ids, _) = restored(&r, 4);
    let held = whole_facts(&r, ids);
    let log = Path::new(DST).join(kvik_log::store::LOG_DIR);
    let newest = r.fs.read_dir(&log).unwrap().into_iter();
    let newest = newest
        .filter_map(|e| kvik_log::name::SegmentName::parse(&e.name))
        .max_by_key(|n| (n.generation, n.file_id))
        .unwrap();
    let path = log.join(newest.to_string());
    let len = r.fs.read(&path).unwrap().len();
    r.fs.poke(&path, len, &[0xa5; 40]);
    let s = r.open(DST).unwrap();
    let losses = s.losses();
    assert_eq!(losses.len(), 1, "{losses:?}");
    assert_eq!(losses[0].kind, LossKind::PossibleLoss);
    assert_eq!(losses[0].cause, crate::health::LossCause::TruncatedTail);
    assert!(losses[0].recorded && losses[0].bytes >= 40, "{losses:?}");
    assert_eq!(positions(&s, ids), held);
    shut(s);
}

/// A closed store of two restores and its batches while whole.
static TWICE: OnceLock<(Rig, Vec<Held>)> = OnceLock::new();

fn twice() -> &'static (Rig, Vec<Held>) {
    TWICE.get_or_init(|| {
        let r = Rig::new();
        twice_restored(&r);
        let held = batches(&r);
        (r, held)
    })
}

proptest! {
    /// Over a store's own reader and finder; the log reader's own is
    /// `every_position_of_a_damaged_older_segment_is_read_or_reported_never_both`.
    #[test]
    fn every_position_of_a_restored_store_is_read_or_in_one_reported_loss(
        pick in any::<prop::sample::Index>(),
        at in 0.0..1.0f64,
        fill in prop::sample::select(vec![0u8, 0xff, 0xa5]),
    ) {
        let (whole, held) = twice();
        let newest = held.last().unwrap().first.generation;
        let mut files: Vec<(u32, u64)> = held.iter().map(|b| (b.first.generation, b.file_id)).collect();
        files.dedup();
        files.retain(|f| f.0 < newest);
        let file = files[pick.index(files.len())];
        let r = copy(whole);
        let len = r.fs.read(&segment_path(file)).unwrap().len() as f64;
        overwrite(&r, file, (len * at) as u64, fill);

        let mut env = r.env();
        let state = crate::durable::restore::state(&env.fs, Path::new(DST)).unwrap().unwrap();
        env.set_aside = Arc::new(state.start.set_aside);
        let mut reader = crate::durable::start::log_reader(Path::new(DST), &env).unwrap();
        let u = reader.refresh().unwrap();
        reader.close().unwrap();
        let mut seen: Vec<Position> = Finder::default()
            .apply(&u.events, u.state.durable)
            .iter()
            .flat_map(|f| {
                let (a, b) = (f.report.first.unwrap(), f.report.last.unwrap());
                assert_eq!((a.generation, f.file_id), file);
                range((a, b, f.file_id))
            })
            .collect();
        let span = |a: Position, b: Position| range((a, b, 0));
        for e in &u.events {
            if let ReadEvent::Batch(b) = e {
                let out = |p: LogPos| Position::new(p.generation, p.sequence);
                seen.extend(span(out(b.first), out(b.last)));
            }
        }
        seen.sort();
        let want: Vec<Position> = held.iter().flat_map(|b| span(b.first, b.last)).collect();
        let twice: Vec<_> = seen.windows(2).filter(|w| w[0] == w[1]).map(|w| w[0]).collect();
        let neither: Vec<_> = want.iter().filter(|p| !seen.contains(p)).collect();
        prop_assert!(seen == want, "{file:?}: neither {neither:?}, twice {twice:?}");
    }
}

/// Removes the last segment of generation `g`, with the restore record of `DST` naming it or not: the positions lost, and
/// the id they are reported under.
fn remove_last(r: &Rig, g: u32, listed: bool) -> (Position, Position, u64) {
    let all = by_segment(r, g);
    let last = all.last().unwrap();
    let file = last[0].file_id;
    r.fs.remove_file(&segment_path((g, file))).unwrap();
    if !listed {
        let path = Path::new(DST).join(kvik_files::MANIFEST);
        let id = read_descriptor(&r.fs, Path::new(DST)).unwrap().store_id;
        let bytes = r.fs.read(&path).unwrap();
        let image = kvik_files::image::read(&bytes, &id).unwrap();
        let mut out = bytes[..kvik_log::header::HEADER_LEN].to_vec();
        for p in &image.records {
            let mut record = p.record.clone();
            if let Some(restore) = kvik_files::restore::RestoreRecord::from_body(&record.body) {
                let mut restore = restore.unwrap();
                restore.files.retain(|f| f.description.file_id != file);
                record.body = restore.to_body();
            }
            out.extend(record.encode().unwrap());
        }
        r.fs.remove_file(&path).unwrap();
        let f = r.fs.open(&path, kvik_log::fs::OpenMode::CreateNew).unwrap();
        f.write_at(&out, 0).unwrap();
        f.sync_all().unwrap();
    }
    (last[0].first, last.last().unwrap().last, file)
}

/// Q-13639, Q-13640: nothing names the segment, or the restore record does.
#[test]
fn a_missing_last_segment_from_before_a_restore_is_reported_once_or_refused_as_missing() {
    let whole = Rig::new();
    let (ids, end) = restored(&whole, 4);
    let held = whole_facts(&whole, ids);
    let r = copy(&whole);
    let gone = remove_last(&r, end.generation, false);
    assert_eq!(gone.1, end);
    let open = || Reader::open(ReaderConfig::new(DST).env(r.env())).unwrap();
    for start in 0..2 {
        let s = r.open(DST).unwrap();
        let once = |when: &str| {
            assert_eq!(lost(&s), [data_lost(gone)], "start {start}, {when}");
            let want = (vec![(Some(gone.0), Some(gone.1))], 1);
            assert_eq!(loss_reasons(&s), want, "start {start}, {when}");
        };
        once("at the open");
        assert_eq!(positions(&s, ids), without(&held, &[gone]));
        once("after a query");
        // The repair pass looks at each segment a reader found damaged; this one it cannot read.
        for _ in 0..200 {
            r.clock.advance(Duration::from_secs(1));
            s.tick().unwrap();
            settle(&s);
        }
        once("after repair");
        assert_eq!(quarantined(&r), [] as [u64; 0]);
        let rd = open();
        assert_eq!(read_by(&rd, ids).unwrap(), without(&held, &[gone]));
        assert_eq!(ends(&rd.losses()), [data_lost(gone)]);
        drop(rd);
        shut(s);
    }

    let r = copy(&whole);
    let (_, _, file) = remove_last(&r, end.generation, true);
    let refused = r.open(DST).map(|_| ()).unwrap_err();
    assert!(
        matches!(refused, OpenError::RestoreUnfinished { files_left: 1 }),
        "{refused:?}"
    );
    let rd = Reader::open(ReaderConfig::new(DST).env(r.env())).unwrap();
    let e = read_by(&rd, ids).unwrap_err().to_string();
    assert!(e.contains(&format!("segment {file} is missing")), "{e}");
}

#[test]
fn a_consumer_behind_a_missing_last_segment_gets_every_kept_fact_once_and_the_loss_is_reported() {
    let whole = Rig::new();
    let (ids, end) = with_consumer(&whole, 12);
    let held = whole_facts(&whole, ids);
    // Gone before the start, then under a store that runs.
    for running in [false, true] {
        let r = copy(&whole);
        let early = running.then(|| {
            let gone = remove_last(&r, end.generation, false);
            let path = segment_path((end.generation, gone.2));
            let f = r.fs.open(&path, kvik_log::fs::OpenMode::CreateNew).unwrap();
            f.write_at(&whole.fs.read(&path).unwrap(), 0).unwrap();
            f.sync_all().unwrap();
            gone
        });
        let gone = early.unwrap_or_else(|| remove_last(&r, end.generation, false));
        let s = open_in_chunks(&r);
        if running {
            s.writer().unwrap().wait_scan();
            r.fs.remove_file(&segment_path((end.generation, gone.2)))
                .unwrap();
        }
        let (facts, causes) = take(&s, Start::Time(Timestamp(0)), usize::MAX);
        assert_eq!(facts, without(&held, &[gone]), "running {running}");
        assert!(
            !causes.contains(&ResyncCause::CursorBehindLog),
            "{causes:?}"
        );
        if running {
            // The start had read the segment: a query meets the loss (Q-928).
            assert_eq!((lost(&s), unreported(&s)), (vec![], 1));
            assert_eq!(positions(&s, ids), without(&held, &[gone]));
        }
        assert_eq!(lost(&s), [data_lost(gone)], "running {running}");
        assert_eq!(unreported(&s), 0);
        assert_eq!(loss_reasons(&s).0, [(Some(gone.0), Some(gone.1))]);
        shut(s);
    }
}
