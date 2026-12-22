//! What makes an uploaded record true of the attached bucket (backup design A1.2 to A1.4): a fresh copy-verified
//! record goes up only once this process has seen its object in this bucket (V-2); the directory and the bucket must
//! describe one history at cursor open (D-1 to D-3); and a marker counts only after a claims read that followed it.

use std::collections::BTreeMap;

use kvik_files::catalogue::Catalogue;
use kvik_files::record::Record;
use kvik_sink_api::{BackupSink, Stored, Verified};

use super::UploadError;
use super::driver::{Out, Stop, Uploader, sink_stop, verify_stop};
use super::mark::Marks;
use super::queue::fresh_deep_copy;
use crate::envelope::Envelope;
use crate::port::ManifestPort;

impl<S: BackupSink, E: Envelope, M: ManifestPort> Uploader<S, E, M> {
    /// V-2: before a fresh `0x27` above the bucket's records at open is put, its object is one this process saw, or
    /// one `stat` reports it with the recorded size and hash. Absent or other content stalls (Q-10414), unless a later
    /// record judged that copy.
    pub(super) async fn vouch_copy(&mut self, r: &Record) -> Out<()> {
        let Some(c) = fresh_deep_copy(r) else {
            return Ok(());
        };
        if r.epoch <= self.top {
            return Ok(());
        }
        let want = Stored::new(c.copy.size, c.copy.sha256);
        let f = c.file.file_ref();
        if self.seen.get(&f) == Some(&want) {
            return Ok(());
        }
        // The record goes up with the later finding that ends its claim; waiting would hold the new upload for good
        // (Q-12778).
        if self.snapshot().bucket_copy_judged_after(f, r.epoch) {
            return Ok(());
        }
        Verified::check(
            &self.sink,
            &self.keys.file(&c.file, c.copy.restatement),
            &want,
        )
        .await
        .map_err(verify_stop)?;
        self.seen.insert(f, want);
        Ok(())
    }

    /// D-1 to D-3 (A1.3), with `top` the highest record epoch the bucket holds and `local` every record of the
    /// manifest. Any of them latches `Diverged` (Q-10411).
    pub(super) async fn check_diverged(
        &mut self,
        snap: &Catalogue,
        marks: &Marks,
        top: u64,
        local: &[Record],
    ) -> Out<()> {
        if top > snap.last_epoch() {
            return self.diverge(top);
        }
        let g = snap.generation();
        let local: BTreeMap<u64, &Record> = local.iter().map(|r| (r.epoch, r)).collect();
        // Q-10611: a manifest holds every epoch from its first, so one it lacks at or above that is another history
        // (a lease moved its appender past it); a rebuilt manifest starts above the bucket's records: not compared.
        let first = local.keys().next().copied();
        let lacks = |e: u64| first.is_some_and(|f| f <= e) && !local.contains_key(&e);
        let marked = marks.marked.epoch;
        if marked > 0 {
            if lacks(marked) {
                return self.diverge(marked);
            }
            if let Some(l) = local.get(&marked)
                && self.fetch_record(g, marked).await?.record != **l
            {
                return self.diverge(marked);
            }
        }
        for u in &marks.found {
            let e = u.record.epoch;
            if lacks(e) || local.get(&e).is_some_and(|l| **l != u.record) {
                return self.diverge(e);
            }
        }
        // Q-10410: a restore puts its claim before it reads its source, so a bucket without it predates the restore.
        // By `stat` alone: a claim put before claims were sealed counts for the store it made (Q-13036).
        if g >= 1
            && self
                .sink
                .stat(&self.keys.claim(g))
                .await
                .map_err(sink_stop)?
                .is_none()
        {
            return self.diverge(0);
        }
        Ok(())
    }

    fn diverge(&mut self, epoch: u64) -> Out<()> {
        self.diverged = Some(epoch);
        Err(Stop::Fail(UploadError::Diverged { epoch }))
    }

    /// A1.4: the latest marker counts once a claims read after its `put` found no higher generation; a claim is
    /// `Superseded` and the figure stays.
    pub(super) async fn vouch_marker(&mut self, g: u32) -> Out<()> {
        let Some(marked) = self
            .cursor
            .as_ref()
            .map(|c| c.marked.epoch)
            .filter(|m| self.vouched < *m)
        else {
            return Ok(());
        };
        self.check_claims(g).await?;
        self.vouched = marked;
        self.progress.marked_through = marked;
        Ok(())
    }
}
