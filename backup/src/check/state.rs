//! `BUCKET-CHECK`, what the check keeps between passes and across restarts (`format.md` A.12; Q-12779).

use std::io;

use kvik_log::crc::crc32c;
use kvik_log::fs::OpenMode;

use crate::LocalStore;

use kvik_files::desc::{FileDescription, FileRef};

/// The file's name in the store directory.
const FILE: &str = "BUCKET-CHECK";
const TMP: &str = "BUCKET-CHECK.tmp";
const MAGIC: [u8; 8] = *b"KVBCHECK";
const VERSION: u16 = 1;
const LEN: usize = 8 + 2 + 8 + 8 + 1 + 13 + 4;
/// `last_complete` before the first complete pass.
const NONE: i64 = i64::MIN;
/// The last sampled file before the first sample; kind 0 names no file.
const NO_KEY: Key = Key {
    kind: 0,
    generation: 0,
    file_id: 0,
};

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
    /// Whether this pass has downloaded its object and recorded what it found.
    pub(super) sampled: bool,
    /// The file last downloaded.
    pub(super) last: Option<Key>,
}

impl State {
    fn encode(&self) -> [u8; LEN] {
        let last = self.last.unwrap_or(NO_KEY);
        let mut b = Vec::with_capacity(LEN);
        b.extend_from_slice(&MAGIC);
        b.extend_from_slice(&VERSION.to_le_bytes());
        b.extend_from_slice(&self.pass_start.to_le_bytes());
        b.extend_from_slice(&self.last_complete.unwrap_or(NONE).to_le_bytes());
        b.push(u8::from(self.sampled));
        b.push(last.kind);
        b.extend_from_slice(&last.generation.to_le_bytes());
        b.extend_from_slice(&last.file_id.to_le_bytes());
        b.extend_from_slice(&crc32c(&b).to_le_bytes());
        b.try_into().expect("the fields make LEN")
    }

    /// `None` for a torn, foreign or unknown-version file: a new pass begins.
    fn decode(b: &[u8; LEN]) -> Option<Self> {
        let (body, crc) = b.split_at(LEN - 4);
        let version = u16::from_le_bytes([b[8], b[9]]);
        if b[..8] != MAGIC || crc32c(body).to_le_bytes() != crc || version != VERSION {
            return None;
        }
        let i64_at = |o: usize| i64::from_le_bytes(b[o..o + 8].try_into().expect("8"));
        let sampled = match b[26] {
            0 => false,
            1 => true,
            _ => return None,
        };
        let last = Key {
            kind: b[27],
            generation: u32::from_le_bytes(b[28..32].try_into().expect("4")),
            file_id: u64::from_le_bytes(b[32..40].try_into().expect("8")),
        };
        Some(Self {
            pass_start: i64_at(10),
            last_complete: Some(i64_at(18)).filter(|t| *t != NONE),
            sampled,
            last: Some(last).filter(|k| *k != NO_KEY),
        })
    }

    /// The stored state; `None` when the file is missing or unreadable as one.
    pub(super) fn read(local: &LocalStore) -> Option<Self> {
        let f = local.fs.open(&local.dir.join(FILE), OpenMode::Read).ok()?;
        if f.len().ok()? != LEN as u64 {
            return None;
        }
        let mut b = [0u8; LEN];
        (f.read_at(&mut b, 0).ok()? == LEN).then_some(())?;
        Self::decode(&b)
    }

    /// Writes a temporary file, syncs it, renames it over `BUCKET-CHECK` and syncs the directory.
    pub(super) fn write(&self, local: &LocalStore) -> io::Result<()> {
        let (fs, tmp) = (&local.fs, local.dir.join(TMP));
        match fs.remove_file(&tmp) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        let f = fs.open(&tmp, OpenMode::CreateNew)?;
        f.write_at(&self.encode(), 0)?;
        f.sync_all()?;
        drop(f);
        fs.rename(&tmp, &local.dir.join(FILE))?;
        fs.sync_dir(&local.dir)
    }

    pub(super) fn begin(before: Option<&State>, wall: i64) -> Self {
        Self {
            pass_start: wall,
            // One not before the new start would show the pass as complete, after a clock set back.
            last_complete: before.and_then(|s| s.last_complete).filter(|t| *t < wall),
            sampled: false,
            last: before.and_then(|s| s.last),
        }
    }

    pub(super) fn sample(&mut self, of: Key) {
        self.sampled = true;
        self.last = Some(of);
    }

    /// Whether the pass begun at `pass_start` has not ended.
    pub(super) fn running(&self) -> bool {
        self.last_complete.is_none_or(|t| t < self.pass_start)
    }

    pub(super) fn complete(&mut self, wall: i64) {
        self.last_complete = Some(wall.max(self.pass_start));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> State {
        State {
            pass_start: 0x0102_0304_0506_0708,
            last_complete: Some(-2),
            sampled: true,
            last: Some(Key {
                kind: 2,
                generation: 3,
                file_id: 0x1122,
            }),
        }
    }

    fn sealed(mut b: [u8; LEN]) -> [u8; LEN] {
        let crc = crc32c(&b[..LEN - 4]).to_le_bytes();
        b[LEN - 4..].copy_from_slice(&crc);
        b
    }

    /// Hand-built from `format.md` A.12.
    #[test]
    fn the_golden_state_is_these_bytes() {
        let mut want = [0u8; LEN];
        want[..8].copy_from_slice(b"KVBCHECK");
        want[8..10].copy_from_slice(&[1, 0]);
        want[10..18].copy_from_slice(&[8, 7, 6, 5, 4, 3, 2, 1]);
        want[18] = 0xfe;
        want[19..26].fill(0xff);
        want[26] = 1;
        want[27] = 2;
        want[28] = 3;
        want[32..34].copy_from_slice(&[0x22, 0x11]);
        want[40..].copy_from_slice(&[0x0b, 0x11, 0x13, 0x77]);
        assert_eq!(state().encode(), want);
        assert_eq!(State::decode(&want), Some(state()));
    }

    #[test]
    fn a_state_with_no_complete_pass_and_no_sample_round_trips() {
        let s = State::begin(None, 7);
        let b = s.encode();
        assert_eq!(b[18..26], i64::MIN.to_le_bytes());
        assert_eq!(State::decode(&b), Some(s));
    }

    #[test]
    fn a_state_of_another_version_or_magic_is_no_state() {
        let mut b = state().encode();
        b[8] = 2;
        assert_eq!(State::decode(&sealed(b)), None);
        let mut b = state().encode();
        b[0] = b'X';
        assert_eq!(State::decode(&sealed(b)), None);
        let mut b = state().encode();
        b[26] = 2;
        assert_eq!(State::decode(&sealed(b)), None);
        assert!(State::decode(&sealed(state().encode())).is_some());
    }

    #[test]
    fn a_state_with_any_bit_flipped_is_no_state() {
        for bit in 0..LEN * 8 {
            let mut b = state().encode();
            b[bit / 8] ^= 1 << (bit % 8);
            assert_eq!(State::decode(&b), None, "bit {bit}");
        }
    }
}
