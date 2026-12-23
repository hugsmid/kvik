//! The on-disk log format of the kvik time-series store: log segment files, their blocks and checksums, and the
//! durable mark, as specified in `docs/format.md` Part A.
//!
//! - [`header`]: the 64-byte file header (A.1).
//! - [`block`]: block framing and checksums (A.2).
//! - [`body`]: the bodies the container reads itself: the data block prefix, commit, segment index, trailer and end
//!   marker (A.5 to A.9).
//! - [`facts`], [`entries`]: typed facts and entries bodies, their canonical encoders and checked decoders (A.5,
//!   A.6).
//! - [`content`]: a batch as typed content, split into blocks canonically and decoded back (A.4, A.7).
//! - [`batch`]: framing a batch and deciding whether one is complete (A.4, A.7).
//! - [`scan`]: reading a segment up to the durable mark or to its end, with resynchronisation past invalid regions,
//!   the tail and the seal (A.2, A.4, A.9).
//! - [`segment`]: the life cycle of a segment as bytes, and the states recovery may find (A.4).
//! - [`setaside`]: the positions a restore set aside (`spec.md` §8 Restore).
//! - [`mark`]: the durable mark's slots (A.10).
//! - [`manifest`]: the manifest's records as far as the log's start needs them (A.14).
//! - [`name`]: segment file names (A.12).
//! - [`registry`]: the registry file (A.16): the registry entries of the kept log with their positions, and an id
//!   floor.
//! - [`store`]: the store directory, its descriptor and lock (A.12).
//! - [`reader`]: a reader process: the log up to the durable mark, tailed as the mark moves, without the lock
//!   (`spec.md` §7 Readers).
//! - [`lease`]: reader leases and the writer's view of them (A.15).
//! - [`directory`]: the derived log directory, series directory and status file (A.18).
//! - [`writer`]: the commit path: group commit, sync, the durable mark, positions, segment creation and sealing
//!   (`spec.md` §3).
//! - [`fs`]: the file-system seam every file operation goes through (A.13).
//!
//! ```
//! use kvik_log::batch::{BatchBuilder, SegmentIdentity};
//! use kvik_log::block::block_type;
//! use kvik_log::body::DataPrefix;
//! use kvik_log::scan::{ScanLimit, Tail, scan};
//! use kvik_log::segment::SegmentImage;
//!
//! let id = SegmentIdentity { store_id: [1; 16], file_id: 1, generation: 0 };
//! let mut seg = SegmentImage::create_ahead(id, 0, 4096).unwrap();
//! seg.take_into_use(1).unwrap();
//! // An entries block holding one alias entry (A.6): type 3, length 16, field 1 (series 7), field 2 ("a").
//! let mut body = vec![0u8; 24];
//! DataPrefix { first_sequence: 1, received_at: 10, count: 1 }.write(&mut body);
//! body.extend_from_slice(&[3, 0, 0, 0, 16, 0, 0, 0]);
//! body.extend_from_slice(&[1, 0, 4, 0, 7, 0, 0, 0, 2, 0, 1, 0, b'a', 0, 0, 0]);
//! let mut batch = BatchBuilder::new();
//! batch.push(block_type::ENTRIES, body).unwrap();
//! let at = seg.append(&batch, 11).unwrap();
//!
//! let report = scan(seg.bytes(), &id, ScanLimit::End).unwrap();
//! assert_eq!(report.batches.len(), 1);
//! assert_eq!(report.batches[0].offset, at);
//! assert_eq!(report.tail, Some(Tail::Clean { offset: report.batches[0].end() }));
//!
//! // A reader process reads only up to the mark's offset.
//! let report = scan(seg.bytes(), &id, ScanLimit::Mark(at)).unwrap();
//! assert!(report.batches.is_empty());
//! ```

#![forbid(unsafe_code)]

pub mod batch;
pub mod block;
pub mod body;
mod bytes;
pub mod content;
mod content_error;
pub mod crc;
pub mod cursor;
pub mod directory;
pub mod entries;
mod error;
pub mod facts;
pub mod fs;
#[doc(hidden)]
pub mod fuzz;
pub mod header;
pub mod lease;
pub mod manifest;
pub mod mark;
pub mod name;
pub mod published;
pub mod reader;
pub mod registry;
pub mod reseal;
mod rle;
pub mod scan;
pub mod sealed_check;
pub mod segment;
pub mod series_batches;
pub mod setaside;
pub mod store;
#[doc(hidden)]
pub mod utf8;
pub mod writer;

pub use content_error::{BodyError, ContentError};
pub use error::{Element, EncodeError, FormatError, NEWER_VERSION, Refusal};

/// The major format version this crate reads and writes.
pub const FORMAT_MAJOR: u8 = 1;
/// The minor format version this crate writes.
pub const FORMAT_MINOR: u16 = 0;
