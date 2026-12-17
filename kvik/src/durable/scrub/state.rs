//! `SCRUB`, the check's state file in the store directory (repair design 2.2 State).

use std::io;
use std::path::Path;

use kvik_log::fs::{Fs, OpenMode};

use super::Key;

/// The file's name in the store directory.
pub(crate) const FILE: &str = "SCRUB";
const TMP: &str = "SCRUB.tmp";
const MAGIC: [u8; 8] = *b"KVSCRUB\0";
const VERSION: u16 = 1;
/// The encoded length with no pending finding.
pub(crate) const LEN: usize = 8 + 2 + 8 + 8 + 8 + 13 + 8 + 1 + 4;
/// Pending findings a state holds at most (Q-10386); the cursor stops on a finding past them.
pub(crate) const PENDING_CAP: usize = 64;
const KEY: usize = 13;
const MAX: usize = LEN + PENDING_CAP * KEY;
const NONE: i64 = i64::MIN;

/// What a start needs to resume a pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct State {
    /// Wall nanoseconds.
    pub(crate) pass_start: i64,
    /// The pass's bytes, `T`.
    pub(crate) total: u64,
    /// Bytes of the files before `next`.
    pub(crate) done: u64,
    /// The first file not yet read; [`Key::END`] once the pass is through.
    pub(crate) next: Key,
    /// The end of the last complete pass, wall nanoseconds.
    pub(crate) last_complete: Option<i64>,
    /// Findings no quarantine record names yet, read again first at a start (Q-10386).
    pub(crate) pending: Vec<Key>,
}

fn put_key(b: &mut Vec<u8>, k: Key) {
    b.push(k.kind);
    b.extend_from_slice(&k.generation.to_le_bytes());
    b.extend_from_slice(&k.file_id.to_le_bytes());
}

fn key_at(b: &[u8], o: usize) -> Key {
    Key {
        kind: b[o],
        generation: u32::from_le_bytes(b[o + 1..o + 5].try_into().expect("4")),
        file_id: u64::from_le_bytes(b[o + 5..o + 13].try_into().expect("8")),
    }
}

impl State {
    pub(crate) fn encode(&self) -> Vec<u8> {
        let pending = &self.pending[..self.pending.len().min(PENDING_CAP)];
        let mut b = Vec::with_capacity(LEN + pending.len() * KEY);
        b.extend_from_slice(&MAGIC);
        b.extend_from_slice(&VERSION.to_le_bytes());
        b.extend_from_slice(&self.pass_start.to_le_bytes());
        b.extend_from_slice(&self.total.to_le_bytes());
        b.extend_from_slice(&self.done.to_le_bytes());
        put_key(&mut b, self.next);
        b.extend_from_slice(&self.last_complete.unwrap_or(NONE).to_le_bytes());
        b.push(u8::try_from(pending.len()).expect("capped"));
        for &k in pending {
            put_key(&mut b, k);
        }
        b.extend_from_slice(&kvik_log::crc::crc32c(&b).to_le_bytes());
        b
    }

    /// `None` for a torn, short, foreign or unknown-version file: a new pass begins.
    pub(crate) fn decode(b: &[u8]) -> Option<State> {
        if b.len() < LEN || b[..8] != MAGIC {
            return None;
        }
        let (body, crc) = b.split_at(b.len() - 4);
        if kvik_log::crc::crc32c(body).to_le_bytes() != crc {
            return None;
        }
        if u16::from_le_bytes([b[8], b[9]]) != VERSION {
            return None;
        }
        let n = usize::from(b[55]);
        if n > PENDING_CAP || b.len() != LEN + n * KEY {
            return None;
        }
        let u64_at = |o: usize| u64::from_le_bytes(b[o..o + 8].try_into().expect("8"));
        let last = u64_at(47).cast_signed();
        Some(State {
            pass_start: u64_at(10).cast_signed(),
            total: u64_at(18),
            done: u64_at(26),
            next: key_at(b, 34),
            last_complete: (last != NONE).then_some(last),
            pending: (0..n).map(|i| key_at(b, 56 + i * KEY)).collect(),
        })
    }
}

/// The stored state; `None` when the file is missing or unreadable as a state.
pub(crate) fn read(fs: &dyn Fs, dir: &Path) -> Option<State> {
    let f = fs.open(&dir.join(FILE), OpenMode::Read).ok()?;
    let len = usize::try_from(f.len().ok()?).ok()?;
    if !(LEN..=MAX).contains(&len) {
        return None;
    }
    let mut b = vec![0u8; len];
    (f.read_at(&mut b, 0).ok()? == len).then_some(())?;
    State::decode(&b)
}

/// Writes a temporary file, syncs it, renames it over `SCRUB` and syncs the directory.
pub(crate) fn write(fs: &dyn Fs, dir: &Path, s: &State) -> io::Result<()> {
    let tmp = dir.join(TMP);
    match fs.remove_file(&tmp) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let f = fs.open(&tmp, OpenMode::CreateNew)?;
    f.write_at(&s.encode(), 0)?;
    f.sync_all()?;
    drop(f);
    fs.rename(&tmp, &dir.join(FILE))?;
    fs.sync_dir(dir)
}
