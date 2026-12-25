//! What a read costs over a jump of 2^32 ids: a few opens and listings, never a name for each id (Q-13159).

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::Instant;

use super::*;
use crate::fs::{Fs, StdFs};

const JUMP: u64 = 1 << 32;
const NONE: fn(u64, u64, u64) -> bool = |_, _, _| false;

/// `fs`'s store copied to a directory of the real file system, removed when dropped.
struct OnDisk(PathBuf);

impl OnDisk {
    fn copy(fs: &MemFs) -> OnDisk {
        let to = std::env::temp_dir().join(format!("kvik-jump-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&to);
        let mut dirs = vec![PathBuf::new()];
        while let Some(at) = dirs.pop() {
            std::fs::create_dir_all(to.join(&at)).unwrap();
            for e in fs.read_dir(&Path::new("s").join(&at)).unwrap() {
                let name = at.join(&e.name);
                match fs.read(&Path::new("s").join(&name)) {
                    Some(bytes) => std::fs::write(to.join(&name), bytes).unwrap(),
                    None => dirs.push(name),
                }
            }
        }
        std::fs::create_dir_all(to.join("leases")).unwrap();
        OnDisk(to)
    }
}

impl Drop for OnDisk {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

type Call = (&'static str, fn(&mut LogReader, &Points));

struct Points {
    below: SegmentName,
    first: WantedAt,
    /// When the first batch was committed.
    time: i64,
}

fn wanted() -> [Wanted; 1] {
    [Wanted {
        series_id: 4,
        from: i64::MIN,
        to: i64::MAX,
    }]
}

const CALLS: &[Call] = &[
    ("refresh", |r, _| {
        assert_eq!(facts_of(&r.refresh().unwrap().events), ALL);
    }),
    ("lookup", |r, _| {
        let got = r.lookup(&wanted(), &NONE).unwrap();
        assert!(got.complete[0]);
        assert_eq!(got.facts.len(), 180);
    }),
    ("lookup_at", |r, p| {
        let got = r.lookup_at(&[p.first], &NONE).unwrap();
        assert!(got.complete[0]);
        assert_eq!(got.facts.len(), 1);
    }),
    ("start_after", |r, p| {
        assert!(r.start_after(p.first.position).unwrap());
        assert!(r.view.file_id <= p.below.file_id);
        r.sealed_bytes_ahead().unwrap();
        r.refresh().unwrap();
    }),
    ("start_past", |r, p| {
        let n = p.below;
        assert!(r.start_past(n.generation, n.file_id).unwrap().is_some());
        r.refresh().unwrap();
    }),
    ("position_at", |r, p| {
        let got = r.position_at(p.time, &NONE).unwrap();
        assert!(got.complete);
        assert!(got.position.unwrap() < r.state().durable);
    }),
];

/// A reader of the store in `dir`, and what it asks of its files from then on.
pub(super) fn watched(dir: &Path, fs: Arc<dyn Fs>) -> (LogReader, Arc<Seen>) {
    let seen = Arc::new(Seen::default());
    let watching = Arc::new(Watching {
        inner: fs,
        seen: seen.clone(),
    });
    let clock = Arc::new(SystemClock::default());
    let cfg = ReaderConfig::new(dir, watching, clock, Some([2; 16]), [80; 16]);
    let r = LogReader::open(cfg).unwrap();
    seen.take();
    (r, seen)
}

/// The segment, first fact and commit time of each batch of `fs`'s log.
fn firsts(fs: &Arc<MemFs>) -> Vec<(u64, WantedAt, i64)> {
    let events = reader(fs, 81).refresh().unwrap().events;
    let first = |e| match e {
        ReadEvent::Batch(b) => {
            let Item::Fact(i) = &b.content.items[0] else {
                panic!("{b:?}")
            };
            let at = WantedAt {
                series_id: i.series_id,
                t: i.t,
                position: b.first,
            };
            (b.file_id, at, b.commit_time)
        }
        e => panic!("{e:?}"),
    };
    events.into_iter().map(first).collect()
}

/// More opens than a search of [`MAX_SEARCH`] names, each under two extensions, and the reads after it take.
const OPENS: u64 = 2 * MAX_SEARCH + 100;

#[test]
fn a_read_over_an_id_jump_of_2_to_the_32_ends_within_100_ms() {
    let f = far_by(JUMP);
    let disk = OnDisk::copy(&f.fs);
    let (_, first, time) = firsts(&f.fs)[0];
    let p = Points {
        below: f.below,
        first,
        time,
    };
    let on: [(&Path, Arc<dyn Fs>); 2] =
        [(Path::new("s"), f.fs.clone()), (&disk.0, Arc::new(StdFs))];
    for (dir, fs) in on {
        for (what, call) in CALLS {
            let mut best = Duration::MAX;
            for _ in 0..5 {
                let (mut r, seen) = watched(dir, fs.clone());
                let from = Instant::now();
                call(&mut r, &p);
                best = best.min(from.elapsed());
                let (opens, _, listings) = seen.take();
                assert!(opens <= OPENS, "{what}: {opens} opens");
                assert!(listings <= 5, "{what}: {listings} listings");
            }
            assert!(best < Duration::from_millis(100), "{what}: {best:?}");
        }
    }
}

#[test]
fn a_search_starts_above_the_released_prefix() {
    const RELEASED: u64 = 131_000;
    let (fs, log) = store(60);
    log.shutdown().unwrap();
    let gap = RELEASED - names(&fs).last().unwrap().file_id;
    let (below, log) = gap_of(&fs, gap);
    put_in(&log, 60..180);
    log.shutdown().unwrap();
    let ids: Vec<_> = (1..=RELEASED)
        .map(|file_id| SegmentName {
            file_id,
            sealed: true,
            ..below
        })
        .collect();
    for some in ids.chunks(1 << 15) {
        record_released(&fs, some);
    }
    for n in names(&fs).iter().filter(|n| n.file_id <= below.file_id) {
        fs.remove_file(&Path::new("s").join(LOG_DIR).join(n.to_string()))
            .unwrap();
    }
    let first = names(&fs)[0].file_id;
    assert!(first > RELEASED);
    let (mut r, seen) = watched(Path::new("s"), fs.clone());
    let mark = r.read_mark().unwrap();
    let last = names(&fs).len() as u64;
    let mut wanted = Vec::new();
    for n in names(&fs) {
        let base = r.base_of(0, n.file_id, mark.file_id, &mut Default::default());
        wanted.extend(base.unwrap().map(|b| (n.file_id, b)));
    }
    seen.take();
    for &(file_id, base) in &wanted {
        let mut probed = Default::default();
        let got = r.segment_holding(base, 0, mark.file_id, &mut probed);
        assert_eq!(got.unwrap(), Some(file_id));
        let lowest = probed.bases.keys().min();
        assert!(lowest.is_some_and(|k| *k > RELEASED), "{lowest:?}");
        let (opens, _, listings) = seen.take();
        assert!(opens <= 2 + 2 * last, "{opens} opens for {last} segments");
        assert_eq!(listings, 0);
    }
    // A released position: every id above the prefix is tried, none in it, and then a listing for one not yet unlinked.
    let mut probed = Default::default();
    let got = r.segment_holding(wanted[0].1 - 1, 0, mark.file_id, &mut probed);
    assert_eq!(got.unwrap(), None);
    assert_eq!(probed.bases.keys().min(), Some(&(RELEASED + 1)));
    assert_eq!(seen.take().2, 2);
    let sequence = wanted[1].1;
    let after = Position {
        generation: 0,
        sequence,
    };
    assert!(r.start_after(after).unwrap());
    assert!(seen.take().0 <= 6 + 2 * last);
}

#[test]
fn a_released_segment_still_on_disk_is_found_by_a_search() {
    for unlinked in [false, true] {
        let (fs, log) = store(300);
        log.shutdown().unwrap();
        let firsts = firsts(&fs);
        let all = names(&fs);
        record_released(&fs, &all[..3]);
        if unlinked {
            fs.remove_file(&Path::new("s").join(LOG_DIR).join(all[2].to_string()))
                .unwrap();
        }
        let r = reader(&fs, 82);
        let last = all.last().unwrap().file_id;
        for (file_id, w, _) in firsts {
            let sequence = w.position.sequence;
            let got = r.segment_holding(sequence, 0, last, &mut Default::default());
            if unlinked && file_id == all[2].file_id {
                assert_eq!(got.unwrap(), Some(all[1].file_id));
            } else {
                assert_eq!(got.unwrap(), Some(file_id), "{sequence} {unlinked}");
            }
        }
    }
}

/// Each name with no file is refused; the listing's search meets none of them but a segment's other name.
#[test]
fn an_open_that_fails_counts_toward_the_names_a_search_tries() {
    let f = far();
    let last = names(&f.fs).last().unwrap().file_id;
    let (r, seen) = watched(Path::new("s"), f.fs.clone());
    seen.refusing.store(true, Ordering::SeqCst);
    let got = r.segment_holding(1, 0, last, &mut Default::default());
    let (opens, _, listings) = seen.take();
    assert!(opens <= OPENS, "{opens} opens");
    assert_eq!(listings, 2);
    // A sealed segment is looked for under its open name first, so each is unreadable here.
    assert!(got.is_err(), "{got:?}");
}
