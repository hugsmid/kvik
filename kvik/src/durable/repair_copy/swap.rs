//! The swap's phases (restore-83 A.4): phase 1 and 2 fetch the copy into `N.copy.tmp`; phase 3 re-checks and swaps
//! it in under the manifest writer.

use kvik_backup::repair::Looked;
use kvik_chunk::file::FileError;

use super::super::manifest::Slot;
use super::*;

/// What the swap of a kept copy gave.
enum Swap {
    /// The copy is of no use any more.
    Dropped,
    /// The file is lost: its series directories are to be voided first (Q-12881).
    Void,
    /// The copy is kept for another try.
    Later(String),
    /// No more tries in this run.
    Refused(String),
    Done(u64),
}

/// What became of a copy written to disk.
enum Written {
    Whole(FileIdentity),
    /// It did not read back from the device.
    Bad,
    /// It read back, and the file system gives it no identity to know it by.
    Unnamed,
}

/// Lends one file's tries to a request and puts them back, also when the request is dropped unfinished.
struct Lent<'a> {
    copy: &'a Shared,
    file: FileRef,
    state: FetchState,
}

impl<'a> Lent<'a> {
    fn of(copy: &'a Shared, file: FileRef) -> Self {
        let state = std::mem::take(&mut copy.lock().files.entry(file).or_default().fetch);
        Self { copy, file, state }
    }
}

impl Drop for Lent<'_> {
    fn drop(&mut self) {
        let state = std::mem::take(&mut self.state);
        self.copy.lock().files.entry(self.file).or_default().fetch = state;
    }
}

impl Repairer {
    /// Phases 1 and 2: S1 under the manifest writer, then the lookup, the download, S2 and S3 with nothing held. The
    /// lookup comes before the space check: whatever is wrong here, the bucket's answers are heard.
    pub(super) async fn fetch_copy(
        &self,
        file: RestoredFile,
        source: &dyn DeepSource,
        now: Duration,
    ) -> CopyStep {
        let desc = file.description.clone();
        let f = desc.file_ref();
        let Some(epoch) = self.quarantine_for_copy(&desc) else {
            return CopyStep::Idle;
        };
        let refused = |reason: String| CopyStep::Refused { file: f, reason };
        let waiting = |reason: String| CopyStep::Waiting { file: f, reason };
        match identity(
            &*self.fs,
            &final_path(&self.dir, desc.generation, desc.file_id),
        ) {
            Ok(Some(_)) => {}
            Ok(None) => return refused(NO_IDENTITY.into()),
            // Q-13023: a file that is gone is judged on its copy's identity, as nothing is there to keep.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return refused(format!("the file cannot be opened: {e}")),
        }
        let mut lent = Lent::of(&self.copy, f);
        match source.look_up(&file, &mut lent.state, now).await {
            Looked::Present => {}
            Looked::Retry { reason, .. } => {
                self.answered(f);
                return waiting(reason);
            }
            Looked::Lost => {
                self.answered(f);
                return CopyStep::NoCopy { file: f };
            }
            Looked::Unreachable { reason } => return self.unanswered(f, &reason),
        }
        let get_at = self.copy.lock().files.get(&f).map_or(now, |t| t.get_at);
        let withheld = if !self.room(file.copy.size) {
            Some("no room on the disk for the copy")
        } else if get_at > now {
            Some("the last copy could not be written or read back")
        } else {
            None
        };
        if let Some(why) = withheld {
            self.answered(f);
            self.tries(f, |t| t.put_off(now));
            return waiting(why.into());
        }
        match source.fetch(&file, &mut lent.state, now).await {
            Fetched::Plain(bytes) => {
                self.answered(f);
                match self.write_copy(&desc, &bytes) {
                    Ok(Written::Whole(tmp)) => {
                        self.tries(f, |t| {
                            t.failures = 0;
                            t.swap_at = now;
                            t.copy = Some(Pending {
                                file: f,
                                epoch,
                                path: tmp_path(&self.dir, &desc),
                                tmp,
                            });
                        });
                        CopyStep::Fetched { file: f }
                    }
                    Ok(Written::Unnamed) => refused(NO_IDENTITY.into()),
                    Ok(Written::Bad) => {
                        let reason = "the copy did not read back from the device".to_string();
                        match source.bad_download(&mut lent.state, now, reason) {
                            Fetched::Lost => CopyStep::NoCopy { file: f },
                            Fetched::Retry { reason, .. } | Fetched::Unreachable { reason } => {
                                waiting(reason)
                            }
                            Fetched::Plain(_) => CopyStep::Idle,
                        }
                    }
                    Err(e) => {
                        self.tries(f, |t| t.get_failed(now));
                        waiting(format!("the copy could not be written or read back: {e}"))
                    }
                }
            }
            Fetched::Retry { reason, .. } => {
                self.answered(f);
                waiting(reason)
            }
            Fetched::Lost => {
                self.answered(f);
                CopyStep::NoCopy { file: f }
            }
            Fetched::Unreachable { reason } => self.unanswered(f, &reason),
        }
    }

    fn tries(&self, f: FileRef, change: impl FnOnce(&mut Tries)) {
        change(self.copy.lock().files.entry(f).or_default());
    }

    /// Whether the disk takes `size` more bytes and stays above the critical mark; unknown free space counts as room.
    pub(crate) fn room(&self, size: u64) -> bool {
        let need = size.saturating_add(self.disk_critical);
        self.fs.space(&self.dir).map_or(true, |s| s.free >= need)
    }

    /// The chunk job may take the file from here on (Q-13025), so it plans again.
    fn unanswered(&self, f: FileRef, reason: &str) -> CopyStep {
        let mut first = false;
        self.tries(f, |t| first = t.answered.replace(false) != Some(false));
        if let Some(j) = self.job.as_ref().filter(|_| first) {
            lock(j).replan();
        }
        CopyStep::Waiting {
            file: f,
            reason: format!("the bucket is unreachable: {reason}"),
        }
    }

    fn answered(&self, f: FileRef) {
        self.copy.heard(f, self.now());
        self.tries(f, |t| t.answered = Some(true));
    }

    /// S1: the epoch of the file's uncleared reason 1 finding, appending a quarantine record if none names it; `None` when
    /// the file is no longer a candidate or the record cannot be written.
    fn quarantine_for_copy(&self, desc: &FileDescription) -> Option<u64> {
        let f = desc.file_ref();
        let _job = self.job.as_ref().map(|j| lock(j));
        let mut d = self.slot.as_ref()?.wait().ok()?;
        let c = d.appender().catalogue();
        if !self.copy_candidates(c).contains(&f) {
            return None;
        }
        let lost = c.restorable(f);
        let e = match lost.or_else(|| c.hot_finding(f)) {
            Some(e) => e,
            None => d.append(quarantine_of(desc), self.clock.wall().0).ok()?,
        };
        let key = (desc.generation, desc.file_id);
        if lost.is_none() && self.latch.damage(key).is_none() {
            self.latch
                .mark_known(key, format!("quarantined by manifest record {e}"));
        }
        Some(e)
    }

    /// S2 and S3: writes and syncs `N.copy.tmp`, then reads it back from the device; removed unless it is whole. An
    /// error says nothing of the download (Q-11115). Each piece is synced, so that a commit's sync does not wait behind
    /// the whole file.
    fn write_copy(&self, desc: &FileDescription, bytes: &[u8]) -> io::Result<Written> {
        let fs = &*self.fs;
        let tmp = tmp_path(&self.dir, desc);
        let written = (|| -> io::Result<Option<FileIdentity>> {
            match fs.remove_file(&tmp) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
            let file = fs.open(&tmp, OpenMode::CreateNew)?;
            let mut at = 0;
            for piece in bytes.chunks(PIECE) {
                file.write_at(piece, at)?;
                file.sync_data()?;
                at += piece.len() as u64;
            }
            file.sync_all()?;
            file.identity()
        })();
        let id = match written {
            Ok(id) => id,
            Err(e) => {
                let _ = fs.remove_file(&tmp);
                return Err(e);
            }
        };
        let matched = reads_back(fs, &tmp, desc.hash, self.clock.wall().0);
        if let (Ok(true), Some(id)) = (&matched, id) {
            return Ok(Written::Whole(id));
        }
        let _ = fs.remove_file(&tmp);
        matched.map(|m| if m { Written::Unnamed } else { Written::Bad })
    }

    /// Phase 3 for the copy `p`; a failure of the link or the rename keeps it and tries the swap alone again.
    pub(super) fn swap(&self, p: Pending, now: Duration) -> CopyStep {
        let file = p.file;
        self.copy.heard(file, now);
        let mut voided = None;
        let done = loop {
            match self.swap_in(&p, voided.as_ref()) {
                Swap::Void => match self.made.void_directories() {
                    Ok(v) => voided = Some(v),
                    Err(e) => {
                        break Swap::Later(format!(
                            "the series directories could not be voided: {e}"
                        ));
                    }
                },
                s => break s,
            }
        };
        match done {
            Swap::Done(epoch) => {
                self.copy.lock().files.remove(&file);
                CopyStep::Swapped { file, epoch }
            }
            Swap::Later(reason) => {
                self.tries(file, |t| t.swap_failed(now));
                CopyStep::Waiting { file, reason }
            }
            Swap::Refused(reason) => {
                self.drop_copy(file);
                CopyStep::Refused { file, reason }
            }
            Swap::Dropped | Swap::Void => {
                self.drop_copy(file);
                CopyStep::Idle
            }
        }
    }

    /// S3c's re-check, then S4 to S7, in one step under the manifest writer. A directory sync that failed is not
    /// repeated in this process (`spec.md` §3 Write or sync failure).
    fn swap_in(&self, p: &Pending, voided: Option<&lost::Voided<'_>>) -> Swap {
        let fs = &*self.fs;
        let mut job = self.job.as_ref().map(|j| lock(j));
        let Some(Ok(mut d)) = self.slot.as_ref().map(Slot::wait) else {
            return Swap::Dropped;
        };
        let c = d.appender().catalogue();
        let f = p.file;
        let lost = c.restorable(f).filter(|_| self.copy.candidate(c, f));
        let desc = c
            .file(f)
            .filter(|e| e.is_live() || lost.is_some())
            .map(|e| e.description.clone());
        let Some(desc) = desc else {
            return Swap::Dropped;
        };
        let still = Damaged::of(self.marks(c), c).contains(&f)
            && lost.or_else(|| c.hot_finding(f)) == Some(p.epoch)
            && identity(fs, &p.path).ok().flatten() == Some(p.tmp);
        if !still {
            return Swap::Dropped;
        }
        let wall = self.clock.wall().0;
        if lost.is_some()
            && let Err(e) = lost::relist_check(&d, &desc, wall)
        {
            return Swap::Refused(format!("the manifest cannot list the file again: {e}"));
        }
        if lost.is_some() && voided.is_none() {
            return Swap::Void;
        }
        // Before a name on disk changes: a file whose index does not read is not listed again (Q-13257).
        let newest = match lost.map(|_| self.made.newest(&desc, &p.path)).transpose() {
            Ok(n) => n,
            Err(FileError::Io(e)) => {
                return Swap::Later(format!("the copy's index could not be read: {e}"));
            }
            Err(e) => return Swap::Refused(format!("the copy's index is not valid: {e}")),
        };
        let n = final_path(&self.dir, desc.generation, desc.file_id);
        let data = self.dir.join(DATA_DIR);
        // Q-13023: a file that is gone leaves nothing to keep.
        let gone =
            matches!(fs.open(&n, OpenMode::Read), Err(e) if e.kind() == io::ErrorKind::NotFound);
        if !gone {
            match fs.hard_link(&n, &kept(&n, p.epoch)) {
                // A link of an earlier swap whose copy was itself damaged stays the first evidence.
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) if e.kind() == io::ErrorKind::Unsupported => {
                    return Swap::Refused(NO_LINKS.into());
                }
                Err(e) => return Swap::Later(format!("the damaged file could not be kept: {e}")),
            }
            if let Err(e) = fs.sync_dir(&data) {
                return Swap::Refused(format!("the kept file could not be synced: {e}"));
            }
        }
        if let Err(e) = fs.rename(&p.path, &n) {
            return Swap::Later(format!("the copy could not be renamed into place: {e}"));
        }
        let restart = |what: &str, e: String| {
            self.tries(f, |t| t.unsynced = true);
            Swap::Refused(format!("{what}: {e}; a restart finishes the repair"))
        };
        if let Err(e) = fs.sync_dir(&data) {
            return restart("the copy's name could not be synced", e.to_string());
        }
        let recorded = match voided.zip(newest) {
            Some((v, n)) => lost::list_again(&mut d, &self.latch, v, (&desc, n), p.epoch, wall),
            None => d.append(clearing(f, p.epoch, OUTCOME_FROM_COPY), wall),
        };
        let epoch = match recorded {
            Ok(e) => e,
            Err(e) => return restart("the repair record failed", e.to_string()),
        };
        self.latch.unmark_damaged((desc.generation, desc.file_id));
        if let Some(j) = job.as_mut() {
            j.swapped(f);
        }
        Swap::Done(epoch)
    }
}
