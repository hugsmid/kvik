use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use proptest::prelude::*;

use super::*;
use crate::fs::{DirEntry, FsFile, MemFs, Space};
use crate::mark::{MarkSlot, ResetStamp, encode_mark_file};
use crate::reader::MARK_RETRIES;
use crate::store::MARK;

const ID: [u8; 16] = [3; 16];
const GENERATION: u32 = 2;

/// A mark file with neither slot valid.
const TORN: &str = "torn";

/// Names the files opened, found or not, and gives [`TORN`] for the next `torn` opens of the mark.
#[derive(Clone, Debug, Default)]
struct Opens {
    inner: MemFs,
    opened: Arc<Mutex<Vec<String>>>,
    torn: Arc<AtomicU32>,
}

impl Fs for Opens {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>> {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let left = self.torn.load(Ordering::Relaxed);
        let torn = name == MARK && left > 0;
        if torn {
            self.torn.store(left - 1, Ordering::Relaxed);
        }
        self.opened.lock().unwrap().push(name);
        if torn {
            return self.inner.open(&path.with_file_name(TORN), mode);
        }
        self.inner.open(path, mode)
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.inner.create_dir_all(path)
    }
    fn read_dir(&self, _: &Path) -> io::Result<Vec<DirEntry>> {
        panic!("a listing")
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
    fn space(&self, path: &Path) -> io::Result<Space> {
        self.inner.space(path)
    }
}

fn path(file_id: u64) -> PathBuf {
    let name = SegmentName {
        generation: GENERATION,
        file_id,
        sealed: true,
    };
    Path::new("s").join(LOG_DIR).join(name.to_string())
}

fn header(file_id: u64, base: u64) -> FileHeader {
    let mut h = FileHeader::new(kind::LOG_SEGMENT, GENERATION, file_id, 0, ID);
    h.base_sequence = base;
    h
}

fn write(fs: &MemFs, path: &Path, bytes: &[u8]) {
    let f = fs.open(path, OpenMode::CreateNew).unwrap();
    f.write_at(bytes, 0).unwrap();
}

/// Sealed segments 1 to `ends.len()`, each ending at its entry, below a mark in the segment after them.
fn log(ends: &[u64]) -> Opens {
    let fs = MemFs::new();
    fs.create_dir_all(&Path::new("s").join(LOG_DIR)).unwrap();
    let mut base = 1;
    for (id, end) in (1..).zip(ends) {
        write(&fs, &path(id), &header(id, base).encode());
        base = end + 1;
    }
    let mark = MarkSlot {
        generation: GENERATION,
        store_id: ID,
        boot_id: [0; 16],
        counter: 1,
        file_id: ends.len() as u64 + 1,
        offset: 64,
        last_sequence: base,
        max_series_id: 0,
        stamp: ResetStamp::default(),
    };
    let at = Path::new("s").join(LOG_DIR).join(MARK);
    write(&fs, &at, &encode_mark_file([Some(mark), None]));
    write(
        &fs,
        &at.with_file_name(TORN),
        &encode_mark_file([None, None]),
    );
    Opens {
        inner: fs,
        opened: Arc::default(),
        torn: Arc::default(),
    }
}

fn past_in(fs: &Opens, generation: u32, sequence: u64, max: u64) -> bool {
    let after = Position {
        generation,
        sequence,
    };
    sealed_past(fs, Path::new("s"), &ID, after, max)
}

/// Ten segments of ten positions each.
fn tens() -> Opens {
    log(&(1..=10).map(|i| i * 10).collect::<Vec<_>>())
}

#[test]
fn a_segment_counts_while_it_holds_a_position_above_the_one_asked_for() {
    let fs = tens();
    let past = |k, max| past_in(&fs, GENERATION, k, max);
    // Above the end of segment 5 lie five; its last position is the first above 49.
    for (k, above) in [
        (50, 5),
        (51, 5),
        (49, 6),
        (45, 6),
        (40, 6),
        (39, 7),
        (0, 10),
    ] {
        assert!(!past(k, above), "{above} above {k}");
        assert!(past(k, above - 1), "{above} above {k}");
    }
    assert!(!past(100, 1), "none above the last");
    assert!(!past(u64::MAX, 1));
}

#[test]
fn another_generation_or_no_more_ids_than_asked_for_is_not_past() {
    let fs = tens();
    assert!(!past_in(&fs, GENERATION - 1, 0, 1));
    assert!(!past_in(&fs, GENERATION + 1, 0, 1));
    fs.opened.lock().unwrap().clear();
    assert!(!past_in(&fs, GENERATION, 0, 11));
    assert!(!past_in(&fs, GENERATION, 0, u64::MAX));
    assert_eq!(*fs.opened.lock().unwrap(), [MARK, MARK], "no header read");
}

#[test]
fn one_header_is_read_when_its_segment_is_there() {
    let fs = tens();
    let name = |id: u64| path(id).file_name().unwrap().to_str().unwrap().to_owned();
    for k in [0, 70, 100] {
        fs.opened.lock().unwrap().clear();
        past_in(&fs, GENERATION, k, 4);
        assert_eq!(*fs.opened.lock().unwrap(), [MARK.to_owned(), name(7)]);
    }
}

#[test]
fn a_segment_missing_unused_or_with_a_damaged_header_leaves_it_to_the_next_one_up() {
    // Four below the mark: segment 7 is asked, whose base is 61.
    let other = |h: FileHeader| Some(h.encode());
    let cases = [
        ("missing", None),
        ("damaged", Some([0xff; HEADER_LEN])),
        ("unused", other(header(7, 0))),
        ("of another id", other(header(6, 61))),
        (
            "of another store",
            other(FileHeader {
                store_id: [4; 16],
                ..header(7, 61)
            }),
        ),
        (
            "of another generation",
            other(FileHeader {
                generation: GENERATION + 1,
                ..header(7, 61)
            }),
        ),
        (
            "of another kind",
            other(FileHeader {
                kind: kind::MANIFEST,
                ..header(7, 61)
            }),
        ),
    ];
    for (why, bytes) in cases {
        let fs = tens();
        assert!(past_in(&fs, GENERATION, 59, 4));
        assert!(!past_in(&fs, GENERATION, 60, 4));
        match bytes {
            None => fs.inner.remove_file(&path(7)).unwrap(),
            Some(b) => fs.inner.poke(&path(7), 0, &b),
        }
        assert!(past_in(&fs, GENERATION, 69, 4), "{why}: base 71 decides");
        assert!(!past_in(&fs, GENERATION, 70, 4), "{why}: base 71 decides");
    }
}

#[test]
fn a_mark_read_while_it_is_written_is_read_again() {
    let fs = tens();
    for (torn, past) in [(1, true), (MARK_RETRIES, true), (MARK_RETRIES + 1, false)] {
        fs.torn.store(torn, Ordering::Relaxed);
        assert_eq!(past_in(&fs, GENERATION, 0, 4), past, "{torn} torn reads");
    }
}

#[test]
fn a_log_that_does_not_read_is_not_past() {
    let fs = tens();
    for id in 7..=10 {
        fs.inner.remove_file(&path(id)).unwrap();
    }
    assert!(!past_in(&fs, GENERATION, 0, 4), "no segment to ask");
    let fs = tens();
    fs.inner.fail_reads(Some(".kvl"));
    assert!(!past_in(&fs, GENERATION, 0, 4), "a header that fails");
    let fs = tens();
    let asked = path(7).file_name().unwrap().to_string_lossy().into_owned();
    fs.inner.fail_opens(Some(&asked));
    assert!(
        !past_in(&fs, GENERATION, 0, 4),
        "a segment that fails to open"
    );
    let fs = tens();
    let mark = Path::new("s").join(LOG_DIR).join(MARK);
    fs.inner.poke(&mark, 0, &encode_mark_file([None, None]));
    assert!(!past_in(&fs, GENERATION, 0, 4), "no valid mark");
    fs.inner.remove_file(&mark).unwrap();
    assert!(!past_in(&fs, GENERATION, 0, 4), "no mark");
}

proptest! {
    #[test]
    fn sealed_past_equals_a_count_of_the_segments_that_end_above(
        lens in prop::collection::vec(1u64..6, 0..90),
        k in any::<prop::sample::Index>(),
        max in 1u64..80,
    ) {
        let ends: Vec<u64> = lens
            .iter()
            .scan(0, |end, len| {
                *end += len;
                Some(*end)
            })
            .collect();
        let k = k.index(ends.last().map_or(1, |&e| e as usize + 2)) as u64;
        let above = ends.iter().filter(|&&e| e > k).count() as u64;
        prop_assert_eq!(past_in(&log(&ends), GENERATION, k, max), above > max);
    }
}
