//! A file recorded lost whose copy answers after all (Q-12876): the swap on its retired name, the record that lists
//! it again, and the closing record of outcome 1 (`spec.md` §8 Self-repair, `format.md` A.14 and A.18).

use kvik_chunk::file::{FileError, Identity, ReadAt};
use kvik_files::catalogue::RestoredLoss;
use kvik_files::record::{OUTCOME_RESTORED, Publish};

use super::super::loss::Newest;
use super::super::loss::stage::Held;
use super::super::loss::{Reports, StepError};
use super::super::manifest::{Busy, DriveError, Driver};
use super::super::read::chunk_source::{newest_of, source_at};
use super::super::repair::driver::close_with;
use super::super::tree::{Dirty, Relisted};
use super::*;
use crate::health::LossReport;

/// The publish record that lists the retired `desc` again.
fn relist(desc: &FileDescription) -> Body {
    Body::Publish(Publish {
        published: vec![desc.clone()],
        ..Publish::default()
    })
}

/// Whether the catalogue would take `desc` listed again now; asked before the swap changes anything on disk.
pub(super) fn relist_check(
    m: &StoreManifest,
    desc: &FileDescription,
    wall: i64,
) -> Result<(), DriveError> {
    m.check_append(relist(desc), wall)
}

/// What is made from the rows of files and was made without those of a lost one (Q-12881).
#[derive(Clone, Debug)]
pub(crate) struct MadeWithout {
    pub(crate) fs: Arc<dyn Fs>,
    pub(crate) dir: std::path::PathBuf,
    pub(crate) store_id: [u8; 16],
    pub(crate) fold: Arc<super::super::derived::SeriesFold>,
    pub(crate) dirty: Arc<Dirty>,
}

impl MadeWithout {
    /// No series directory is written from here on, nor is one on disk trusted. The fold first: a directory made from
    /// it before is then covered by the marker, and none is made after the marker is removed with those it covers.
    pub(super) fn void_directories(&self) -> io::Result<Voided<'_>> {
        self.fold.give_up();
        kvik_log::directory::mark_series_void(&*self.fs, &self.dir)?;
        Ok(Voided(self))
    }

    /// The greatest `t` of each series of file `desc`, whose clean copy is `src`: what the running duplicate check is
    /// told before the file is listed again (Q-13257).
    pub(super) fn newest(
        &self,
        desc: &FileDescription,
        src: impl ReadAt,
    ) -> Result<Newest, FileError> {
        let id = Identity {
            store_id: self.store_id,
            generation: desc.generation,
            file_id: desc.file_id,
        };
        newest_of(src, &id)
    }
}

/// The series directories are void: a file may be listed again.
pub(super) struct Voided<'a>(&'a MadeWithout);

/// Lists `desc` again, its copy in place and `newest` its series, then clears finding `epoch` by outcome 5 and lets the
/// file serve; the epoch of the last record. In this order a start between the two still finds the finding its kept
/// file names. The duplicate check is told before the record and after it, written or not ([`Latch::take_claims`]).
pub(super) fn list_again(
    m: &mut StoreManifest,
    latch: &Latch,
    voided: &Voided<'_>,
    (desc, newest): (&FileDescription, Arc<Newest>),
    epoch: u64,
    wall: i64,
) -> Result<u64, DriveError> {
    latch.claim(newest);
    #[cfg(test)]
    super::super::pause::at(&voided.0.dir, super::super::pause::Point::Relisting);
    let listed = m.append(relist(desc), wall);
    #[cfg(test)]
    super::super::pause::at(&voided.0.dir, super::super::pause::Point::Relisted);
    latch.claims_settled();
    let listed = listed?;
    let owed = Relisted::of(m.appender().catalogue(), desc.file_ref(), listed);
    voided.0.dirty.relist([owed]);
    let e = m.append(clearing(desc.file_ref(), epoch, OUTCOME_FROM_COPY), wall)?;
    latch.mark_back((desc.generation, desc.file_id));
    Ok(e)
}

/// The start's roll-forward of a retired file still lost, whose kept file names finding `epoch`: a clean `N` that is
/// not the kept file is the copy of a swap that stopped before its records. One that is the kept file stays a
/// candidate, since outcome 4 would name the finding seen and close the loss; a closed loss stays closed (Q-246).
pub(super) fn roll_forward(
    m: &mut StoreManifest,
    latch: &Latch,
    made: &MadeWithout,
    desc: &FileDescription,
    epoch: u64,
    (swapped, clean): (bool, bool),
    wall: i64,
) -> io::Result<()> {
    let open = m.appender().catalogue().restorable(desc.file_ref()) == Some(epoch);
    if !(swapped && clean && open) || relist_check(m, desc, wall).is_err() {
        return Ok(());
    }
    // Its index unread or the directories not voided, the file stays a candidate: its copy is asked for again.
    let n = final_path(&made.dir, desc.generation, desc.file_id);
    let Ok(newest) = source_at(&*made.fs, &n).and_then(|src| made.newest(desc, src)) else {
        return Ok(());
    };
    let Ok(voided) = made.void_directories() else {
        return Ok(());
    };
    list_again(m, latch, &voided, (desc, Arc::new(newest)), epoch, wall)
        .map(|_| ())
        .map_err(io::Error::other)
}

/// Losses reported as one: their identities, the range they cover and the positions restored.
struct Whole {
    identities: Vec<Position>,
    first: Position,
    last: Position,
    positions: u64,
}

/// `restored` as the reports fold it: ranges that meet are one loss (Q-1102).
fn whole(mut restored: Vec<RestoredLoss>) -> Vec<Whole> {
    let at = |(g, s): (u32, u64)| Position::new(g, s);
    restored.sort_by_key(|r| (r.first, r.identity));
    let mut out: Vec<Whole> = Vec::with_capacity(restored.len());
    for r in restored {
        match out.last_mut().filter(|w| at(r.first) <= w.last) {
            Some(w) => {
                w.identities.push(at(r.identity));
                w.last = w.last.max(at(r.last));
                w.positions = w.positions.saturating_add(r.positions);
            }
            None => out.push(Whole {
                identities: vec![at(r.identity)],
                first: at(r.first),
                last: at(r.last),
                positions: r.positions,
            }),
        }
    }
    out
}

impl Reports {
    /// What this process knows of `l` beside its records, `lost` being the files still lost under it.
    pub(crate) fn knows(&self, l: &LossReport, lost: &[StillLost]) -> Held {
        let (guarded, done) = self.driver.held(l);
        Held {
            guarded,
            done,
            copying: lost.iter().any(|f| f.copyable && self.copy.answers(f.file)),
            judged: self.copy.judged(lost.iter().map(|f| f.file)),
        }
    }

    /// Closes as restored in full every open loss of files that are all listed again, from the records alone, so a
    /// torn closing record is given again and one over a later loss is not (Q-249); under `Manual` too. Returns how
    /// many records were written.
    pub(crate) fn close_restored(
        &self,
        hold: impl Fn() -> Result<Driver, Busy>,
    ) -> Result<usize, StepError> {
        if !lock(&self.acks).any_restored() {
            return Ok(0);
        }
        let mut d = hold().map_err(StepError::Busy)?;
        let wall = self.env.clock.wall().0;
        let mut n = 0;
        for w in whole(d.appender().catalogue().restored_losses()) {
            let range = (w.first, w.last);
            let count = Some(w.positions);
            n += close_with(&mut d, &w.identities, range, OUTCOME_RESTORED, count, wall)
                .map_err(StepError::Refused)?;
            self.driver.forget_all(&w.identities);
        }
        Ok(n)
    }
}

impl Shared {
    /// Whether a copy of `f`, one [`copyable`] gives, is awaited: this run has not handed it back and the bucket
    /// answered the last try (Q-12877).
    fn answers(&self, f: FileRef) -> bool {
        let s = self.lock();
        let t = s.files.get(&f);
        s.source.is_some() && t.is_some_and(|t| t.answered == Some(true) && t.out.is_none())
    }

    /// When this run last judged the copy of one of `files` lost in the bucket.
    fn judged(&self, files: impl Iterator<Item = FileRef>) -> Option<i64> {
        let s = self.lock();
        files.filter_map(|f| s.files.get(&f)?.judged).max()
    }
}

/// A file still lost under a loss, and whether a copy of it may be swapped in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StillLost {
    file: FileRef,
    copyable: bool,
}

impl StillLost {
    pub(crate) fn of(c: &Catalogue, file: FileRef) -> Self {
        Self {
            file,
            copyable: copyable(c, file).is_some(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restored_losses_that_share_only_an_end_position_are_closed_as_one() {
        let r = |identity, first, last, positions| RestoredLoss {
            identity: (0, identity),
            first: (0, first),
            last: (0, last),
            positions,
        };
        let folded = |v: Vec<RestoredLoss>| -> Vec<_> {
            let at = |p: Position| p.sequence;
            whole(v)
                .into_iter()
                .map(|w| {
                    let ids: Vec<_> = w.identities.into_iter().map(at).collect();
                    (ids, at(w.first), at(w.last), w.positions)
                })
                .collect()
        };
        let apart = r(20, 11, 15, 5);
        assert_eq!(
            folded(vec![r(5, 5, 9, 4), r(1, 1, 5, 3), apart]),
            [(vec![1, 5], 1, 9, 7), (vec![20], 11, 15, 5)],
            "Q-1102: ranges that meet are one loss"
        );
    }
}
