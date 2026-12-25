//! The attach checks (Q-162, Q-283, Q-341): no other store's files, the key against the bucket's `STORE`, then the
//! probe a full restore makes (format A.17 Probe), then the claims above the catalogue's generation (Q-265). The
//! reads come first; the probe objects stay (the engine never deletes).

use kvik_sink_api::{BackupSink, SinkError};

use super::Refused;
use super::driver::{Stop, Uploader};
use crate::envelope::{Envelope, EnvelopeError};
use crate::keys::Keys;
use crate::port::ManifestPort;
use crate::restore::{RestoreError, probe};
use crate::upload::UploadError;

fn refusal(e: RestoreError) -> Refused {
    match e {
        RestoreError::Refused(r) => r,
        RestoreError::Sink(e) => Refused::Sink(e),
        e => Refused::Sink(SinkError::Failed {
            reason: e.to_string(),
        }),
    }
}

impl<S: BackupSink, E: Envelope, M: ManifestPort> Uploader<S, E, M> {
    pub(super) async fn probe_bucket(
        &mut self,
        random: &mut (dyn FnMut() -> u64 + Send),
    ) -> Result<(), Refused> {
        self.other_store().await?;
        self.store_key().await?;
        probe::probe(&self.sink, &self.envelope, &self.keys, random)
            .await
            .map_err(refusal)?;
        let g = self.snapshot().generation();
        match self.check_claims(g).await {
            Ok(()) => Ok(()),
            Err(Stop::Fail(UploadError::Superseded { by })) => Err(Refused::Superseded { by }),
            Err(Stop::Fail(UploadError::ForeignClaim { generation, .. })) => {
                Err(Refused::ForeignClaim { generation })
            }
            Err(Stop::Retry(e)) => Err(Refused::Sink(e)),
            Err(Stop::Fail(e)) => Err(Refused::Sink(SinkError::Failed {
                reason: e.to_string(),
            })),
        }
    }

    /// Lists the bucket around this store's keys: any key under another store id refuses it (spec §8
    /// Generations). A listing that lags can miss a key; this check is best effort.
    async fn other_store(&mut self) -> Result<(), Refused> {
        let own = self.keys.store_id();
        let root = self.keys.store();
        let root = root.strip_suffix("STORE").unwrap_or(&root);
        // Above every key of this store and below every key of a store with a higher id.
        let past_own = format!("{}0", root.trim_end_matches('/'));
        let mut after: Option<String> = None;
        loop {
            let page = self.sink.list("", after.as_deref()).await?;
            let mut jump = false;
            for k in &page.keys {
                match Keys::store_id_of(k) {
                    Some(id) if id != own => return Err(Refused::OtherStore { store_id: id }),
                    Some(_) => {
                        jump = true;
                        break;
                    }
                    None => {}
                }
            }
            if jump && after.as_deref() < Some(past_own.as_str()) {
                after = Some(past_own.clone());
                continue;
            }
            match page.keys.last() {
                Some(last) if page.more => after = Some(last.clone()),
                _ => return Ok(()),
            }
        }
    }

    /// A copy-verified or restore record implies `STORE` was verified in the bucket first, so with `STORE` absent
    /// the manifest's copies cannot be trusted.
    fn nothing_recorded(&self) -> Result<(), Refused> {
        let snap = self.snapshot();
        if snap.has_backup() {
            return Err(Refused::BackupMissing);
        }
        Ok(())
    }

    /// The bucket's `STORE`, if any, must open under this key.
    async fn store_key(&mut self) -> Result<(), Refused> {
        let key = self.keys.store();
        let header = match self
            .sink
            .get(&key, Some(0..self.envelope.header_len()))
            .await
        {
            Ok(h) => h,
            Err(SinkError::NotFound { .. }) => return self.nothing_recorded(),
            Err(e) => return Err(Refused::Sink(e)),
        };
        match self.envelope.check_header(&header) {
            Ok(()) => Ok(()),
            Err(EnvelopeError::WrongKey) => Err(Refused::WrongKey),
            Err(e) => Err(Refused::Sink(SinkError::Failed {
                reason: format!("{key}: {e}"),
            })),
        }
    }
}
