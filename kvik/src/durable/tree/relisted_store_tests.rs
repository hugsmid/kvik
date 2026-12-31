//! A tree checkpointed while a file was lost holds its rows once it is back (Q-12881).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use kvik_files::catalogue::{FileEntry, Tier};
use kvik_files::desc::FileDescription;
use kvik_files::tier::{CopyVerified, DeepCopy};
use kvik_log::fs::{Fs, OpenMode};
use kvik_tree::root::Root;
use kvik_tree::set::{Key, Seen};

use super::rebuild_tests::{assert_same_nodes, assert_t3, remove_tree};
use super::released_rebuild_tests::{checkpointed, release};
use crate::durable::compact::publish::final_path;
use crate::durable::compact::run::DATA_DIR;
use crate::durable::read::chunk_rig::ChunkRig;
use crate::durable::repair_copy::fake::Fake;
use crate::durable::repair_copy::{COPY_WAIT, CopyStep};
use crate::durable::side_names::{copy_tmp, kept};
use crate::{CompactedFile, RecordLost};

const MIN: i64 = 60_000_000_000;
const DAY: i64 = 24 * 60 * MIN;

type Tree = (Root, BTreeMap<Key, Seen>);

struct Lost {
    rig: ChunkRig,
    file: FileDescription,
    plain: Vec<u8>,
    /// The tree with the file's rows.
    whole: Tree,
}

impl Lost {
    fn path(&self) -> std::path::PathBuf {
        final_path(&self.rig.dir, self.file.generation, self.file.file_id)
    }

    /// The store as a power loss leaves it now, open again.
    fn killed(&mut self) {
        let fs = self.rig.fs.snapshot();
        self.rig.w.shutdown().unwrap();
        fs.power_loss();
        self.rig.config.env.fs = Arc::new(fs.clone());
        self.rig.config.env.reboot();
        self.rig.fs = fs;
        self.rig.reopen();
    }

    fn swap(&self) {
        self.rig
            .w
            .set_copy_source(Fake::new(self.plain.clone()), COPY_WAIT);
        let step = || kvik_backup::fake::block_on(self.rig.w.repair_step());
        assert!(matches!(step(), CopyStep::Fetched { .. }));
        assert!(matches!(step(), CopyStep::Swapped { .. }));
    }
}

/// A store whose second compacted file, its segments released, is recorded lost, and whose tree was built since.
fn lost(name: &str) -> Lost {
    let mut rig = ChunkRig::new(name, 2);
    let day0: Vec<(usize, i64, f64)> = (0..120)
        .map(|k| (k % 2, -3 * 60 * MIN + k as i64 * MIN, k as f64))
        .collect();
    // Each compacted alone: the first holds the definitions, and a release leaves no segment under the second.
    rig.seal_then(&[(0, -5 * 60 * MIN, 1.0)]);
    assert!(rig.compact() > 0, "the first segment compacts");
    rig.emit(&day0);
    rig.seal_then(&[(0, 30 * MIN, 2.0)]);
    assert!(rig.compact() > 0, "the second segment compacts");
    rig.clock.advance(Duration::from_nanos(8 * DAY as u64));
    rig.seal_then(&[(0, 8 * DAY, 3.0)]);
    rig.seal_then(&[(0, 8 * DAY + 120 * MIN, 4.0)]);
    assert!(rig.compact() > 0, "the sealed segments compact");
    let whole = checkpointed(&rig);
    assert!(release(&rig, 9) > 0, "segments are released");
    let slot = rig.w.manifest.as_ref().unwrap().slot.clone().unwrap();
    let mut d = slot.wait().unwrap();
    let file = {
        let c = d.appender().catalogue();
        // One of facts alone: an unseeded start needs the file that holds the definitions.
        let facts = |e: &&FileEntry| {
            let l = c.layout(e.description.file_ref());
            l.is_some_and(|l| l.fact_count > 0 && !l.has_entries)
        };
        let files = c.live().filter(facts);
        let most = files.max_by_key(|e| c.layout(e.description.file_ref()).unwrap().fact_count);
        most.unwrap().description.clone()
    };
    let path = final_path(&rig.dir, file.generation, file.file_id);
    let plain = rig.fs.read(&path).unwrap();
    let copy = CopyVerified {
        file: file.clone(),
        tier: Tier::Deep,
        copy: DeepCopy {
            restatement: 0,
            size: plain.len() as u64,
            sha256: [7; 32],
        },
    };
    d.append(copy.to_body(), 20).unwrap();
    drop(d);
    rig.fs.poke(&path, 64, b"XXXXXXXX");
    let call = RecordLost {
        file: CompactedFile {
            generation: file.generation,
            file_id: file.file_id,
        },
        accept_unreadable: false,
        abandon_sources: false,
    };
    assert!(rig.w.record_file_lost(call).unwrap().report.recorded);
    rig.w.shutdown().unwrap();
    remove_tree(&rig.fs, &rig.dir);
    rig.reopen();
    let without = checkpointed(&rig);
    assert!(
        without.1.len() < whole.1.len(),
        "the tree lacks the lost rows"
    );
    Lost {
        rig,
        file,
        plain,
        whole,
    }
}

fn assert_whole(l: &Lost) {
    assert_t3(&checkpointed(&l.rig), &l.whole);
}

/// [`assert_whole`] after [`Lost::killed`]: the checkpoint also covers the recovery entry, the one position its start
/// adds (`spec.md` §3 Recovery rule 3).
fn assert_whole_after_the_reboot(l: &Lost) {
    let tree = checkpointed(&l.rig);
    let (now, before) = (tree.0.checkpoint, l.whole.0.checkpoint);
    assert_eq!(
        (now.generation, now.sequence),
        (before.generation, before.sequence + 1)
    );
    assert_same_nodes(&tree, &l.whole);
}

#[test]
fn the_tree_holds_the_rows_of_a_file_that_came_back() {
    let l = lost("relisted-tree");
    l.swap();
    assert_whole(&l);
}

#[test]
fn a_kill_between_the_listing_and_the_next_checkpoint_leaves_the_tree_owing_the_rows() {
    let mut l = lost("relisted-tree-kill");
    l.swap();
    l.killed();
    assert_whole_after_the_reboot(&l);
}

#[test]
fn the_tree_holds_the_rows_of_a_file_a_start_listed_again() {
    let mut l = lost("relisted-tree-start");
    let c = crate::durable::acks::catalogue(&l.rig.fs, &l.rig.dir, &l.rig.w.store_id).unwrap();
    let epoch = c.restorable(l.file.file_ref()).expect("still lost");
    l.rig.w.shutdown().unwrap();
    let n = l.path();
    l.rig.fs.hard_link(&n, &kept(&n, epoch)).unwrap();
    let f = l.rig.fs.open(&copy_tmp(&n), OpenMode::CreateNew).unwrap();
    f.write_at(&l.plain, 0).unwrap();
    f.sync_all().unwrap();
    l.rig.fs.rename(&copy_tmp(&n), &n).unwrap();
    l.rig.fs.sync_dir(&l.rig.dir.join(DATA_DIR)).unwrap();
    l.rig.reopen();
    // Killed before that run's first checkpoint: the next start owes the rows by the records alone.
    l.killed();
    assert_whole_after_the_reboot(&l);
}
