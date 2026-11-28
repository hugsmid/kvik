//! Parts streamed to their files (design tree-memory section 6): a [`NewPart`] writes `<name>.tmp` as its entries
//! arrive, [`TreeFiles::finish_part`] syncs and renames it, and [`TreeFiles::publish`] lists finished parts.

use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;

use kvik_log::fs::{Fs, FsFile, OpenMode};

use super::{TreeFiles, WriteError, io_err, part_name};
use crate::part::{self, Entry, Part, PartHead, PartWriter, StreamError};
use crate::root::PartRef;

/// A part being written to its temporary file; dropped unfinished, the file is removed.
#[derive(Debug)]
pub struct NewPart {
    w: Option<PartWriter<FileSink>>,
    fs: Arc<dyn Fs>,
    tmp: PathBuf,
    path: PathBuf,
    renamed: bool,
}

/// A part written, synced and renamed to its name; no root lists it until [`TreeFiles::publish`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Written(PartRef);

impl Written {
    /// The root's record of the part.
    pub fn part_ref(&self) -> PartRef {
        self.0
    }
}

impl NewPart {
    /// Adds `e` to the run of `(series, level)`, in the order [`PartWriter::push`] takes.
    pub fn push(&mut self, series: u64, level: u8, e: &Entry) -> Result<(), WriteError> {
        let w = self.w.as_mut().expect("an unfinished part");
        w.push(series, level, e)
            .map_err(|e| stream_err(e, &self.tmp))
    }

    /// Writes the open run and releases the block buffers ([`PartWriter::end_run`]).
    pub fn end_run(&mut self) -> Result<(), WriteError> {
        let w = self.w.as_mut().expect("an unfinished part");
        w.end_run().map_err(|e| stream_err(e, &self.tmp))
    }

    /// Heap bytes the writer holds now ([`PartWriter::held`]).
    pub fn held(&self) -> usize {
        self.w.as_ref().map_or(0, PartWriter::held)
    }
}

impl Drop for NewPart {
    fn drop(&mut self) {
        if !self.renamed {
            let _ = self.fs.remove_file(&self.tmp);
        }
    }
}

fn stream_err(e: StreamError, tmp: &std::path::Path) -> WriteError {
    match e {
        StreamError::Encode(e) => WriteError::Encode(e),
        StreamError::Io(source) => WriteError::Io {
            op: "write",
            path: tmp.to_path_buf(),
            source,
        },
    }
}

#[derive(Debug)]
struct FileSink {
    f: Box<dyn FsFile>,
    at: u64,
}

impl Write for FileSink {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.f.write_at(b, self.at)?;
        self.at += b.len() as u64;
        Ok(b.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl TreeFiles {
    /// Opens a part for streaming under `head` (its `file_id` from [`TreeFiles::take_file_id`] or a checkpoint).
    pub fn new_part(&self, head: PartHead) -> Result<NewPart, WriteError> {
        let name = part_name(self.id.generation, head.header.file_id);
        let tmp = self.dir.join(format!("{name}.tmp"));
        let f = self
            .fs
            .open(&tmp, OpenMode::CreateNew)
            .map_err(io_err("create", &tmp))?;
        let mut p = NewPart {
            w: None,
            fs: Arc::clone(&self.fs),
            path: self.dir.join(name),
            tmp,
            renamed: false,
        };
        let w = PartWriter::new(head, FileSink { f, at: 0 }).map_err(|e| stream_err(e, &p.tmp))?;
        p.w = Some(w);
        Ok(p)
    }

    /// Ends `p`, syncs it and renames it to its name; on an error its temporary file is removed.
    pub fn finish_part(&self, mut p: NewPart) -> Result<Written, WriteError> {
        let w = p.w.take().expect("an unfinished part");
        let (r, sink) = w.finish().map_err(|e| stream_err(e, &p.tmp))?;
        sink.f.sync_all().map_err(io_err("sync", &p.tmp))?;
        drop(sink);
        self.fs
            .rename(&p.tmp, &p.path)
            .map_err(io_err("rename", &p.tmp))?;
        p.renamed = true;
        Ok(Written(r))
    }

    /// Streams whole parts to their files; on an error the parts this call renamed are removed again.
    pub fn write_parts(&self, parts: &[Part]) -> Result<Vec<Written>, WriteError> {
        let mut out = Vec::with_capacity(parts.len());
        let r = (|| {
            for p in parts {
                let mut n = self.new_part(p.head())?;
                let w = n.w.as_mut().expect("an unfinished part");
                part::push_runs(w, &p.runs).map_err(|e| stream_err(e, &n.tmp))?;
                out.push(self.finish_part(n)?);
            }
            Ok(())
        })();
        if let Err(e) = r {
            self.remove_written(&out);
            return Err(e);
        }
        Ok(out)
    }

    /// Removes parts finished by [`TreeFiles::finish_part`] that no root lists (Q-2421).
    pub fn remove_written(&self, parts: &[Written]) {
        for p in parts {
            let _ = self
                .fs
                .remove_file(&self.dir.join(part_name(self.id.generation, p.0.file_id)));
        }
    }
}
