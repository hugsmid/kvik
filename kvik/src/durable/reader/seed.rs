//! The state a new reader starts from (Q-1003, Q-4401).

use super::*;

impl DurableReader {
    /// The state a new reader starts from (Q-1003): the newest series directory of the mark's generation, written
    /// under its reset stamp, not behind a loss since (`format.md` A.18), with a registry file of that generation,
    /// and the log reader started after the directory's `through`; otherwise the kept log from its start.
    pub(super) fn seed(
        &self,
        log: &mut LogReader,
    ) -> Result<(Latest, Option<LogStamp>), ReaderError> {
        // The mark and the manifest as they are now, not as at the open: a directory written since is judged
        // against a mark at or past its `through` (the query design's section 3.2).
        log.reread()?;
        let st = log.state();
        let lost = lost_entries(log.lost_ranges());
        let fs = &*self.env.fs;
        let id = self.store_id;
        // Q-2900: the marker voids every directory for a reader as for the start.
        let voided = kvik_log::directory::series_voided(fs, &self.dir);
        // The conditions are applied per generation, so a newest file that fails them falls back to the one kept.
        let dir = kvik_log::directory::read_latest(fs, &self.dir, Family::Series, |b| {
            let (f, d) = SeriesDirectory::decode(b, &id)?;
            let valid = f.generation == st.generation
                && d.through.generation == st.generation
                && d.through <= st.durable
                && d.stamp.unwrap_or_default() == st.stamp
                && d.lost != u32::MAX
                && kvik_log::writer::lost_below(&lost, d.through) <= d.lost;
            if valid {
                Ok((f, d))
            } else {
                Err(DerivedError::Invalid("not valid for this reader"))
            }
        })
        .ok()
        .flatten()
        .filter(|_| !voided);
        let file = kvik_log::registry::read_latest_where(fs, &self.dir, &id, |f| {
            f.generation == st.generation && f.through <= st.durable.sequence
        })
        .ok()
        .flatten()
        .map(|(_, f)| f);
        if let (Some((frame, d)), Some(file)) = (dir, file)
            && log.start_after(d.through)?
        {
            let judged = d.judged_at.max(frame.written_at);
            return Ok((Latest::seeded(&file, &d, judged), Some(st.stamp)));
        }
        // From the kept log's start: compacted files hold the entries below it (Q-4401); unreadable over a released
        // prefix is an error, as at the writer's start (Q-4532), and otherwise left to the log.
        let rows = crate::durable::read::chunks::Chunks::try_read(fs, &self.dir, &id, u64::MAX)
            .map_err(|_| (self.dir.clone(), None))
            .and_then(|c| {
                crate::durable::read::chunk_source::entry_rows(fs, &self.dir, id, &c)
                    .map_err(|(path, e)| (path, Some(e)))
            })
            // A reader has no health to name a skipped file in, so a damaged one stays an error (Q-7750).
            .and_then(|(rows, skipped)| match skipped.into_iter().next() {
                None => Ok(rows),
                Some(((generation, file_id), _, e)) => Err((
                    crate::durable::compact::final_path(&self.dir, generation, file_id),
                    Some(kvik_chunk::file::FileError::Io(std::io::Error::other(e))),
                )),
            });
        let rows = match rows {
            Ok(rows) => rows,
            Err((path, e)) if crate::durable::open::released_prefix(fs, &self.dir, &id) => {
                if let Some(error) = e
                    .as_ref()
                    .and_then(crate::durable::read::chunk_source::log_refusal)
                {
                    return Err(ReaderError::Unsupported { path, error });
                }
                let why = e.map_or("the manifest could not be read".to_string(), |e| {
                    e.to_string()
                });
                return Err(ReaderError::Io {
                    path,
                    source: std::io::Error::other(format!(
                        "a compacted file could not be read over a released prefix: {why}"
                    )),
                });
            }
            Err(_) => Vec::new(),
        };
        Ok((Latest::below(rows), None))
    }
}
