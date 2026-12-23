//! The upload queue as it was before it was kept from step to step (Q-12793): everything worked out from a snapshot
//! of the whole catalogue at every step. The tests hold the kept queue against it.

use std::collections::BTreeMap;
use std::time::Duration;

use kvik_files::catalogue::{Catalogue, FileEntry};
use kvik_files::desc::{FileDescription, FileRef, kind};
use kvik_files::record::{Body, Record};
use kvik_sink_api::BackupSink;

use super::driver::{Cursor, Out, Uploader, port, size_of, take};
use super::queue::{copied, names, uploaded};
use crate::envelope::Envelope;
use crate::port::ManifestPort;

/// Whether every live file `r` names that has a local path is verified in deep.
pub(super) fn ready(r: &Record, snap: &Catalogue) -> bool {
    names(r)
        .into_iter()
        .filter(|f| uploaded(*f))
        .all(|f| snap.file(f).is_none_or(|e| !e.is_live() || copied(e)))
}

/// The upload queue: live files with a local path not verified in deep; log segments first, as the only copy of new
/// facts and what a restore reads, then by ascending position (Q-280; backup-81d 3.6).
pub(super) fn queue(snap: &Catalogue) -> Vec<&FileEntry> {
    let mut q: Vec<&FileEntry> = snap
        .live()
        .filter(|e| uploaded(e.description.file_ref()) && !copied(e))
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
/// copy-verified records are both uploaded.
pub(super) fn backed_up_through(c: &Cursor, snap: &Catalogue) -> Option<(u32, u64)> {
    let mut segs: Vec<&FileEntry> = snap
        .live()
        .filter(|e| e.description.kind == kind::LOG_SEGMENT)
        .collect();
    segs.sort_by_key(|e| (e.description.range.map(|r| r.0), e.description.file_ref()));
    let mut through = None;
    for e in segs {
        let up = |epoch: Option<u64>| epoch.is_some_and(|x| x <= c.uploaded);
        let listed = e.published.is_none_or(|p| p <= c.uploaded);
        if !(listed && up(c.copied_at.get(&e.description.file_ref()).copied())) {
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
            self.recompute_progress(&snap);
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
        let front = self.cursor.as_ref().and_then(|c| c.pending.front());
        if let Some(u) = front
            && ready(&u.record, snap)
            && !(u.record.epoch == snap.last_epoch() && u.record.body == Body::Empty)
        {
            let u = u.clone();
            self.upload_record(&u, now).await?;
            return Ok(true);
        }
        let Some(e) = queue(snap).first().map(|e| (*e).clone()) else {
            return Ok(false);
        };
        self.upload_file(&e, now).await?;
        Ok(true)
    }

    fn refresh_from(&mut self, snap: &Catalogue) -> Out<()> {
        let Some(c) = self.cursor.as_mut() else {
            return Ok(());
        };
        if c.scanned >= snap.last_epoch() {
            return Ok(());
        }
        let records = self.manifest.records_after(c.scanned).map_err(port)?;
        take(c, records, snap);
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

    fn recompute_progress(&mut self, snap: &Catalogue) {
        let q: Vec<FileDescription> = queue(snap).iter().map(|e| e.description.clone()).collect();
        if let Some(sizes) = self.reference.as_mut() {
            sizes.retain(|f, _| q.iter().any(|d| d.file_ref() == *f));
        }
        let bytes = q
            .iter()
            .fold(0u64, |acc, d| acc.saturating_add(self.local_size(d)));
        self.progress.queued_files = q.len() as u64;
        self.progress.queued_bytes = bytes;
        let Some(c) = self.cursor.as_ref() else {
            return;
        };
        self.progress.queued_records = c.pending.len() as u64;
        self.progress.backed_up_through = backed_up_through(c, snap);
    }
}
