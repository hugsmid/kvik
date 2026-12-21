//! A torn log tail built from a real batch, so that no crash point depends on how the store's threads interleave.

use std::path::Path;

use kvik_log::fs::{FaultOp, MemFs};
use kvik_log::store::LOG_DIR;

/// The kills a test covers: batches written whole first, then the fifths of the next batch that reach the file; at
/// five the batch is complete and only the mark does not cover it.
pub(super) const KILLS: [(usize, usize); 5] = [(0, 1), (1, 2), (3, 3), (6, 4), (10, 5)];

/// The store as a kill inside the log write that `emit` causes leaves it, with `fifths` of the batch written.
/// `emit` returns once its batch is synced.
pub(super) fn killed_in_log_write(
    fs: &MemFs,
    dir: &Path,
    fifths: usize,
    emit: impl FnOnce(),
) -> MemFs {
    let killed = fs.snapshot();
    fs.clear_ops();
    emit();
    let log = dir.join(LOG_DIR);
    let batch = fs
        .ops()
        .into_iter()
        .find(|o| {
            o.op == FaultOp::Write
                && o.path.starts_with(&log)
                && o.path.extension().is_some_and(|e| e == "open")
        })
        .expect("a log write");
    let at = usize::try_from(batch.offset).unwrap();
    let len = usize::try_from(batch.len).unwrap() * fifths / 5;
    let bytes = fs.read(&batch.path).unwrap();
    killed.poke(&batch.path, at, &bytes[at..at + len]);
    killed
}
