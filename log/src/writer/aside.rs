//! Keeping a file found under a segment's sealed name (`format.md` A.4 Sealing, A.12, Q-13691): it is moved to a name
//! the log ignores, never replaced.

use std::io;
use std::path::Path;

use super::maint::{SealError, fault};
use super::recovery::StartReport;
use super::{Fault, FaultOp, Halt};
use crate::batch::SegmentIdentity;
use crate::fs::{Fs, OpenMode, aside_name};
use crate::name::SegmentName;

/// Names tried for one file. A segment is sealed once, so more than a few are never taken.
const NAMES: u32 = 1 << 16;

/// Whether nothing has the name `path`, as opposed to a file that does not open.
pub(super) fn is_gone(fs: &dyn Fs, path: &Path) -> bool {
    fs.open(path, OpenMode::Read)
        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
}

/// Moves the file at `sealed` to its first free [`aside_name`] and syncs the directory, so that no power loss keeps
/// the seal's rename and undoes this one. A file that cannot be moved blocks the seal; one gone by itself does not.
/// The name it has now.
pub(super) fn keep_aside(
    fs: &dyn Fs,
    log_dir: &Path,
    sealed: &Path,
    halt: &Halt,
) -> Result<Option<String>, SealError> {
    let name = sealed
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut moved: io::Result<()> = Err(io::ErrorKind::AlreadyExists.into());
    let mut to = String::new();
    for n in 0..NAMES {
        if halt.is_set() {
            return Err(SealError::Halted);
        }
        to = aside_name(&name, n);
        moved = fs.rename_new(sealed, &log_dir.join(&to));
        if !matches!(&moved, Err(e) if e.kind() == io::ErrorKind::AlreadyExists) {
            break;
        }
    }
    // A move that took effect and then failed its flush leaves the name free too (A.13).
    if let Err(e) = moved
        && !is_gone(fs, sealed)
    {
        return Err(SealError::Blocked(e.kind()));
    }
    if halt.is_set() {
        return Err(SealError::Halted);
    }
    fs.sync_dir(log_dir)
        .map_err(|e| SealError::Fault(fault(FaultOp::Sync, log_dir, &e)))?;
    Ok((!is_gone(fs, &log_dir.join(&to))).then_some(to))
}

/// Removes the unused unsealed segment `id` at `path`, the stray under its sealed name moved aside first: with the
/// `.open` gone nothing would tell that file from a misnamed segment, which refuses every start (Q-13691). `false`:
/// it cannot be moved, and both files stay for the next start.
pub(super) fn remove_unused(
    fs: &dyn Fs,
    path: &Path,
    id: &SegmentIdentity,
    report: &mut StartReport,
    halt: &Halt,
) -> Result<bool, Fault> {
    let is_it = |n: &SegmentName| (n.generation, n.file_id) == (id.generation, id.file_id);
    if let Some(i) = report.strays.iter().position(is_it) {
        let log_dir = path.parent().unwrap_or(Path::new(""));
        match keep_aside(
            fs,
            log_dir,
            &log_dir.join(report.strays[i].to_string()),
            halt,
        ) {
            Ok(kept) => {
                report.strays.remove(i);
                report.aside.extend(kept);
            }
            Err(SealError::Fault(f)) => return Err(f),
            Err(SealError::Blocked(_) | SealError::Halted) => return Ok(false),
        }
    }
    fs.remove_file(path)
        .map_err(|e| fault(FaultOp::Write, path, &e))?;
    report.deleted.push(id.file_id);
    Ok(true)
}
