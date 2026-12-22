//! A file recorded lost whose copy answers after all (Q-12876): the swap on its retired name, the record that lists
//! it again, and the closing record of outcome 1 (`spec.md` §8 Self-repair, `format.md` A.14 and A.18).

use kvik_files::catalogue::RestoredLoss;
use kvik_files::record::{OUTCOME_RESTORED, Publish};

use super::super::loss::stage::Held;
use super::super::manifest::DriveError;
use super::super::repair::driver::{RepairDriver, close_with};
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

/// Lists `desc` again, its copy in place, then clears finding `epoch` by outcome 5 and lets the file serve; the
/// epoch of the last record. In this order a start between the two still finds the finding its kept file names.
pub(super) fn list_again(
    m: &mut StoreManifest,
    latch: &Latch,
    desc: &FileDescription,
    epoch: u64,
    wall: i64,
) -> Result<u64, DriveError> {
    m.append(relist(desc), wall)?;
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
    desc: &FileDescription,
    epoch: u64,
    (swapped, clean): (bool, bool),
    wall: i64,
) -> io::Result<()> {
    let open = m.appender().catalogue().restorable(desc.file_ref()) == Some(epoch);
    if !(swapped && clean && open) || relist_check(m, desc, wall).is_err() {
        return Ok(());
    }
    list_again(m, latch, desc, epoch, wall)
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

impl Writer {
    /// Closes as restored in full every open loss of files that are all listed again, from the records alone, so a
    /// torn closing record is given again and one over a later loss is not (Q-249); under `Manual` too. Returns how
    /// many records were written.
    pub(crate) fn close_restored_losses(&self) -> usize {
        if self.writable().is_err() || !lock(&self.acks).any_restored() {
            return 0;
        }
        let Some(mut d) = self
            .manifest
            .as_ref()
            .and_then(|m| m.slot.clone())
            .and_then(|s| s.wait().ok())
        else {
            return 0;
        };
        let wall = self.env.clock.wall().0;
        let mut n = 0;
        for w in whole(d.appender().catalogue().restored_losses()) {
            let range = (w.first, w.last);
            let count = Some(w.positions);
            match close_with(&mut d, &w.identities, range, OUTCOME_RESTORED, count, wall) {
                Ok(k) => n += k,
                Err(_) => break,
            }
            self.driver.forget_all(&w.identities);
        }
        n
    }
}

impl Shared {
    /// Whether a copy of `f`, one [`copyable`] gives, is awaited: this run has not handed it back and the bucket
    /// answered the last try (Q-12877).
    fn answers(&self, f: FileRef) -> bool {
        let s = self.lock();
        let t = s.files.get(&f);
        s.source.is_some() && t.is_some_and(|t| t.answered && t.out.is_none())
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

impl RepairDriver {
    /// What this process knows of `l` beside its records, `lost` being the files still lost under it.
    pub(crate) fn knows(&self, l: &LossReport, lost: &[StillLost]) -> Held {
        let (guarded, done) = self.held(l);
        Held {
            guarded,
            done,
            copying: lost.iter().any(|f| f.copyable && self.copy.answers(f.file)),
            judged: self.copy.judged(lost.iter().map(|f| f.file)),
        }
    }
}
