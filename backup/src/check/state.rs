//! What the check keeps between passes.

use kvik_files::desc::{FileDescription, FileRef};

/// A file's place in the sample's order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Key {
    kind: u8,
    generation: u32,
    file_id: u64,
}

impl Key {
    pub(super) fn of(d: &FileDescription) -> Self {
        Self {
            kind: d.kind,
            generation: d.generation,
            file_id: d.file_id,
        }
    }

    pub(super) fn file(&self) -> FileRef {
        FileRef {
            kind: self.kind,
            file_id: self.file_id,
        }
    }
}

/// The schedule and the sample's place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct State {
    /// Wall nanoseconds.
    pub(super) pass_start: i64,
    /// The end of the last complete pass, never before its start.
    pub(super) last_complete: Option<i64>,
    /// Whether this pass has downloaded its object.
    pub(super) sampled: bool,
    /// The file last downloaded.
    pub(super) last: Option<Key>,
}

impl State {
    pub(super) fn begin(before: Option<&State>, wall: i64) -> Self {
        Self {
            pass_start: wall,
            // One not before the new start would show the pass as complete, after a clock set back.
            last_complete: before.and_then(|s| s.last_complete).filter(|t| *t < wall),
            sampled: false,
            last: before.and_then(|s| s.last),
        }
    }

    /// Whether the pass begun at `pass_start` has not ended.
    pub(super) fn running(&self) -> bool {
        self.last_complete.is_none_or(|t| t < self.pass_start)
    }

    pub(super) fn complete(&mut self, wall: i64) {
        self.last_complete = Some(wall.max(self.pass_start));
    }
}
