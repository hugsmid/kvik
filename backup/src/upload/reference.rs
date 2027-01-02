//! The upload queue as it was before it was kept from step to step (Q-12793): everything worked out from a snapshot
//! of the whole catalogue at every step. The tests hold the kept queue against it.

use std::collections::BTreeMap;
use std::time::Duration;

use kvik_files::catalogue::{Catalogue, FileEntry};
use kvik_files::desc::{FileDescription, FileRef, kind};
use kvik_files::record::{Body, Record};
use kvik_files::restore::record_bytes;
use kvik_sink_api::BackupSink;

use super::behind::Behind;
use super::driver::{
    Cursor, Out, Stop, Uploader, given_up_absent, lost_in_bucket, on_disk, port, size_of,
};
use super::queue::{copied, given_up, held_in_bucket, names, sent, take, uncopyable, uploaded};
use crate::envelope::Envelope;
use crate::port::ManifestPort;

/// Whether every live file `r` names that has a local path is verified in deep, or can never be.
pub(super) fn ready(
    r: &Record,
    snap: &Catalogue,
    behind: &Behind,
    on_disk: impl Fn(&FileDescription) -> bool,
) -> bool {
    names(r).into_iter().filter(|f| uploaded(*f)).all(|f| {
        snap.file(f)
            .is_none_or(|e| !e.is_live() || copied(e) || uncopyable(e, snap, behind, &on_disk))
    })
}

/// The upload queue: live files with a local path not verified in deep; log segments first, as the only copy of new
/// facts and what a restore reads, then by ascending position (Q-280). A file that can never be copied is
/// left out.
pub(super) fn queue<'a>(
    snap: &'a Catalogue,
    behind: &Behind,
    on_disk: impl Fn(&FileDescription) -> bool,
) -> Vec<&'a FileEntry> {
    let mut q: Vec<&FileEntry> = snap
        .live()
        .filter(|e| uploaded(e.description.file_ref()) && !copied(e))
        .filter(|e| !uncopyable(e, snap, behind, &on_disk))
        .collect();
    q.sort_by_key(|e| {
        let d = &e.description;
        (
            d.kind != kind::LOG_SEGMENT,
            d.range.map(|r| r.0),
            d.file_ref(),
        )
    });
    q
}

/// The last position of the longest run of live log segments, from the first, whose sealed-segment and
/// copy-verified records are both uploaded, or whose positions the bucket holds otherwise.
pub(super) fn backed_up_through(
    c: &Cursor,
    snap: &Catalogue,
    given_up: impl Fn(&FileEntry) -> bool,
) -> Option<(u32, u64)> {
    let mut segs: Vec<&FileEntry> = snap
        .live()
        .filter(|e| e.description.kind == kind::LOG_SEGMENT)
        .collect();
    segs.sort_by_key(|e| (e.description.range.map(|r| r.0), e.description.file_ref()));
    let mut through = None;
    for e in segs {
        if !sent(c, e) && !held_in_bucket(c, e, snap, given_up(e)) {
            break;
        }
        if let Some((_, last)) = e.description.range {
            through = Some(last);
        }
    }
    through
}

impl<S: BackupSink, E: Envelope, M: ManifestPort> Uploader<S, E, M> {
    /// This driver, working everything out from a snapshot at every step, for tests.
    pub fn recomputing(mut self) -> Self {
        self.reference = Some(BTreeMap::new());
        self
    }

    pub(super) async fn advance_recomputing(&mut self, now: Duration) -> Out<bool> {
        if !self.store_done && self.upload_store(now).await? {
            let snap = self.manifest.snapshot();
            self.recompute_queue(&snap);
            return Ok(true);
        }
        let snap = self.manifest.snapshot();
        if self.cursor.is_none() {
            let c = self.open_cursor(&snap).await?;
            self.cursor = Some(c);
        }
        self.refresh_from(&snap)?;
        let moved = self.next_object_of(&snap, now).await?;
        let snap = self.manifest.snapshot();
        self.refresh_from(&snap)?;
        self.recompute_progress(&snap);
        Ok(moved)
    }

    async fn next_object_of(&mut self, snap: &Catalogue, now: Duration) -> Out<bool> {
        if self.marker_due() {
            self.put_marker(snap.generation()).await?;
            return Ok(true);
        }
        self.vouch_marker(snap.generation()).await?;
        loop {
            let front = self.cursor.as_ref().and_then(|c| c.pending.front());
            let on_disk = |d: &FileDescription| on_disk(&self.local, d);
            if let Some(u) = front
                && ready(&u.record, snap, &self.behind, on_disk)
                && !(u.record.epoch == snap.last_epoch() && u.record.body == Body::Empty)
            {
                let u = u.clone();
                self.upload_record(&u, now).await?;
                return Ok(true);
            }
            let queued = queue(snap, &self.behind, on_disk);
            self.behind
                .keep(|f| queued.iter().any(|e| e.description.file_ref() == f));
            let Some(e) = queued.into_iter().find(|e| !self.behind.tried(e)).cloned() else {
                return self
                    .behind
                    .report()
                    .map_or(Ok(false), |x| Err(Stop::Fail(x)));
            };
            match self.upload_file(&e, lost_in_bucket(snap, &e), now).await {
                Ok(()) => {
                    self.behind.done(e.description.file_ref());
                    return Ok(true);
                }
                Err(Stop::Fail(x)) => self.behind.note(&e, x).map_err(Stop::Fail)?,
                Err(stop) => return Err(stop),
            }
        }
    }

    fn refresh_from(&mut self, snap: &Catalogue) -> Out<()> {
        self.behind.follow(snap);
        let Some(c) = self.cursor.as_mut() else {
            return Ok(());
        };
        if c.scanned >= snap.last_epoch() {
            return Ok(());
        }
        let records = self.manifest.records_after(c.scanned).map_err(port)?;
        for f in take(c, records, snap) {
            self.seen.remove(&f);
        }
        Ok(())
    }

    fn local_size(&mut self, d: &FileDescription) -> u64 {
        let f: FileRef = d.file_ref();
        let Some(sizes) = self.reference.as_mut() else {
            return 0;
        };
        if let Some(n) = sizes.get(&f) {
            return *n;
        }
        let n = size_of(&self.local, d);
        if let Some(n) = n {
            sizes.insert(f, n);
        }
        n.unwrap_or(0)
    }

    pub(super) fn recount_recomputing(&mut self) {
        let snap = self.manifest.snapshot();
        // As the kept queue does: what was read last is counted on a failure.
        let _ = self.refresh_from(&snap);
        self.recompute_queue(&snap);
    }

    fn recompute_queue(&mut self, snap: &Catalogue) {
        let q = queue(snap, &self.behind, |d| on_disk(&self.local, d));
        let q: Vec<FileDescription> = q.iter().map(|e| e.description.clone()).collect();
        if let Some(sizes) = self.reference.as_mut() {
            sizes.retain(|f, _| q.iter().any(|d| d.file_ref() == *f));
        }
        let bytes = q
            .iter()
            .fold(0u64, |acc, d| acc.saturating_add(self.local_size(d)));
        self.progress.queued_files = q.len() as u64;
        self.progress.queued_bytes = bytes;
        self.progress.restore_bytes = record_bytes(snap);
        self.progress.given_up_absent = given_up_absent(snap, &self.behind, &self.local);
        if let Some(c) = self.cursor.as_ref() {
            self.progress.queued_records = c.pending.len() as u64;
        }
    }

    fn recompute_progress(&mut self, snap: &Catalogue) {
        self.recompute_queue(snap);
        if let Some(c) = self.cursor.as_ref() {
            let on_disk = |d: &FileDescription| on_disk(&self.local, d);
            let given_up = |e: &FileEntry| given_up(e, snap, &self.behind, &on_disk);
            self.progress.backed_up_through = backed_up_through(c, snap, given_up);
        }
    }
}
