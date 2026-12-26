//! The files a clean shutdown writes after its last mark sync, while it holds the store's lock (`docs/api.md` Handles
//! and life cycle).

use super::*;

impl Writer {
    pub(super) fn hub_fault(&self) -> Option<LogFault> {
        self.hub.as_ref().and_then(|h| lock(&h.fault).clone())
    }

    /// The registry file, then the cursor files whether or not that was written. A failed registry write is returned, a
    /// failed cursor write is the hub's fault.
    pub(super) fn last_files(&self, w: &LogWriter) -> io::Result<()> {
        let registry = self.last_registry(w);
        if let Some(h) = &self.hub {
            h.close();
            // One hold of the deliverer: a confirmation between the flush and the close would be answered and lost.
            // Quiet, as consumers are woken once the lock is released.
            let flushed = h.run_quiet(|d, c| {
                #[cfg(test)]
                super::pause::at(&self.dir, super::pause::Point::ShutdownCursors);
                let r = d.flush_all(c);
                d.close();
                r
            });
            if let Err(super::deliver::CursorError::File(e)) = flushed {
                h.failed(&e);
            }
        }
        registry
    }

    /// The registry file up to the mark the shutdown synced, from the deliverer's index once it has taken the log up
    /// to that mark.
    fn last_registry(&self, w: &LogWriter) -> io::Result<()> {
        if lock(&self.own_fault).is_some() || self.hub_fault().is_some() {
            return Ok(());
        }
        let _written = lock(&self.registry_written);
        let floor = w.stats().max_series_id;
        let file = self
            .hub
            .as_ref()
            .and_then(|h| h.run(|d, c| d.registry_file(c, floor)));
        let Some(file) = file else {
            return Ok(());
        };
        let wall = self.env.clock.wall().0;
        kvik_log::registry::write(&*self.env.fs, &self.dir, self.store_id, wall, &file).map(|_| ())
    }
}

#[cfg(test)]
mod tests;
