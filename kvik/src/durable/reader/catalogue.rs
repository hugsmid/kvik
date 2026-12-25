//! The round's catalogue, read under the manifest its cut names (design reader-cuts 3.1; RC-4, RC-6).

use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::Ordering;

use kvik_log::reader::LogReader;

use super::{DurableReader, query_error};
use crate::durable::open::released_prefix;
use crate::durable::read::chunks::{Chunks, ChunksError, HeldChunks};
use crate::durable::read::cut::{self, Cut};
use crate::error::QueryError;

/// Times a round takes the manifest again because it moved under the catalogue read, before `CutExpired`.
pub(crate) const SETTLE_TRIES: usize = 3;

impl DurableReader {
    /// The round's cut and the catalogue at its epoch from the same manifest, kept in `held` for the next cut to
    /// extend. An unreadable manifest is the origin unless a prefix may have been released
    /// (Q-4532, Q-7097), then `Corrupt`; the cut taken is released on every error.
    pub(super) fn catalogue(
        &self,
        log: &mut LogReader,
        held: &mut Option<HeldChunks>,
    ) -> Result<(Cut, Arc<Chunks>), Arc<QueryError>> {
        for _ in 0..SETTLE_TRIES {
            let cut = cut::take(log);
            #[cfg(test)]
            if self.log_only.load(Ordering::Relaxed) {
                return Ok((cut, Arc::new(Chunks::origin(cut.epoch))));
            }
            let witness = log.witness();
            let fs = &*self.env.fs;
            let c = match HeldChunks::cut(held, fs, &self.dir, &self.store_id, cut.epoch, &witness)
            {
                Ok(c) => c,
                Err(ChunksError::Unreadable) if !released_prefix(fs, &self.dir, &self.store_id) => {
                    let origin = Arc::new(Chunks::origin(cut.epoch).under(&witness));
                    *held = Some(HeldChunks::of_view(origin.clone()));
                    origin
                }
                Err(ChunksError::Unreadable) => {
                    log.release(cut.id);
                    return Err(Arc::new(QueryError::Corrupt {
                        file: self.dir.join(kvik_log::store::MANIFEST),
                    }));
                }
                Err(ChunksError::Unsettled) => {
                    log.release(cut.id);
                    log.retake_manifest()
                        .map_err(|e| Arc::new(query_error(&self.dir, e)))?;
                    continue;
                }
            };
            return Ok((cut, c));
        }
        Err(Arc::new(QueryError::CutExpired))
    }
}

#[cfg(test)]
impl DurableReader {
    /// One catalogue round on the reader's own log, and the witness the log holds after it.
    pub(crate) fn catalogue_round(
        &self,
        held: &mut Option<HeldChunks>,
    ) -> Result<(Arc<Chunks>, kvik_log::reader::ManifestWitness), Arc<QueryError>> {
        let mut w = self.lock();
        let log = w.log.as_mut().expect("an open log");
        let (cut, c) = self.catalogue(log, held)?;
        log.release(cut.id);
        Ok((c, log.witness()))
    }

    /// The epoch of a cut taken now, and the witness of the manifest it names.
    pub(crate) fn cut_witness(&self) -> (u64, kvik_log::reader::ManifestWitness) {
        let mut w = self.lock();
        let log = w.log.as_mut().expect("an open log");
        let cut = cut::take(log);
        log.release(cut.id);
        (cut.epoch, log.witness())
    }

    /// Takes the manifest as the files now hold it.
    pub(crate) fn retake_manifest(&self) {
        let mut w = self.lock();
        w.log
            .as_mut()
            .expect("an open log")
            .retake_manifest()
            .unwrap();
    }
}
