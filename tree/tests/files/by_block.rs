//! A part read by block from memory, counting reads, and the edits the block-read tests make.

use std::collections::BTreeSet;
use std::io;
use std::sync::{Arc, Mutex};

use kvik_log::fs::{FileIdentity, FsFile};
use kvik_log::header::HEADER_LEN;
use kvik_tree::part::{Class, Entry, Part, PartFile, Run};
use kvik_tree::read::PartError;
use kvik_tree::root::PartRef;
use kvik_tree::set::part_ref;
use kvik_tree::{FileError, Kind, LEVELS, Refusal};

use super::*;

/// A file in memory that records each read as `(offset, length)`.
#[derive(Debug)]
pub struct Counted {
    pub bytes: Vec<u8>,
    pub reads: Arc<Mutex<Vec<(u64, usize)>>>,
}

impl FsFile for Counted {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        self.reads.lock().unwrap().push((offset, buf.len()));
        let at = (offset as usize).min(self.bytes.len());
        let n = buf.len().min(self.bytes.len() - at);
        buf[..n].copy_from_slice(&self.bytes[at..at + n]);
        Ok(n)
    }
    fn write_at(&self, _: &[u8], _: u64) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn sync_data(&self) -> io::Result<()> {
        Ok(())
    }
    fn sync_all(&self) -> io::Result<()> {
        Ok(())
    }
    fn set_len(&self, _: u64) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn len(&self) -> io::Result<u64> {
        Ok(self.bytes.len() as u64)
    }
    fn try_lock_exclusive(&self) -> io::Result<bool> {
        Ok(true)
    }
    fn identity(&self) -> io::Result<Option<FileIdentity>> {
        Ok(None)
    }
}

pub type Reads = Arc<Mutex<Vec<(u64, usize)>>>;

pub fn open_as(bytes: &[u8], r: &PartRef) -> (Result<PartFile, PartError>, Reads) {
    let reads = Reads::default();
    let f = Counted {
        bytes: bytes.to_vec(),
        reads: reads.clone(),
    };
    (PartFile::open(Box::new(f), r), reads)
}

pub fn open(bytes: &[u8]) -> (PartFile, Reads) {
    let r = part_ref(&Part::decode(bytes).unwrap(), bytes);
    let (f, reads) = open_as(bytes, &r);
    (f.unwrap(), reads)
}

pub fn take(reads: &Reads) -> Vec<(u64, usize)> {
    std::mem::take(&mut *reads.lock().unwrap())
}

pub fn refusal<T: std::fmt::Debug>(r: Result<T, PartError>) -> Refusal {
    match r {
        Err(PartError::Decode(FileError { refusal, .. })) => refusal,
        other => panic!("not a refusal: {other:?}"),
    }
}

pub fn trailer_at(bytes: &[u8]) -> usize {
    let tail = bytes.len() - 16;
    u64::from_le_bytes(bytes[tail..tail + 8].try_into().unwrap()) as usize
}

/// `r` with the `file_crc32c` that `bytes`' trailer now holds.
pub fn with_crc(r: &PartRef, bytes: &[u8]) -> PartRef {
    let at = trailer_at(bytes) + 16 + 96;
    PartRef {
        file_crc32c: u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()),
        ..*r
    }
}

/// Every entry of a part read through its cursors, as runs.
pub fn runs_of(f: &PartFile) -> Vec<Run> {
    f.runs()
        .unwrap()
        .into_iter()
        .map(|(series, level)| {
            let mut c = f.cursor(series, level, i64::MIN, i64::MAX).unwrap();
            let mut entries = Vec::new();
            while let Some(e) = c.next_entry().unwrap() {
                entries.push(e);
            }
            Run {
                series,
                level,
                entries,
            }
        })
        .collect()
}

/// A part of many one-entry series: one nodes block each, so the directory takes two blocks.
pub fn wide_part() -> Part {
    let q = width(2);
    Part {
        header: part_header(7),
        seq: 4,
        class: Class::Delta,
        period_start: T0,
        period_len: DAY as u64,
        through: pos(3, 50),
        levels: LEVELS.to_vec(),
        runs: (0..1_500u64)
            .map(|s| Run {
                series: s,
                level: 2,
                entries: vec![Entry {
                    start: T0 + (s as i64 % 96) * q,
                    stale: false,
                    as_of: pos(3, s),
                    node: Some(node(Kind::Gauge, T0 + (s as i64 % 96) * q, q, 2, s as u32)),
                }],
            })
            .collect(),
    }
}

/// `day_part` with its long minute run of series 7 first.
pub fn long_part() -> Part {
    let p = day_part();
    assert_eq!((p.runs[0].series, p.runs[0].level), (7, 1));
    p
}

pub fn regions(bytes: &[u8]) -> Vec<(u8, u64, u64)> {
    let mut at = HEADER_LEN as u64;
    let end = bytes.len() as u64 - 16;
    let mut out = Vec::new();
    while at < end {
        let len = u32::from_le_bytes(bytes[at as usize + 4..at as usize + 8].try_into().unwrap());
        let next = at + 16 + u64::from(len).div_ceil(8) * 8;
        out.push((bytes[at as usize], at, next));
        at = next;
    }
    out
}

pub fn spans(reads: &[(u64, usize)]) -> BTreeSet<(u64, u64)> {
    reads.iter().map(|&(o, n)| (o, o + n as u64)).collect()
}

/// `bytes` with directory record `i` of the first directory block changed by `edit` and the part reassembled.
pub fn edit_record(bytes: &[u8], i: usize, edit: impl Fn(&mut [u8])) -> Vec<u8> {
    let (header, mut blocks) = split(bytes);
    let d = blocks.iter_mut().find(|b| b.0 == 0x61).unwrap();
    edit(&mut d.1[8 + i * 48..8 + (i + 1) * 48]);
    assemble(&header, &blocks)
}
