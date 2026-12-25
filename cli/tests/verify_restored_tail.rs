//! `kvik verify` on a restored store with a segment from before the restore damaged to its end: the positions lost are
//! on that segment's row, once (`spec.md` §3 Recovery rule 2, Q-13337 (b)).

#[path = "common/bucket.rs"]
mod bucket_support;
mod common;

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use bucket_support::{KEY, bucket_of};
use common::{Fixture, block_on};
use kvik::env::OpenMode;
use kvik_files::restore::RestoreRecord;
use kvik_log::batch::SegmentIdentity;
use kvik_log::block::encode_block;
use kvik_log::fs::{DirEntry, Fs, FsFile, MemFs, Space};
use kvik_log::manifest::{LossCause, LostRange, RECORD_LOST_RANGE, encode_record, read_manifest};
use kvik_log::name::SegmentName;
use kvik_log::scan::{ScanLimit, scan};

const DST: &str = "restored";

/// A sealed segment while whole.
#[derive(Clone, Debug)]
struct Segment {
    name: SegmentName,
    /// (offset, first, last) of each batch.
    batches: Vec<(u64, u64, u64)>,
    seal: u64,
    trailer: u64,
}

impl Segment {
    fn row(&self) -> String {
        format!("log/{}", self.name)
    }

    fn last(&self) -> u64 {
        self.batches.last().unwrap().2
    }
}

/// A closed store restored from three sealed segments or more and written since, the last two of them, and the one
/// before those.
struct Restored {
    f: Fixture,
    fs: MemFs,
    before: Segment,
    old: [Segment; 2],
}

fn restored() -> &'static Restored {
    static MADE: OnceLock<Restored> = OnceLock::new();
    MADE.get_or_init(|| {
        (0..20)
            .find_map(|_| try_restored())
            .expect("the timer sealed a short segment every time")
    })
}

/// `None` when a segment the tests damage holds too few batches: the timer seals whatever is written by then.
fn try_restored() -> Option<Restored> {
    let (f, sink) = bucket_of(3, Duration::from_millis(200));
    block_on(kvik::Store::restore_in(
        DST,
        sink,
        kvik::Encryption::Key(KEY),
        kvik::RestoreMode::Full,
        f.env.clone(),
    ))
    .unwrap();
    let mut config = kvik::StoreConfig::new(DST, "Etc/UTC")
        .compaction(kvik::CompactionConfig::default().enabled(false))
        .env(f.env.clone());
    config.log.seal_interval = Duration::from_millis(200);
    let s = block_on(kvik::Store::open(config)).unwrap();
    // Until a new segment is sealed, then past it.
    let mut more = 2;
    for k in 0.. {
        assert!(k < 10_000, "no segment was sealed");
        let r = kvik::Reading::new(f.ids[0], f.at(k), kvik::Value::F64(2.0));
        block_on(s.emit(&[r])).unwrap();
        std::thread::sleep(Duration::from_millis(5));
        if segments(&f.fs).iter().any(|n| n.sealed && n.generation > 0) {
            more -= 1;
            if more == 0 {
                break;
            }
        }
    }
    block_on(s.shutdown()).unwrap();
    drop(s);
    let fs = f.fs.clone();
    let (mut old, new): (Vec<Segment>, Vec<Segment>) = segments(&fs)
        .into_iter()
        .filter(|n| n.sealed)
        .map(|n| segment(&fs, n))
        .partition(|s| s.name.generation == 0);
    let last = old.pop().unwrap();
    let inner = old.pop().unwrap();
    let before = old.pop().unwrap();
    let short = |s: &&Segment| s.batches.len() < 3;
    if [&before, &inner, &last, &new[0]].iter().any(short) {
        return None;
    }
    assert_eq!(inner.last() + 1, last.batches[0].1);
    let old = [inner, last];
    Some(Restored { f, fs, before, old })
}

fn segments(fs: &MemFs) -> Vec<SegmentName> {
    let dir = fs.read_dir(&Path::new(DST).join("log")).unwrap();
    let mut v: Vec<_> = dir
        .iter()
        .filter_map(|e| SegmentName::parse(&e.name))
        .collect();
    v.sort_by_key(|n| (n.generation, n.file_id));
    v
}

fn path(n: SegmentName) -> PathBuf {
    Path::new(DST).join("log").join(n.to_string())
}

fn store_id(fs: &MemFs) -> [u8; 16] {
    kvik_log::store::read_descriptor(fs, Path::new(DST))
        .unwrap()
        .store_id
}

fn segment(fs: &MemFs, name: SegmentName) -> Segment {
    let id = SegmentIdentity {
        store_id: store_id(fs),
        file_id: name.file_id,
        generation: name.generation,
    };
    let bytes = fs.read(&path(name)).unwrap();
    let s = scan(&bytes, &id, ScanLimit::End).unwrap();
    let batches: Vec<_> = s
        .batches
        .iter()
        .map(|b| (b.offset, b.commit.first_sequence, b.commit.last_sequence))
        .collect();
    Segment {
        name,
        batches,
        seal: s.batches.last().unwrap().end(),
        trailer: s.seal.unwrap().trailer_offset,
    }
}

fn overwrite(fs: &MemFs, n: SegmentName, from: u64) {
    let len = fs.read(&path(n)).unwrap().len();
    fs.poke(&path(n), from as usize, &vec![0xff; len - from as usize]);
}

/// The rows (path, result, clause, detail) that are not ok or say something.
fn verify(fs: &MemFs, flags: &str) -> Vec<(String, String, String, String)> {
    verify_on(Arc::new(fs.clone()), flags)
}

fn verify_on(fs: Arc<dyn Fs>, flags: &str) -> Vec<(String, String, String, String)> {
    let mut env = restored().f.env.clone();
    env.fs = fs;
    let (out, _) = restored()
        .f
        .run_both(&format!("verify --store {DST} --format csv {flags}"), env);
    out.lines()
        .skip(1)
        .map(|l| {
            let mut c = l.splitn(5, ',');
            let mut next = || c.next().unwrap_or_default().trim_matches('"').to_owned();
            let (path, _, result, clause, detail) = (next(), next(), next(), next(), next());
            (path, result, clause, detail)
        })
        .filter(|(_, result, _, detail)| result != "ok" || !detail.is_empty())
        .collect()
}

fn stated(s: &Segment, first: u64, last: u64) -> String {
    let g = s.name.generation;
    format!("; positions {first}-{last} of generation {g} are lost")
}

#[test]
fn verify_states_the_positions_a_damaged_end_of_an_older_generation_lost_once() {
    let r = restored();
    let clean = verify(&r.fs, "");
    for s in &r.old {
        for k in [0, 1, s.batches.len() - 1] {
            for flags in ["", "--quick"] {
                let fs = r.fs.snapshot();
                let (offset, first, _) = s.batches[k];
                overwrite(&fs, s.name, offset);
                let mut rows = verify(&fs, flags);
                // The log's directory, derived from it, disagrees with a segment that lost its first batch.
                rows.retain(|r| !clean.contains(r) && !r.0.starts_with("derived/"));
                let case = format!("{} from batch {k} {flags}: {rows:?}", s.name);
                assert_eq!(rows.len(), 1, "{case}");
                let (path, result, clause, detail) = &rows[0];
                assert_eq!((path, result.as_str()), (&s.row(), "error"), "{case}");
                assert_eq!(clause, "A.2", "{case}");
                assert!(detail.ends_with(&stated(s, first, s.last())), "{case}");
                assert_eq!(detail.matches("lost").count(), 1, "{case}");
            }
        }
    }
}

#[test]
fn verify_states_no_positions_for_a_damaged_trailer_alone() {
    let r = restored();
    for s in &r.old {
        // The seal's blocks too: they hold no position.
        for from in [s.seal, s.trailer] {
            let fs = r.fs.snapshot();
            overwrite(&fs, s.name, from);
            let rows = verify(&fs, "");
            let row = rows.iter().find(|r| r.0 == s.row()).unwrap();
            assert_eq!(row.1, "error", "{row:?}");
            assert!(!format!("{rows:?}").contains("lost"), "{rows:?}");
        }
    }
}

/// Records `first..=last` of `s` lost in `DST`'s manifest.
fn record_lost(fs: &MemFs, s: &Segment, first: u64, last: u64) {
    let manifest = Path::new(DST).join("MANIFEST");
    let bytes = fs.read(&manifest).unwrap();
    let epoch = read_manifest(&bytes, &store_id(fs)).unwrap().last_epoch() + 1;
    let g = s.name.generation;
    let range = LostRange {
        positions: None,
        identity: (g, first),
        first: (g, first),
        last: (g, last),
        file_id: s.name.file_id,
        offset: s.batches[0].0,
        length: 8,
        cause: LossCause::Corruption,
        boot_id: [0; 16],
        id_floor: 0,
        time_before: None,
        time_after: None,
        extends: false,
        stamp: None,
    };
    let f = fs.open(&manifest, OpenMode::ReadWrite).unwrap();
    let record = encode_record(RECORD_LOST_RANGE, epoch, g + 1, 0, Some(&range));
    f.write_at(&record, f.len().unwrap()).unwrap();
    f.sync_all().unwrap();
}

#[test]
fn verify_notes_a_damaged_end_a_recorded_loss_covers() {
    let r = restored();
    for s in &r.old {
        let (offset, first, _) = s.batches[1];
        for (to, covered) in [(s.last(), true), (s.last() - 1, false)] {
            let fs = r.fs.snapshot();
            overwrite(&fs, s.name, offset);
            record_lost(&fs, s, first, to);
            let rows = verify(&fs, "");
            let row = rows.iter().find(|r| r.0 == s.row()).unwrap();
            assert_eq!(row.1, "error", "the file is damaged all the same");
            let mut want = stated(s, first, s.last());
            if covered {
                want.push_str(", covered by recorded losses");
            }
            assert!(row.3.ends_with(&want), "{row:?}");
        }
    }
}

/// The next segment's own positions are not claimed for the one before it, whether its header reads or it is gone.
#[test]
fn verify_ends_a_lost_end_before_a_later_segment_that_cannot_be_read() {
    let r = restored();
    let [inner, last] = &r.old;
    for gone in [false, true] {
        let fs = r.fs.snapshot();
        let (offset, first, _) = inner.batches[1];
        overwrite(&fs, inner.name, offset);
        if gone {
            fs.remove_file(&path(last.name)).unwrap();
        } else {
            fs.poke(&path(last.name), 0, &[0xff; 64]);
        }
        let rows = verify(&fs, "");
        let row = rows.iter().find(|r| r.0 == inner.row()).unwrap();
        let mut want = stated(inner, first, inner.last());
        if gone {
            // What the segment gone held is stated apart (Q-13639).
            let (from, to) = (last.batches[0].1, last.last());
            want +=
                &format!("; positions {from}-{to} of generation 0 are lost: no segment holds them");
        }
        assert!(row.3.ends_with(&want), "gone {gone}: {row:?}");
    }
}

/// Rewrites `DST`'s restore record in place to one that restored generation 0 to `end`: the rest is set aside.
fn restore_to(fs: &MemFs, end: u64) {
    let manifest = Path::new(DST).join("MANIFEST");
    let image = kvik_files::image::read(&fs.read(&manifest).unwrap(), &store_id(fs)).unwrap();
    let (placed, mut restore) = image
        .records
        .iter()
        .find_map(|p| Some((p, RestoreRecord::from_body(&p.record.body)?.unwrap())))
        .unwrap();
    assert_eq!(restore.restored_end.0, 0);
    restore.restored_end.1 = end;
    let mut record = placed.record.clone();
    record.body = restore.to_body();
    let bytes = record.encode().unwrap();
    assert_eq!(bytes.len() as u64, placed.end - placed.offset);
    fs.poke(&manifest, placed.offset as usize, &bytes);
}

#[test]
fn verify_does_not_fail_the_next_segment_for_a_gap_past_the_restored_end() {
    let r = restored();
    let [inner, last] = &r.old;
    let (offset, first, end) = inner.batches[1];
    assert!(end < inner.last());
    let fs = r.fs.snapshot();
    restore_to(&fs, end);
    let clean = verify(&fs, "");
    overwrite(&fs, inner.name, offset);
    let mut rows = verify(&fs, "");
    rows.retain(|r| !clean.contains(r) && !r.0.starts_with("derived/"));
    assert!(!rows.iter().any(|r| r.0 == last.row()), "{rows:?}");
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].0, inner.row());
    assert!(rows[0].3.ends_with(&stated(inner, first, end)), "{rows:?}");
}

/// The rows of `fs` that `clean` does not have, but for files derived from the log.
fn new_rows(
    fs: &MemFs,
    clean: &[(String, String, String, String)],
) -> Vec<(String, String, String, String)> {
    let mut rows = verify(fs, "");
    rows.retain(|r| !clean.contains(r) && !r.0.starts_with("derived/"));
    rows
}

#[test]
fn verify_does_not_fail_the_next_segment_when_the_damage_lies_wholly_past_the_restored_end() {
    let r = restored();
    let [inner, last] = &r.old;
    // From the first position past the end, and from a later one.
    for k in [1, 2] {
        let (offset, first, _) = inner.batches[k];
        for end in [first - 1, inner.batches[0].2] {
            let fs = r.fs.snapshot();
            restore_to(&fs, end);
            let clean = verify(&fs, "");
            overwrite(&fs, inner.name, offset);
            let rows = new_rows(&fs, &clean);
            assert_eq!(rows.len(), 1, "from {first}, end {end}: {rows:?}");
            assert_eq!(rows[0].0, inner.row(), "not {}", last.name);
            assert!(!rows[0].3.contains("are lost"), "{rows:?}");
        }
    }
}

#[test]
fn verify_still_fails_a_gap_that_starts_below_the_restored_end() {
    let r = restored();
    let [inner, last] = &r.old;
    let first = inner.batches[0].1;
    for (end, fails) in [(first, true), (first - 1, false)] {
        let fs = r.fs.snapshot();
        restore_to(&fs, end);
        let clean = verify(&fs, "");
        fs.remove_file(&path(inner.name)).unwrap();
        let rows = new_rows(&fs, &clean);
        let gap = |r: &&(String, String, String, String)| r.0 == last.row() && r.3.contains("gap");
        assert_eq!(rows.iter().any(|r| gap(&r)), fails, "end {end}: {rows:?}");
    }
}

#[test]
fn verify_states_the_positions_of_a_missing_last_segment_of_an_older_generation_once() {
    let r = restored();
    let [inner, last] = &r.old;
    let clean = verify(&r.fs, "");
    let first = last.batches[0].1;
    let says = |first: u64, last: u64| {
        format!("positions {first}-{last} of generation 0 are lost: no segment holds them")
    };
    let stating = |fs: &MemFs| {
        let mut rows = new_rows(fs, &clean);
        rows.retain(|r| r.3.contains("are lost"));
        rows
    };
    let fs = r.fs.snapshot();
    fs.remove_file(&path(last.name)).unwrap();
    let rows = stating(&fs);
    let want = |s: &Segment, result: &str, detail: String| {
        vec![(s.row(), result.to_owned(), "A.4".to_owned(), detail)]
    };
    assert_eq!(rows, want(inner, "error", says(first, last.last())));

    // Up to a lower restored end, or not at all.
    for end in [first, first - 1] {
        let fs = fs.snapshot();
        restore_to(&fs, end);
        let rows = stating(&fs);
        if end == first {
            assert_eq!(rows, want(inner, "error", says(first, end)));
        } else {
            assert_eq!(rows, []);
        }
    }

    // The one before it is missing too.
    let both = fs.snapshot();
    both.remove_file(&path(inner.name)).unwrap();
    let from = inner.batches[0].1;
    let rows = stating(&both);
    assert_eq!(rows, want(&r.before, "error", says(from, last.last())));

    // Every segment of the generation is.
    let none = both.snapshot();
    for n in segments(&none).into_iter().filter(|n| n.generation == 0) {
        none.remove_file(&path(n)).unwrap();
    }
    let rows = stating(&none);
    assert_eq!((rows.len(), rows[0].0.as_str()), (1, "MANIFEST"));
    assert!(rows[0].3.ends_with(&says(1, last.last())), "{rows:?}");

    // A row that fails for something else keeps it: `inner` is damaged between two batches.
    let other = fs.snapshot();
    let offset = inner.batches[1].0 as usize;
    other.poke(&path(inner.name), offset + 40, &[0xff; 8]);
    let rows = stating(&other);
    assert_eq!((rows.len(), &rows[0].0), (1, &inner.row()));
    assert!(!rows[0].3.starts_with("positions"), "{rows:?}");
    assert!(rows[0].3.ends_with(&says(first, last.last())), "{rows:?}");

    // Recorded in part, then whole.
    for to in [last.last() - 1, last.last()] {
        let fs = fs.snapshot();
        record_lost(&fs, last, first, to);
        let rows = stating(&fs);
        if to < last.last() {
            assert_eq!(rows, want(inner, "error", says(to + 1, last.last())));
        } else {
            assert_eq!(rows.len(), 1, "{rows:?}");
            assert_eq!((&rows[0].0, rows[0].1.as_str()), (&inner.row(), "ok"));
            assert!(rows[0].3.ends_with("covered by recorded losses"));
        }
    }

    // The end of the segment before it is damaged too: each position is stated once.
    let end = inner.last();
    let (offset, from, _) = inner.batches[1];
    overwrite(&fs, inner.name, offset);
    let rows = stating(&fs);
    assert_eq!((rows.len(), &rows[0].0), (1, &inner.row()));
    let own = format!("positions {from}-{end} of generation 0 are lost");
    let both = format!("{own}; {}", says(first, last.last()));
    assert!(rows[0].3.ends_with(&both), "{rows:?}");
}

/// Rows that name positions as lost.
fn stating(rows: Vec<(String, String, String, String)>) -> Vec<(String, String, String, String)> {
    let mut rows = rows;
    rows.retain(|r| r.3.contains("are lost"));
    rows
}

/// Fails every open of one path, around a [`MemFs`].
#[derive(Debug)]
struct Unreadable {
    inner: MemFs,
    path: PathBuf,
}

impl Fs for Unreadable {
    fn open(&self, path: &Path, mode: OpenMode) -> std::io::Result<Box<dyn FsFile>> {
        if path == self.path {
            return Err(std::io::Error::other("injected device error"));
        }
        self.inner.open(path, mode)
    }
    fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        self.inner.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> std::io::Result<Vec<DirEntry>> {
        self.inner.read_dir(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        self.inner.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> std::io::Result<()> {
        self.inner.remove_file(path)
    }
    fn sync_dir(&self, path: &Path) -> std::io::Result<()> {
        self.inner.sync_dir(path)
    }
    fn space(&self, path: &Path) -> std::io::Result<Space> {
        self.inner.space(path)
    }
}

#[test]
fn verify_states_no_position_of_a_last_segment_whose_header_does_not_read() {
    let r = restored();
    let [_, last] = &r.old;
    let clean = verify(&r.fs, "");
    let fs = r.fs.snapshot();
    fs.poke(&path(last.name), 0, &[0xff; 64]);
    let rows = new_rows(&fs, &clean);
    assert!(rows.iter().any(|r| r.0 == last.row()), "{rows:?}");
    assert_eq!(stating(rows), []);
}

#[test]
fn verify_states_no_position_of_a_last_segment_the_device_does_not_read() {
    let r = restored();
    let [_, last] = &r.old;
    let fs = Unreadable {
        inner: r.fs.snapshot(),
        path: path(last.name),
    };
    let rows = verify_on(Arc::new(fs), "");
    let row = rows.iter().find(|r| r.0 == last.row()).unwrap();
    assert!(row.3.contains("injected device error"), "{row:?}");
    assert_eq!(stating(rows), []);
}

#[test]
fn verify_states_no_position_of_a_last_segment_with_a_block_of_a_newer_version() {
    let r = restored();
    let [_, last] = &r.old;
    let fs = r.fs.snapshot();
    let mut block = Vec::new();
    // A critical block of a type no version defines.
    encode_block(0x6f, 0, &[0; 8], &mut block).unwrap();
    fs.poke(&path(last.name), last.batches[0].0 as usize, &block);
    let rows = verify(&fs, "");
    let row = rows.iter().find(|r| r.0 == last.row()).unwrap();
    assert_eq!(
        (row.1.as_str(), row.2.as_str()),
        ("error", "A.2"),
        "{row:?}"
    );
    assert!(row.3.contains("newer"), "{row:?}");
    assert_eq!(stating(rows), []);
}

/// Neither a segment of the next generation nor one before the last present may hold what is missing.
#[test]
fn verify_states_a_missing_last_segment_beside_an_unreadable_one_that_cannot_hold_it() {
    let r = restored();
    let [inner, last] = &r.old;
    let mut later = segments(&r.fs).into_iter().filter(|n| n.generation > 0);
    for unread in [later.next().unwrap(), r.before.name] {
        let fs = r.fs.snapshot();
        fs.remove_file(&path(last.name)).unwrap();
        fs.poke(&path(unread), 0, &[0xff; 64]);
        let rows = stating(verify(&fs, ""));
        assert_eq!((rows.len(), &rows[0].0), (1, &inner.row()), "{unread}");
        let (from, to) = (last.batches[0].1, last.last());
        let want = format!("positions {from}-{to} of generation 0 are lost: no segment holds them");
        assert!(rows[0].3.ends_with(&want), "{unread}: {rows:?}");
    }
}

#[test]
fn verify_states_no_position_of_a_generation_whose_only_segment_does_not_read() {
    let r = restored();
    let [_, last] = &r.old;
    let fs = r.fs.snapshot();
    let old = segments(&fs).into_iter().filter(|n| n.generation == 0);
    for n in old.filter(|&n| n != last.name) {
        fs.remove_file(&path(n)).unwrap();
    }
    fs.poke(&path(last.name), 0, &[0xff; 64]);
    let rows = verify(&fs, "");
    assert!(rows.iter().any(|r| r.0 == last.row()), "{rows:?}");
    assert_eq!(stating(rows), []);
}

#[test]
fn verify_states_what_is_missing_past_a_recorded_loss_that_ends_a_damaged_end() {
    let r = restored();
    let [inner, last] = &r.old;
    let fs = r.fs.snapshot();
    fs.remove_file(&path(last.name)).unwrap();
    let (first, to) = (last.batches[0].1, last.batches[0].2);
    record_lost(&fs, last, first, to);
    let (offset, from, _) = inner.batches[1];
    overwrite(&fs, inner.name, offset);
    let rows = verify(&fs, "");
    let row = rows.iter().find(|r| r.0 == inner.row()).unwrap();
    let own = format!("positions {from}-{} of generation 0 are lost", first - 1);
    let past = format!(
        "positions {}-{} of generation 0 are lost",
        to + 1,
        last.last()
    );
    assert_eq!(row.3.matches(&own).count(), 1, "{row:?}");
    assert_eq!(row.3.matches(&past).count(), 1, "{row:?}");
}

#[test]
fn verify_still_fails_the_segment_after_a_missing_one_that_follows_a_lost_end() {
    let r = restored();
    let [inner, last] = &r.old;
    let before = &r.before;
    let fs = r.fs.snapshot();
    overwrite(&fs, before.name, before.batches[1].0);
    fs.remove_file(&path(inner.name)).unwrap();
    let rows = verify(&fs, "");
    let of = |s: &Segment| rows.iter().find(|r| r.0 == s.row()).unwrap();
    let lost = stated(before, before.batches[1].1, before.last());
    assert!(of(before).3.ends_with(&lost), "{rows:?}");
    let (_, result, clause, detail) = of(last);
    assert_eq!((result.as_str(), clause.as_str()), ("error", "A.4"));
    assert!(detail.contains("gap"), "{detail}");
}

#[test]
fn verify_of_a_damaged_end_in_the_current_generation_is_as_before() {
    let r = restored();
    let new: Vec<_> = segments(&r.fs)
        .into_iter()
        .filter(|n| n.generation > 0)
        .collect();
    assert!(new[0].sealed && new.len() > 1, "{new:?}");
    let s = segment(&r.fs, new[0]);
    let fs = r.fs.snapshot();
    overwrite(&fs, s.name, s.batches[1].0);
    let rows = verify(&fs, "");
    let of = |n: SegmentName| {
        let path = format!("log/{n}");
        rows.iter().find(|r| r.0 == path).unwrap().clone()
    };
    let (_, result, clause, detail) = of(new[0]);
    assert_eq!((result.as_str(), clause.as_str()), ("error", "A.2"));
    assert!(!detail.contains("lost"), "{detail}");
    let (_, result, clause, detail) = of(new[1]);
    assert_eq!((result.as_str(), clause.as_str()), ("error", "A.4"));
    let gap = format!("starts at {}, expected {}", s.last() + 1, s.batches[1].1);
    assert!(detail.contains(&gap), "{detail}");
}

#[test]
fn verify_states_no_position_a_compacted_file_holds() {
    let r = restored();
    let fs = r.fs.snapshot();
    let mut env = r.f.env.clone();
    env.fs = Arc::new(fs.clone());
    let config = kvik::StoreConfig::new(DST, "Etc/UTC")
        .compaction(kvik::CompactionConfig::default().enabled(true))
        .env(env);
    let s = block_on(kvik::Store::open(config)).unwrap();
    let end = r.old[1].last();
    let compacted = || {
        let bytes = fs.read(&Path::new(DST).join("MANIFEST")).unwrap();
        let image = kvik_files::image::read(&bytes, &store_id(&fs)).unwrap();
        let catalogue = kvik_files::catalogue::Catalogue::replay(image.records()).unwrap();
        let mut live = catalogue.live().map(|e| &e.description);
        live.any(|d| {
            let last = d.range.map(|(_, last)| last);
            d.kind == kvik_files::desc::kind::COMPACTED && last >= Some((0, end))
        })
    };
    let mut turns = 0;
    while !compacted() {
        turns += 1;
        assert!(turns < 10_000, "nothing was compacted");
        r.f.clock.advance(Duration::from_secs(1));
        s.tick().unwrap();
        std::thread::sleep(Duration::from_millis(1));
    }
    block_on(s.shutdown()).unwrap();
    drop(s);
    for s in &r.old {
        let fs = fs.snapshot();
        overwrite(&fs, s.name, s.batches[1].0);
        let rows = verify(&fs, "");
        let row = rows.iter().find(|r| r.0 == s.row()).unwrap();
        assert_eq!(row.1, "error", "{row:?}");
        assert!(!format!("{rows:?}").contains("lost"), "{rows:?}");
        assert!(!format!("{rows:?}").contains("gap"), "{rows:?}");
    }
}
