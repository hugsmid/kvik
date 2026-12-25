//! Keeping a file found under a segment's sealed name (`format.md` A.4 Sealing, A.12, Q-13691): it is moved to a name
//! the log ignores, never replaced.

use std::io;
use std::path::Path;

use super::maint::{SealError, fault};
use super::{FaultOp, Halt};
use crate::fs::{Fs, OpenMode, aside_name};

/// Names tried for one file. A segment is sealed once, so more than a few are never taken.
const NAMES: u32 = 1 << 16;

/// Whether nothing has the name `path`, as opposed to a file that does not open.
pub(super) fn is_gone(fs: &dyn Fs, path: &Path) -> bool {
    fs.open(path, OpenMode::Read)
        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
}

/// Moves the file at `sealed` to its first free [`aside_name`] and syncs the directory, so that no power loss keeps
/// the seal's rename and undoes this one. A file that cannot be moved blocks the seal; one gone by itself does not.
pub(super) fn keep_aside(
    fs: &dyn Fs,
    log_dir: &Path,
    sealed: &Path,
    halt: &Halt,
) -> Result<(), SealError> {
    let name = sealed
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut moved: io::Result<()> = Err(io::ErrorKind::AlreadyExists.into());
    for n in 0..NAMES {
        if halt.is_set() {
            return Err(SealError::Halted);
        }
        moved = fs.rename_new(sealed, &log_dir.join(aside_name(&name, n)));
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
        .map_err(|e| SealError::Fault(fault(FaultOp::Sync, log_dir, &e)))
}
