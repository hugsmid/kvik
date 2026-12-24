//! The manifest's bytes. No format rule bounds its length, so memory is taken for what the file holds, not for the
//! length it claims (Q-13158).

use std::io;
use std::path::Path;

use super::MAX_MANIFEST_FILE;
use crate::fs::{Fs, FsFile, OpenMode, too_long};

const PIECE: usize = 256 << 10;
static ZEROS: [u8; PIECE] = [0; PIECE];

/// The bytes of `f` from `from` to `to`, or to its end if that comes first, and whether `to` was reached. Of zeros that
/// run to the end only the first piece is kept: more than any record's padding, and no record starts in them.
fn grown(f: &dyn FsFile, from: u64, to: u64) -> io::Result<(Vec<u8>, bool)> {
    if to > MAX_MANIFEST_FILE {
        return Err(too_long(to, MAX_MANIFEST_FILE));
    }
    let mut out: Vec<u8> = Vec::new();
    let mut piece =
        vec![0u8; usize::try_from(to.saturating_sub(from)).map_or(PIECE, |n| n.min(PIECE))];
    let mut at = from;
    // Zeros read since the last byte that is none, not in `out`.
    let mut zeros = 0u64;
    let mut kept = false;
    while at < to {
        let want = usize::try_from(to - at).map_or(piece.len(), |n| n.min(piece.len()));
        let n = f.read_at(&mut piece[..want], at)?;
        if n == 0 {
            return Ok((out, false));
        }
        at += n as u64;
        let read = &piece[..n];
        if kept && *read == ZEROS[..n] {
            zeros += n as u64;
            continue;
        }
        let gap = usize::try_from(zeros).map_err(|_| io::ErrorKind::OutOfMemory)?;
        let more = gap.checked_add(n).ok_or(io::ErrorKind::OutOfMemory)?;
        out.try_reserve(more)
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        out.resize(out.len() + gap, 0);
        out.extend_from_slice(read);
        zeros = 0;
        kept = n == PIECE && *read == ZEROS[..n];
    }
    Ok((out, true))
}

/// The bytes of a manifest from `from` to `to`, or those before its end.
pub fn read_tail(f: &dyn FsFile, from: u64, to: u64) -> io::Result<Vec<u8>> {
    Ok(grown(f, from, to)?.0)
}

/// A whole open manifest; one cut short while it is read gives [`io::ErrorKind::UnexpectedEof`].
pub fn read_open(f: &dyn FsFile) -> io::Result<Vec<u8>> {
    match grown(f, 0, f.len()?)? {
        (b, true) => Ok(b),
        _ => Err(io::ErrorKind::UnexpectedEof.into()),
    }
}

/// The manifest at `path`; one cut short while it is read gives the bytes before its end.
pub fn read_path(fs: &dyn Fs, path: &Path) -> io::Result<Vec<u8>> {
    let f = fs.open(path, OpenMode::Read)?;
    let len = f.len()?;
    read_tail(&*f, 0, len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::MemFs;

    fn file(bytes: &[u8]) -> (MemFs, Box<dyn FsFile>) {
        let fs = MemFs::new();
        let f = fs.open(Path::new("f"), OpenMode::CreateNew).unwrap();
        f.write_at(bytes, 0).unwrap();
        (fs, f)
    }

    #[test]
    fn a_manifest_is_read_whole_with_zeros_inside_it_and_from_any_offset() {
        let mut bytes = vec![7u8; PIECE + 9];
        bytes.resize(5 * PIECE + 3, 0);
        bytes.push(8);
        let (fs, f) = file(&bytes);
        assert!(read_open(&*f).unwrap() == bytes);
        assert!(read_path(&fs, Path::new("f")).unwrap() == bytes);
        for from in [1, PIECE, 3 * PIECE + 1, bytes.len()] {
            let got = read_tail(&*f, from as u64, bytes.len() as u64).unwrap();
            assert!(got == bytes[from..], "{from}");
        }
    }

    #[test]
    fn zeros_that_run_to_the_end_take_memory_for_one_piece() {
        let mut bytes = vec![7u8; 9];
        bytes.resize(8 * PIECE, 0);
        let (_, f) = file(&bytes);
        let got = read_open(&*f).unwrap();
        assert!(got == bytes[..got.len()]);
        assert_eq!(got.len(), 2 * PIECE);
    }

    #[cfg(unix)]
    #[test]
    fn a_manifest_above_a_gib_is_read_and_one_above_the_limit_refused() {
        let dir = std::env::temp_dir().join(format!("kvik-manifest-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("f");
        let f = std::fs::File::create(&p).unwrap();
        f.set_len((1 << 31) + 8).unwrap();
        let open = crate::fs::StdFs.open(&p, OpenMode::Read).unwrap();
        let read = read_tail(&*open, 1 << 31, (1 << 31) + 8);
        f.set_len(MAX_MANIFEST_FILE + 1).unwrap();
        let above = read_path(&crate::fs::StdFs, &p);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(read.unwrap(), [0; 8]);
        assert_eq!(above.unwrap_err().kind(), io::ErrorKind::InvalidData);
    }
}
