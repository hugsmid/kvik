//! The file half of a repair that replaces a file `N` under its name: `N.copy.tmp` written and read back, then `N`
//! kept as `N.damaged-<e>` and the side file renamed over it, each name synced before the next step (`spec.md` §8
//! Self-repair). The record that says so is the caller's.

use std::io;
use std::path::Path;

use kvik_log::fs::{FileIdentity, Fs, OpenMode, is_sharing_error};
use sha2::{Digest, Sha256};

use crate::durable::release::DeviceReadBack;
use crate::durable::side_names::{copy_tmp, kept};

/// Bytes one write or read-back takes.
const PIECE: usize = 1 << 20;

/// A side file as written and synced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Side {
    pub(crate) identity: FileIdentity,
    pub(crate) hash: [u8; 32],
}

/// What a device read of a side file gave.
#[derive(Clone, Debug)]
pub(crate) struct Back {
    pub(crate) matched: bool,
    pub(crate) cache_dropped: bool,
    pub(crate) bytes: Vec<u8>,
}

/// Why a file was not swapped.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SwapError {
    /// The file system makes no second names, or its files give no identity (Q-10862).
    #[error("the file system cannot keep the damaged file under a second name")]
    Unsupported,
    /// Another program holds the file (`format.md` A.13).
    #[error("another program holds the file: {0}")]
    Sharing(io::Error),
    /// The side file is not the one written.
    #[error("the side file is not the one written")]
    Changed,
    /// Nothing was renamed.
    #[error(transparent)]
    Io(io::Error),
    /// The rename happened and its directory sync failed: no record may follow.
    #[error("the new name could not be synced: {0}")]
    Unsynced(io::Error),
}

impl From<io::Error> for SwapError {
    fn from(e: io::Error) -> Self {
        match e.kind() {
            io::ErrorKind::Unsupported => Self::Unsupported,
            _ if is_sharing_error(&e) => Self::Sharing(e),
            _ => Self::Io(e),
        }
    }
}

fn identity(fs: &dyn Fs, path: &Path) -> Result<FileIdentity, SwapError> {
    let id = fs.open(path, OpenMode::Read)?.identity()?;
    id.ok_or(SwapError::Unsupported)
}

/// Removes `n`'s side file, if there is one.
pub(crate) fn remove_side(fs: &dyn Fs, n: &Path) -> io::Result<()> {
    match fs.remove_file(&copy_tmp(n)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Writes `n`'s side file new, `len` bytes that `fill` gives by offset, and syncs it; removed on any error.
pub(crate) fn write_side(
    fs: &dyn Fs,
    n: &Path,
    len: u64,
    fill: &mut dyn FnMut(u64, &mut [u8]),
) -> Result<Side, SwapError> {
    remove_side(fs, n)?;
    let written = (|| {
        let file = fs.open(&copy_tmp(n), OpenMode::CreateNew)?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; PIECE.min(usize::try_from(len).unwrap_or(PIECE))];
        let mut at = 0;
        while at < len {
            let k = usize::try_from(len - at).map_or(buf.len(), |r| r.min(buf.len()));
            fill(at, &mut buf[..k]);
            hasher.update(&buf[..k]);
            file.write_at(&buf[..k], at)?;
            at += k as u64;
        }
        file.sync_all()?;
        Ok(Side {
            identity: file.identity()?.ok_or(SwapError::Unsupported)?,
            hash: hasher.finalize().into(),
        })
    })();
    if written.is_err() {
        let _ = remove_side(fs, n);
    }
    written
}

/// Reads the file at `path` whole from the device, its cached pages dropped first.
pub(crate) fn read_back(fs: &dyn Fs, path: &Path, hash: [u8; 32]) -> io::Result<Back> {
    let mut rb = DeviceReadBack::start(fs, path, hash, 0)?;
    let mut bytes = Vec::new();
    loop {
        if let Some(r) = rb.step_feeding(PIECE, &mut |b| bytes.extend_from_slice(b))? {
            return Ok(Back {
                matched: r.matched,
                cache_dropped: r.cache_dropped,
                bytes,
            });
        }
    }
}

/// Keeps `n` as `N.damaged-<epoch>` and renames its side file over it, the directory synced after each. A kept name
/// already there stays: it is the first evidence (Q-11112).
pub(crate) fn swap_in(
    fs: &dyn Fs,
    n: &Path,
    side: FileIdentity,
    epoch: u64,
) -> Result<(), SwapError> {
    let tmp = copy_tmp(n);
    let dir = n.parent().unwrap_or(Path::new(""));
    if identity(fs, &tmp)? != side {
        return Err(SwapError::Changed);
    }
    match fs.hard_link(n, &kept(n, epoch)) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e.into()),
        _ => fs.sync_dir(dir)?,
    }
    if let Err(e) = fs.rename(&tmp, n) {
        // Where a platform flushes after the rename, a failed flush reports the call failed though the name moved.
        return Err(match identity(fs, n) {
            Ok(id) if id == side => SwapError::Unsynced(e),
            _ => e.into(),
        });
    }
    fs.sync_dir(dir).map_err(SwapError::Unsynced)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use kvik_log::fs::{FaultOp, MemFs};

    use super::*;

    const N: &str = "swap/n";

    fn rig() -> (MemFs, PathBuf) {
        let fs = MemFs::new();
        let n = PathBuf::from(N);
        fs.create_dir_all(n.parent().unwrap()).unwrap();
        let f = fs.open(&n, OpenMode::CreateNew).unwrap();
        f.write_at(b"old", 0).unwrap();
        f.sync_all().unwrap();
        fs.sync_dir(n.parent().unwrap()).unwrap();
        (fs, n)
    }

    /// Bytes that differ by offset, over two pieces and a bit.
    const LEN: u64 = 2 * PIECE as u64 + 17;

    fn byte(at: u64) -> u8 {
        (at % 251) as u8
    }

    fn write(fs: &MemFs, n: &Path) -> Result<Side, SwapError> {
        write_side(fs, n, LEN, &mut |at, buf| {
            assert!(buf.len() <= PIECE);
            for (k, b) in buf.iter_mut().enumerate() {
                *b = byte(at + k as u64);
            }
        })
    }

    #[test]
    fn a_side_file_holds_the_pieces_in_order_and_its_hash_is_theirs() {
        let (fs, n) = rig();
        fs.create_dir_all(n.parent().unwrap()).unwrap();
        let stale = fs.open(&copy_tmp(&n), OpenMode::CreateNew).unwrap();
        stale.write_at(&vec![9; LEN as usize + 40], 0).unwrap();
        let side = write(&fs, &n).unwrap();
        let want: Vec<u8> = (0..LEN).map(byte).collect();
        assert_eq!(fs.read_durable(&copy_tmp(&n)).unwrap(), want);
        assert_eq!(side.hash, <[u8; 32]>::from(Sha256::digest(&want)));
        let back = read_back(&fs, &copy_tmp(&n), side.hash).unwrap();
        assert!(back.matched && back.cache_dropped);
        assert_eq!(back.bytes, want);
        assert_eq!(fs.cache_drops(&copy_tmp(&n)), 1);
        assert!(!read_back(&fs, &copy_tmp(&n), [0; 32]).unwrap().matched);
    }

    #[test]
    fn a_side_file_that_cannot_be_written_or_synced_is_removed() {
        for (op, skip) in [(FaultOp::Write, 0), (FaultOp::Write, 2), (FaultOp::Sync, 0)] {
            let (fs, n) = rig();
            fs.fail_nth(op, ".copy.tmp", skip, io::ErrorKind::StorageFull);
            assert!(matches!(write(&fs, &n), Err(SwapError::Io(_))), "{op:?}");
            assert_eq!(fs.read(&copy_tmp(&n)), None, "{op:?}");
            assert_eq!(fs.read(&n).unwrap(), b"old");
        }
    }

    #[test]
    fn a_swap_keeps_the_old_file_and_syncs_each_name_before_the_next() {
        let (fs, n) = rig();
        let side = write(&fs, &n).unwrap();
        fs.clear_ops();
        swap_in(&fs, &n, side.identity, 7).unwrap();
        let ops: Vec<FaultOp> = fs.ops().iter().map(|o| o.op).collect();
        assert_eq!(
            ops,
            [
                FaultOp::Link,
                FaultOp::SyncDir,
                FaultOp::Rename,
                FaultOp::SyncDir
            ]
        );
        fs.power_loss();
        assert_eq!(fs.read(&kept(&n, 7)).unwrap(), b"old");
        assert_eq!(fs.read(&n).unwrap().len() as u64, LEN);
    }

    #[test]
    fn a_kept_name_already_there_stays_the_first_evidence() {
        let (fs, n) = rig();
        let first = write(&fs, &n).unwrap();
        swap_in(&fs, &n, first.identity, 7).unwrap();
        let second = write(&fs, &n).unwrap();
        swap_in(&fs, &n, second.identity, 7).unwrap();
        assert_eq!(fs.read(&kept(&n, 7)).unwrap(), b"old");
    }

    #[test]
    fn each_failure_of_a_swap_says_whether_the_name_changed() {
        let fault = |op, skip, kind| {
            let (fs, n) = rig();
            let side = write(&fs, &n).unwrap();
            fs.fail_nth(op, "swap", skip, kind);
            let e = swap_in(&fs, &n, side.identity, 7).unwrap_err();
            (e, fs.read(&n).unwrap() == b"old")
        };
        use io::ErrorKind::{Other, ResourceBusy, Unsupported};
        assert!(matches!(
            fault(FaultOp::Link, 0, Unsupported),
            (SwapError::Unsupported, true)
        ));
        assert!(matches!(
            fault(FaultOp::Link, 0, Other),
            (SwapError::Io(_), true)
        ));
        assert!(matches!(
            fault(FaultOp::SyncDir, 0, Other),
            (SwapError::Io(_), true)
        ));
        assert!(matches!(
            fault(FaultOp::Rename, 0, ResourceBusy),
            (SwapError::Sharing(_), true)
        ));
        for (op, skip) in [(FaultOp::SyncDir, 1), (FaultOp::RenameFlush, 0)] {
            let got = fault(op, skip, Other);
            assert!(matches!(got, (SwapError::Unsynced(_), false)), "{got:?}");
        }
    }

    #[test]
    fn a_side_file_replaced_since_it_was_written_is_not_swapped_in() {
        let (fs, n) = rig();
        let side = write(&fs, &n).unwrap();
        write(&fs, &n).unwrap();
        let e = swap_in(&fs, &n, side.identity, 7).unwrap_err();
        assert!(matches!(e, SwapError::Changed), "{e:?}");
        assert_eq!(fs.read(&n).unwrap(), b"old");
        assert_eq!(fs.read(&kept(&n, 7)), None);
    }
}
