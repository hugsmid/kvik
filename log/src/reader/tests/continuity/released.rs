//! Reads over a released prefix: `Released`, never an incomplete read or a silent gap (reader cuts RC-18, 3.5).

use super::*;
use crate::reader::WantedAt;

/// Removes `victims` from `log/` once its first listing has returned.
#[derive(Debug)]
struct RemovesAfterListing {
    inner: Arc<MemFs>,
    victims: Vec<PathBuf>,
    listed: AtomicBool,
}

impl Fs for RemovesAfterListing {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>> {
        self.inner.open(path, mode)
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.inner.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        let v = self.inner.read_dir(path)?;
        if path.ends_with(crate::store::LOG_DIR) && !self.listed.swap(true, Ordering::SeqCst) {
            for p in &self.victims {
                self.inner.remove_file(p)?;
            }
        }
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

/// A reader over a store whose two lowest segments are recorded released and are unlinked after its next listing.
fn released_under_the_listing(id: u8) -> LogReader {
    let (fs, all, _) = stopped();
    list_sealed(&fs, &all);
    record_released(&fs, &all[..2]);
    let wrapped = Arc::new(RemovesAfterListing {
        inner: fs.clone(),
        victims: vec![segment_path(all[0]), segment_path(all[1])],
        listed: AtomicBool::new(false),
    });
    LogReader::open(ReaderConfig::new(
        "s",
        wrapped,
        Arc::new(SystemClock::default()),
        Some([2; 16]),
        [id; 16],
    ))
    .unwrap()
}

#[test]
fn a_range_read_over_a_segment_released_under_it_is_released_not_incomplete() {
    let mut r = released_under_the_listing(93);
    let lost = |_, _, _| false;
    let got = r.lookup_within(&wanted(), &lost, Within::default());
    assert!(
        matches!(got, Err(ReaderError::Released { .. })),
        "{:?}",
        got.map(|l| l.complete)
    );
}

#[test]
fn position_at_over_a_segment_released_under_it_is_released_not_incomplete() {
    let mut r = released_under_the_listing(94);
    let lost = |_, _, _| false;
    let got = r.position_at(i64::MIN, &lost);
    assert!(
        matches!(got, Err(ReaderError::Released { .. })),
        "{:?}",
        got.map(|c| c.complete)
    );
}

/// Q-12874: the segments of an earlier lookup's facts are released and removed; the kept log then answers alone.
#[test]
fn position_at_after_a_release_of_segments_an_earlier_lookup_read_is_complete() {
    let (fs, all, _) = stopped();
    list_sealed(&fs, &all);
    let mut r = LogReader::open(ReaderConfig::new(
        "s",
        fs.clone(),
        Arc::new(SystemClock::default()),
        Some([2; 16]),
        [96; 16],
    ))
    .unwrap();
    let lost = |_, _, _| false;
    let read = r
        .lookup_within(&wanted(), &lost, Within::default())
        .unwrap();
    assert!(read.complete.iter().all(|c| *c));
    let before = r.position_at(i64::MAX, &lost).unwrap();
    assert!(before.complete && before.position.is_some());
    record_released(&fs, &all[..2]);
    for n in &all[..2] {
        fs.remove_file(&segment_path(*n)).unwrap();
    }
    let after = r.position_at(i64::MAX, &lost).unwrap();
    assert!(after.complete);
    assert_eq!(after.position, before.position);
}

pub(super) fn counting(fs: &Arc<MemFs>, id: u8) -> (LogReader, Arc<Counting>) {
    let c = Arc::new(Counting {
        inner: fs.clone(),
        manifest_opens: std::sync::atomic::AtomicU64::new(0),
    });
    let r = LogReader::open(ReaderConfig::new(
        "s",
        c.clone(),
        Arc::new(SystemClock::default()),
        Some([2; 16]),
        [id; 16],
    ))
    .unwrap();
    (r, c)
}

/// Overwrites the middle half of `n` so that a read of it fails.
fn corrupt(fs: &MemFs, n: SegmentName) {
    let f = fs.open(&segment_path(n), OpenMode::ReadWrite).unwrap();
    let len = f.len().unwrap();
    f.write_at(&vec![0xA5; usize::try_from(len / 2).unwrap()], len / 4)
        .unwrap();
}

fn at(sequences: impl IntoIterator<Item = u64>) -> Vec<WantedAt> {
    sequences
        .into_iter()
        .map(|sequence| WantedAt {
            series_id: 0,
            t: 0,
            position: Position {
                generation: 0,
                sequence,
            },
        })
        .collect()
}

#[test]
fn lookup_at_reads_the_manifest_once_for_many_incomplete_positions_above_a_released_prefix() {
    let (fs, all, spans) = stopped();
    list_sealed(&fs, &all);
    record_released(&fs, &all[..1]);
    fs.remove_file(&segment_path(all[0])).unwrap();
    corrupt(&fs, all[3]);
    let (first, last) = spans[&all[3].file_id];
    let (mut r, c) = counting(&fs, 95);
    let wanted = at((first..=last).take(8));
    let before = c.manifest_opens.load(Ordering::SeqCst);
    let got = r.lookup_at(&wanted, &|_, _, _| false).unwrap();
    assert!(got.complete.iter().all(|&c| !c));
    assert!(c.manifest_opens.load(Ordering::SeqCst) - before <= 1);
}

#[test]
fn lookup_at_over_a_recorded_segment_still_present_but_unreadable_is_incomplete_and_keeps_the_cut()
{
    let (fs, all, spans) = stopped();
    list_sealed(&fs, &all);
    let mut r = reader(&fs, 96);
    let (_, more) = r.refresh_some(1).unwrap();
    assert!(more);
    let cut = r.hold();
    record_released(&fs, &all[..2]);
    corrupt(&fs, all[1]);
    let (first, _) = spans[&all[1].file_id];
    let got = r.lookup_at(&at([first + 1]), &|_, _, _| false);
    assert!(
        matches!(&got, Ok(l) if !l.complete[0]),
        "{:?}",
        got.map(|l| l.complete)
    );
    r.check_cut(cut.id).unwrap();
}

#[test]
fn lookup_at_over_a_ranged_released_segment_still_present_but_unreadable_is_incomplete_and_keeps_the_cut()
 {
    let (fs, all, spans) = stopped();
    list_sealed(&fs, &all);
    let mut r = reader(&fs, 98);
    let (_, more) = r.refresh_some(1).unwrap();
    assert!(more);
    let cut = r.hold();
    let (first, last) = spans[&all[1].file_id];
    record_released_through(&fs, &[(all[0], spans[&all[0].file_id].1), (all[1], last)]);
    corrupt(&fs, all[1]);
    let got = r.lookup_at(&at([first + 1]), &|_, _, _| false);
    assert!(
        matches!(&got, Ok(l) if !l.complete[0]),
        "{:?}",
        got.map(|l| l.complete)
    );
    r.check_cut(cut.id).unwrap();
}

#[test]
fn restart_after_released_reads_on_from_the_prefix_and_keeps_a_cut_held_before_it() {
    let (fs, all, spans) = stopped();
    list_sealed(&fs, &all);
    let mut r = reader(&fs, 97);
    let (_, more) = r.refresh_some(1).unwrap();
    assert!(more);
    record_released(&fs, &all[..2]);
    fs.remove_file(&segment_path(all[0])).unwrap();
    fs.remove_file(&segment_path(all[1])).unwrap();
    assert!(matches!(r.refresh(), Err(ReaderError::Released { .. })));
    let cut = r.hold();
    r.restart();
    let u = r.refresh().unwrap();
    assert!(holes(&u.events).is_empty());
    let first = u.events.iter().find_map(|e| match e {
        ReadEvent::Batch(b) => Some(b.first),
        _ => None,
    });
    assert_eq!(first.map(|p| p.sequence), Some(spans[&all[2].file_id].0));
    r.check_cut(cut.id).unwrap();
}

/// A segment that lost everything, above a released prefix and with a recorded loss of its own at its end, lost only
/// what lies between the two.
#[test]
fn the_lost_end_of_the_lowest_segment_starts_after_the_released_prefix_and_ends_before_its_recorded_loss()
 {
    for whole in [false, true] {
        let (fs, all, spans) = stopped();
        let released = spans[&all[0].file_id].1;
        record_released_through(&fs, &[(all[0], released)]);
        fs.remove_file(&segment_path(all[0])).unwrap();
        let file = all[1].file_id;
        let (first, last) = spans[&file];
        assert_eq!(first, released + 1);
        let recorded = if whole {
            first
        } else {
            first + (last - first) / 2
        };
        record_lost(&fs, file, recorded, last);
        let f = fs.open(&segment_path(all[1]), OpenMode::ReadWrite).unwrap();
        let len = f.len().unwrap();
        f.write_at(&vec![0xff; len as usize], 0).unwrap();

        let events = reader(&fs, 99).refresh().unwrap().events;
        assert_eq!(holes(&events), []);
        let lost: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                ReadEvent::Corruption {
                    file_id,
                    region,
                    through,
                    ..
                } => Some((*file_id, region.last_sequence_before, *through)),
                _ => None,
            })
            .collect();
        let want = (file, Some(released), Some(recorded - 1));
        assert_eq!(lost, if whole { vec![] } else { vec![want] });
        let mut r = reader(&fs, 100);
        assert_eq!(complete(&mut r), whole);
        let taken = |f, _, _| f == file;
        let got = r.lookup_within(&wanted(), &taken, Within::default());
        assert!(got.unwrap().complete.iter().all(|&c| c));
    }
}
