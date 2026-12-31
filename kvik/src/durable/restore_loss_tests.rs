//! A restore of a store that holds a recorded file loss over a listed segment that is gone, and a torn tail
//! (design B.6, `spec.md` §8 Restore; Q-8712, Q-8962, Q-9355).

use std::future::Future;
use std::pin::Pin;

use super::*;
use crate::durable::restore::Pause;

const MID: &str = "middle";

type Range = ((u32, u64), (u32, u64), u64);
type Recorded = (
    Position,
    Option<Position>,
    Option<Position>,
    Option<u64>,
    bool,
);

/// Moves the manual clock on by each wait, so Q-82's absent-object thresholds pass without sleeping.
struct ClockPause(ManualClock);

impl Pause for ClockPause {
    fn pause(&self, d: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        self.0.advance(d);
        Box::pin(std::future::ready(()))
    }
}

fn restore_paused(r: &Rig, dir: &str, sink: Arc<MemSink>) -> Position {
    let mut env = r.env();
    // No two restores have one nonce: a report tells its own losses by the stamp.
    let seed = dir.bytes().fold(1, |a, b| a * 31 + u64::from(b));
    env.entropy = Arc::new(crate::env::FixedEntropy::new(seed));
    block_on(restore(
        dir.into(),
        sink,
        &Encryption::Key(KEY),
        &RestoreMode::Full.into(),
        &env,
        &ClockPause(r.clock.clone()),
    ))
    .unwrap()
    .restored_end
}

fn store_id(r: &Rig, dir: &str) -> [u8; 16] {
    read_descriptor(&r.fs, Path::new(dir)).unwrap().store_id
}

/// The lost ranges the log reader of the closed store in `dir` lists, as (first, last, file).
fn lost_ranges(r: &Rig, dir: &str) -> Vec<Range> {
    let reader = crate::durable::start::log_reader(Path::new(dir), &r.env()).unwrap();
    let mut v: Vec<_> = reader
        .lost_ranges()
        .iter()
        .map(|l| (l.first, l.last, l.file_id))
        .collect();
    v.sort();
    v
}

fn recorded(s: &Store) -> Vec<Recorded> {
    let mut v: Vec<_> = s
        .losses()
        .iter()
        .filter(|l| l.recorded)
        .map(|l| (l.identity, l.first, l.last, l.file_id, l.acknowledged))
        .collect();
    v.sort();
    v
}

/// What [`lossy`] built.
struct Lossy {
    r: Rig,
    series: [SeriesId; 2],
    /// The positions the gone segment held.
    gone: Vec<Position>,
    /// Every fact the source served before the segment went.
    all: Vec<Fact>,
    /// The bucket `MID` was restored from, which its own backup continues.
    sink: Arc<MemSink>,
    /// The gone segment's object, as (key, bytes).
    removed: (String, Vec<u8>),
}

/// `MID`: restored from `SRC` with a sealed segment that holds facts only gone from the bucket, so the restore records it
/// lost; then written to, torn at its newest segment's tail, started again and sealed.
fn lossy() -> Lossy {
    let r = Rig::new();
    let s = r.open(SRC).unwrap();
    let a = block_on(s.define_series(gauge("site/a/power"))).unwrap();
    let b = block_on(s.define_series(gauge("site/b/power"))).unwrap();
    let sealed = || {
        crate::durable::manifest::listing::sealed_in_log(&r.fs, Path::new(SRC), store_id(&r, SRC))
            .unwrap()
            .kept
    };
    // Q-9650: the seal timer may split the definitions over two segments, so the segment removed is one sealed
    // wholly after the first facts, never the second sealed segment by count.
    r.seal(&s, SRC);
    let mut after_first_facts = Default::default();
    for i in 0..12 {
        emit(&s, a, i, i as f64);
        emit(&s, b, i, -(i as f64));
        if (i + 1) % 4 == 0 {
            r.seal(&s, SRC);
            if i == 3 {
                after_first_facts = sealed();
            }
        }
    }
    shut(s);
    let (g, file_id) = *sealed()
        .iter()
        .find(|x| !after_first_facts.contains(*x))
        .unwrap();
    let s = r.open(SRC).unwrap();
    let all = [history(&s, a), history(&s, b)].concat();
    shut(s);
    let sink = Arc::new(MemSink::new());
    r.upload(SRC, &sink);
    let name = format!("log/{g:08x}-{file_id:016x}.kvl");
    let key = sink
        .objects()
        .into_keys()
        .find(|k| k.ends_with(&name))
        .expect("the segment was uploaded");
    let removed = (key.clone(), sink.objects()[&key].clone());
    sink.remove(&key);
    restore_paused(&r, MID, sink.clone());
    let s = r.open(MID).unwrap();
    let kept: Vec<Position> = [history(&s, a), history(&s, b)]
        .concat()
        .iter()
        .map(|f| f.position)
        .collect();
    let gone: Vec<Position> = all
        .iter()
        .map(|f| f.position)
        .filter(|p| !kept.contains(p))
        .collect();
    for i in 100..104 {
        emit(&s, a, i, i as f64);
    }
    shut(s);
    torn_tail(&r, MID);
    // The start after the tear recovers the tail; sealing it puts what it kept within reach of a backup.
    let s = r.open(MID).unwrap();
    r.seal(&s, MID);
    shut(s);
    Lossy {
        r,
        series: [a, b],
        gone,
        all,
        sink,
        removed,
    }
}

/// Appends bytes that form no batch to the newest segment in `dir`'s log, as a write torn by a crash leaves it.
fn torn_tail(r: &Rig, dir: &str) {
    let log = Path::new(dir).join(kvik_log::store::LOG_DIR);
    let newest =
        r.fs.read_dir(&log)
            .unwrap()
            .into_iter()
            .filter_map(|e| kvik_log::name::SegmentName::parse(&e.name).map(|n| (n, e.name)))
            .max_by_key(|(n, _)| (n.generation, n.file_id))
            .unwrap()
            .1;
    let path = log.join(newest);
    let len = r.fs.read(&path).unwrap().len();
    r.fs.poke(&path, len, &[0xA5; 40]);
}

/// `MID` backed up into the bucket it was restored from and restored again into `DST`; both opened after.
fn restored_again(l: &Lossy) -> (Store, Store) {
    l.r.upload(MID, &l.sink);
    restore_paused(&l.r, DST, l.sink.clone());
    (l.r.open(MID).unwrap(), l.r.open(DST).unwrap())
}

#[test]
fn the_rig_records_the_gone_segment_lost_in_the_restore() {
    let l = lossy();
    assert!(!l.gone.is_empty());
    let s = l.r.open(MID).unwrap();
    let losses = recorded(&s);
    assert!(
        losses
            .iter()
            .any(|&(_, first, last, _, _)| first <= Some(l.gone[0])
                && last >= l.gone.last().copied()),
        "{losses:?} {:?}",
        l.gone
    );
    assert!(has_torn_tail(&s));
}

/// Q-13549: what `MID` recorded later has no part in what its restore lost, nor in what `Stats` says of it.
#[test]
fn a_stores_own_later_losses_are_not_in_the_report_of_its_restore() {
    let l = lossy();
    let s = l.r.open(MID).unwrap();
    assert!(has_torn_tail(&s) && recorded(&s).len() > 1);
    let lost = s.stats().restore.report.unwrap().lost;
    assert_eq!(lost.len(), 1, "{lost:?}");
    assert!(lost[0].first <= l.gone[0] && lost[0].last >= *l.gone.last().unwrap());
    shut(s);
    // As the check of the bucket records a restored file lost: the restore's cause, no stamp.
    let fs: Arc<dyn Fs> = Arc::new(l.r.fs.clone());
    let local = LocalStore {
        fs: fs.clone(),
        dir: MID.into(),
    };
    let found = local_restore(&local).unwrap().unwrap();
    let mut kept = found.record.files.iter().map(|f| &f.description);
    let kept = kept.rfind(|d| d.file_id != lost[0].file_id);
    let (first, last) = kept.unwrap().range.unwrap();
    let later = kvik_log::manifest::LostRange {
        identity: first,
        first,
        last,
        file_id: kept.unwrap().file_id,
        stamp: None,
        ..found.lost[0].clone()
    };
    let id = store_id(&l.r, MID);
    let Opened::Ready(mut app) = Appender::open(&*fs, Path::new(MID), id, 0).unwrap() else {
        panic!("the manifest does not open");
    };
    app.append(kvik_files::record::Body::LostRange(later), 0)
        .unwrap();
    drop(app);
    let (_, report) = opening(&fs, Path::new(MID)).unwrap().unwrap();
    assert_eq!(report.lost, lost);
}

/// Q-13549: they say nothing against the backup.
#[test]
fn a_loss_the_source_recorded_is_not_reported_as_the_restores() {
    let l = lossy();
    let (mid, dst) = restored_again(&l);
    shut(mid);
    assert!(!recorded(&dst).is_empty());
    assert_eq!(dst.stats().restore.report.unwrap().lost, []);
    shut(dst);
}

fn has_torn_tail(s: &Store) -> bool {
    s.losses().iter().any(|l| {
        l.recorded
            && l.kind == crate::health::LossKind::PossibleLoss
            && l.cause == crate::health::LossCause::TruncatedTail
    })
}

fn served(s: &Store, series: &[SeriesId; 2]) -> Vec<Position> {
    let mut v: Vec<Position> = series
        .iter()
        .flat_map(|&id| history(s, id))
        .map(|f| f.position)
        .collect();
    v.sort();
    v
}

#[test]
fn a_restored_store_reports_the_losses_of_the_store_it_was_restored_from() {
    let l = lossy();
    let (mid, dst) = restored_again(&l);
    let want = recorded(&mid);
    assert!(!want.is_empty());
    assert_eq!(recorded(&dst), want);
    assert!(has_torn_tail(&dst));
}

#[test]
fn a_loss_a_restore_carries_is_not_recorded_again_by_the_next_restore() {
    let l = lossy();
    let (mid, dst) = restored_again(&l);
    shut(mid);
    shut(dst);
    let want = lost_ranges(&l.r, MID);
    assert!(!want.is_empty());
    // Q-8962: the restored reader lists the ranges its restore record carries.
    assert_eq!(lost_ranges(&l.r, DST), want);
}

#[test]
fn reads_of_a_restored_store_skip_the_lost_range_and_serve_the_rest() {
    let l = lossy();
    let (mid, dst) = restored_again(&l);
    let positions = |s: &Store| -> Vec<Position> {
        let mut v: Vec<Position> = l
            .series
            .iter()
            .flat_map(|&id| history(s, id))
            .map(|f| f.position)
            .collect();
        v.sort();
        v
    };
    let served = positions(&dst);
    assert_eq!(served, positions(&mid));
    assert!(l.gone.iter().all(|p| !served.contains(p)));
    let kept_from_source = l
        .all
        .iter()
        .filter(|f| !l.gone.contains(&f.position))
        .count();
    assert_eq!(
        served
            .iter()
            .filter(|p| l.all.iter().any(|f| f.position == **p))
            .count(),
        kept_from_source
    );
}

/// Q-9355: an open loss whose copy answers again is restored (`spec.md` §8 Self-repair, design 2.4, Q-8128).
#[test]
fn a_segment_under_a_carried_loss_is_fetched_when_its_object_answers_again() {
    let l = lossy();
    l.sink.set(&l.removed.0, &l.removed.1);
    let (mid, dst) = restored_again(&l);
    let served = served(&dst, &l.series);
    shut(mid);
    shut(dst);
    assert!(
        l.gone.iter().all(|p| served.contains(p)),
        "{served:?} {:?}",
        l.gone
    );
}

/// The losses the unseen alerts of `s` name.
fn alerting(s: &Store) -> Vec<Position> {
    let mut v: Vec<_> = s
        .attention()
        .into_iter()
        .filter_map(|a| match a {
            crate::Alert::Corruption(c) => c.loss,
            _ => None,
        })
        .collect();
    v.sort();
    v
}

/// Q-13863: an alert seen stays seen in the store restored from it, and one not seen alerts there.
#[test]
fn a_restore_of_a_restored_store_alerts_of_the_losses_not_seen_in_its_source_alone() {
    for seen in [true, false] {
        let l = lossy();
        let s = l.r.open(MID).unwrap();
        let named = alerting(&s);
        assert!(!named.is_empty());
        if seen {
            block_on(s.acknowledge_losses(&named)).unwrap();
            assert_eq!(alerting(&s), []);
        }
        shut(s);
        let (s, d) = restored_again(&l);
        let want = if seen { Vec::new() } else { named };
        assert_eq!(alerting(&s), want, "{seen}: the source");
        assert_eq!(alerting(&d), want, "{seen}: the restored store");
        shut(s);
        shut(d);
        l.r.upload(DST, &l.sink);
        restore_paused(&l.r, "third", l.sink.clone());
        let t = l.r.open("third").unwrap();
        assert_eq!(alerting(&t), want, "{seen}: restored from that one");
        shut(t);
    }
}
