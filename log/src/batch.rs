//! Batches: data blocks followed by one commit block (`format.md` A.4, A.7).
//!
//! The batch layer (roadmap 4.3) produces the bodies of facts and entries blocks; this module frames them, counts
//! their sequences and computes the commit block, and on reading decides whether a batch is complete.

use crate::block::{BLOCK_HEADER_LEN, BlockFault, BlockHeader, RawBlock, block_type, encode_block};
use crate::body::{COMMIT_LEN, Commit, DataPrefix, undefined_commit_flags};
use crate::content::{DataBody, decode_block};
use crate::content_error::BodyError;
use crate::crc::Crc32c;
use crate::error::{Element, EncodeError, FormatError};
use crate::scan::Reads;

/// The most bytes of data blocks in one batch (A, common rules: a batch is at most 8 MiB of data blocks plus its
/// commit block).
pub const MAX_BATCH_DATA: u64 = 8 << 20;

/// What a segment's batches are checked against: the store's id (from the store descriptor) and the file id and
/// generation (from the file name, `format.md` A.12). They are taken from outside the file because the header may be
/// invalid while complete batches follow it (A.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SegmentIdentity {
    /// The store's id.
    pub store_id: [u8; 16],
    /// The segment's file id.
    pub file_id: u64,
    /// The generation in which the segment was created.
    pub generation: u32,
}

/// A data block of a complete batch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DataBlock<'a> {
    /// The block.
    pub block: RawBlock<'a>,
    /// The prefix of a facts or entries block; `None` for a skipped block of unknown type.
    pub prefix: Option<DataPrefix>,
}

/// A complete batch (`format.md` A.7).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Batch<'a> {
    /// File offset of the first block header (`o` in A.7).
    pub offset: u64,
    /// The data blocks, in order.
    pub blocks: Vec<DataBlock<'a>>,
    /// The commit block body.
    pub commit: Commit,
}

impl Batch<'_> {
    /// File offset of the commit block header.
    pub fn commit_offset(&self) -> u64 {
        self.offset + self.commit.batch_bytes
    }

    /// File offset just past the commit block: where the next batch starts.
    pub fn end(&self) -> u64 {
        self.commit_offset() + (BLOCK_HEADER_LEN + COMMIT_LEN) as u64
    }

    /// Entries in the batch.
    pub fn entry_count(&self) -> u64 {
        self.blocks
            .iter()
            .filter_map(|b| b.prefix)
            .map(|p| u64::from(p.count))
            .sum()
    }
}

/// Why no complete batch starts at an offset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BatchFault {
    /// A block that is not checksum-valid, or does not fit below the limit.
    Block(BlockFault),
    /// A checksum-valid data block whose body fails the checks of its type (A.2: cause 4, invalid content).
    Content,
    /// Checksum-valid blocks that do not form a complete batch (A.7: a disagreement with valid checksums).
    Disagreement,
}

pub(crate) enum BatchRead<'a> {
    /// The batch, and with `keep` its data bodies as the checks decoded them.
    Complete(Batch<'a>, Vec<DataBody>),
    Incomplete {
        fault: BatchFault,
    },
    Refused(FormatError),
}

/// How an unknown critical block, or a commit block with undefined flags (A.7), is treated while reading a batch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// At a block boundary reached from a valid position: refused at once (`format.md` A, common rules).
    AtOnce,
    /// At a candidate offset while resynchronising: refused only if the rest of the batch checks out (its commit
    /// block, `block_count`, `batch_bytes`, `batch_crc32c` and generation); otherwise the offset is not a batch
    /// (Q-105 (c)).
    IfBatchVerifies,
}

/// Reads the batch starting at `o`, accepting it only if it ends at or below `limit` and its first sequence is at
/// least `min_first`; with `keep`, also returns the bodies its checks decoded, so that it is decoded once.
pub(crate) fn read_batch<'a>(
    reads: &mut Reads<'a>,
    id: &SegmentIdentity,
    o: u64,
    limit: u64,
    min_first: u64,
    refusal: Refusal,
    keep: bool,
) -> BatchRead<'a> {
    read_batch_framed(
        reads, 0, id, o, limit, min_first, refusal, keep, false, None,
    )
}

/// [`read_batch`] on `bytes` holding the file from offset `base`: offsets and limits are the file's; the blocks of
/// the batch returned carry offsets into `bytes`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn read_batch_in<'a>(
    bytes: &'a [u8],
    base: u64,
    id: &SegmentIdentity,
    o: u64,
    limit: u64,
    min_first: u64,
    refusal: Refusal,
    keep: bool,
) -> BatchRead<'a> {
    read_batch_framed(
        &mut Reads::new(bytes),
        base,
        id,
        o,
        limit,
        min_first,
        refusal,
        keep,
        false,
        None,
    )
}

/// [`read_batch_in`] leaving the data bodies' checks of A.5 and A.6 to the caller, which must make them, as a lookup
/// does in [`crate::content::BatchContent::take_wanted`], so that each row is checked once.
#[allow(clippy::too_many_arguments)]
pub(crate) fn read_batch_in_unjudged<'a>(
    bytes: &'a [u8],
    base: u64,
    id: &SegmentIdentity,
    o: u64,
    limit: u64,
    min_first: u64,
    refusal: Refusal,
) -> BatchRead<'a> {
    read_batch_framed(
        &mut Reads::new(bytes),
        base,
        id,
        o,
        limit,
        min_first,
        refusal,
        false,
        true,
        None,
    )
}

/// [`read_batch`] of a batch whose data blocks a boundary read of this scan has already judged, each body passing
/// the checks of its type: the bodies are not checked again, so a kept body is checked once (Q-651); with `keep`,
/// each is decoded for its content outside the counted checks (Q-990).
pub(crate) fn read_judged_batch<'a>(
    reads: &mut Reads<'a>,
    id: &SegmentIdentity,
    o: u64,
    limit: u64,
    min_first: u64,
    keep: bool,
) -> BatchRead<'a> {
    read_batch_framed(
        reads,
        0,
        id,
        o,
        limit,
        min_first,
        Refusal::AtOnce,
        keep,
        true,
        None,
    )
}

/// [`read_judged_batch`] of a resynchronisation candidate whose blocks up to its commit block a boundary read has
/// judged, each passing; with the facts and entries body bytes that [`framing_holds`] and then [`read_batch`] would
/// have checked and not kept, which the caller charges (Q-873).
pub(crate) fn read_remembered_batch<'a>(
    reads: &mut Reads<'a>,
    id: &SegmentIdentity,
    o: u64,
    limit: u64,
    min_first: u64,
    keep: bool,
) -> (BatchRead<'a>, u64) {
    let mut framed = 0;
    let r = read_batch_framed(
        reads,
        0,
        id,
        o,
        limit,
        min_first,
        Refusal::IfBatchVerifies,
        keep,
        true,
        Some(&mut framed),
    );
    let failed = if matches!(r, BatchRead::Complete(..)) {
        0
    } else {
        framed
    };
    (r, failed)
}

/// [`read_blocks`] into the scan's spare list of blocks, which a read that keeps no batch hands back, so a long
/// failed read does not allocate its list again.
#[allow(clippy::too_many_arguments)]
fn read_batch_framed<'a>(
    reads: &mut Reads<'a>,
    base: u64,
    id: &SegmentIdentity,
    o: u64,
    limit: u64,
    min_first: u64,
    refusal: Refusal,
    keep: bool,
    judged: bool,
    framed: Option<&mut u64>,
) -> BatchRead<'a> {
    let mut blocks = std::mem::take(&mut reads.spare);
    blocks.clear();
    let r = read_blocks(
        reads,
        base,
        id,
        o,
        limit,
        min_first,
        refusal,
        keep,
        judged,
        framed,
        &mut blocks,
    );
    if !matches!(r, BatchRead::Complete(..)) {
        blocks.clear();
        reads.spare = blocks;
    }
    r
}

/// `framed`, if given, is set to the facts and entries body bytes once the framing holds.
#[allow(clippy::too_many_arguments)]
fn read_blocks<'a>(
    reads: &mut Reads<'a>,
    base: u64,
    id: &SegmentIdentity,
    o: u64,
    limit: u64,
    min_first: u64,
    refusal: Refusal,
    keep: bool,
    judged: bool,
    framed: Option<&mut u64>,
    blocks: &mut Vec<DataBlock<'a>>,
) -> BatchRead<'a> {
    let incomplete = |fault| BatchRead::Incomplete { fault };
    let (Some(rel), Some(limit)) = (o.checked_sub(base), limit.checked_sub(base)) else {
        return incomplete(BatchFault::Block(BlockFault::Header));
    };
    let mut crc = Crc32c::new();
    crc.update(&id.store_id);
    crc.update(&id.file_id.to_le_bytes());
    crc.update(&o.to_le_bytes());
    let mut unknown_critical = None;
    let mut recovery = false;
    let mut bodies = Vec::new();
    let mut pos = rel;
    let commit_block = loop {
        // Sizes are judged on the header, before the body is checksummed: a data block that would take the batch
        // past 8 MiB, or a commit block of another length, ends the batch here.
        if let Some(h) = reads.peek(pos, limit) {
            let too_long = match h.block_type {
                block_type::COMMIT => h.body_len as usize != COMMIT_LEN,
                _ => pos - rel + h.block_len() > MAX_BATCH_DATA,
            };
            if too_long {
                let fault = if h.block_type == block_type::COMMIT {
                    BatchFault::Content
                } else {
                    BatchFault::Disagreement
                };
                return incomplete(fault);
            }
        }
        let b = match reads.block(pos, limit) {
            Ok(b) => b,
            Err(f) => return incomplete(BatchFault::Block(f)),
        };
        let t = b.header.block_type;
        let prefix = match t {
            block_type::COMMIT => break b,
            // The body checks of A.5 and A.6; an unknown critical element inside is refused like an unknown
            // critical block.
            block_type::FACTS | block_type::ENTRIES if judged => {
                let Ok(p) = DataPrefix::decode(t, b.body) else {
                    return incomplete(BatchFault::Content);
                };
                recovery |= t == block_type::ENTRIES && crate::entries::holds_recovery(b.body);
                Some(p)
            }
            block_type::FACTS | block_type::ENTRIES => match reads.check_body(t, b.body, keep) {
                Ok((p, r, body)) => {
                    recovery |= r;
                    bodies.extend(body);
                    Some(p)
                }
                Err(BodyError::Unsupported(element)) => {
                    let refused = FormatError::Unsupported {
                        offset: base + pos,
                        element,
                    };
                    if refusal == Refusal::AtOnce {
                        return BatchRead::Refused(refused);
                    }
                    unknown_critical.get_or_insert(refused);
                    None
                }
                Err(_) => return incomplete(BatchFault::Content),
            },
            // Seal blocks never belong to a batch.
            block_type::SEGMENT_INDEX | block_type::SERIES_BATCHES | block_type::TRAILER => {
                return incomplete(BatchFault::Disagreement);
            }
            _ if b.header.skippable() => None,
            _ => {
                let refused = FormatError::Unsupported {
                    offset: base + pos,
                    element: Element::BlockType(t),
                };
                if refusal == Refusal::AtOnce {
                    return BatchRead::Refused(refused);
                }
                unknown_critical.get_or_insert(refused);
                None
            }
        };
        // Bytes 0..12: without `header_crc32c`, which would cancel them out of the sum (Q-119).
        crc.update(&b.header_bytes[..12]);
        blocks.push(DataBlock { block: b, prefix });
        pos = b.next_offset();
    };
    let Ok(commit) = Commit::decode(commit_block.body) else {
        return incomplete(BatchFault::Content);
    };
    if let Some(flags) = undefined_commit_flags(commit_block.body) {
        let refused = FormatError::Unsupported {
            offset: base + commit_block.offset,
            element: Element::CommitFlags(flags),
        };
        if refusal == Refusal::AtOnce {
            return BatchRead::Refused(refused);
        }
        unknown_critical.get_or_insert(refused);
    }
    let framing_holds = !blocks.is_empty()
        && commit.block_count as usize == blocks.len()
        && commit.batch_bytes == commit_block.offset - rel
        && commit.generation == id.generation
        && commit.batch_crc32c == crc.finish();
    if !framing_holds {
        return incomplete(BatchFault::Disagreement);
    }
    if let Some(framed) = framed {
        *framed = blocks
            .iter()
            .filter(|b| {
                matches!(
                    b.block.header.block_type,
                    block_type::FACTS | block_type::ENTRIES
                )
            })
            .map(|b| u64::from(b.block.header.body_len))
            .sum();
    }
    if let Some(refused) = unknown_critical {
        return BatchRead::Refused(refused);
    }
    // Sequences are counted from the commit's first sequence; a skipped block takes none (Q-105 (b)). A reader
    // accepts any gap above the last kept sequence (A.4 Gaps). That a batch starts higher only after an invalid
    // region or with a recovery entry (A.7) is checked by the writer's recovery, roadmap 4.5 (Q-105 (d)).
    if commit.first_sequence < min_first.max(1) {
        return incomplete(BatchFault::Disagreement);
    }
    let received_at = blocks.iter().find_map(|b| b.prefix).map(|p| p.received_at);
    let mut next = Some(commit.first_sequence);
    for p in blocks.iter().filter_map(|b| b.prefix) {
        if Some(p.first_sequence) != next || Some(p.received_at) != received_at {
            return incomplete(BatchFault::Disagreement);
        }
        next = p.first_sequence.checked_add(u64::from(p.count));
    }
    // `next` is one past the last counted sequence; `None` is an overflow. A batch takes at least one sequence.
    if next.map(|n| n - 1) != Some(commit.last_sequence)
        || commit.last_sequence < commit.first_sequence
    {
        return incomplete(BatchFault::Disagreement);
    }
    // A recovery entry is the only entry of its batch (A.6).
    if recovery && commit.last_sequence != commit.first_sequence {
        return incomplete(BatchFault::Content);
    }
    // Decoded only once the batch is kept, so a read that keeps none does no work its charge leaves out (Q-990).
    if keep && judged {
        for d in blocks.iter().filter(|d| d.prefix.is_some()) {
            let Ok(body) = decode_block(d.block.header.block_type, d.block.body) else {
                return incomplete(BatchFault::Content);
            };
            bodies.push(body);
        }
    }
    BatchRead::Complete(
        Batch {
            offset: o,
            blocks: std::mem::take(blocks),
            commit,
        },
        bodies,
    )
}

/// Whether the blocks from `o` frame a batch, judged on block headers and the 48-byte commit body only: the commit
/// block is reached within 8 MiB of data blocks, and its `block_count`, `batch_bytes`, generation and
/// `batch_crc32c` hold. No data block body is checksummed, so this costs O(blocks); a candidate that passes it is a
/// batch image for this store, file and offset, and only then is read in full.
pub(crate) fn framing_holds(
    reads: &mut Reads<'_>,
    id: &SegmentIdentity,
    o: u64,
    limit: u64,
) -> bool {
    framing(reads, id, o, limit, o).is_some()
}

/// [`framing_holds`], with the body bytes of the facts and entries blocks that start below `stop` when it holds.
pub(crate) fn framing(
    reads: &mut Reads<'_>,
    id: &SegmentIdentity,
    o: u64,
    limit: u64,
    stop: u64,
) -> Option<u64> {
    let mut crc = Crc32c::new();
    crc.update(&id.store_id);
    crc.update(&id.file_id.to_le_bytes());
    crc.update(&o.to_le_bytes());
    let mut pos = o;
    let mut count: u64 = 0;
    let mut data = 0;
    loop {
        let (h, raw) = reads.peek_raw(pos, limit)?;
        match h.block_type {
            block_type::COMMIT => {
                if h.body_len as usize != COMMIT_LEN {
                    return None;
                }
                let b = reads.block(pos, limit).ok()?;
                let c = Commit::decode(b.body).ok()?;
                return (count >= 1
                    && u64::from(c.block_count) == count
                    && c.batch_bytes == pos - o
                    && c.generation == id.generation
                    && c.batch_crc32c == crc.finish())
                .then_some(data);
            }
            block_type::SEGMENT_INDEX | block_type::SERIES_BATCHES | block_type::TRAILER => {
                return None;
            }
            t => {
                if pos - o + h.block_len() > MAX_BATCH_DATA {
                    return None;
                }
                if pos < stop && matches!(t, block_type::FACTS | block_type::ENTRIES) {
                    data += u64::from(h.body_len);
                }
                crc.update(&raw[..12]);
                count += 1;
                pos += h.block_len();
            }
        }
    }
}

/// Builds the bytes of one batch from data block bodies.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BatchBuilder {
    blocks: Vec<(u8, u8, Vec<u8>)>,
}

impl BatchBuilder {
    /// An empty batch.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a facts or entries block. `body` starts with its [`DataPrefix`].
    pub fn push(&mut self, block_type: u8, body: Vec<u8>) -> Result<&mut Self, EncodeError> {
        if !matches!(block_type, block_type::FACTS | block_type::ENTRIES) {
            return Err(EncodeError::BlockType(block_type));
        }
        DataPrefix::decode(block_type, &body)
            .map_err(|_| EncodeError::DataPrefix(self.blocks.len()))?;
        self.blocks.push((block_type, 0, body));
        Ok(self)
    }

    /// Adds a block of a type this version does not know, as a later minor version would write it. For tests of
    /// the critical and ignorable rule.
    pub fn push_unknown(
        &mut self,
        block_type: u8,
        flags: u8,
        body: Vec<u8>,
    ) -> Result<&mut Self, EncodeError> {
        if block_type == 0 || block_type::is_known(block_type) {
            return Err(EncodeError::BlockType(block_type));
        }
        self.blocks.push((block_type, flags, body));
        Ok(self)
    }

    /// A builder that writes the blocks of `batch` again, types, flags and bodies unchanged.
    pub fn from_batch(batch: &Batch<'_>) -> Self {
        let blocks = batch.blocks.iter().map(|b| {
            (
                b.block.header.block_type,
                b.block.header.flags,
                b.block.body.to_vec(),
            )
        });
        Self {
            blocks: blocks.collect(),
        }
    }

    /// Whether the builder holds exactly these blocks `(type, flags, body)`.
    pub fn blocks_eq<'b>(&self, other: impl Iterator<Item = (u8, u8, &'b [u8])>) -> bool {
        let mut n = 0;
        for (i, (t, f, b)) in other.enumerate() {
            match self.blocks.get(i) {
                Some((t2, f2, bs2)) if *t2 == t && *f2 == f && bs2.as_slice() == b => n += 1,
                _ => return false,
            }
        }
        n == self.blocks.len()
    }

    /// Bytes of the data blocks when framed: their headers, bodies and padding, without the commit block.
    pub fn data_len(&self) -> u64 {
        self.blocks
            .iter()
            .map(|(_, _, b)| (BLOCK_HEADER_LEN + b.len().div_ceil(8) * 8) as u64)
            .sum()
    }

    /// Whether an entries block added so far holds a label change (A.8 bit 1), from the entry headers alone.
    pub(crate) fn holds_labels(&self) -> bool {
        self.blocks.iter().any(|(t, _, b)| {
            *t == block_type::ENTRIES
                && crate::entries::holds_entry_type(b, crate::entries::entry_type::LABEL)
        })
    }

    /// The types of the blocks added so far, in order.
    pub fn block_types(&self) -> impl Iterator<Item = u8> + '_ {
        self.blocks.iter().map(|b| b.0)
    }

    /// The first and last sequence of the batch, from its data block prefixes.
    pub fn sequences(&self) -> Result<(u64, u64), EncodeError> {
        let mut first = None;
        let mut next: Option<(u64, i64)> = None;
        for (i, (t, _, body)) in self.blocks.iter().enumerate() {
            let Ok(p) = DataPrefix::decode(*t, body) else {
                continue;
            };
            if let Some((n, r)) = next
                && (p.first_sequence != n || p.received_at != r)
            {
                return Err(EncodeError::NotConsecutive(i));
            }
            if p.first_sequence == 0 {
                return Err(EncodeError::DataPrefix(i));
            }
            first.get_or_insert(p.first_sequence);
            let n = p
                .first_sequence
                .checked_add(u64::from(p.count))
                .ok_or(EncodeError::NotConsecutive(i))?;
            next = Some((n, p.received_at));
        }
        match (first, next) {
            (Some(f), Some((n, _))) => Ok((f, n - 1)),
            _ => Err(EncodeError::EmptyBatch),
        }
    }

    /// The bytes of the batch at file offset `offset` of the segment `id`, its commit block included.
    pub fn encode(
        &self,
        id: &SegmentIdentity,
        offset: u64,
        commit_time: i64,
    ) -> Result<Vec<u8>, EncodeError> {
        if !offset.is_multiple_of(8) {
            return Err(EncodeError::Misaligned(offset));
        }
        let (first_sequence, last_sequence) = self.sequences()?;
        let mut out = Vec::new();
        let mut crc = Crc32c::new();
        crc.update(&id.store_id);
        crc.update(&id.file_id.to_le_bytes());
        crc.update(&offset.to_le_bytes());
        for (t, flags, body) in &self.blocks {
            let h: BlockHeader = encode_block(*t, *flags, body, &mut out)?;
            crc.update(&h.encode()[..12]);
        }
        // A batch holds at most 8 MiB of data blocks (A, common rules: sizes).
        if out.len() as u64 > MAX_BATCH_DATA {
            return Err(EncodeError::TooLarge);
        }
        let commit = Commit {
            generation: id.generation,
            block_count: self.blocks.len() as u32,
            first_sequence,
            last_sequence,
            commit_time,
            batch_bytes: out.len() as u64,
            batch_crc32c: crc.finish(),
        };
        encode_block(block_type::COMMIT, 0, &commit.encode(), &mut out)?;
        Ok(out)
    }
}
