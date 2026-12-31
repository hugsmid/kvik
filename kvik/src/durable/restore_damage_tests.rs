//! Damage in the log from before a restore: what the restored store reports, serves and keeps (`spec.md` §3 Recovery
//! rule 2, §8 Restore).

use kvik_log::manifest::{LossCause, LostRange, RECORD_LOST_RANGE, encode_record, read_manifest};
use kvik_log::reader::ReadEvent;
use kvik_log::writer::Position as LogPos;

use super::*;
use crate::durable::index::log_pos;
use crate::durable::tree::loss_tests::found::left_out_hash;
use crate::env::FixedBootId;
use crate::health::LossKind;
use crate::read::{Aggregate, Window};
use crate::time::{TimeRange, Timestamp};

/// One batch of the log in `DST`.
#[derive(Clone, Copy, Debug)]
struct Held {
    file_id: u64,
    offset: u64,
    first: Position,
    last: Position,
}

/// Every batch in `DST`'s log, in order.
fn batches(r: &Rig) -> Vec<Held> {
    let out = |p: LogPos| Position::new(p.generation, p.sequence);
    let mut reader = crate::durable::start::log_reader(Path::new(DST), &r.env()).unwrap();
    let u = reader.refresh().unwrap();
    reader.close().unwrap();
    u.events
        .iter()
        .filter_map(|e| match e {
            ReadEvent::Batch(b) => Some(Held {
                file_id: b.file_id,
                offset: b.offset,
                first: out(b.first),
                last: out(b.last),
            }),
            _ => None,
        })
        .collect()
}

/// The batches of each segment of generation `g`, in order.
fn by_segment(r: &Rig, g: u32) -> Vec<Vec<Held>> {
    let mut v: Vec<Vec<Held>> = Vec::new();
    for b in batches(r).into_iter().filter(|b| b.first.generation == g) {
        match v.last_mut() {
            Some(s) if s[0].file_id == b.file_id => s.push(b),
            _ => v.push(vec![b]),
        }
    }
    v
}

/// The last two old segments that hold more than a seal's leftovers (Q-9010): the last one ends at the restored end.
fn long(r: &Rig, end: Position) -> [Vec<Held>; 2] {
    let mut v = by_segment(r, end.generation);
    v.retain(|s| s.len() >= 6);
    let last = v.pop().unwrap();
    assert_eq!(last.last().unwrap().last, end);
    [v.pop().unwrap(), last]
}

fn damage(r: &Rig, batches: &[Held]) {
    for b in batches {
        let name = format!("{:08x}-{:016x}.kvl", b.first.generation, b.file_id);
        let path = Path::new(DST).join(kvik_log::store::LOG_DIR).join(name);
        r.fs.poke(&path, b.offset as usize + 40, &[0xff; 8]);
    }
}

/// A closed source store of two series with three long segments: the seal timer, which the shared `source` runs
/// at 20 ms, rarely fires between the seals asked for. `define` runs before the first fact.
fn long_segments(r: &Rig, define: impl FnOnce(&Store, [SeriesId; 2])) -> [SeriesId; 2] {
    let mut config = r.config(SRC);
    config.log.seal_interval = Duration::from_millis(900);
    let s = block_on(Store::open(config)).unwrap();
    let ids =
        ["site/a/power", "site/b/power"].map(|n| block_on(s.define_series(gauge(n))).unwrap());
    define(&s, ids);
    for i in 0..30 {
        ids.iter().for_each(|&id| emit(&s, id, i, i as f64));
        if (i + 1) % 10 == 0 {
            r.seal(&s, SRC);
        }
    }
    shut(s);
    ids
}

/// `DST` restored from a source of two series over several segments, with `new` facts of the first series written
/// since: the two series and the end the restore restored.
fn restored(r: &Rig, new: i64) -> ([SeriesId; 2], Position) {
    restored_with(r, new, |_, _| {})
}

/// [`restored`] from a source `define` ran in.
fn restored_with(
    r: &Rig,
    new: i64,
    define: impl FnOnce(&Store, [SeriesId; 2]),
) -> ([SeriesId; 2], Position) {
    let [a, b] = long_segments(r, define);
    let sink = Arc::new(MemSink::new());
    r.upload(SRC, &sink);
    let end = r.restore(DST, sink).unwrap();
    let s = r.open(DST).unwrap();
    for k in 0..new {
        emit(&s, a, 1_000 + k, 1.0);
    }
    shut(s);
    ([a, b], end)
}

fn positions(s: &Store, ids: [SeriesId; 2]) -> Vec<Position> {
    let mut v: Vec<Position> = ids
        .iter()
        .flat_map(|&id| history(s, id))
        .map(|f| f.position)
        .collect();
    v.sort();
    v
}

type Lost = (LossKind, Option<Position>, Option<Position>, Option<u64>);

fn lost(s: &Store) -> Vec<Lost> {
    s.losses()
        .iter()
        .map(|l| (l.kind, l.first, l.last, l.file_id))
        .collect()
}

#[derive(Clone, Copy, Debug)]
enum Place {
    Start,
    Middle,
    End,
}

fn in_segment(s: &[Held], at: Place) -> &[Held] {
    let n = s.len();
    match at {
        Place::Start => &s[..2],
        Place::Middle => &s[n / 2..n / 2 + 2],
        Place::End => &s[n - 2..],
    }
}

/// With one new fact, the new generation ends below every lost position: an open-ended region must still be reported.
#[test]
fn damage_in_the_restored_log_is_reported_where_it_is() {
    for new in [1, 60] {
        let whole = Rig::new();
        let (ids, end) = restored(&whole, new);
        let old = long(&whole, end);
        let s = whole.open(DST).unwrap();
        let held = positions(&s, ids);
        shut(s);
        for (i, segment) in old.iter().enumerate() {
            for place in [Place::Start, Place::Middle, Place::End] {
                let case = format!("{new} new facts, segment {i}, {place:?}");
                let r = Rig {
                    fs: whole.fs.snapshot(),
                    clock: whole.clock.clone(),
                    envs: whole.envs.clone(),
                };
                let hit = in_segment(segment, place);
                let (from, to) = (hit[0].first, hit[1].last);
                damage(&r, hit);
                let s = r.open(DST).unwrap();
                let file = Some(hit[0].file_id);
                let want = vec![(LossKind::DataLost, Some(from), Some(to), file)];
                assert_eq!(lost(&s), want, "{case}: at the open");
                let left = positions(&s, ids);
                assert_eq!(lost(&s), want, "{case}: after a read");
                let missing: Vec<Position> =
                    held.iter().filter(|p| !left.contains(p)).copied().collect();
                let reported: Vec<Position> = (from.sequence..=to.sequence)
                    .map(|q| Position::new(end.generation, q))
                    .collect();
                assert_eq!(missing, reported, "{case}");
                shut(s);
            }
        }
    }
}

/// How the page cache of a running store is lost (`spec.md` §3 Recovery rules 1 and 3).
#[derive(Clone, Copy, Debug)]
enum Kill {
    /// A power loss: the next start has another boot identity.
    Reboot,
    /// The file system is remounted within the boot: rule 1's accepted limit is the last batch acknowledged.
    Remount,
}

/// Opens `DST` on the `n`th start after the store ran, under the boot identity `kill` gives it.
fn open_after(r: &Rig, kill: Kill, n: u8) -> Store {
    let mut env = r.env();
    if let Kill::Reboot = kill {
        env.boot = Arc::new(FixedBootId::new(Some([0x10 + n; 16])));
    }
    block_on(Store::open(r.config(DST).env(env))).unwrap()
}

/// Q-13341, Q-12707: a start that repairs what a kill left of the new generation's log begins at its series directory,
/// and the next start reads the same facts and reports the same losses.
#[test]
fn a_restored_store_torn_by_a_kill_reads_the_same_in_the_next_two_starts() {
    let whole = Rig::new();
    let (ids, end) = restored(&whole, 3);
    let s = with_seed_files(&whole, whole.open(DST).unwrap());
    let images = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (fs, taken) = (whole.fs.clone(), images.clone());
    whole.fs.set_sync_hook(Some(Arc::new(move |p: &Path| {
        if p.starts_with(DST) {
            taken.lock().unwrap().push(fs.snapshot());
        }
    })));
    let mut acked = Vec::new();
    for k in 0..6 {
        let from = images.lock().unwrap().len();
        emit(&s, ids[0], 2_000 + k, 1.0);
        acked.push((from, positions(&s, ids)));
    }
    whole.fs.set_sync_hook(None);
    shut(s);
    let images = std::mem::take(&mut *images.lock().unwrap());
    assert!(images.len() >= 6);
    let mut torn = 0;
    for (i, fs) in images.iter().enumerate() {
        for (kill, seed) in [Kill::Reboot, Kill::Remount]
            .into_iter()
            .flat_map(|k| [(k, 0u64), (k, 1)])
        {
            let r = Rig {
                fs: fs.snapshot(),
                clock: whole.clock.clone(),
                envs: whole.envs.clone(),
            };
            r.fs.power_loss_partial(seed);
            let case = format!("image {i}, {kill:?}, seed {seed}");
            let s = open_after(&r, kill, 1);
            let got = (positions(&s, ids), lost(&s));
            let recovered = s.stats().restore.report.unwrap().generation;
            assert!(recovered > end.generation, "{case}");
            // The second start follows a kill of the first.
            let r = Rig {
                fs: r.fs.snapshot(),
                clock: whole.clock.clone(),
                envs: whole.envs.clone(),
            };
            shut(s);
            r.fs.power_loss_partial(seed + 2);
            let s = open_after(&r, kill, 2);
            assert_eq!((positions(&s, ids), lost(&s)), got, "{case}");
            shut(s);
            let s = open_after(&r, kill, 2);
            assert_eq!((positions(&s, ids), lost(&s)), got, "{case}: once more");
            shut(s);
            if let Some((_, before)) = acked.iter().rev().find(|(from, _)| *from < i) {
                // The facts of the emit under way may or may not be there; those before it are.
                let kept = &before[..before.len() - 1];
                let missing: Vec<_> = kept.iter().filter(|p| !got.0.contains(p)).collect();
                match kill {
                    Kill::Reboot => assert!(missing.is_empty(), "{case}: {missing:?}"),
                    Kill::Remount => assert!(
                        missing.is_empty()
                            || missing == [&kept[kept.len() - 1]] && !got.1.is_empty(),
                        "{case}: {missing:?}, reported {:?}",
                        got.1
                    ),
                }
            }
            torn += usize::from(!got.1.is_empty());
        }
    }
    assert!(torn > 0, "a kill tore the log above the synced mark");
}

/// The synced mark names the first of two facts acknowledged in one segment: the second outlives a power loss, and is
/// reported when a remount within the boot takes it.
#[test]
fn an_acknowledged_fact_above_the_synced_mark_outlives_a_power_loss() {
    let whole = Rig::new();
    let (ids, _) = restored(&whole, 0);
    let mut config = whole.config(DST);
    config.log.seal_interval = Duration::from_secs(3_600);
    config.log.mark_sync = crate::config::MarkSync::Interval(Duration::from_secs(3_600));
    let s = block_on(Store::open(config)).unwrap();
    for k in 0..2 {
        emit(&s, ids[0], 2_000 + k, 1.0);
    }
    let held = positions(&s, ids);
    let image = whole.fs.snapshot();
    shut(s);
    for kill in [Kill::Reboot, Kill::Remount] {
        let r = Rig {
            fs: image.snapshot(),
            clock: whole.clock.clone(),
            envs: whole.envs.clone(),
        };
        r.fs.power_loss();
        let s = open_after(&r, kill, 1);
        let got = (positions(&s, ids), lost(&s));
        shut(s);
        match kill {
            Kill::Reboot => assert_eq!(got, (held.clone(), Vec::new())),
            Kill::Remount => {
                assert_eq!(got.0, held[..held.len() - 1]);
                assert!(
                    got.1.iter().any(|l| l.0 == LossKind::PossibleLoss),
                    "{got:?}"
                );
            }
        }
    }
}

/// Seals what `s` holds and opens the store again with the seed files of its generation written.
fn with_seed_files(r: &Rig, s: Store) -> Store {
    r.seal(&s, DST);
    shut(s);
    let s = r.open(DST).unwrap();
    settle_seed_files(r, &s, DST, s.stats().restore.report.unwrap().generation);
    s
}

fn series_directories(r: &Rig) -> usize {
    kvik_log::directory::generations(&r.fs, Path::new(DST), kvik_log::directory::Family::Series)
        .len()
}

#[test]
fn a_read_over_damage_in_the_restored_log_leaves_no_series_directory() {
    let r = Rig::new();
    let ([a, b], end) = restored(&r, 0);
    let s = r.open(DST).unwrap();
    // The restored series are not written again: the directory's newest facts of them are of the old generation.
    let c = block_on(s.define_series(gauge("site/c/power"))).unwrap();
    emit(&s, c, 1_000, 1.0);
    let s = with_seed_files(&r, s);
    assert!(series_directories(&r) > 0);
    damage(&r, in_segment(&long(&r, end)[1], Place::End));
    let left = positions(&s, [a, b]);
    assert!(
        left.iter().all(|p| p.sequence < end.sequence - 1),
        "{left:?}"
    );
    shut(s);
    assert_eq!(series_directories(&r), 0);
    let s = r.open(DST).unwrap();
    let answers = |s: &Store| {
        let live = [a, b, c].map(|id| format!("{:?}", s.reader().live(id).unwrap()));
        (positions(s, [a, b]), history(s, c), live)
    };
    let got = answers(&s);
    assert_eq!(got.0, left);
    shut(s);
    let derived = Path::new(DST).join("derived");
    for p in r.fs.paths().into_iter().filter(|p| p.starts_with(&derived)) {
        r.fs.remove_file(&p).unwrap();
    }
    let s = r.open(DST).unwrap();
    assert_eq!(got, answers(&s));
    shut(s);
}

/// The region a reader meets in `DST`'s log, as (segment, start, end).
fn region(r: &Rig) -> (u64, u64, u64) {
    let mut reader = crate::durable::start::log_reader(Path::new(DST), &r.env()).unwrap();
    let u = reader.refresh().unwrap();
    reader.close().unwrap();
    let met: Vec<_> = u
        .events
        .iter()
        .filter_map(|e| match e {
            ReadEvent::Corruption {
                file_id, region, ..
            } => Some((*file_id, region.start, region.end)),
            _ => None,
        })
        .collect();
    assert_eq!(met.len(), 1, "{met:?}");
    met[0]
}

/// Records `first..=last` lost in `DST`'s manifest, over the region its log holds.
fn record_lost(r: &Rig, first: Position, last: Position, generation: u32) {
    let (file_id, start, end) = region(r);
    let path = Path::new(DST).join(kvik_log::store::MANIFEST);
    let id = read_descriptor(&r.fs, Path::new(DST)).unwrap().store_id;
    let bytes = r.fs.read(&path).unwrap();
    let epoch = read_manifest(&bytes, &id).unwrap().last_epoch() + 1;
    let at = |p: Position| (p.generation, p.sequence);
    let range = LostRange {
        positions: None,
        identity: at(first),
        first: at(first),
        last: at(last),
        file_id,
        offset: start,
        length: end - start,
        cause: LossCause::Corruption,
        boot_id: [0; 16],
        id_floor: 0,
        time_before: None,
        time_after: None,
        extends: false,
        stamp: None,
    };
    let f = r.fs.open(&path, kvik_log::fs::OpenMode::ReadWrite).unwrap();
    let wall = r.clock.wall().0;
    f.write_at(
        &encode_record(RECORD_LOST_RANGE, epoch, generation, wall, Some(&range)),
        f.len().unwrap(),
    )
    .unwrap();
    f.sync_all().unwrap();
}

/// Q-12631 over a loss of the generation before the restore. The directory seeds the readers and the fold; a writer of
/// a restored generation reads the whole log whatever it finds (Q-9020).
#[test]
fn a_carried_recorded_range_in_the_restored_log_keeps_the_series_directory() {
    for place in [Place::Middle, Place::End] {
        let r = Rig::new();
        let (ids, end) = restored(&r, 4);
        let old = long(&r, end);
        let hit = in_segment(&old[0], place);
        let (from, to) = (hit[0].first, hit[1].last);
        damage(&r, hit);
        record_lost(&r, from, to, end.generation + 1);
        let s = r.open(DST).unwrap();
        emit(&s, ids[0], 2_000, 1.0);
        let s = with_seed_files(&r, s);
        let want = positions(&s, ids);
        shut(s);
        for start in 0..3 {
            let s = r.open(DST).unwrap();
            let w = s.writer().unwrap();
            w.wait_scan();
            assert_eq!(positions(&s, ids), want, "{place:?}");
            assert_eq!(w.latch.closed_count(), 1, "{place:?}: not met");
            let losses = s.losses();
            assert_eq!(losses.len(), 1, "{place:?} {losses:?}");
            assert!(losses[0].recorded, "{place:?} {losses:?}");
            assert_eq!((losses[0].first, losses[0].last), (Some(from), Some(to)));
            shut(s);
            assert!(series_directories(&r) > 0, "{place:?}, start {start}");
        }
    }
}

/// Q-13286, Q-13338: the root of a restored store names the losses recorded in the generation before it, and one that is
/// only reported (Q-13776), over which a reader that found it takes facts (Q-13287); writer and reader agree across
/// starts.
#[test]
fn the_root_of_a_restored_store_names_the_losses_of_the_generation_before() {
    let r = Rig::new();
    let (ids, end) = restored(&r, 4);
    let old = long(&r, end);
    let hit = in_segment(&old[0], Place::Middle);
    damage(&r, hit);
    record_lost(&r, hit[0].first, hit[1].last, end.generation + 1);
    const T0: i64 = 1_767_225_600_000_000_000;
    let root = || kvik_tree::read::newest_root(&r.fs, Path::new(DST), |_| true).expect("a root");
    let recorded = || {
        let id = read_descriptor(&r.fs, Path::new(DST)).unwrap().store_id;
        let bytes = r.fs.read(&Path::new(DST).join(kvik_log::store::MANIFEST));
        let m = read_manifest(&bytes.unwrap(), &id).unwrap();
        m.lost_ranges().cloned().collect::<Vec<_>>()
    };
    let day = || {
        let reader =
            crate::store::Reader::open(crate::config::ReaderConfig::new(DST).env(r.env())).unwrap();
        let used = crate::durable::windows::nodes::NODES_USED.get();
        let range = TimeRange::new(Timestamp(T0), Timestamp(T0 + 86_400_000_000_000));
        let count: Vec<u64> = ids
            .iter()
            .map(|&id| {
                reader
                    .window(id, Window::Absolute(range), Aggregate::Count)
                    .unwrap()
                    .count
            })
            .collect();
        let of_tree = crate::durable::windows::nodes::NODES_USED.get() > used;
        (count.iter().sum::<u64>(), of_tree)
    };
    let checked = |s: &Store, found: &[(LogPos, LogPos)], what: &str| {
        crate::settle_retry::settle_retrying(|| s.settle());
        let k = root();
        assert_eq!(k.checkpoint.generation, end.generation + 1, "{what}");
        let found_too = found.iter().copied();
        let hash = left_out_hash(&r.fs, Path::new(DST), found_too, k.checkpoint);
        assert_eq!((k.lost, recorded().len()), (hash, 1), "{what}");
        let facts = positions(s, ids).len() as u64;
        assert_eq!(day(), (facts, found.is_empty()), "{what}");
        k.floor
    };
    // A window ends at the clock's now, and the source's facts are of its first half hour.
    r.clock.advance(Duration::from_secs(2 * 86_400));
    let s = r.open(DST).unwrap();
    let floor = checked(&s, &[], "the first start");
    shut(s);
    let s = r.open(DST).unwrap();
    assert_eq!(
        checked(&s, &[], "the next start"),
        floor,
        "the tree is kept"
    );
    shut(s);

    let hit = in_segment(&old[1], Place::Middle);
    damage(&r, hit);
    let found = [(hit[0].first, hit[1].last)].map(|(a, z)| (log_pos(a), log_pos(z)));
    let s = r.open(DST).unwrap();
    assert_eq!(lost(&s).len(), 2);
    assert!(checked(&s, &found, "a loss reported and not recorded") > floor);
    shut(s);
    let s = r.open(DST).unwrap();
    checked(&s, &found, "the start after it");
    shut(s);
}
#[path = "restore_tail_tests.rs"]
mod tail_tests;
