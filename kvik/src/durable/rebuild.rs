//! `Store::rebuild(Rebuild::Derived)` and its marker (restore design 2.5, 4.4): trees are functions of the facts, so
//! a rebuild marks every series and lets the tree job recompute them; `REBUILD` makes an interrupted one resumable.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::sync::atomic::Ordering;

use kvik_log::fs::{Fs, OpenMode};
use kvik_log::writer::Position as LogPos;

use super::Writer;
use crate::BackupError;

/// The marker of an unfinished rebuild, in the store directory.
pub(crate) const MARKER: &str = "REBUILD";

/// Whether `dir` holds the marker; an unreadable listing counts as holding it, so a start never skips a rebuild.
pub(crate) fn marked(fs: &dyn Fs, dir: &Path) -> bool {
    fs.read_dir(dir)
        .map_or(true, |v| v.iter().any(|e| e.name == MARKER))
}

/// Writes the marker whole: temporary name, sync, rename, directory sync. Body: the durable position at the call.
fn write_marker(fs: &dyn Fs, dir: &Path, at: LogPos) -> io::Result<()> {
    let tmp = dir.join(format!("{MARKER}.tmp"));
    match fs.remove_file(&tmp) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let f = fs.open(&tmp, OpenMode::CreateNew)?;
    f.write_at(format!("{} {}\n", at.generation, at.sequence).as_bytes(), 0)?;
    f.sync_all()?;
    drop(f);
    fs.rename(&tmp, &dir.join(MARKER))?;
    fs.sync_dir(dir)
}

fn remove_marker(fs: &dyn Fs, dir: &Path) -> io::Result<()> {
    match fs.remove_file(&dir.join(MARKER)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => fs.sync_dir(dir),
    }
}

fn failed(what: &str, e: impl std::fmt::Display) -> BackupError {
    BackupError::Rebuild {
        cause: format!("{what}: {e}"),
    }
}

impl Writer {
    pub(crate) fn synced_now(&self) -> LogPos {
        self.log()
            .as_ref()
            .map_or(LogPos::default(), |l| l.stats().mark_synced)
    }

    /// Marks every series, retired or not, for the tree job to rebuild from the facts at or below `at`.
    pub(crate) fn mark_every_series(&self, at: LogPos) {
        let series: BTreeMap<u32, LogPos> = self
            .decision(&mut self.waiting.call())
            .registry
            .iter()
            .map(|s| (s.def.id, at))
            .collect();
        self.dirty.fill(&BTreeMap::new(), &series);
    }

    /// `Store::rebuild(Rebuild::Derived)`: returns once the trees are rebuilt and the marker is gone.
    pub(crate) fn rebuild_derived(&self) -> Result<(), BackupError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(failed("the store", "closed"));
        }
        if let Some(f) = self.fault() {
            return Err(BackupError::ReadOnly(self.fault_of(&f)));
        }
        if self.tree.is_none() {
            return Err(failed("the summary tree", "off"));
        }
        let fs = &*self.env.fs;
        let at = self.synced_now();
        write_marker(fs, &self.dir, at).map_err(|e| failed(MARKER, e))?;
        self.mark_every_series(at);
        self.settle_tree().map_err(|e| failed("tree", e))?;
        self.finish_rebuild()?;
        self.rebuild_owed.store(false, Ordering::SeqCst);
        if let Some(r) = super::lock(&self.reader).as_ref() {
            r.forget_tree_listing();
        }
        Ok(())
    }

    /// Removes the marker once the tree job is drained: also how a start's rebuild ends (`Store::settle`).
    pub(crate) fn finish_rebuild(&self) -> Result<(), BackupError> {
        remove_marker(&*self.env.fs, &self.dir).map_err(|e| failed(MARKER, e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvik_log::fs::{FaultOp, MemFs};

    /// Q-8580: an unreadable listing must not read as unmarked; pinned without counting the start's listings.
    #[test]
    fn an_unreadable_store_listing_counts_as_marked() {
        let fs = MemFs::new();
        let dir = Path::new("/s");
        fs.create_dir_all(dir).unwrap();
        fs.open(&dir.join("STORE"), OpenMode::CreateNew).unwrap();
        assert!(!marked(&fs, dir));
        fs.fail_nth(FaultOp::ReadDir, "/s", 0, io::ErrorKind::Other);
        assert!(marked(&fs, dir));
        assert!(!marked(&fs, dir));
        write_marker(
            &fs,
            dir,
            LogPos {
                generation: 0,
                sequence: 1,
            },
        )
        .unwrap();
        assert!(marked(&fs, dir));
    }
}
