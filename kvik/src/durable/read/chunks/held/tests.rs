//! The view held from cut to cut against the manifest read whole, over hand-built manifests of a real store.

use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

use kvik_files::catalogue::Catalogue;
use kvik_files::quarantine::{CopyTried, Quarantine, Reason};
use kvik_log::fs::OpenMode;
use kvik_log::store::MANIFEST;
use proptest::prelude::*;

use super::*;
use crate::durable::image_rig::{StoreImage, overwrite_manifest};
use crate::durable::read::chunk_rig::ChunkRig;
use crate::durable::read::pmap::count;
use crate::durable::reader::DurableReader;
use crate::env::{Env, ManualClock};
use crate::time::Timestamp;

mod counting;
mod manifests;

use counting::Counting;
use manifests::*;

/// The files of a store without compacted files, by path.
fn base() -> &'static [(PathBuf, Vec<u8>)] {
    static BASE: OnceLock<Vec<(PathBuf, Vec<u8>)>> = OnceLock::new();
    BASE.get_or_init(|| {
        let rig = ChunkRig::new("held-base", 1);
        rig.emit(&[(0, 0, 1.0)]);
        let mut out = Vec::new();
        let mut dirs = vec![rig.dir.clone()];
        while let Some(dir) = dirs.pop() {
            for e in rig.fs.read_dir(&dir).unwrap() {
                let path = dir.join(&e.name);
                match rig.fs.read(&path) {
                    Some(bytes) => out.push((path, bytes)),
                    None => dirs.push(path),
                }
            }
        }
        out
    })
}

/// A store whose manifest a test writes, with a reader and what it holds.
struct Held {
    fs: Counting,
    dir: PathBuf,
    store_id: [u8; 16],
    image: StoreImage,
    /// The fold of the image's records that a catalogue takes.
    c: Catalogue,
    d: DurableReader,
    held: Option<HeldChunks>,
}

impl Held {
    fn new() -> Self {
        let dir = PathBuf::from("durable-unit/chunks/held-base");
        let fs = Counting::default();
        for (path, bytes) in base() {
            fs.create_dir_all(path.parent().unwrap()).unwrap();
            let f = fs.open(path, OpenMode::CreateNew).unwrap();
            f.write_at(bytes, 0).unwrap();
            f.sync_all().unwrap();
        }
        let store_id = kvik_log::store::read_descriptor(&fs, &dir)
            .unwrap()
            .store_id;
        let image = StoreImage::read(&fs, &dir);
        let mut env = Env::test(ManualClock::new(Timestamp(
            crate::durable::read::chunk_rig::T0,
        )));
        env.fs = Arc::new(fs.clone());
        let hour = Duration::from_secs(3_600);
        let c = Catalogue::replay(&image.records).unwrap();
        assert!(c.files().next().is_none(), "nothing listed yet");
        Held {
            d: DurableReader::open(&dir, &env, hour, hour).unwrap(),
            fs,
            dir,
            store_id,
            image,
            c,
            held: None,
        }
    }

    fn next(&self, body: Body) -> Record {
        let last = self.image.records.last().unwrap();
        Record::new(last.epoch + 1, 0, 1, body)
    }

    /// Adds a record of `body` to the image and, where the catalogue takes it, to its fold.
    fn push(&mut self, body: Body) -> bool {
        let r = self.next(body);
        let taken = self.c.apply(&r).is_ok();
        self.image.records.push(r);
        taken
    }

    fn write(&self) {
        overwrite_manifest(&self.image, &self.fs, &self.dir);
    }

    /// Writes the bodies' records at the end of the manifest.
    fn append(&mut self, bodies: impl IntoIterator<Item = Body>) {
        for b in bodies {
            assert!(self.push(b), "a record the catalogue takes");
        }
        self.write();
    }

    fn put(&self, bytes: &[u8]) {
        let f = self
            .fs
            .open(&self.dir.join(MANIFEST), OpenMode::ReadWrite)
            .unwrap();
        f.set_len(0).unwrap();
        f.write_at(bytes, 0).unwrap();
    }

    /// The witness of the manifest as it now is, and what the held view and one read whole give under it.
    fn cut(&mut self) -> Cuts {
        self.d.retake_manifest();
        let (epoch, w) = self.d.cut_witness();
        self.fs.take();
        let got = self.cut_under(epoch, &w);
        let read = self.fs.take();
        let whole = Chunks::at_cut(&self.fs, &self.dir, &self.store_id, epoch, &w);
        assert_eq!(got.as_deref(), whole.as_ref());
        assert_eq!(self.held.is_some(), got.is_ok(), "an error holds nothing");
        Cuts {
            got,
            read,
            len: self.fs.take(),
        }
    }

    fn cut_under(&mut self, epoch: u64, w: &ManifestWitness) -> Result<Arc<Chunks>, ChunksError> {
        HeldChunks::cut(
            &mut self.held,
            &self.fs,
            &self.dir,
            &self.store_id,
            epoch,
            w,
        )
    }

    /// The view at `epoch` under `w`, which is what one read whole gives.
    fn view_at(&mut self, epoch: u64, w: &ManifestWitness) -> Arc<Chunks> {
        let got = self.cut_under(epoch, w).unwrap();
        let whole = Chunks::at_cut(&self.fs, &self.dir, &self.store_id, epoch, w).unwrap();
        assert_eq!(*got, whole);
        got
    }

    fn view(&mut self) -> Arc<Chunks> {
        self.cut().got.unwrap()
    }

    fn visited(&self) -> u64 {
        let held = self.held.as_ref().unwrap();
        held.judged.as_ref().unwrap().visited()
    }
}

/// What a cut gave, the manifest bytes it read, and those that reading it whole does.
struct Cuts {
    got: Result<Arc<Chunks>, ChunksError>,
    read: u64,
    len: u64,
}

impl Cuts {
    fn read_whole(&self) -> bool {
        self.read >= self.len
    }
}

/// An operation, whether a cut follows it, and whether the manifest is replaced by a new file at that cut.
type Step = (Op, bool, bool);

/// The held view against one read whole at each cut of `steps`, and each view given out against its later self.
fn assert_as_read_whole(steps: &[Step]) {
    let mut h = Held::new();
    let mut views: Vec<(Arc<Chunks>, Chunks)> = Vec::new();
    for (op, cut, replaced) in steps {
        if let Some(body) = body(&h.c, op) {
            h.push(body);
        }
        if !cut {
            continue;
        }
        if *replaced {
            h.image.write(&h.fs, &h.dir);
        } else {
            h.write();
        }
        let had = h.held.is_some();
        let now = h.cut();
        if let Ok(view) = now.got {
            let (epoch, w) = h.d.cut_witness();
            let whole = Chunks::at_cut(&h.fs, &h.dir, &h.store_id, epoch, &w).unwrap();
            views.push((view, whole));
            let judged = h.held.as_ref().unwrap().judged.as_ref().unwrap();
            assert!(*judged == JudgedCatalogue::new(h.c.clone()));
            assert_eq!(had && !replaced, now.read < now.len);
        }
    }
    for (view, then) in &views {
        assert_eq!(&**view, then, "a view taken before an extension");
    }
}

proptest! {
    #[test]
    fn an_extended_view_equals_a_full_read_at_every_cut(
        steps in proptest::collection::vec(
            (op(), prop::bool::weighted(0.5), prop::bool::weighted(0.05)),
            1..40,
        ),
    ) {
        assert_as_read_whole(&steps);
    }
}

#[test]
fn a_file_of_one_row_merged_twice_keeps_a_record_that_can_be_written() {
    let ops = [
        Op::Seal(1),
        Op::Run(1, false),
        Op::MergeDroppingARow(0),
        Op::Merge(0, 2),
    ];
    assert_as_read_whole(&ops.map(|op| (op, true, false)));
}

/// A store with `n` compacted segments and `open` listed after them; the reader holds its view.
fn history(n: usize, open: usize) -> Held {
    let mut h = Held::new();
    for _ in 0..n {
        h.push(seal(&h.c, 4));
        h.push(run(&h.c, 1));
    }
    for _ in 0..open {
        h.push(seal(&h.c, 4));
    }
    h.write();
    assert_eq!(h.view().files().len(), n);
    h
}

#[test]
fn a_new_cut_reads_only_the_records_added_and_visits_as_many_files_at_ten_times_the_history() {
    let cost = |n, open| {
        let mut h = history(n, open);
        let mut round = None;
        let first = h.d.catalogue_round(&mut round).unwrap().0;
        let new = [seal(&h.c, 4), Body::Empty];
        let from = h.image.manifest().len();
        h.append(new);
        h.append([run(&h.c, 1)]);
        let added = (h.image.manifest().len() - from) as u64;
        h.held = round.take();
        let before = h.visited();
        // The log reader's reads are counted with the catalogue's.
        h.fs.take();
        h.d.retake_manifest();
        let (now, copied) = count::during(|| h.d.catalogue_round(&mut h.held).unwrap().0);
        let read = h.fs.take();
        assert_eq!(now.files().len(), first.files().len() + 1);
        assert_eq!(first.files().len(), n);
        (read - 2 * added, h.visited() - before, copied.copied)
    };
    for half in [false, true] {
        let at = |n| cost(n, if half { n } else { 0 });
        let ((read, visited, copied), (read_10, visited_10, copied_10)) = (at(150), at(1_500));
        assert!(read < 2_000, "{read} bytes beside the records added");
        assert_eq!((read, visited), (read_10, visited_10), "half {half}");
        assert!(visited < 20, "{visited}");
        // Two maps of at most two levels, each with one entry added.
        assert!(copied.max(copied_10) <= 4 * 64, "{copied} {copied_10}");
    }
}

#[test]
fn a_cut_at_another_epoch_of_the_held_manifest_is_not_given_the_held_view() {
    let mut h = history(3, 1);
    h.append([run(&h.c, 1)]);
    assert_eq!(h.view().files().len(), 4);
    let (epoch, w) = h.d.cut_witness();
    assert_eq!(h.view_at(epoch - 1, &w).files().len(), 3);
}

#[test]
fn a_view_below_the_manifests_last_epoch_is_never_extended() {
    let mut h = history(3, 2);
    h.append([run(&h.c, 1)]);
    h.d.retake_manifest();
    let (epoch, w) = h.d.cut_witness();
    assert_eq!(h.view_at(epoch - 1, &w).files().len(), 3);
    assert_eq!(h.view_at(epoch, &w).files().len(), 4);
    assert_eq!(h.view_at(epoch - 1, &w).files().len(), 3);
    h.append([run(&h.c, 1)]);
    assert_eq!(h.view().files().len(), 5);
}

#[test]
fn a_held_view_is_not_extended_past_the_epoch_of_the_cut() {
    let mut h = history(3, 2);
    h.append([run(&h.c, 1)]);
    assert_eq!(h.view().files().len(), 4);
    h.append([run(&h.c, 1)]);
    h.d.retake_manifest();
    let (epoch, w) = h.d.cut_witness();
    assert_eq!(h.view_at(epoch - 1, &w).files().len(), 4);
}

#[test]
fn a_replaced_manifest_is_read_whole() {
    let mut h = history(3, 1);
    h.append([seal(&h.c, 2)]);
    assert!(!h.cut().read_whole());
    h.push(seal(&h.c, 2));
    h.image.write(&h.fs, &h.dir);
    assert!(h.cut().read_whole());
}

#[test]
fn a_manifest_whose_held_record_changed_is_read_whole() {
    let mut h = history(3, 1);
    h.append([seal(&h.c, 2)]);
    h.view();
    h.image.records.last_mut().unwrap().written_at += 1;
    h.append([run(&h.c, 2)]);
    let now = h.cut();
    assert!(now.read_whole());
    assert_eq!(now.got.unwrap().files().len(), 4);
}

#[test]
fn a_manifest_shorter_than_the_held_one_is_read_whole_or_unsettled() {
    let mut h = history(3, 1);
    let short = h.image.manifest();
    h.append([run(&h.c, 1)]);
    assert_eq!(h.view().files().len(), 4);
    let (epoch, w) = h.d.cut_witness();
    h.put(&short);
    assert_eq!(h.cut_under(epoch, &w).map(|v| v.epoch()), Ok(epoch), "held");
    let now = h.cut();
    assert!(now.read_whole());
    assert_eq!(now.got.unwrap().files().len(), 3);
    assert_eq!(h.cut_under(epoch, &w), Err(ChunksError::Unsettled));
    assert!(h.held.is_none());
}

#[test]
fn a_witness_cut_inside_its_padding_is_extended_from_the_aligned_end() {
    let mut h = history(3, 1);
    h.append([lost_range(&h.c)]);
    let whole = h.image.manifest();
    let last = h.image.records.last().unwrap().encode().unwrap();
    let body = u32::from_le_bytes(last[4..8].try_into().unwrap()) as usize;
    let content = kvik_log::block::BLOCK_HEADER_LEN + body;
    assert!(content < last.len(), "the record has padding");
    h.append([seal(&h.c, 3), run(&h.c, 1)]);
    let next = h.image.manifest();
    for cut in content..=last.len() {
        h.held = None;
        h.put(&whole[..whole.len() - last.len() + cut]);
        assert_eq!(h.view().files().len(), 3);
        h.put(&whole);
        assert!(!h.cut().read_whole(), "cut {cut}: the padding");
        h.put(&next);
        let now = h.cut();
        assert!(!now.read_whole(), "cut {cut}");
        assert_eq!(now.got.unwrap().files().len(), 4);
    }
}

#[test]
fn a_record_the_catalogue_refuses_gives_the_error_of_the_full_read_and_holds_nothing() {
    let mut h = history(3, 1);
    let good = h.image.clone();
    let first = file_of(&h.c, 1);
    h.append([retire(&first)]);
    assert_eq!(h.view().files().len(), 2);
    assert!(!h.push(publish(vec![first], vec![])));
    h.write();
    assert_eq!(h.cut().got, Err(ChunksError::Unreadable));
    assert!(h.held.is_none());
    h.image = good;
    h.write();
    assert_eq!(h.view().files().len(), 3);
}

#[test]
fn a_view_taken_before_an_extension_does_not_change() {
    let mut h = history(70, 2);
    let before = h.view();
    let copy = Chunks::clone(&before);
    let (files, below) = (before.files().to_vec(), before.below.clone());
    let merged = [file_of(&h.c, 1), file_of(&h.c, 2)];
    h.append([merge(&h.c, &merged)]);
    h.append([run(&h.c, 1)]);
    let after = h.view();
    assert_eq!(after.files().len(), 70, "one file for two, and a new one");
    h.append([lost_file(&h.c, 5)]);
    assert_eq!(h.view().files().len(), 69);
    assert_eq!(*before, copy);
    assert_eq!(before.files().to_vec(), files);
    assert_eq!(before.below, below);
}

#[test]
fn a_verdict_that_stops_holding_gives_the_origin_and_one_that_holds_again_gives_the_files() {
    let mut h = history(2, 3);
    let second = uncovered(&h.c).remove(1);
    h.append([run_over(&h.c, &[second])]);
    let skipped = h.cut();
    assert!(!skipped.read_whole());
    let origin = skipped.got.unwrap();
    assert!(origin.through().is_empty() && origin.files().is_empty());
    h.append([run(&h.c, 1)]);
    let mended = h.cut();
    assert!(!mended.read_whole());
    assert_eq!(mended.got.unwrap().files().len(), 4);
}

#[test]
fn a_live_file_without_a_layout_is_passed_over_until_c_g_reaches_it() {
    let mut h = history(2, 3);
    h.append([unlaid_ahead(&h.c)]);
    assert_eq!(h.view().files().len(), 2);
    assert!(h.held.as_ref().unwrap().passes_over);
    h.append([run(&h.c, 1)]);
    let now = h.cut();
    assert_eq!(now.got.unwrap().files().len(), 3);
    h.append([run(&h.c, 1)]);
    assert_eq!(h.cut().got, Err(ChunksError::Unreadable));
}

#[test]
fn a_file_recorded_lost_before_it_is_listed_never_joins_the_view() {
    let mut h = history(2, 1);
    h.append([lost_unlisted(&h.c, 3)]);
    let before = h.view();
    h.append([run(&h.c, 1)]);
    let after = h.view();
    assert_eq!(after.files().len(), 2);
    assert_ne!(before.withheld(), after.withheld(), "the file's own range");
}

#[test]
fn a_lost_file_listed_again_joins_the_held_view() {
    let mut h = history(3, 1);
    let first = file_of(&h.c, 1);
    h.append([lost_file(&h.c, 1), retire(&first)]);
    assert_eq!(h.view().files().len(), 2);
    let back = body(&h.c, &Op::Relist(0)).unwrap();
    h.append([back]);
    let now = h.cut();
    assert!(!now.read_whole());
    assert_eq!(now.got.unwrap().files().len(), 3);
}

#[test]
fn a_publish_after_the_loss_of_its_file_joins_the_held_view_once_its_finding_is_cleared() {
    let mut h = history(2, 1);
    h.append([lost_unlisted(&h.c, 3), run(&h.c, 1)]);
    let third = file_of(&h.c, 3).0;
    h.append([Quarantine {
        file: third,
        reason: Reason::DamagedOnHot,
        copy_tried: CopyTried::None,
    }
    .to_body()]);
    assert_eq!(h.view().files().len(), 2);
    let clear = body(&h.c, &Op::ClearFinding(0)).unwrap();
    h.append([clear]);
    let now = h.cut();
    assert!(!now.read_whole());
    assert_eq!(now.got.unwrap().files().len(), 3);
}
