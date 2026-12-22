//! The swap's phases (restore-83 A.4): phase 1 and 2 fetch the copy into `N.copy.tmp`; phase 3 re-checks and swaps
//! it in under the manifest writer.

use super::*;

impl Writer {
    /// Phases 1 and 2: S1 under the manifest writer, then the fetch, S2 and S3 with nothing held.
    pub(super) async fn fetch_copy(
        &self,
        file: RestoredFile,
        source: &dyn DeepSource,
        now: Duration,
    ) -> CopyStep {
        let desc = file.description.clone();
        let f = desc.file_ref();
        let fs = &*self.env.fs;
        let Some(epoch) = self.quarantine_for_copy(&desc) else {
            return CopyStep::Idle;
        };
        let n = final_path(&self.dir, desc.generation, desc.file_id);
        match identity(fs, &n) {
            Ok(Some(_)) => {}
            Ok(None) => {
                return CopyStep::Refused {
                    file: f,
                    reason: NO_IDENTITY.into(),
                };
            }
            Err(e) => {
                return CopyStep::Refused {
                    file: f,
                    reason: format!("the file cannot be opened: {e}"),
                };
            }
        }
        let mut state = std::mem::take(&mut self.copy.lock().files.entry(f).or_default().fetch);
        let got = source.fetch(&file, &mut state, now).await;
        let step = match got {
            Fetched::Plain(bytes) => {
                self.answered(f, None);
                match self.write_copy(&desc, &bytes) {
                    Ok(Some(tmp)) => {
                        self.copy.lock().pending = Some(Pending {
                            file: f,
                            epoch,
                            path: tmp_path(&self.dir, &desc),
                            tmp: Some(tmp),
                        });
                        CopyStep::Fetched { file: f }
                    }
                    Ok(None) => {
                        let reason = "the copy did not read back from the device".to_string();
                        match source.bad_download(&mut state, now, reason) {
                            Fetched::Lost => CopyStep::NoCopy { file: f },
                            Fetched::Retry { reason, .. } | Fetched::Unreachable { reason } => {
                                CopyStep::Waiting { file: f, reason }
                            }
                            Fetched::Plain(_) => CopyStep::Idle,
                        }
                    }
                    Err(e) => CopyStep::Waiting {
                        file: f,
                        reason: format!("the copy could not be written or read back: {e}"),
                    },
                }
            }
            Fetched::Retry { reason, .. } => {
                self.answered(f, None);
                CopyStep::Waiting { file: f, reason }
            }
            Fetched::Lost => {
                self.answered(f, None);
                CopyStep::NoCopy { file: f }
            }
            Fetched::Unreachable { reason } => {
                self.answered(f, Some(now));
                CopyStep::Waiting {
                    file: f,
                    reason: format!("the bucket is unreachable: {reason}"),
                }
            }
        };
        self.copy.lock().files.entry(f).or_default().fetch = state;
        step
    }

    /// Q-10860: an answer clears the unanswered time; no answer starts it if it is not running.
    fn answered(&self, f: FileRef, unanswered: Option<Duration>) {
        let mut s = self.copy.lock();
        let t = s.files.entry(f).or_default();
        t.answered = unanswered.is_none();
        t.unanswered_since = unanswered.map(|now| t.unanswered_since.unwrap_or(now));
    }

    /// S1: the epoch of the file's uncleared finding, appending a quarantine record if none names it; `None` when
    /// the file is no longer a candidate or the record cannot be written.
    fn quarantine_for_copy(&self, desc: &FileDescription) -> Option<u64> {
        let f = desc.file_ref();
        let slot = self.manifest.as_ref()?.slot.clone()?;
        let _job = self.job_task.as_ref().map(|j| lock(j));
        let mut d = slot.wait().ok()?;
        let c = d.appender().catalogue();
        if !self.copy_candidates(c).contains(&f) {
            return None;
        }
        let lost = c.restorable(f);
        let e = match lost.or_else(|| c.quarantined().get(&f).copied()) {
            Some(e) => e,
            None => d
                .append(quarantine_of(desc), self.env.clock.wall().0)
                .ok()?,
        };
        let key = (desc.generation, desc.file_id);
        if lost.is_none() && self.latch.damage(key).is_none() {
            self.latch
                .mark_damaged(key, format!("quarantined by manifest record {e}"));
        }
        Some(e)
    }

    /// S2 and S3: writes and syncs `N.copy.tmp`, then reads it back from the device. `Ok(Some(identity))` when it
    /// matched; `Ok(None)` after a mismatch, with the file removed; an error, with the file removed, when it cannot
    /// be written or read, which says nothing of the download (Q-11115).
    fn write_copy(&self, desc: &FileDescription, bytes: &[u8]) -> io::Result<Option<FileIdentity>> {
        let fs = &*self.env.fs;
        let tmp = tmp_path(&self.dir, desc);
        let written = (|| -> io::Result<Option<FileIdentity>> {
            match fs.remove_file(&tmp) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
            let file = fs.open(&tmp, OpenMode::CreateNew)?;
            file.write_at(bytes, 0)?;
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
        let matched = reads_back(fs, &tmp, desc.hash, self.env.clock.wall().0);
        if matches!(matched, Ok(true)) && id.is_some() {
            return Ok(id);
        }
        let _ = fs.remove_file(&tmp);
        matched.map(|_| None)
    }

    /// Phase 3: S3c's re-check, then S4 to S7, in one step under the manifest writer.
    pub(super) fn swap_in(&self, p: Pending) -> CopyStep {
        let fs = &*self.env.fs;
        let Some(slot) = self.manifest.as_ref().and_then(|m| m.slot.clone()) else {
            return CopyStep::Idle;
        };
        let mut job = self.job_task.as_ref().map(|j| lock(j));
        let Ok(mut d) = slot.wait() else {
            return CopyStep::Idle;
        };
        let c = d.appender().catalogue();
        let lost = c
            .restorable(p.file)
            .filter(|_| self.copy.candidate(c, p.file));
        let desc = c
            .file(p.file)
            .filter(|e| e.is_live() || lost.is_some())
            .map(|e| e.description.clone());
        let tmp = p.path;
        let Some(desc) = desc else {
            let _ = fs.remove_file(&tmp);
            return CopyStep::Idle;
        };
        let still = Damaged::of(self.marks(c), c).contains(&p.file)
            && lost.or_else(|| c.quarantined().get(&p.file).copied()) == Some(p.epoch)
            && p.tmp.is_some()
            && identity(fs, &tmp).ok().flatten() == p.tmp;
        if !still {
            let _ = fs.remove_file(&tmp);
            return CopyStep::Idle;
        }
        let f = p.file;
        let wall = self.env.clock.wall().0;
        if lost.is_some()
            && let Err(e) = lost::relist_check(&d, &desc, wall)
        {
            let _ = fs.remove_file(&tmp);
            return CopyStep::Refused {
                file: f,
                reason: format!("the manifest cannot list the file again: {e}"),
            };
        }
        let n = final_path(&self.dir, desc.generation, desc.file_id);
        let data = self.dir.join(DATA_DIR);
        let waiting = |what: &str, e: io::Error| CopyStep::Waiting {
            file: f,
            reason: format!("{what}: {e}"),
        };
        match fs.hard_link(&n, &kept(&n, p.epoch)) {
            // A.4 S3: a link of an earlier swap whose copy was itself damaged stays the first evidence.
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) if e.kind() == io::ErrorKind::Unsupported => {
                let _ = fs.remove_file(&tmp);
                return CopyStep::Refused {
                    file: f,
                    reason: NO_LINKS.into(),
                };
            }
            Err(e) => {
                let _ = fs.remove_file(&tmp);
                return waiting("the damaged file could not be kept", e);
            }
        }
        if let Err(e) = fs.sync_dir(&data) {
            let _ = fs.remove_file(&tmp);
            return waiting("the kept file could not be synced", e);
        }
        if let Err(e) = fs.rename(&tmp, &n) {
            let _ = fs.remove_file(&tmp);
            return waiting("the copy could not be renamed into place", e);
        }
        if let Err(e) = fs.sync_dir(&data) {
            return waiting("the copy's name could not be synced", e);
        }
        let recorded = if lost.is_some() {
            lost::list_again(&mut d, &self.latch, &desc, p.epoch, wall)
        } else {
            d.append(clearing(f, p.epoch, OUTCOME_FROM_COPY), wall)
        };
        let epoch = match recorded {
            Ok(e) => e,
            Err(e) => return waiting("the repair record failed", io::Error::other(e)),
        };
        self.latch.unmark_damaged((desc.generation, desc.file_id));
        self.copy.lock().files.remove(&f);
        if let Some(j) = job.as_mut() {
            j.replan();
        }
        CopyStep::Swapped { file: f, epoch }
    }
}
