//! The manifest as a reader holds it between calls (Q-852): checked by path at every call, by its
//! length, its file identity where the platform gives one and the bytes of the last record the reader holds; a longer
//! manifest is parsed from the offset last parsed to, a shorter or changed one from its start. A file that no longer
//! holds the held last record at its offset with its bytes does not extend the held manifest (Q-7093).

use super::files::read_at_full;
use super::{LogReader, ReaderError, io_err};
use crate::block::{BLOCK_HEADER_LEN, BlockHeader};
use crate::fs::{FileIdentity, FsFile, OpenMode};
use crate::manifest::{
    LostRange, RECORD_REBUILD, Record, ReleasedPrefix, extend_released, read_manifest,
    read_records, read_tail, released_prefix,
};
use crate::store::MANIFEST;
use crate::writer::Position;

/// What the reader parsed of the manifest. `valid_end` is 0 before the first read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct HeldManifest {
    identity: Option<FileIdentity>,
    valid_end: u64,
    /// The last valid record: its offset and bytes.
    last: Option<(u64, Vec<u8>)>,
    /// The last record's epoch.
    pub(super) epoch: u64,
    pub(super) lost: Vec<LostRange>,
    /// The released prefix of the same bytes as `epoch` (reader cuts 3.5).
    pub(super) released: Option<ReleasedPrefix>,
    /// It was rebuilt once: the residence records of before are not known (`spec.md` §7 Manifest).
    rebuilt: bool,
}

/// What a reader holds of the manifest, enough to tell whether a later file extends it (Q-7093).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ManifestWitness {
    identity: Option<FileIdentity>,
    last: Option<(u64, Vec<u8>)>,
    /// The epoch of the held last record.
    pub epoch: u64,
}

impl ManifestWitness {
    /// Whether `f`, of `identity`, extends the witnessed manifest: the same file where the platform tells, and the
    /// last record at its offset with its bytes. Its padding is not judged, so a file cut inside it still extends
    /// (Q-4475, Q-7093).
    pub fn extended_by(
        &self,
        f: &dyn FsFile,
        identity: Option<FileIdentity>,
    ) -> std::io::Result<bool> {
        if let (Some(a), Some(b)) = (self.identity, identity)
            && a != b
        {
            return Ok(false);
        }
        let Some((offset, bytes)) = &self.last else {
            return Ok(true);
        };
        let content = &bytes[..unpadded_len(bytes)];
        let mut b = vec![0u8; content.len()];
        Ok(read_at_full(f, &mut b, *offset)? == b.len() && b == content)
    }

    /// The bytes of the witnessed manifest, `[0, valid_end)`, read from `f`; `None` when `f` does not extend it
    /// (RC-4). A file cut inside the last record's padding is read whole.
    pub fn held_bytes(
        &self,
        f: &dyn FsFile,
        identity: Option<FileIdentity>,
    ) -> std::io::Result<Option<Vec<u8>>> {
        if !self.extended_by(f, identity)? {
            return Ok(None);
        }
        let end = self
            .last
            .as_ref()
            .map_or(0, |(o, b)| o + b.len() as u64)
            .min(f.len()?);
        Ok(Some(read_tail(f, 0, end)?))
    }

    /// The bytes this witness's manifest holds past the one `held` witnessed, read from `f`; `None` where they
    /// cannot be told apart from those `held` covers, so the manifest is to be read whole: `f` does not extend both, or
    /// `held` witnessed no record or a later one (Q-7093, Q-13481), or `f` was cut short meanwhile.
    pub fn added_since(
        &self,
        held: &ManifestWitness,
        f: &dyn FsFile,
        identity: Option<FileIdentity>,
    ) -> std::io::Result<Option<Vec<u8>>> {
        let (Some((from, first)), Some((at, last))) = (&held.last, &self.last) else {
            return Ok(None);
        };
        if held.epoch > self.epoch
            || !held.extended_by(f, identity)?
            || !self.extended_by(f, identity)?
        {
            return Ok(None);
        }
        // The same record, its padding cut or not (Q-4475).
        if at == from {
            return Ok(Some(Vec::new()));
        }
        // Q-7510: past the held record's padding, which `held` may have been cut inside.
        let start = from + aligned_len(first) as u64;
        let end = (at + last.len() as u64).min(f.len()?);
        if *at < start || end < start {
            return Ok(None);
        }
        let added = read_tail(f, start, end)?;
        Ok((added.len() as u64 == end - start).then_some(added))
    }
}

/// Whether the manifest at `path` has moved since `w`: gone, another file, without the witnessed last record at its
/// offset, or holding a valid record past that record's aligned end (RC-9, Q-7490); bytes there that hold no record
/// are a torn append, not a move, and bytes that cannot be judged are an error. Does not touch any reader's held
/// manifest.
pub fn manifest_moved(
    fs: &dyn crate::fs::Fs,
    path: &std::path::Path,
    w: &ManifestWitness,
) -> std::io::Result<bool> {
    let f = match fs.open(path, OpenMode::Read) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(e) => return Err(e),
    };
    if !w.extended_by(&*f, f.identity()?)? {
        return Ok(true);
    }
    let end = w
        .last
        .as_ref()
        .map_or(0, |(o, b)| o + aligned_len(b) as u64);
    let len = f.len()?;
    if len <= end {
        return Ok(false);
    }
    let tail = read_tail(&*f, end, len)?;
    match read_records(&tail, end, w.epoch) {
        Ok((records, _)) => Ok(!records.is_empty()),
        Err(e) => Err(std::io::Error::other(e.to_string())),
    }
}

/// The length of a record's block with its padding, even when `bytes` were cut inside it (Q-4475, Q-7510); the
/// whole slice when its header cannot be read.
fn aligned_len(bytes: &[u8]) -> usize {
    bytes
        .first_chunk::<BLOCK_HEADER_LEN>()
        .and_then(BlockHeader::decode)
        .and_then(|h| usize::try_from(h.body_len).ok())
        .and_then(|n| (BLOCK_HEADER_LEN + n).checked_next_multiple_of(8))
        .map_or(bytes.len(), |n| n.max(bytes.len()))
}

/// The length of a record's block without its padding; the whole slice when its header cannot be read.
fn unpadded_len(bytes: &[u8]) -> usize {
    bytes
        .first_chunk::<BLOCK_HEADER_LEN>()
        .and_then(BlockHeader::decode)
        .and_then(|h| usize::try_from(h.body_len).ok())
        .map_or(bytes.len(), |n| (BLOCK_HEADER_LEN + n).min(bytes.len()))
}

impl LogReader {
    /// The released prefix of the held manifest.
    pub fn released(&self) -> Option<&ReleasedPrefix> {
        self.manifest.released.as_ref()
    }

    /// Whether the log may ever have released a segment, by the held manifest.
    pub fn ever_released(&self) -> bool {
        self.manifest.rebuilt || self.manifest.released.is_some()
    }

    /// Whether the manifest, read again, may name a position above `after` released: one with a release that gives no
    /// end (Q-7094), or rebuilt, may.
    pub fn released_above(&self, after: Position) -> Result<bool, ReaderError> {
        let now = self.check_manifest()?;
        let m = now.as_ref().map_or(&self.manifest, |(m, _)| m);
        let above = |p: &ReleasedPrefix| p.unranged || p.through.is_some_and(|t| t > after);
        Ok(m.rebuilt || m.released.as_ref().is_some_and(above))
    }

    /// What the reader holds of the manifest, to judge a later file by (Q-7093).
    pub fn witness(&self) -> ManifestWitness {
        let m = &self.manifest;
        ManifestWitness {
            identity: m.identity,
            last: m.last.clone(),
            epoch: m.epoch,
        }
    }

    /// The manifest as the files now hold it, and whether it extends the one held; `None` when it is what the
    /// reader holds.
    pub(super) fn check_manifest(&self) -> Result<Option<(HeldManifest, bool)>, ReaderError> {
        let path = self.cfg.dir.join(MANIFEST);
        let f = self
            .cfg
            .fs
            .open(&path, OpenMode::Read)
            .map_err(io_err(&path))?;
        let len = f.len().map_err(io_err(&path))?;
        let identity = f.identity().map_err(io_err(&path))?;
        let held = &self.manifest;
        let same_file = held.valid_end > 0
            && len >= held.valid_end
            && match (held.identity, identity) {
                (Some(a), Some(b)) => a == b,
                _ => true,
            }
            && match &held.last {
                Some((offset, bytes)) => {
                    let mut b = vec![0u8; bytes.len()];
                    read_at_full(&*f, &mut b, *offset).map_err(io_err(&path))? == b.len()
                        && b == *bytes
                }
                None => true,
            };
        if same_file && len == held.valid_end {
            return Ok(None);
        }
        let extends = same_file
            || held.valid_end == 0
            || self
                .witness()
                .extended_by(&*f, identity)
                .map_err(io_err(&path))?;
        let mut next = if same_file {
            held.clone()
        } else {
            HeldManifest::default()
        };
        if !same_file {
            let bytes = read_tail(&*f, 0, len).map_err(io_err(&path))?;
            let m = read_manifest(&bytes, &self.store_id).map_err(ReaderError::Manifest)?;
            next.lost = m.lost_ranges().cloned().collect();
            next.released = released_prefix(&bytes, &m);
            next.rebuilt = rebuilt(&m.records);
            next.epoch = m.last_epoch();
            // Q-4475: never an end inside padding; a file shorter than the held end is read whole.
            next.valid_end = m
                .records
                .last()
                .map_or(m.valid_end, |r| r.end.max(m.valid_end));
            next.last = m
                .records
                .last()
                .map(|r| (r.offset, record_bytes(&bytes, 0, r)));
        } else {
            let tail = read_tail(&*f, held.valid_end, len).map_err(io_err(&path))?;
            let (records, end) =
                read_records(&tail, held.valid_end, held.epoch).map_err(ReaderError::Manifest)?;
            if let Some(r) = records.last() {
                next.last = Some((r.offset, record_bytes(&tail, held.valid_end, r)));
                next.epoch = r.epoch;
            }
            next.valid_end = records.last().map_or(end, |r| r.end.max(end));
            extend_released(&mut next.released, &tail, held.valid_end, &records);
            next.rebuilt |= rebuilt(&records);
            next.lost.extend(records.into_iter().filter_map(|r| r.lost));
        }
        next.identity = identity;
        Ok(Some((next, extends)))
    }
}

fn rebuilt(records: &[Record]) -> bool {
    records.iter().any(|r| r.record_type == RECORD_REBUILD)
}

/// The bytes of record `r` in `bytes`, which start at file offset `base`; its padding past the end of the file is left
/// out.
fn record_bytes(bytes: &[u8], base: u64, r: &Record) -> Vec<u8> {
    let at = |o: u64| {
        usize::try_from(o.saturating_sub(base)).map_or(bytes.len(), |o| o.min(bytes.len()))
    };
    bytes[at(r.offset)..at(r.end)].to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::{Fs, MemFs};
    use crate::manifest::{RECORD_EMPTY, encode_initial, encode_record};
    use std::path::Path;

    const M: &str = "MANIFEST";

    fn write(fs: &MemFs, bytes: &[u8]) {
        let f = fs
            .open(Path::new(M), OpenMode::ReadWrite)
            .or_else(|_| fs.open(Path::new(M), OpenMode::CreateNew))
            .unwrap();
        f.set_len(0).unwrap();
        f.write_at(bytes, 0).unwrap();
    }

    /// The initial manifest and a witness of its last record.
    fn witnessed() -> (MemFs, Vec<u8>, ManifestWitness) {
        let fs = MemFs::new();
        let bytes = encode_initial([2; 16], 0);
        write(&fs, &bytes);
        let rec = encode_record(RECORD_EMPTY, 1, 0, 0, None);
        let at = (bytes.len() - rec.len()) as u64;
        let w = ManifestWitness {
            identity: None,
            last: Some((at, rec)),
            epoch: 1,
        };
        (fs, bytes, w)
    }

    fn moved(fs: &MemFs, w: &ManifestWitness) -> std::io::Result<bool> {
        manifest_moved(fs, Path::new(M), w)
    }

    #[test]
    fn a_span_ending_at_the_manifests_limit_is_read_and_one_past_it_refused() {
        let (fs, bytes, _) = witnessed();
        let f = fs.open(Path::new(M), OpenMode::Read).unwrap();
        assert_eq!(read_tail(&*f, 0, bytes.len() as u64).unwrap(), bytes);
        use crate::manifest::MAX_MANIFEST_FILE;
        let last = MAX_MANIFEST_FILE - 1;
        assert!(read_tail(&*f, last, MAX_MANIFEST_FILE).unwrap().is_empty());
        let e = read_tail(&*f, last, MAX_MANIFEST_FILE + 1).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidData, "{e}");
    }

    #[test]
    fn a_gone_manifest_has_moved() {
        let (fs, _, w) = witnessed();
        assert!(!moved(&fs, &w).unwrap());
        fs.remove_file(Path::new(M)).unwrap();
        assert!(moved(&fs, &w).unwrap());
    }

    #[test]
    fn a_manifest_replaced_by_one_no_longer_without_the_witnessed_record_has_moved() {
        let (fs, mut bytes, w) = witnessed();
        let rec = encode_record(RECORD_EMPTY, 1, 0, 1, None);
        let at = bytes.len() - rec.len();
        bytes[at..].copy_from_slice(&rec);
        write(&fs, &bytes);
        assert!(moved(&fs, &w).unwrap());
    }

    #[test]
    fn a_torn_tail_has_not_moved_and_a_valid_record_past_the_witness_has() {
        let (fs, bytes, w) = witnessed();
        for tail in [[0u8; 37], [0xAB; 37]] {
            let mut torn = bytes.clone();
            torn.extend_from_slice(&tail);
            write(&fs, &torn);
            assert!(!moved(&fs, &w).unwrap());
        }
        let mut next = bytes.clone();
        next.extend(encode_record(RECORD_EMPTY, 2, 0, 0, None));
        write(&fs, &next);
        assert!(moved(&fs, &w).unwrap());
    }

    /// A lost-range record, whose block has padding.
    fn padded(epoch: u64) -> Vec<u8> {
        use crate::manifest::{LossCause, LostRange, RECORD_LOST_RANGE};
        let l = LostRange {
            identity: (0, 4),
            first: (0, 4),
            last: (0, 9),
            file_id: 1,
            offset: 64,
            length: 128,
            cause: LossCause::Corruption,
            boot_id: [1; 16],
            id_floor: 3,
            positions: None,
            time_before: Some(5),
            time_after: None,
            extends: false,
            stamp: None,
        };
        let rec = encode_record(RECORD_LOST_RANGE, epoch, 0, 1, Some(&l));
        assert!(unpadded_len(&rec) < rec.len(), "the record has padding");
        rec
    }

    /// The witness of the last of `records`, laid end to end after `head` bytes, that record cut to `cut` bytes.
    fn witness_of(head: usize, records: &[Vec<u8>], cut: usize, inode: u64) -> ManifestWitness {
        let (last, before) = records.split_last().unwrap();
        ManifestWitness {
            identity: Some(FileIdentity { device: 1, inode }),
            last: Some(((head + before.concat().len()) as u64, last[..cut].to_vec())),
            epoch: 1 + records.len() as u64,
        }
    }

    fn added(
        fs: &MemFs,
        now: &ManifestWitness,
        held: &ManifestWitness,
        identity: Option<FileIdentity>,
    ) -> Option<Vec<u8>> {
        let f = fs.open(Path::new(M), OpenMode::Read).unwrap();
        now.added_since(held, &*f, identity).unwrap()
    }

    #[test]
    fn the_bytes_added_since_a_witness_start_at_the_aligned_end_of_its_record() {
        let head = encode_initial([2; 16], 0);
        let records: Vec<_> = (2..5).map(padded).collect();
        let whole = padded(2).len();
        let fs = MemFs::new();
        for held_cut in unpadded_len(&records[0])..=whole {
            let held = witness_of(head.len(), &records[..1], held_cut, 7);
            for n in 1..=3 {
                for cut in unpadded_len(&records[0])..=whole {
                    let now = witness_of(head.len(), &records[..n], cut, 7);
                    let end = head.len() + (n - 1) * whole + cut;
                    let mut bytes = [head.clone(), records[..n].concat()].concat();
                    bytes.truncate(end.max(head.len() + held_cut));
                    write(&fs, &bytes);
                    let want = bytes.get(head.len() + whole..end).unwrap_or_default();
                    let got = added(&fs, &now, &held, now.identity);
                    assert_eq!(got.as_deref(), Some(want), "{held_cut} {n} {cut}");
                }
            }
        }
    }

    /// A file that was as many bytes longer when its length was asked for.
    #[derive(Debug)]
    struct CutSince(Box<dyn FsFile>, u64);

    impl FsFile for CutSince {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
            self.0.read_at(buf, offset)
        }
        fn write_at(&self, buf: &[u8], offset: u64) -> std::io::Result<()> {
            self.0.write_at(buf, offset)
        }
        fn sync_data(&self) -> std::io::Result<()> {
            self.0.sync_data()
        }
        fn sync_all(&self) -> std::io::Result<()> {
            self.0.sync_all()
        }
        fn set_len(&self, len: u64) -> std::io::Result<()> {
            self.0.set_len(len)
        }
        fn len(&self) -> std::io::Result<u64> {
            Ok(self.0.len()? + self.1)
        }
        fn try_lock_exclusive(&self) -> std::io::Result<bool> {
            self.0.try_lock_exclusive()
        }
    }

    #[test]
    fn no_bytes_are_given_since_a_witness_the_file_does_not_extend() {
        let head = encode_initial([2; 16], 0);
        let records: Vec<_> = (2..5).map(padded).collect();
        let len = records[0].len();
        let of = |n| witness_of(head.len(), &records[..n], len, 7);
        let (held, now) = (of(1), of(3));
        let id = now.identity;
        let fs = MemFs::new();
        let bytes = [head.clone(), records.concat()].concat();
        write(&fs, &bytes);
        assert_eq!(added(&fs, &now, &held, id), Some(records[1..].concat()));
        assert_eq!(added(&fs, &now, &held, None), Some(records[1..].concat()));
        assert_eq!(added(&fs, &now, &ManifestWitness::default(), id), None);
        assert_eq!(added(&fs, &ManifestWitness::default(), &held, id), None);
        assert_eq!(added(&fs, &held, &now, id), None, "an earlier manifest");
        let moved = witness_of(head.len(), &records[..1], len, 8);
        assert_eq!(added(&fs, &now, &moved, id), None, "another file");
        assert_eq!(added(&fs, &moved, &held, id), None, "another file");
        for at in [head.len(), head.len() + 2 * len] {
            let mut changed = bytes.clone();
            changed[at + BLOCK_HEADER_LEN] ^= 1;
            write(&fs, &changed);
            assert_eq!(added(&fs, &now, &held, id), None, "a changed record");
        }
        write(&fs, &bytes);
        assert_eq!(added(&fs, &now, &now, id), Some(Vec::new()));
        let mut later = now.clone();
        later.epoch += 1;
        assert_eq!(added(&fs, &now, &later, id), None, "a later epoch");
        // Cut inside the last record's padding after its length was taken.
        write(&fs, &bytes[..bytes.len() - len + unpadded_len(&records[2])]);
        let f = CutSince(fs.open(Path::new(M), OpenMode::Read).unwrap(), len as u64);
        assert_eq!(now.added_since(&held, &f, id).unwrap(), None, "cut short");
        write(&fs, &bytes[..bytes.len() - len]);
        assert_eq!(added(&fs, &now, &held, id), None, "a shorter file");
    }

    // Q-7510: a witness cut inside its record's padding (Q-4475).
    #[test]
    fn a_record_appended_after_a_witness_cut_in_padding_has_moved() {
        let fs = MemFs::new();
        let mut bytes = encode_initial([2; 16], 0);
        let at = bytes.len() as u64;
        let rec = padded(2);
        bytes.extend_from_slice(&rec);
        let unpadded = unpadded_len(&rec);
        let mut next = bytes.clone();
        next.extend(encode_record(RECORD_EMPTY, 3, 0, 0, None));
        for cut in unpadded..=rec.len() {
            let w = ManifestWitness {
                identity: None,
                last: Some((at, rec[..cut].to_vec())),
                epoch: 2,
            };
            write(&fs, &bytes[..at as usize + cut]);
            assert!(!moved(&fs, &w).unwrap(), "cut {cut}: the file as witnessed");
            write(&fs, &bytes);
            assert!(!moved(&fs, &w).unwrap(), "cut {cut}: padded, no new record");
            write(&fs, &next);
            assert!(
                moved(&fs, &w).unwrap(),
                "cut {cut}: a new record past the aligned end"
            );
        }
    }
}
