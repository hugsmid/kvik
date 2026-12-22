//! Buffers sized by a file (Q-13042): a length above what the file's format allows is refused before anything is
//! allocated, and an allocation that fails is an error, not the end of the process.

use std::io;
use std::path::Path;

use super::{Fs, FsFile, OpenMode};

/// The limit of a file whose format and record give no length: only the reservation can refuse it (Q-13158).
pub const NO_LIMIT: u64 = u64::MAX;

/// One read's bytes: zeroing a whole buffer before its first read slows a cold open.
const PIECE: usize = 256 << 10;

/// The `len` bytes at `offset`, or those before the end of a file that ends first.
pub fn read_span(f: &dyn FsFile, offset: u64, len: u64) -> io::Result<Vec<u8>> {
    let len = usize::try_from(len).map_err(|_| io::ErrorKind::OutOfMemory)?;
    let mut b = Vec::new();
    b.try_reserve_exact(len)
        .map_err(|_| io::ErrorKind::OutOfMemory)?;
    while b.len() < len {
        let at = b.len();
        b.resize(len.min(at + PIECE), 0);
        let n = f.read_at(&mut b[at..], offset + at as u64)?;
        b.truncate(at + n);
        if n == 0 {
            break;
        }
    }
    Ok(b)
}

/// The error of a file of `len` bytes where its kind holds at most `max`.
pub fn too_long(len: u64, max: u64) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{len} bytes, above the {max} a file of its kind may hold"),
    )
}

/// [`read_span`] of exactly `len` bytes; a file that ends first gives [`io::ErrorKind::UnexpectedEof`].
pub fn read_exact(f: &dyn FsFile, offset: u64, len: u64) -> io::Result<Vec<u8>> {
    let b = read_span(f, offset, len)?;
    if (b.len() as u64) < len {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(b)
}

fn len_within(f: &dyn FsFile, max: u64) -> io::Result<u64> {
    let len = f.len()?;
    if len > max {
        return Err(too_long(len, max));
    }
    Ok(len)
}

/// A whole file of at most `max` bytes; one cut short while it is read gives [`io::ErrorKind::UnexpectedEof`].
pub fn read_whole(f: &dyn FsFile, max: u64) -> io::Result<Vec<u8>> {
    read_exact(f, 0, len_within(f, max)?)
}

/// The file at `path`, of at most `max` bytes; one cut short while it is read gives the bytes before its end.
pub fn read_file(fs: &dyn Fs, path: &Path, max: u64) -> io::Result<Vec<u8>> {
    let f = fs.open(path, OpenMode::Read)?;
    let len = len_within(&*f, max)?;
    read_span(&*f, 0, len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::MemFs;

    fn file(fs: &dyn Fs, p: &Path, bytes: &[u8]) -> Box<dyn FsFile> {
        let f = fs.open(p, OpenMode::CreateNew).unwrap();
        f.write_at(bytes, 0).unwrap();
        f
    }

    /// Answers a length its bytes do not reach.
    #[derive(Debug)]
    struct Short(Box<dyn FsFile>, u64);

    impl FsFile for Short {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
            self.0.read_at(buf, offset)
        }
        fn write_at(&self, _: &[u8], _: u64) -> io::Result<()> {
            unreachable!()
        }
        fn sync_data(&self) -> io::Result<()> {
            unreachable!()
        }
        fn sync_all(&self) -> io::Result<()> {
            unreachable!()
        }
        fn set_len(&self, _: u64) -> io::Result<()> {
            unreachable!()
        }
        fn len(&self) -> io::Result<u64> {
            Ok(self.1)
        }
        fn try_lock_exclusive(&self) -> io::Result<bool> {
            unreachable!()
        }
    }

    #[test]
    fn a_file_at_its_limit_is_read_and_one_above_it_refused() {
        let (fs, p) = (MemFs::new(), Path::new("f"));
        let f = file(&fs, p, b"1234");
        assert_eq!(read_file(&fs, p, 4).unwrap(), b"1234");
        assert_eq!(read_whole(&*f, 4).unwrap(), b"1234");
        for r in [read_file(&fs, p, 3), read_whole(&*f, 3)] {
            assert_eq!(r.unwrap_err().kind(), io::ErrorKind::InvalidData);
        }
    }

    #[test]
    fn a_file_shorter_than_its_length_is_an_error_whole_and_cut_as_a_span() {
        let f = Short(file(&MemFs::new(), Path::new("f"), b"1234"), 9);
        assert_eq!(read_span(&f, 1, 8).unwrap(), b"234");
        assert_eq!(
            read_whole(&f, 9).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[test]
    fn a_file_of_several_pieces_is_read_whole_and_from_any_offset() {
        let bytes: Vec<u8> = (0..2 * PIECE + 77).map(|i| (i % 251) as u8).collect();
        let f = file(&MemFs::new(), Path::new("f"), &bytes);
        assert_eq!(read_whole(&*f, NO_LIMIT).unwrap(), bytes);
        for (at, len) in [(3, PIECE), (3, PIECE + 1), (PIECE, 2 * PIECE)] {
            let end = bytes.len().min(at + len);
            let got = read_span(&*f, at as u64, len as u64).unwrap();
            assert_eq!(got, bytes[at..end], "{len} at {at}");
        }
    }

    #[test]
    fn a_length_that_cannot_be_reserved_is_an_error() {
        for len in [u64::MAX, i64::MAX as u64] {
            let f = Short(file(&MemFs::new(), Path::new("f"), b"1234"), len);
            let read = read_whole(&f, NO_LIMIT);
            assert_eq!(read.unwrap_err().kind(), io::ErrorKind::OutOfMemory);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_file_longer_than_its_limit_is_refused_before_it_is_allocated() {
        use crate::fs::StdFs;
        let dir = std::env::temp_dir().join(format!("kvik-sparse-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("f");
        std::fs::File::create(&p).unwrap().set_len(8 << 40).unwrap();
        let limited = read_file(&StdFs, &p, 1 << 20);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(limited.unwrap_err().kind(), io::ErrorKind::InvalidData);
    }
}
