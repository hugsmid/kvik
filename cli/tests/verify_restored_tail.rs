//! `kvik verify` on a restored store with a segment from before the restore damaged to its end: the positions lost are
//! on that segment's row, once (`spec.md` §3 Recovery rule 2, Q-13337 (b)).

#[path = "common/bucket.rs"]
mod bucket_support;
mod common;

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use bucket_support::{KEY, bucket_of};
use common::{Fixture, block_on};
use kvik::env::OpenMode;
use kvik_files::restore::RestoreRecord;
use kvik_log::batch::SegmentIdentity;
use kvik_log::fs::{Fs, MemFs};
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
    let mut env = restored().f.env.clone();
    env.fs = std::sync::Arc::new(fs.clone());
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
        assert!(
            row.3.ends_with(&stated(inner, first, inner.last())),
            "gone {gone}: {row:?}"
        );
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
    env.fs = std::sync::Arc::new(fs.clone());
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
