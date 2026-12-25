use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use super::parts_and_lookup::{names, reader, store};
use crate::fs::{DirEntry, Fs, FsFile, MemFs, OpenMode};
use crate::mark::MarkSlot;
use crate::name::SegmentName;
use crate::reader::segments::MAX_PROBES;
use crate::reader::{LogReader, ReadEvent, ReaderConfig, ReaderError};
use crate::reader::{Wanted, Within};
use crate::writer::SystemClock;

/// A listing of `log/` that lacks the names in `hidden` (a rename on each side of a directory read, 3.4), and a
/// count of opens of any name holding `counted`.
#[derive(Debug)]
pub(super) struct Hiding {
    inner: Arc<MemFs>,
    hidden: Mutex<Vec<String>>,
    counted: Mutex<String>,
    pub(super) opens: AtomicU64,
    /// A seal (`.open` to `.kvl`) run at the first open that misses: a rename between two opens.
    seal_on_miss: Mutex<Option<(PathBuf, PathBuf)>>,
}

impl Fs for Hiding {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>> {
        let c = self.counted.lock().unwrap();
        if !c.is_empty() && path.to_string_lossy().contains(c.as_str()) {
            self.opens.fetch_add(1, Ordering::SeqCst);
        }
        let r = self.inner.open(path, mode);
        if r.as_ref()
            .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
            && let Some((from, to)) = self.seal_on_miss.lock().unwrap().take()
        {
            self.inner.rename(&from, &to)?;
        }
        r
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.inner.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        let hidden = self.hidden.lock().unwrap();
        let mut v = self.inner.read_dir(path)?;
        v.retain(|e| !hidden.iter().any(|h| e.name.contains(h.as_str())));
        Ok(v)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.inner.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.inner.remove_file(path)
    }
    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        self.inner.sync_dir(path)
    }
    fn space(&self, path: &Path) -> io::Result<crate::fs::Space> {
        self.inner.space(path)
    }
}

pub(super) fn hiding(
    fs: &Arc<MemFs>,
    hidden: Vec<String>,
    counted: &str,
) -> (Arc<Hiding>, LogReader) {
    let h = Arc::new(Hiding {
        inner: fs.clone(),
        hidden: Mutex::new(hidden),
        counted: Mutex::new(counted.into()),
        opens: AtomicU64::new(0),
        seal_on_miss: Mutex::new(None),
    });
    let r = LogReader::open(ReaderConfig::new(
        "s",
        h.clone(),
        Arc::new(SystemClock::default()),
        Some([2; 16]),
        [40; 16],
    ))
    .unwrap();
    (h, r)
}

pub(super) fn stem(n: SegmentName) -> String {
    format!("{:08x}-{:016x}.", n.generation, n.file_id)
}

fn facts_read(r: &mut LogReader) -> usize {
    r.refresh()
        .unwrap()
        .events
        .iter()
        .map(|e| match e {
            ReadEvent::Batch(b) => b.content.items.len(),
            _ => 0,
        })
        .sum()
}

fn wanted() -> Vec<Wanted> {
    (0..20)
        .map(|series_id| Wanted {
            series_id,
            from: i64::MIN,
            to: i64::MAX,
        })
        .collect()
}

#[test]
fn a_listing_that_lacks_a_file_id_below_the_mark_is_filled_by_name() {
    let (fs, log) = store(200);
    let all = names(&fs);
    assert!(all.len() >= 4, "{all:?}");
    let gap = all[1];
    let whole = facts_read(&mut reader(&fs, 41));
    let (_, mut r) = hiding(&fs, vec![stem(gap)], "");
    assert!(
        r.segments()
            .unwrap()
            .iter()
            .all(|n| n.file_id != gap.file_id),
        "the listing lacks it"
    );
    assert_eq!(facts_read(&mut r), whole, "the first pass reads it");

    let lost = |_, _, _| false;
    let full = reader(&fs, 42).lookup(&wanted(), &lost).unwrap();
    let (_, mut r) = hiding(&fs, vec![stem(gap)], "");
    let got = r
        .lookup_within(&wanted(), &lost, Within::default())
        .unwrap();
    assert!(got.complete.iter().all(|&c| c));
    assert_eq!(got.facts.len(), full.facts.len(), "the range read reads it");
    assert!(got.listed.contains(&gap.file_id));
    log.shutdown().unwrap();
}

#[test]
fn a_file_id_found_absent_is_probed_once() {
    let (fs, log) = store(200);
    let all = names(&fs);
    let gap = all[1];
    let (h, r) = hiding(&fs, vec![stem(gap)], &stem(gap));
    let dir = Path::new("s").join(crate::store::LOG_DIR);
    fs.remove_file(&dir.join(gap.to_string())).unwrap();
    let mark = r.read_mark().unwrap();
    assert!(gap.file_id < mark.file_id);

    for _ in 0..3 {
        let mut listed: Vec<SegmentName> = all.iter().copied().filter(|n| *n != gap).collect();
        listed.retain(|n| n.file_id <= mark.file_id);
        r.fill(&mut listed, &mark).unwrap();
        assert!(listed.iter().all(|n| n.file_id != gap.file_id));
    }
    assert_eq!(
        h.opens.load(Ordering::SeqCst),
        2,
        "below the mark's: once, under both names"
    );
    assert_eq!(r.gone.len(), 1);

    // At the mark's file id the same absence is probed again at each use, never remembered.
    let at = crate::mark::MarkSlot {
        file_id: gap.file_id,
        ..mark
    };
    let (h, r) = hiding(&fs, vec![], &stem(gap));
    for _ in 0..3 {
        assert!(
            r.probe_once(gap.file_id, gap.generation, at.file_id)
                .unwrap()
                .is_none()
        );
    }
    assert_eq!(h.opens.load(Ordering::SeqCst), 6);
    assert_eq!(r.gone.len(), 0);
    log.shutdown().unwrap();
}

#[test]
fn the_marks_segment_missing_from_the_listing_is_found_by_name() {
    let (fs, log) = store(200);
    let r0 = reader(&fs, 43);
    let mark = r0.read_mark().unwrap();
    let at = names(&fs)
        .into_iter()
        .find(|n| n.file_id == mark.file_id)
        .unwrap();
    let whole = facts_read(&mut reader(&fs, 44));
    let (_, mut r) = hiding(&fs, vec![stem(at)], "");
    assert_eq!(facts_read(&mut r), whole);
    let lost = |_, _, _| false;
    let (_, mut r) = hiding(&fs, vec![stem(at)], "");
    let got = r
        .lookup_within(&wanted(), &lost, Within::default())
        .unwrap();
    assert!(got.complete.iter().all(|&c| c));
    assert!(got.listed.contains(&at.file_id));
    log.shutdown().unwrap();
}

#[test]
fn a_probe_opens_the_open_name_before_the_sealed_one() {
    let (fs, log) = store(200);
    let gap = names(&fs)[1];
    let dir = Path::new("s").join(crate::store::LOG_DIR);
    let open = SegmentName {
        sealed: false,
        ..gap
    };
    fs.rename(&dir.join(gap.to_string()), &dir.join(open.to_string()))
        .unwrap();
    let (h, r) = hiding(&fs, vec![], "");
    *h.seal_on_miss.lock().unwrap() = Some((dir.join(open.to_string()), dir.join(gap.to_string())));
    // `.open` first: a miss there can only be followed by the `.kvl` a seal made.
    assert!(r.probe(gap.file_id, gap.generation).unwrap().is_some());
    log.shutdown().unwrap();
}

#[test]
fn position_at_over_a_listing_that_lacks_a_segment_answers_as_the_whole_log() {
    let (fs, log) = store(200);
    let gap = names(&fs)[1];
    let times: Vec<i64> = reader(&fs, 92)
        .refresh()
        .unwrap()
        .events
        .into_iter()
        .filter_map(|e| match e {
            ReadEvent::Batch(b) => Some(b.commit_time),
            _ => None,
        })
        .collect();
    assert!(!times.is_empty());
    let mut plain = reader(&fs, 45);
    let (_, mut r) = hiding(&fs, vec![stem(gap)], "");
    for &at in &times {
        let want = plain.position_at(at, &|_, _, _| false).unwrap();
        let got = r.position_at(at, &|_, _, _| false).unwrap();
        assert!(got.complete, "at {at}");
        assert_eq!(got.position, want.position, "at {at}");
    }
    log.shutdown().unwrap();
}

#[test]
fn fill_opens_only_the_ids_the_listing_lacks() {
    let (fs, log) = store(200);
    let all = names(&fs);
    let gap = all[1];
    let dir = Path::new("s").join(crate::store::LOG_DIR);
    let (h, r) = hiding(&fs, vec![], &dir.to_string_lossy());
    let mark = r.read_mark().unwrap();
    let below: Vec<SegmentName> = all
        .iter()
        .copied()
        .filter(|n| n.file_id <= mark.file_id)
        .collect();

    let base = h.opens.load(Ordering::SeqCst);
    let mut whole = below.clone();
    r.fill(&mut whole, &mark).unwrap();
    assert_eq!(whole, below);
    assert_eq!(
        h.opens.load(Ordering::SeqCst) - base,
        0,
        "a whole listing opens nothing"
    );

    let mut lacking: Vec<SegmentName> = below.iter().copied().filter(|n| *n != gap).collect();
    r.fill(&mut lacking, &mark).unwrap();
    assert_eq!(lacking, below);
    assert_eq!(
        h.opens.load(Ordering::SeqCst) - base,
        2,
        "the lacking id's two names only"
    );
    log.shutdown().unwrap();
}

#[test]
fn fill_tries_both_neighbours_generations_across_a_boundary() {
    let (fs, log) = store(200);
    let all = names(&fs);
    let gap = all[1];
    let dir = Path::new("s").join(crate::store::LOG_DIR);
    let mark0 = reader(&fs, 47).read_mark().unwrap();
    let upper = gap.generation + 1;
    let mark = crate::mark::MarkSlot {
        generation: upper,
        ..mark0
    };
    let listing: Vec<SegmentName> = all
        .iter()
        .copied()
        .filter(|n| n.file_id <= mark.file_id && *n != gap)
        .map(|n| SegmentName {
            generation: if n.file_id > gap.file_id {
                upper
            } else {
                n.generation
            },
            ..n
        })
        .collect();

    let mut l = listing.clone();
    reader(&fs, 48).fill(&mut l, &mark).unwrap();
    assert!(
        l.contains(&gap),
        "found under the lower neighbour's generation"
    );

    let moved = SegmentName {
        generation: upper,
        ..gap
    };
    fs.rename(&dir.join(gap.to_string()), &dir.join(moved.to_string()))
        .unwrap();
    let mut l = listing;
    reader(&fs, 49).fill(&mut l, &mark).unwrap();
    assert!(
        l.contains(&moved),
        "found under the upper neighbour's generation"
    );
    log.shutdown().unwrap();
}

#[test]
fn fill_finds_a_segment_under_a_generation_between_its_neighbours() {
    let (fs, log) = store(200);
    let all = names(&fs);
    let gap = all[1];
    let dir = Path::new("s").join(crate::store::LOG_DIR);
    let mark0 = reader(&fs, 47).read_mark().unwrap();
    let upper = gap.generation + 2;
    let mark = crate::mark::MarkSlot {
        generation: upper,
        ..mark0
    };
    let listing: Vec<SegmentName> = all
        .iter()
        .copied()
        .filter(|n| n.file_id <= mark.file_id && *n != gap)
        .map(|n| SegmentName {
            generation: if n.file_id > gap.file_id {
                upper
            } else {
                n.generation
            },
            ..n
        })
        .collect();
    let middle = SegmentName {
        generation: gap.generation + 1,
        ..gap
    };
    fs.rename(&dir.join(gap.to_string()), &dir.join(middle.to_string()))
        .unwrap();
    let mut l = listing;
    reader(&fs, 50).fill(&mut l, &mark).unwrap();
    assert!(l.contains(&middle), "{l:?}");
    log.shutdown().unwrap();
}

#[test]
fn position_at_with_the_marks_segment_missing_is_incomplete() {
    let (fs, log) = store(200);
    let mark = reader(&fs, 50).read_mark().unwrap();
    let at = names(&fs)
        .into_iter()
        .find(|n| n.file_id == mark.file_id)
        .unwrap();
    let dir = Path::new("s").join(crate::store::LOG_DIR);
    fs.remove_file(&dir.join(at.to_string())).unwrap();
    let got = reader(&fs, 51).position_at(0, &|_, _, _| false).unwrap();
    assert!(!got.complete);
    log.shutdown().unwrap();
}

/// The listing up to the mark's, less the names in `gap`; a reader counting every open of `log/` until then.
fn lacking(
    fs: &Arc<MemFs>,
    gap: &[SegmentName],
    mark: &MarkSlot,
) -> (Vec<SegmentName>, Arc<Hiding>, LogReader) {
    let mut listed = names(fs);
    listed.retain(|n| n.file_id < mark.file_id && !gap.contains(n));
    let dir = Path::new("s").join(crate::store::LOG_DIR);
    let (h, r) = hiding(fs, vec![], &dir.to_string_lossy());
    h.opens.store(0, Ordering::SeqCst);
    (listed, h, r)
}

#[test]
fn a_mark_far_past_the_listed_segments_is_refused_with_no_probe() {
    let (fs, log) = store(200);
    let near = reader(&fs, 60).read_mark().unwrap();
    let last = names(&fs).last().unwrap().file_id;
    for far in [last + MAX_PROBES + 2, u64::MAX] {
        let mark = MarkSlot {
            file_id: far,
            ..near
        };
        let (listed, h, r) = lacking(&fs, &[], &mark);
        let mut names = listed.clone();
        let e = r.fill(&mut names, &mark).unwrap_err();
        assert!(
            matches!(e, ReaderError::GapTooLong { from, to } if from == last + 1 && to == far - 1),
            "{e:?}"
        );
        assert_eq!(names, listed);
        assert_eq!(h.opens.load(Ordering::SeqCst), 0);
        assert_eq!(r.gone.len(), 0);
    }
    log.shutdown().unwrap();
}

#[test]
fn a_gap_at_the_limit_is_filled_and_one_above_is_refused() {
    let (fs, log) = store(200);
    let all = names(&fs);
    // Two gaps, of two ids and of one: the count runs over the whole listing.
    let gap = [all[1], all[2], all[4]];
    let mark = reader(&fs, 61).read_mark().unwrap();
    assert!(all[5].file_id < mark.file_id);

    let (listed, h, mut r) = lacking(&fs, &gap, &mark);
    r.probe_limit = 3;
    let mut filled = listed.clone();
    r.fill(&mut filled, &mark).unwrap();
    assert!(gap.iter().all(|n| filled.contains(n)));
    assert_eq!(filled.len(), listed.len() + 3);

    h.opens.store(0, Ordering::SeqCst);
    r.probe_limit = 2;
    let mut refused = listed.clone();
    let e = r.fill(&mut refused, &mark).unwrap_err();
    assert!(
        matches!(e, ReaderError::GapTooLong { from, to }
            if (from, to) == (all[1].file_id, all[4].file_id)),
        "{e:?}"
    );
    assert_eq!(h.opens.load(Ordering::SeqCst), 0);
    log.shutdown().unwrap();
}

#[test]
fn a_wide_step_between_generations_counts_towards_the_limit() {
    let (fs, log) = store(200);
    let all = names(&fs);
    let near = reader(&fs, 62).read_mark().unwrap();
    for (step, fits) in [(9, true), (10, false), (u32::MAX, false)] {
        let mark = MarkSlot {
            generation: step,
            ..near
        };
        let (mut listed, h, mut r) = lacking(&fs, &[all[1]], &mark);
        for n in listed.iter_mut().skip(1) {
            n.generation = step;
        }
        r.probe_limit = 10;
        let got = r.fill(&mut listed, &mark);
        if fits {
            got.unwrap();
        } else {
            assert!(
                matches!(got, Err(ReaderError::GapTooLong { .. })),
                "{got:?}"
            );
            assert_eq!(h.opens.load(Ordering::SeqCst), 0);
        }
    }
    log.shutdown().unwrap();
}

#[test]
fn an_id_below_a_lower_generation_counts_as_the_two_names_looked_for() {
    let (fs, log) = store(200);
    let all = names(&fs);
    let near = reader(&fs, 65).read_mark().unwrap();
    for (limit, fits) in [(2, true), (1, false)] {
        let (mut listed, h, mut r) = lacking(&fs, &[all[1]], &near);
        listed[0].generation = all[0].generation + 1;
        r.probe_limit = limit;
        let got = r.fill(&mut listed, &near);
        assert_eq!(got.is_ok(), fits, "{got:?}");
        assert_eq!(h.opens.load(Ordering::SeqCst) > 0, fits);
        assert_eq!(listed.contains(&all[1]), fits);
    }
    log.shutdown().unwrap();
}

#[test]
fn the_refusal_is_the_same_on_a_second_call() {
    let (fs, log) = store(200);
    let all = names(&fs);
    let near = reader(&fs, 63).read_mark().unwrap();
    let (listed, _, mut r) = lacking(&fs, &[all[1]], &near);
    r.probe_limit = 8;
    let far = MarkSlot {
        file_id: near.file_id + 8,
        ..near
    };
    // Ids a shorter walk found absent are remembered, and still count.
    let shorter = MarkSlot {
        file_id: far.file_id - 3,
        ..near
    };
    r.fill(&mut listed.clone(), &shorter).unwrap();
    assert!(r.gone.len() > 0);
    let said = |r: &LogReader| r.fill(&mut listed.clone(), &far).unwrap_err().to_string();
    assert_eq!(said(&r), said(&r));
    log.shutdown().unwrap();
}

#[test]
fn a_reader_caught_up_stops_at_the_limit_of_absent_ids() {
    let (fs, log) = store(200);
    log.shutdown().unwrap();
    let path = Path::new("s")
        .join(crate::store::LOG_DIR)
        .join(crate::store::MARK);
    let mut r = reader(&fs, 64);
    r.probe_limit = 3;
    r.refresh().unwrap();
    let near = r.read_mark().unwrap();
    // A segment opened past the mark's is present.
    let last = names(&fs).last().unwrap().file_id;
    let mut told = Vec::new();
    for (counter, far) in [(1, 4), (2, 5), (3, 5), (4, 4)] {
        let mark = MarkSlot {
            counter: near.counter + counter,
            file_id: last + far,
            ..near
        };
        fs.poke(&path, 0, &crate::mark::encode_mark_file([Some(mark), None]));
        told.push(r.refresh().unwrap_err());
    }
    let missing = last + 4;
    let (from, to) = (last + 1, last + 4);
    let whole = |e: &ReaderError| matches!(e, ReaderError::SegmentMissing { file_id } if *file_id == missing);
    let refused = |e: &ReaderError| matches!(e, ReaderError::GapTooLong { from: f, to: t } if (*f, *t) == (from, to));
    assert!(whole(&told[0]) && whole(&told[3]), "{told:?}");
    assert!(refused(&told[1]) && refused(&told[2]), "{told:?}");
}
