//! A restore of a store that holds a recorded file loss over a listed segment that is gone, and a torn tail
//! (spec B.6; Q-8712, Q-8962).

use std::future::Future;
use std::pin::Pin;

use super::*;
use crate::durable::restore::Pause;

const MID: &str = "middle";

/// Moves the manual clock on by each wait, so Q-82's absent-object thresholds pass without sleeping.
struct ClockPause(ManualClock);

impl Pause for ClockPause {
    fn pause(&self, d: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        self.0.advance(d);
        Box::pin(std::future::ready(()))
    }
}

fn restore_paused(r: &Rig, dir: &str, sink: Arc<MemSink>) -> Position {
    block_on(restore(
        dir.into(),
        sink,
        &Encryption::Key(KEY),
        &RestoreMode::Full,
        &r.env(),
        &ClockPause(r.clock.clone()),
    ))
    .unwrap()
}

fn store_id(r: &Rig, dir: &str) -> [u8; 16] {
    read_descriptor(&r.fs, Path::new(dir)).unwrap().store_id
}

/// The lost ranges the log reader of the closed store in `dir` lists, as (first, last, file).
fn lost_ranges(r: &Rig, dir: &str) -> Vec<((u32, u64), (u32, u64), u64)> {
    let reader = crate::durable::start::log_reader(Path::new(dir), &r.env()).unwrap();
    let mut v: Vec<_> = reader
        .lost_ranges()
        .iter()
        .map(|l| (l.first, l.last, l.file_id))
        .collect();
    v.sort();
    v
}

fn recorded(s: &Store) -> Vec<(Position, Option<Position>, Option<Position>, Option<u64>, bool)> {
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
    a: SeriesId,
    /// The positions of `a` the gone segment held.
    gone: Vec<Position>,
    /// Every fact of `a` the source served before the segment went.
    all: Vec<Fact>,
}

/// `MID`: restored from `SRC` with `SRC`'s second sealed segment (the first defines the series) gone from the bucket, so the restore records it
/// lost; then written to and closed with a torn tail on its newest segment.
fn lossy() -> Lossy {
    let r = Rig::new();
    let (a, _) = source(&r, 12, 4);
    let (g, file_id) = *crate::durable::manifest::listing::sealed_in_log(
        &r.fs,
        Path::new(SRC),
        store_id(&r, SRC),
    )
    .unwrap()
    .iter()
    .nth(1)
    .unwrap();
    let s = r.open(SRC).unwrap();
    let all = history(&s, a);
    shut(s);
    let sink = Arc::new(MemSink::new());
    r.upload(SRC, &sink);
    let name = format!("log/{g:08x}-{file_id:016x}.kvl");
    let key = sink
        .objects()
        .into_keys()
        .find(|k| k.ends_with(&name))
        .expect("the segment was uploaded");
    sink.remove(&key);
    restore_paused(&r, MID, sink);
    let s = r.open(MID).unwrap();
    let kept: Vec<Position> = history(&s, a).iter().map(|f| f.position).collect();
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
    Lossy { r, a, gone, all }
}

/// Appends bytes that form no batch to the newest segment in `dir`'s log, as a write torn by a crash leaves it.
fn torn_tail(r: &Rig, dir: &str) {
    let log = Path::new(dir).join(kvik_log::store::LOG_DIR);
    let newest = r
        .fs
        .read_dir(&log)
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

#[test]
fn the_rig_records_the_gone_segment_lost_in_the_restore() {
    let l = lossy();
    assert!(!l.gone.is_empty());
    let s = l.r.open(MID).unwrap();
    let losses = recorded(&s);
    assert!(
        losses
            .iter()
            .any(|&(_, first, last, _, _)| first == Some(l.gone[0]) && last >= l.gone.last().copied()),
        "{losses:?} {:?}",
        l.gone
    );
    let _ = l.all;
    let _ = l.a;
}
