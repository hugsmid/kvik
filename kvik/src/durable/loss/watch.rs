//! The loss watch (Q-927): a log reader of the writer's process that moves only when `losses` or `health` asks,
//! reading everything written since the previous ask and the newest batch it had read, and keeping no facts.

use std::path::Path;
use std::sync::Arc;

use kvik_log::entries::Entry;
use kvik_log::fs::Fs;
use kvik_log::manifest::LostRange;
use kvik_log::reader::{LogReader, ReaderError};
use kvik_log::writer::Position as LogPos;

use super::{Finder, Latch};
use crate::durable::read::chunks::Chunks;
use crate::health::LossReport;

/// Items a catch-up takes from the log at a time.
pub(crate) const PART: usize = 1 << 16;

/// See the module documentation.
#[derive(Debug)]
pub(crate) struct Watch {
    /// `None` after a shutdown.
    reader: Option<LogReader>,
    finder: Finder,
    /// The manifest's lost ranges as last read, kept when the reader is given up.
    recorded: Vec<LostRange>,
    part: usize,
    /// The catalogue view at the manifest its reader holds, kept while that manifest is unchanged.
    view: Option<Arc<Chunks>>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        // Deletes the lease; a reader that cannot is a lease left to expire.
        if let Some(r) = self.reader.take() {
            let _ = r.close();
        }
    }
}

impl Watch {
    /// The watch of a reader that has read the log so far, every event of it through `finder`.
    pub(crate) fn from_start(reader: LogReader, finder: Finder) -> Self {
        Watch::with_part(reader, finder, PART)
    }

    /// Takes the recovery entries compacted files hold below the log this watch reads (Q-12810).
    pub(crate) fn restore_below<'a>(
        &mut self,
        entries: impl Iterator<Item = &'a (LogPos, i64, Entry)>,
    ) {
        self.finder
            .seed_recoveries(entries.filter_map(|(p, _, e)| match e {
                Entry::Recovery(r) => Some((*p, r.clone())),
                _ => None,
            }));
    }

    /// A watch that takes `part` items at a time.
    pub(crate) fn with_part(reader: LogReader, finder: Finder, part: usize) -> Self {
        Watch {
            recorded: reader.lost_ranges().to_vec(),
            reader: Some(reader),
            finder,
            part,
            view: None,
        }
    }

    /// Reads what was written since the last call, one part at a time, noting the losses found in `latch`. Keeps no
    /// segment bytes afterwards, failed or not. After a shutdown, reads nothing.
    pub(crate) fn catch_up(&mut self, latch: &Latch) -> Result<(), ReaderError> {
        let Some(reader) = self.reader.as_mut() else {
            return Ok(());
        };
        let r = read(
            reader,
            &mut self.finder,
            &mut self.recorded,
            self.part,
            latch,
        );
        reader.release_bytes();
        r
    }

    /// Gives up the reader, deleting its lease; the reports stay as last read.
    pub(crate) fn close(&mut self) {
        if let Some(r) = self.reader.take() {
            let _ = r.close();
        }
    }

    /// Q-11333: continues with `reader` started past sealed segment `file_id` of `generation`, which is missing and
    /// lies wholly at or below C(g); `false`, keeping the reader it has, when `reader` cannot start there.
    pub(crate) fn pass_over(
        &mut self,
        mut reader: LogReader,
        generation: u32,
        file_id: u64,
    ) -> Result<bool, ReaderError> {
        let started = match self.reader {
            Some(_) => reader.start_past(generation, file_id),
            None => Ok(None),
        };
        if !matches!(started, Ok(Some(_))) {
            let _ = reader.close();
            return started.map(|_| false);
        }
        if let Some(old) = self.reader.replace(reader) {
            let _ = old.close();
        }
        Ok(true)
    }

    /// The catalogue view at the manifest its reader holds, read again only when that manifest changed; `None` after
    /// a shutdown or when it cannot be read.
    pub(crate) fn chunks(
        &mut self,
        fs: &dyn Fs,
        dir: &Path,
        store_id: &[u8; 16],
    ) -> Option<Arc<Chunks>> {
        let witness = self.reader.as_ref()?.witness();
        if let Some(c) = self.view.as_ref().filter(|c| c.witness() == Some(&witness)) {
            return Some(c.clone());
        }
        let c = Arc::new(Chunks::at_cut(fs, dir, store_id, u64::MAX, &witness).ok()?);
        self.view = Some(c.clone());
        Some(c)
    }

    /// The files' loss reports as of the last catch-up, with the losses this watch found.
    pub(crate) fn reports(&self) -> Vec<LossReport> {
        self.finder.losses(&self.recorded)
    }

    /// The manifest's lost ranges as last read.
    pub(crate) fn recorded(&self) -> &[LostRange] {
        &self.recorded
    }

    /// Bytes its reader keeps between catch-ups.
    #[cfg(test)]
    pub(crate) fn kept_bytes(&self) -> usize {
        self.reader.as_ref().map_or(0, LogReader::kept_bytes)
    }
}

fn read(
    reader: &mut LogReader,
    finder: &mut Finder,
    recorded: &mut Vec<LostRange>,
    part: usize,
    latch: &Latch,
) -> Result<(), ReaderError> {
    loop {
        let (u, more) = reader.refresh_some(part)?;
        recorded.clear();
        recorded.extend_from_slice(reader.lost_ranges());
        finder.follow(latch);
        let found = finder.apply(&u.events, u.state.durable);
        if !found.is_empty() {
            latch.note(&found);
        }
        if !more {
            return Ok(());
        }
    }
}
