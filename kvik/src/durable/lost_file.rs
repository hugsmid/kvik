//! Recording a damaged compacted file as lost: one driver step, W0 to W4 and W7 (corruption-ack design 2 and 4).

use std::collections::BTreeSet;
use std::io;

use kvik_files::catalogue::{Catalogue, Loss};
use kvik_files::corruption::Corruption;
use kvik_files::damage::Damaged;
use kvik_files::desc::{FileDescription, FileRef, kind};
use kvik_files::lost::{Refused, lost_range_check_with};
use kvik_files::quarantine::{CopyTried, Quarantine, Reason};
use kvik_files::record::{Acknowledgement, Body, OUTCOME_READS_CLEAN, Publish};
use kvik_log::manifest::{LossCause, LostRange, RecordPosition};
use kvik_log::store::LOG_DIR;

use super::acks::identities;
use super::compact::publish::final_path;
use super::compact::run::DATA_DIR;
use super::derived::lost::left::Left;
use super::derived::lost::{Judged as JudgedFold, LostSeries};
use super::manifest::{DriveError, StoreManifest};
use super::read::chunk_source::times_in;
use super::read::chunks::Chunks;
use super::release::DeviceReadBack;
use super::tree::Relisted;
use super::*;
use crate::lost::{
    Abandoned, CompactedFile, LostRefusal, RecordLost, RecordLostError, RecordedLoss,
};

/// Bytes one read-back piece reads; the call reads the whole file inside its step.
const PIECE: usize = 1 << 20;

const TAKEN_AS_DAMAGED: &str = "unreadable, taken as damaged by the operator";

/// What the device read-back found.
enum Found {
    Matched,
    Mismatch,
    Unreadable(String),
}

/// What the call may do once the checks before the listing pass.
struct Judged {
    desc: FileDescription,
    /// The read-back failed and the operator took that as damage: no mark or W1 before the listing passes (S5).
    held_back: bool,
}

impl Writer {
    /// Records `call.file` lost, or refuses; one driver step under the job's lock and the manifest slot (M-1).
    pub(crate) fn record_file_lost(
        &self,
        call: RecordLost,
    ) -> Result<RecordedLoss, RecordLostError> {
        self.writable().map_err(|e| e.write(&self.dir))?;
        // Outlives the fold's hold, which a call keeps after it gives the manifest slot back.
        let _one = self.made.fold.losing();
        let (report, abandoned) = self.lost_step(
            call.file,
            Some(call.accept_unreadable),
            call.abandon_sources,
        )?;
        Ok(RecordedLoss {
            report: report.expect("the call reports"),
            abandoned,
        })
    }

    /// The refusal the call would return now, before its read-back, or what it would abandon; writes nothing.
    pub(crate) fn lost_check(
        &self,
        file: CompactedFile,
        abandon_sources: bool,
    ) -> Result<Abandoned, LostRefusal> {
        match self.lost_step(file, None, abandon_sources) {
            Ok((_, a)) => Ok(a),
            Err(RecordLostError::Write(_)) => Ok(Abandoned::default()),
            Err(RecordLostError::Refused(r)) => Err(r),
        }
    }

    /// `accept` is `None` for the check, which stops before the read-back and writes nothing.
    fn lost_step(
        &self,
        file: CompactedFile,
        accept: Option<bool>,
        abandon: bool,
    ) -> Result<(Option<LossReport>, Abandoned), RecordLostError> {
        let none = Abandoned::default;
        let unwritable = |why: &str| Error::ReadOnly(why.to_string()).write(&self.dir);
        let slot = self
            .manifest
            .as_ref()
            .and_then(|m| m.slot.clone())
            .ok_or_else(|| unwritable("the manifest cannot take records in this process"))?;
        let job = self.job_task.as_ref().map(|j| lock(j));
        let mut d = slot.wait().map_err(|_| Error::Closed.write(&self.dir))?;
        let f = FileRef {
            kind: kind::COMPACTED,
            file_id: file.file_id,
        };
        let c = d.appender().catalogue();
        let entry = c.file(f);
        if entry.is_some_and(|e| e.description.generation != file.generation) {
            return Err(LostRefusal::NotCompacted.into());
        }
        if c.is_lost_file(f) && entry.is_some_and(|e| !e.is_live()) {
            let ids = naming(c, f);
            drop(d);
            return self.report_of(&ids).map(|r| (Some(r), none()));
        }
        // Q-11303: a file not known as damaged is read back first; the check, which reads nothing, takes it as damaged.
        let known = accept.is_none() || Damaged::of(self.marks(c), c).contains(&f);
        if known && !c.is_lost_file(f) && entry.is_some_and(|e| e.is_live()) {
            self.may_be_lost(c, f)?;
        }
        let held = self.manifest.as_ref().is_some_and(|m| m.hold.is_some()) || d.appender().holds();
        if held {
            return Err(LostRefusal::ManifestHeld.into());
        }
        if c.is_lost_file(f) {
            if accept.is_none() {
                return Ok((None, none()));
            }
            retire(&mut d, f, self.env.clock.wall().0).map_err(|_| self.append_failed())?;
            self.latch.mark_lost((file.generation, f.file_id));
            let ids = naming(d.appender().catalogue(), f);
            drop(d);
            return self.report_of(&ids).map(|r| (Some(r), none()));
        }
        let Some(desc) = entry
            .filter(|e| e.is_live() && e.description.kind == kind::COMPACTED)
            .map(|e| e.description.clone())
        else {
            return Err(LostRefusal::NotCompacted.into());
        };
        let spans = spans(&desc);
        if !spans && job.as_ref().is_some_and(|j| j.holds(c, f)) {
            return Err(LostRefusal::JobHolds.into());
        }
        let judged = match accept {
            Some(accept) => self.read_back(&mut d, desc, accept, spans)?,
            None if spans => return Err(LostRefusal::RangeUnsupported.into()),
            None => Judged {
                desc,
                held_back: false,
            },
        };
        let (local, on_disk) = self.listing(&d, desc_generation(&judged.desc))?;
        let c = d.appender().catalogue();
        let marks = self.marks(c);
        let (first, last) = judged.desc.range.expect("judged");
        let abandoned = abandons(c, f, marks, (first, last), (&local, &on_disk), abandon)?;
        if accept.is_none() {
            return Ok((None, abandoned));
        }
        let wall = self.env.clock.wall().0;
        if judged.held_back {
            self.mark_and_quarantine(&mut d, &judged.desc, TAKEN_AS_DAMAGED)?;
        }
        let positions = d.appender().catalogue().layout(f).map_or(0, |l| {
            l.positions
                .iter()
                .filter(|(g, _)| *g == first.0)
                .map(|(_, n)| *n)
                .sum()
        });
        let (identity, extends) = identity_of(d.appender().catalogue(), f, (first, last));
        let lost = LostRange {
            identity,
            first,
            last,
            file_id: f.file_id,
            offset: 0,
            length: self.file_len(&judged.desc),
            cause: LossCause::Corruption,
            boot_id: self.env.boot.current().unwrap_or_default(),
            id_floor: 0,
            time_before: None,
            time_after: None,
            extends,
            stamp: None,
            positions: Some(positions),
        };
        let fold = self.append_loss(&mut d, &judged.desc, lost, wall)?;
        let retired = retire(&mut d, f, wall);
        if retired.is_ok() {
            self.latch.mark_lost((judged.desc.generation, f.file_id));
        }
        let c = d.appender().catalogue();
        let ids = naming(c, f);
        let left = Chunks::of(c, c.last_epoch());
        drop(d);
        drop(job);
        if let Ok(chunks) = left {
            self.times_left(fold, chunks);
        } else {
            // Its bounds stand, and the next directory does not wait for the report.
            drop(fold);
        }
        retired.map_err(|_| self.append_failed())?;
        self.report_of(&ids).map(|r| (Some(r), abandoned))
    }

    /// Gives the series of `fold` the times of the facts left in `chunks` and the kept log, then lets the next series
    /// directory be written. Without the manifest slot and the job's lock, as it may read much.
    fn times_left(&self, mut fold: JudgedFold<'_>, chunks: Chunks) {
        let split = chunks.files().iter().any(|f| f.layout.name_range.is_some());
        let names = split.then(|| {
            let d = lock(&self.decider);
            let judged = d.registry.iter().filter(|x| fold.holds(x.def.id));
            judged.map(|x| (x.def.id, x.def.name.clone())).collect()
        });
        fold.times_left(&Left {
            env: &self.env,
            dir: &self.dir,
            store_id: self.store_id,
            latch: &self.latch,
            chunks,
            names: names.unwrap_or_default(),
        });
    }

    /// W2, and the series directory's fold judged without the file before the loss counts in one (`format.md` A.18,
    /// Q-13718). Before the retire, whose failure leaves the loss recorded.
    fn append_loss(
        &self,
        d: &mut StoreManifest,
        desc: &FileDescription,
        lost: LostRange,
        wall: i64,
    ) -> Result<JudgedFold<'_>, RecordLostError> {
        let series = self.series_lost(d.appender().catalogue(), desc);
        let held = self.made.fold.hold();
        let first = lost.first;
        let recorded = |l: &Loss| {
            let (a, z) = l.extent();
            a <= first && first <= z
        };
        // Every loss the fold counts is a record of the catalogue's manifest.
        let covered = d.appender().catalogue().losses().any(recorded);
        if covered && kvik_log::directory::mark_series_void(&*self.env.fs, &self.dir).is_err() {
            held.unrecorded();
            return Err(self.append_failed());
        }
        if d.append(Body::LostRange(lost.clone()), wall).is_err() {
            if covered {
                // The record may be there all the same.
                self.made.fold.give_up();
            }
            return Err(self.append_failed());
        }
        self.latch.push_recorded(lost.clone());
        Ok(held.judge(&series, &lost))
    }

    /// The series the file may have held: those of its index, else those whose names its layout does not leave out.
    fn series_lost(&self, c: &Catalogue, desc: &FileDescription) -> LostSeries {
        let key = (desc.generation, desc.file_id);
        if let Some(s) = times_in(&*self.env.fs, &self.dir, self.store_id, key, |_| true) {
            return LostSeries::These(s.into_keys().collect());
        }
        let names = Relisted::of(c, desc.file_ref(), 0);
        // Not waited for under the manifest slot; without the names every series is judged.
        let out = self.decider.try_lock().map(|d| {
            let all = d.registry.iter();
            all.filter(|x| !names.holds(&x.def.name))
                .map(|x| x.def.id)
                .collect()
        });
        LostSeries::Not(out.unwrap_or_default())
    }

    /// Refuses `Backup` while a copy of the live file `f` may still come: asked before a known damaged file is read and
    /// again after every read-back that goes on, so that no first call records a loss beside a good copy (Q-11303).
    fn may_be_lost(&self, c: &Catalogue, f: FileRef) -> Result<(), RecordLostError> {
        if self.copy.refuses_loss(c, f, self.mono()) {
            return Err(LostRefusal::Backup.into());
        }
        Ok(())
    }

    /// W0's read-back and what follows from it: the mark and W1 after a mismatch, W7 after a match (design 2).
    fn read_back(
        &self,
        d: &mut StoreManifest,
        desc: FileDescription,
        accept: bool,
        spans: bool,
    ) -> Result<Judged, RecordLostError> {
        let f = desc.file_ref();
        let found = self.device_read_back(&desc);
        if spans {
            if matches!(found, Found::Matched) {
                self.clear(d, f)?;
            }
            return Err(LostRefusal::RangeUnsupported.into());
        }
        match found {
            // Its name may not outlast a power loss, so its finding stays for the next start (Q-11116).
            Found::Matched if self.copy.unsynced(f) => {
                Err(LostRefusal::ReadsClean { cleared: false }.into())
            }
            Found::Matched => {
                let cleared = self.clear(d, f)?;
                Err(LostRefusal::ReadsClean { cleared }.into())
            }
            Found::Unreadable(error) if !accept => Err(LostRefusal::Unreadable { error }.into()),
            Found::Unreadable(_) => {
                if let Err(refused) = self.may_be_lost(d.appender().catalogue(), f) {
                    // Marked, the file is fetched from its copy.
                    self.mark_and_quarantine(d, &desc, TAKEN_AS_DAMAGED)?;
                    return Err(refused);
                }
                Ok(Judged {
                    desc,
                    held_back: true,
                })
            }
            Found::Mismatch => {
                self.mark_and_quarantine(d, &desc, "the device read-back did not match its hash")?;
                self.may_be_lost(d.appender().catalogue(), f)?;
                Ok(Judged {
                    desc,
                    held_back: false,
                })
            }
        }
    }

    fn device_read_back(&self, desc: &FileDescription) -> Found {
        let path = final_path(&self.dir, desc.generation, desc.file_id);
        let run = || -> io::Result<bool> {
            let mut rb =
                DeviceReadBack::start(&*self.env.fs, &path, desc.hash, self.env.clock.wall().0)?;
            loop {
                if let Some(r) = rb.step(PIECE)? {
                    return Ok(r.matched);
                }
            }
        };
        match run() {
            Ok(true) => Found::Matched,
            Ok(false) => Found::Mismatch,
            Err(e) => Found::Unreadable(e.to_string()),
        }
    }

    /// Drops the mark of a file that read back clean and writes W7 if an uncleared reason 1 finding
    /// names it.
    fn clear(&self, d: &mut StoreManifest, f: FileRef) -> Result<bool, RecordLostError> {
        let epoch = d.appender().catalogue().hot_finding(f);
        let cleared = if let Some(epoch) = epoch {
            let body = Body::Acknowledgement(Acknowledgement {
                losses: Vec::new(),
                rebuild: None,
                outcome: Some(OUTCOME_READS_CLEAN),
                restored: None,
                seen: vec![Corruption::File { file: f, epoch }],
                restated: None,
            });
            d.append(body, self.env.clock.wall().0)
                .map_err(|_| self.append_failed())?;
            true
        } else {
            false
        };
        let g = d
            .appender()
            .catalogue()
            .file(f)
            .map_or(0, |e| e.description.generation);
        self.latch.unmark_damaged((g, f.file_id));
        Ok(cleared)
    }

    /// The latch mark, then W1 unless an uncleared and unseen reason 1 record names the file (O-1).
    fn mark_and_quarantine(
        &self,
        d: &mut StoreManifest,
        desc: &FileDescription,
        why: &str,
    ) -> Result<(), RecordLostError> {
        let f = desc.file_ref();
        let c = d.appender().catalogue();
        let key = (desc.generation, desc.file_id);
        if c.damaged_on_hot(f) {
            self.latch.mark_known(key, why.to_string());
        } else {
            self.latch.mark_damaged(key, why.to_string());
        }
        let unseen = c
            .hot_finding(f)
            .is_some_and(|epoch| !c.seen().contains(&Corruption::File { file: f, epoch }));
        if !unseen {
            let q = Quarantine {
                file: desc.clone(),
                reason: Reason::DamagedOnHot,
                copy_tried: CopyTried::None,
            };
            d.append(q.to_body(), self.env.clock.wall().0)
                .map_err(|_| self.append_failed())?;
        }
        Ok(())
    }

    /// The local sealed segments of generation `g` and the retired compacted files in `data/`, each directory
    /// synced before it is listed so that only durable unlinks count (A-12, Q-7081).
    fn listing(
        &self,
        m: &StoreManifest,
        g: u32,
    ) -> Result<(BTreeSet<FileRef>, BTreeSet<FileRef>), RecordLostError> {
        let fs = &*self.env.fs;
        let failed = |e: io::Error| LostRefusal::ListingFailed {
            error: e.to_string(),
        };
        fs.sync_dir(&self.dir.join(LOG_DIR)).map_err(failed)?;
        fs.sync_dir(&self.dir.join(DATA_DIR)).map_err(failed)?;
        Ok(listed(
            fs,
            &self.dir,
            self.store_id,
            m.appender().catalogue(),
            g,
        )?)
    }

    fn file_len(&self, d: &FileDescription) -> u64 {
        let path = final_path(&self.dir, d.generation, d.file_id);
        self.env
            .fs
            .open(&path, kvik_log::fs::OpenMode::Read)
            .and_then(|f| f.len())
            .unwrap_or(0)
    }

    pub(super) fn marks(&self, c: &Catalogue) -> Vec<FileRef> {
        marks(&self.latch, c)
    }

    fn append_failed(&self) -> RecordLostError {
        Error::SyncFailed.write(&self.dir).into()
    }

    /// The loss report the records give for a file named under `ids` (W4: the watch catches up from the manifest
    /// first): a loss of several files gives one `file_id` only, and may be reported under a lower identity, unrecorded
    /// where an unrecorded one made it longer (Q-200).
    fn report_of(&self, ids: &BTreeSet<Position>) -> Result<LossReport, RecordLostError> {
        self.losses()
            .into_iter()
            .find(|l| identities(l).any(|i| ids.contains(&i)))
            .ok_or_else(|| self.append_failed())
    }
}

/// The identities of the losses that name `f`.
fn naming(c: &Catalogue, f: FileRef) -> BTreeSet<Position> {
    c.losses()
        .filter(|l| l.files.iter().any(|x| x.file == f))
        .map(|l| Position::new(l.identity().0, l.identity().1))
        .collect()
}

/// The identity a lost range of `f` over `first..=last` takes, and whether a loss has it already (`docs/spec.md` §3
/// Order of a start, step 4; Q-13109). A file lost again keeps its own: a copy is swapped in only while every loss
/// naming it holds it lost.
pub(super) fn identity_of(
    c: &Catalogue,
    f: FileRef,
    (first, last): (RecordPosition, RecordPosition),
) -> (RecordPosition, bool) {
    let own = naming(c, f).first().map(|p| (p.generation, p.sequence));
    let meets = |l: &&Loss| {
        let (a, z) = l.extent();
        a <= last && first <= z
    };
    own.or_else(|| c.losses().filter(meets).map(Loss::identity).min())
        .map_or((first, false), |i| (i, true))
}

/// The files `c` knows that this run marked damaged.
pub(super) fn marks(latch: &Latch, c: &Catalogue) -> Vec<FileRef> {
    latch
        .damaged()
        .into_iter()
        .map(|((_, file_id), _)| FileRef {
            kind: kind::COMPACTED,
            file_id,
        })
        .filter(|f| c.file(*f).is_some())
        .collect()
}

fn desc_generation(d: &FileDescription) -> u32 {
    d.range.map_or(d.generation, |r| r.0.0)
}

/// The sealed log segments of `g` and the retired compacted files still named in the data directory, unsynced.
fn listed(
    fs: &dyn kvik_log::fs::Fs,
    dir: &std::path::Path,
    store_id: [u8; 16],
    c: &Catalogue,
    g: u32,
) -> Result<(BTreeSet<FileRef>, BTreeSet<FileRef>), LostRefusal> {
    let failed = |e: io::Error| LostRefusal::ListingFailed {
        error: e.to_string(),
    };
    let local = super::release_executor::local_sealed(fs, dir, store_id, c, g)
        .map_err(failed)?
        .into_iter()
        .map(|file_id| FileRef {
            kind: kind::LOG_SEGMENT,
            file_id,
        })
        .collect();
    let names: BTreeSet<_> = fs
        .read_dir(&dir.join(DATA_DIR))
        .map_err(failed)?
        .into_iter()
        .map(|e| e.name)
        .collect();
    Ok((local, retired_named(c, dir, &names)))
}

type Range = (RecordPosition, RecordPosition);

/// What recording `f` over `range` would abandon, or the refusal; `marked` joins the files with a local finding.
fn abandons(
    c: &Catalogue,
    f: FileRef,
    marked: Vec<FileRef>,
    (first, last): Range,
    (local, on_disk): (&BTreeSet<FileRef>, &BTreeSet<FileRef>),
    abandon: bool,
) -> Result<Abandoned, LostRefusal> {
    let damaged = Damaged::local(marked.into_iter().chain([f]), c);
    match lost_range_check_with(c, first, last, local, &damaged, on_disk, abandon) {
        Ok(p) => Ok(Abandoned {
            segments: p.segments.iter().map(|s| s.file_id).collect(),
            kept_inputs: p.inputs.iter().map(|s| s.file_id).collect(),
        }),
        Err(Refused::Empty) => Err(LostRefusal::RangeUnsupported),
        Err(Refused::NotDamaged) => Err(LostRefusal::NotCompacted),
        Err(Refused::LogHolds(h)) => Err(LostRefusal::LogHolds { file_id: h.file_id }),
        Err(Refused::FileHolds(h)) => Err(LostRefusal::FileHolds { file_id: h.file_id }),
        Err(Refused::InputsHeld(h)) => Err(LostRefusal::InputsHeld { file_id: h.file_id }),
    }
}

/// [`Writer::lost_check`] read-only from a catalogue, as a reader judges: it lists without syncing and cannot
/// see the chunk job, the writer's hold or its start's damage marks (Q-7598, Q-9510): it can refuse `FileHolds`
/// where the writer passes, never the reverse.
pub(crate) fn check_read_only(
    fs: &dyn kvik_log::fs::Fs,
    dir: &std::path::Path,
    store_id: [u8; 16],
    c: &Catalogue,
    desc: &FileDescription,
    abandon: bool,
) -> Result<Abandoned, LostRefusal> {
    let range = desc.range.ok_or(LostRefusal::RangeUnsupported)?;
    let (local, on_disk) = listed(fs, dir, store_id, c, desc_generation(desc))?;
    abandons(
        c,
        desc.file_ref(),
        Vec::new(),
        range,
        (&local, &on_disk),
        abandon,
    )
}

/// Retired compacted files whose final name `names` lists.
fn retired_named(
    c: &Catalogue,
    dir: &std::path::Path,
    names: &BTreeSet<String>,
) -> BTreeSet<FileRef> {
    c.files()
        .filter(|e| e.description.kind == kind::COMPACTED && e.retired.is_some())
        .filter(|e| {
            final_path(dir, e.description.generation, e.description.file_id)
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| names.contains(n))
        })
        .map(|e| e.description.file_ref())
        .collect()
}

/// W3: one record retiring `f`, publishing nothing.
fn retire(m: &mut StoreManifest, f: FileRef, written_at: i64) -> Result<(), DriveError> {
    let Some(d) = m
        .appender()
        .catalogue()
        .file(f)
        .filter(|e| e.is_live())
        .map(|e| e.description.clone())
    else {
        return Ok(());
    };
    let body = Body::Publish(Publish {
        retired: vec![d],
        ..Publish::default()
    });
    m.append(body, written_at).map(|_| ())
}

/// The roll-forward (design 4, W2): every live file a file-scoped loss names is retired, before anything plans.
pub(crate) fn roll_forward(m: &mut StoreManifest, written_at: i64) -> Result<(), DriveError> {
    let c = m.appender().catalogue();
    let live: Vec<FileRef> = c
        .lost_files()
        .map(|l| l.file)
        .filter(|f| c.file(*f).is_some_and(|e| e.is_live()))
        .collect();
    for f in live {
        retire(m, f, written_at)?;
    }
    Ok(())
}

/// Whether one count cannot name the file's positions: no range, or a range spanning generations (section 3.1).
pub(crate) fn spans(desc: &FileDescription) -> bool {
    #[cfg(test)]
    if SPANS.get() {
        return true;
    }
    desc.range.is_none_or(|(a, b)| a.0 != b.0)
}

#[cfg(test)]
thread_local! {
    /// Takes every file as spanning: a real one needs a restore between runs, which no store rig builds (F-3).
    pub(crate) static SPANS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
