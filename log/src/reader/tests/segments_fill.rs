use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use super::parts_and_lookup::{names, reader, store};
use crate::fs::{DirEntry, Fs, FsFile, MemFs, OpenMode};
use crate::name::SegmentName;
use crate::reader::{LogReader, ReadEvent, ReaderConfig};
use crate::reader::{Wanted, Within};
use crate::writer::SystemClock;

/// A listing of `log/` that lacks the names in `hidden` (a rename on each side of a directory read, 3.4), and a
/// count of opens of any name holding `counted`.
#[derive(Debug)]
struct Hiding {
    inner: Arc<MemFs>,
    hidden: Mutex<Vec<String>>,
    counted: Mutex<String>,
    opens: AtomicU64,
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
    fn free_space(&self, path: &Path) -> io::Result<u64> {
        self.inner.free_space(path)
    }
    fn total_space(&self, path: &Path) -> io::Result<u64> {
        self.inner.total_space(path)
    }
}

fn hiding(fs: &Arc<MemFs>, hidden: Vec<String>, counted: &str) -> (Arc<Hiding>, LogReader) {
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

fn stem(n: SegmentName) -> String {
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
