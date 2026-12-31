//! The state a new reader starts from (Q-1003, Q-4401).

use kvik_log::directory::CheckedRead;
use kvik_log::directory::cadence::READER_ALLOWANCE;
use kvik_log::reader::ReaderState as LogState;

use super::*;
use crate::durable::read::chunk_source::EntryRow;
use crate::durable::read::chunks::{Chunks, ChunksError};
use crate::durable::reader::catalogue::SETTLE_TRIES;

/// A version refusal is passed over as before: the kept log alone suffices (A.16, A.18).
fn checked<T: Default>(r: Result<T, CheckedRead>) -> Result<T, ReaderError> {
    match r {
        Ok(v) => Ok(v),
        Err(CheckedRead::Unsettled) => Err(ReaderError::Unsettled),
        Err(CheckedRead::Denied { path, source }) => Err(ReaderError::Io { path, source }),
        Err(CheckedRead::Format(_)) => Ok(T::default()),
    }
}

/// What a failed round asks of the next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Ended {
    /// Nothing: a first round may settle in another try.
    Open,
    /// The answer is final.
    Final,
    /// The mark is of another generation than the reader's: it takes the restored store.
    OtherGeneration,
}

impl DurableReader {
    pub(super) fn round(
        &self,
        mut current: Option<Arc<View>>,
        quick: bool,
    ) -> Result<Arc<View>, Arc<QueryError>> {
        let mut tries = 0;
        loop {
            let first = self.lock().latest.is_none();
            let ended = Cell::new(Ended::Open);
            let r = self.round_once(current.clone(), quick, &ended);
            let Err(e) = r.as_ref() else {
                self.note_missing(None);
                return r;
            };
            if ended.get() == Ended::OtherGeneration {
                self.adopt()?;
                current = None;
                tries += 1;
                if tries >= SETTLE_TRIES {
                    return r;
                }
                continue;
            }
            let terminal = ended.get() == Ended::Final;
            // RC-17's answer after its one reseed is final; RC-11 settles only what has not seeded again.
            if first && terminal {
                self.unlatch();
            }
            if !first || terminal {
                return r;
            }
            // RC-10: a first round that published no view latches nothing; RC-11: within SETTLE_TRIES.
            self.unlatch();
            tries += 1;
            if !matches!(**e, QueryError::CutExpired) || tries >= SETTLE_TRIES {
                return r;
            }
        }
    }

    fn unlatch(&self) {
        let mut w = self.lock();
        w.latest = None;
        w.seed_stamp = None;
        w.lost_ranges = Default::default();
        if let Some(f) = w.facts.take() {
            let _ = f.log.close();
        }
        if let Some(log) = w.log.as_mut() {
            log.restart();
        }
        self.seeded.store(false, Ordering::Relaxed);
    }

    /// The state a new reader starts from (Q-1003): the newest series directory of the mark's generation, written
    /// under its reset stamp, not behind a loss since (`format.md` A.18), with a registry file of that generation,
    /// and the log reader started after the directory's `through`; otherwise the kept log from its start.
    pub(super) fn seed(
        &self,
        log: &mut LogReader,
    ) -> Result<(Latest, Option<LogStamp>), ReaderError> {
        // The mark and the manifest as they are now, not as at the open: a directory written since is judged
        // against a mark at or past its `through` (the query design's section 3.2).
        #[cfg(test)]
        self.seeds.fetch_add(1, Ordering::Relaxed);
        log.reread()?;
        let st = log.state();
        let lost = kvik_log::writer::lost_entries(log.lost_ranges());
        let fs = &*self.env.fs;
        let id = self.store_id;
        // Q-2900: the marker voids every directory for a reader as for the start. Each file is a checked read,
        // the marker read before and after the directory (reader-cuts design 3.6).
        let voided = checked(kvik_log::directory::series_voided_checked(fs, &self.dir))?;
        // The conditions are applied per generation, so a newest file that fails them falls back to the one kept.
        let dir = checked(kvik_log::directory::read_latest_checked(
            fs,
            &self.dir,
            Family::Series,
            |b| {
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
            },
        ))?;
        if checked(kvik_log::directory::series_voided_checked(fs, &self.dir))? != voided {
            return Err(ReaderError::Unsettled);
        }
        let dir = dir.filter(|(_, d)| {
            !voided && crate::durable::seed::registry_file_whole(d.through.generation)
        });
        let file = checked(kvik_log::registry::read_latest_checked(
            fs,
            &self.dir,
            &id,
            |f| f.generation == st.generation && f.through <= st.durable.sequence,
        ))?
        .map(|(_, f)| f);
        if !log.mark_holds(&st)? {
            return Err(ReaderError::Unsettled);
        }
        if let (Some((frame, d)), Some(file)) = (dir, file)
            && log.start_after(d.through)?
        {
            self.within_allowance(log, Some(d.through))?;
            let judged = d.judged_at.max(frame.written_at);
            return Ok((Latest::seeded(&file, &d, judged), Some(st.stamp)));
        }
        // From the kept log's start: compacted files hold the entries below it (Q-4401).
        self.within_allowance(log, None)?;
        let rows = self.compacted_entries(log, &st)?;
        Ok((Latest::below(rows), None))
    }

    /// The registry entries of the compacted files (Q-4401), none above the durable position of `st` (B-8).
    fn compacted_entries(
        &self,
        log: &LogReader,
        st: &LogState,
    ) -> Result<Vec<EntryRow>, ReaderError> {
        let fs = &*self.env.fs;
        let id = self.store_id;
        // Under the manifest the log reader holds (B-8): a file written since is met by the next round.
        let witness = log.witness();
        let rows = match Chunks::at_cut(fs, &self.dir, &id, u64::MAX, &witness) {
            Err(ChunksError::Unsettled) => return Err(ReaderError::Unsettled),
            c => c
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
                }),
        };
        // Unreadable over a released prefix is an error, as at the writer's start (Q-4532); otherwise left to the log.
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
        // The mark is read again after the compacted entries (Q-7860).
        if !log.mark_holds(st)? {
            return Err(ReaderError::Unsettled);
        }
        Ok(at_or_below(rows, st.durable))
    }

    /// Gives the fact index of a broken state the registry entries below the kept log, once per index (Q-13289); one
    /// whose mark moved meanwhile is dropped, to be read whole again at the next round.
    pub(super) fn complete_index(
        &self,
        facts: &mut Option<FactsReader>,
        st: &LogState,
    ) -> Result<(), ReaderError> {
        let Some(f) = facts.as_mut().filter(|f| !f.index.took_below()) else {
            return Ok(());
        };
        match self.compacted_entries(&f.log, st) {
            Ok(rows) => {
                f.index.restore_below(rows);
            }
            Err(ReaderError::Unsettled) => {
                if let Some(f) = facts.take() {
                    let _ = f.log.close();
                }
            }
            Err(e) => return Err(e),
        }
        Ok(())
    }

    /// The registry of a new index after [`Self::complete_index`] against the log's state as `change` leaves it; `None`
    /// if the index was dropped.
    #[cfg(test)]
    pub(crate) fn completed_index(
        &self,
        change: impl FnOnce(&mut LogState),
    ) -> Option<crate::durable::registry::Registry> {
        let mut log = self.second_reader().unwrap();
        log.reread().unwrap();
        let mut st = log.state();
        change(&mut st);
        let index = Index::default();
        let mut facts = Some(FactsReader { log, index });
        self.complete_index(&mut facts, &st).unwrap();
        facts.map(|f| {
            let _ = f.log.close();
            f.index.registry().clone()
        })
    }

    /// `Uncovered` when the sealed segments the seed would read pass [`READER_ALLOWANCE`], or the longest sealed segment where that is longer, and the reader does not scan
    /// (`format.md` A.18, Q-8302).
    fn within_allowance(
        &self,
        log: &LogReader,
        through: Option<LogPos>,
    ) -> Result<(), ReaderError> {
        if self.limits.scan {
            return Ok(());
        }
        let bytes = log.sealed_bytes_ahead()?;
        // At least one sealed segment, so that a healthy writer whose `log.segment_size` passes the allowance does
        // not trip it with each seal (Q-11321); the longest sealed segment stands for that size. It takes a listing of
        // the log, so only once the allowance is passed.
        if bytes > READER_ALLOWANCE && bytes > log.longest_sealed()? {
            return Err(ReaderError::Uncovered { through, bytes });
        }
        Ok(())
    }
}

fn at_or_below(rows: Vec<EntryRow>, durable: LogPos) -> Vec<EntryRow> {
    rows.into_iter().filter(|(p, ..)| *p <= durable).collect()
}

#[cfg(test)]
mod tests {
    use kvik_log::entries::Entry;

    use super::*;

    fn pos(sequence: u64) -> LogPos {
        LogPos {
            generation: 1,
            sequence,
        }
    }

    /// Q-12810.
    #[test]
    fn a_seed_from_compacted_files_lists_the_possible_loss_of_a_recovery_entry_they_hold() {
        let r = kvik_log::entries::Recovery {
            after: 1,
            tail_bytes: 180,
            stamp: None,
            boot_id: [1; 16],
            mark_state: kvik_log::entries::MarkState::Readable,
            id_floor: 0,
            readable_commits: 1,
            consumers: Vec::new(),
        };
        let losses = Latest::below(vec![(pos(2), 0, Entry::Recovery(r))]).losses(&[]);
        assert_eq!(losses.len(), 1);
        assert_eq!(losses[0].kind, crate::health::LossKind::PossibleLoss);
    }

    #[test]
    fn a_seed_holds_no_entry_above_its_durable_position() {
        let rows = (1..=5)
            .map(|k| {
                (
                    pos(k),
                    0,
                    Entry::Alias {
                        id: k as u32,
                        name: "a".into(),
                    },
                )
            })
            .collect();
        let kept: Vec<u64> = at_or_below(rows, pos(3))
            .iter()
            .map(|(p, ..)| p.sequence)
            .collect();
        assert_eq!(kept, [1, 2, 3]);
    }
}
