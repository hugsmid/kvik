//! The chunk job's part of the differential (Q-7801): histories compacted and released, then a compacted file
//! damaged and recorded lost. The model backend runs no job and has no files, so after the damage every durable read
//! gives the model's answer or refuses (Q-8040).

use std::fmt::Debug;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use kvik::{CompactedFile, Fact, Position, Reader, RecordLost, SeriesId, Store, StoreConfig, View};
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;

use crate::common::durable::World;
use crate::common::release::{self, RELEASE_LIMIT};
use crate::common::{at, block_on};

pub const RELEASE_AFTER: Duration = Duration::from_secs(3_600);
/// The chunk job's grace hour after a start.
const GRACE: Duration = Duration::from_secs(3_600);

/// Starts in the release drive, enough for the segments a generated history seals.
const RESTARTS: usize = 12;
pub const SEAL_INTERVAL: Duration = Duration::from_millis(20);

/// Settles `s`, starting it again while the read's cut expired, as its error asks (Q-7970, Q-8041).
pub fn settle(s: &Store) -> Result<(), String> {
    let mut r = s.settle();
    for _ in 0..3 {
        match &r {
            Err(e) if e.to_string().contains("start it again") => r = s.settle(),
            _ => break,
        }
    }
    r.map_err(|e| e.to_string())
}

/// Gives the durable log's real-clock seal timer time to seal the segment in use.
pub fn await_seal(s: &Store) {
    if s.is_durable() {
        std::thread::sleep(SEAL_INTERVAL * 3);
    }
}

/// Histories that compacted a file, released a segment, damaged a file and recorded one lost.
pub static COMPACTED: AtomicU64 = AtomicU64::new(0);
pub static RELEASED: AtomicU64 = AtomicU64::new(0);
pub static REFUSED: AtomicU64 = AtomicU64::new(0);
pub static LOST: AtomicU64 = AtomicU64::new(0);

/// The error's variant: what the backends must agree on when both refuse.
fn class(e: &impl Debug) -> String {
    let s = format!("{e:?}");
    s.split(|c: char| !c.is_alphanumeric())
        .next()
        .unwrap_or("")
        .to_owned()
}

fn unpositioned(mut f: Fact) -> Fact {
    f.position = Position::ORIGIN;
    f
}

/// Gives the durable store time to release within a history. No decision is awaited: a check that found nothing to
/// release waits a minute of real time.
pub fn await_release(s: &Store) {
    if !s.is_durable() {
        return;
    }
    let (mut last, mut same) = (None, 0);
    for _ in 0..400 {
        let m = s.stats().maintenance;
        if m.awaiting_release_bytes == 0 {
            break;
        }
        same = if last == m.awaiting_release {
            same + 1
        } else {
            0
        };
        if same >= 40 {
            break;
        }
        last = m.awaiting_release;
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The refusal's class and its full text.
fn refused(e: &impl Debug) -> (String, String) {
    (class(e), format!("{e:?}"))
}

fn facts_explained(
    r: &Reader,
    id: SeriesId,
    from: i64,
    to: i64,
    view: View,
) -> Result<Vec<Fact>, (String, String)> {
    r.facts(id, at(from)..at(to), view)
        .map_err(|e| refused(&e))?
        .map(|f| f.map(unpositioned).map_err(|e| refused(&e)))
        .collect()
}

fn facts(r: &Reader, id: SeriesId, from: i64, to: i64, view: View) -> Result<Vec<Fact>, String> {
    facts_explained(r, id, from, to, view).map_err(|e| e.0)
}

/// Point lookups and bounded reads of a series, each as text or its refusal's class.
pub fn lookups(r: &Reader, id: SeriesId) -> Vec<Result<String, String>> {
    lookups_explained(r, id).0
}

/// [`lookups`], with the full text of each refusal, which the comparison does not see (Q-11477).
pub fn lookups_explained(r: &Reader, id: SeriesId) -> (Vec<Result<String, String>>, Vec<String>) {
    let row = |t| {
        r.at(id, at(t), View::Current)
            .map(|f| format!("{:?}", f.map(unpositioned)))
            .map_err(|e| refused(&e))
    };
    let bounded = |from, to, view| facts_explained(r, id, from, to, view).map(|f| format!("{f:?}"));
    let all = [
        row(-300),
        row(0),
        row(300),
        bounded(-300, 300, View::History),
        bounded(0, 1, View::Current),
    ];
    let reasons = all
        .iter()
        .filter_map(|x| x.as_ref().err().map(|e| e.1.clone()))
        .collect();
    (
        all.into_iter().map(|x| x.map_err(|e| e.0)).collect(),
        reasons,
    )
}

/// Every read the fault phase compares: each series id in use and some past them, in two views, whole and bounded,
/// and the lookups.
fn cells(r: &Reader) -> Vec<Result<String, String>> {
    let mut out = Vec::new();
    for id in (0..24).map(SeriesId) {
        for view in [View::History, View::Current] {
            for (from, to) in [(-1_000_000, 1_000_000), (-300, 300)] {
                out.push(facts(r, id, from, to, view).map(|f| format!("{f:?}")));
            }
        }
        out.extend(lookups(r, id));
    }
    out
}

/// Each durable read gives the model's answer or refuses where the model, which has no faults, answers; never a
/// different answer. Returns the reads refused.
fn agree_or_refuse(
    what: &str,
    model: &[Result<String, String>],
    durable: &[Result<String, String>],
) -> Result<u64, TestCaseError> {
    let mut refused = 0;
    for (k, (m, d)) in model.iter().zip(durable).enumerate() {
        match (m, d) {
            _ if m == d => {}
            (Ok(_), Err(_)) => refused += 1,
            _ => prop_assert!(false, "{what}: read {k}: model {m:?} durable {d:?}"),
        }
    }
    Ok(refused)
}

fn kvc(w: &World) -> Vec<(PathBuf, CompactedFile)> {
    let data = Path::new(&w.dir).join("data");
    let mut out: Vec<_> =
        w.fs.paths()
            .into_iter()
            .filter(|p| p.starts_with(&data))
            .filter_map(|p| {
                let stem = p.file_name()?.to_str()?.strip_suffix(".kvc")?.to_owned();
                let (g, id) = stem.split_once('-')?;
                let file = CompactedFile {
                    generation: u32::from_str_radix(g, 16).ok()?,
                    file_id: u64::from_str_radix(id, 16).ok()?,
                };
                Some((p, file))
            })
            .collect();
    out.sort();
    out
}

/// Compacts what is due, then releases segments: each start moves the clock past the hold and the grace hour before
/// the job's first release turn, since a held turn waits a minute of real time. A segment's release record and its
/// unlink take a start each, as the store's own readers lease the epoch they opened at (6.4 row 3, X-6).
fn released(w: &World, config: &StoreConfig, durable: Store) -> Result<Store, TestCaseError> {
    await_seal(&durable);
    let settled = settle(&durable);
    prop_assert!(settled.is_ok(), "{settled:?}");
    let mut s = durable;
    let (mut last, mut released) = (None, false);
    let (mut starts, limit) = (0, Instant::now() + RELEASE_LIMIT);
    while starts < RESTARTS {
        block_on(s.shutdown()).unwrap();
        drop(s);
        s = block_on(Store::open(config.clone())).unwrap();
        w.clock
            .advance(RELEASE_AFTER.max(GRACE) + Duration::from_secs(1));
        // A check made before the clock moved is held by the grace hour: that start does not count.
        if release::await_release(&w.fs, &w.dir, &s).as_deref() == Some("Grace") {
            prop_assert!(Instant::now() < limit, "every check came early");
            continue;
        }
        starts += 1;
        let (mut n, mut same) = (kvc(w).len(), 0);
        while same < 60 {
            std::thread::sleep(Duration::from_millis(5));
            let now = kvc(w).len();
            (n, same) = if now == n { (n, same + 1) } else { (now, 0) };
        }
        let m = s.stats().maintenance;
        released |= m.released_segments > 0;
        let state = (n, m.awaiting_release_bytes, m.released_segments);
        if last == Some(state) && m.released_segments == 0 {
            break;
        }
        last = Some(state);
    }
    RELEASED.fetch_add(u64::from(released), Ordering::Relaxed);
    Ok(s)
}

/// Damages the `pick`th compacted file, records it lost, starts again and compacts again; each read agrees with
/// the model or refuses, and the loss stays reported through the restart and the later compaction.
pub fn faults(
    w: &World,
    config: &StoreConfig,
    durable: Store,
    model: &Store,
    pick: usize,
) -> Result<Store, TestCaseError> {
    let durable = released(w, config, durable)?;
    let files = kvc(w);
    if files.is_empty() {
        return Ok(durable);
    }
    COMPACTED.fetch_add(1, Ordering::Relaxed);
    let expected = cells(&model.reader());
    // A retired file, or a live one not yet damaged, is refused `NotCompacted`; another refusal names a live file,
    // whose damage reads meet.
    let live: Vec<_> = files
        .iter()
        .filter(|(_, f)| format!("{:?}", durable.lost_check(*f, false)) != "Err(NotCompacted)")
        .collect();
    let (path, file) = if live.is_empty() {
        &files[pick % files.len()]
    } else {
        live[pick % live.len()]
    };
    let len = w.fs.read(path).map_or(0, |b| b.len());
    w.fs.poke(path, (64 + pick % 4_096) % len.max(1), b"XXXXXXXX");
    let mut refused = agree_or_refuse("damaged, fresh reader", &expected, &cells(&w.reader()))?;
    refused += agree_or_refuse("damaged, store", &expected, &cells(&durable.reader()))?;
    let call = RecordLost::new(*file).accept_unreadable(true);
    let recorded = block_on(durable.record_file_lost(call));
    let losses = durable.losses();
    if let Ok(report) = &recorded {
        LOST.fetch_add(1, Ordering::Relaxed);
        prop_assert!(
            losses.contains(&report.report),
            "{report:?} not in {losses:?}"
        );
    }
    refused += agree_or_refuse("recorded", &expected, &cells(&durable.reader()))?;
    block_on(durable.shutdown()).unwrap();
    drop(durable);
    let s = block_on(Store::open(config.clone())).unwrap();
    prop_assert_eq!(&s.losses(), &losses, "after the restart");
    refused += agree_or_refuse("restarted", &expected, &cells(&s.reader()))?;
    let settled = settle(&s);
    await_release(&s);
    prop_assert_eq!(
        &s.losses(),
        &losses,
        "after compacting again: {:?}",
        settled
    );
    refused += agree_or_refuse("compacted again", &expected, &cells(&s.reader()))?;
    REFUSED.fetch_add(u64::from(refused > 0), Ordering::Relaxed);
    Ok(s)
}
