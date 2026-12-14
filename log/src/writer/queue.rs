//! The bounded ingest queue (`spec.md` §3 Back-pressure) and how a batch is taken from it (`format.md` A.4 Sizes).

use std::collections::VecDeque;

use super::{Call, MAX_CALL_BYTES};

/// Where the writer takes the calls of its next batch from.
pub trait CallSource {
    /// Whether no call waits.
    fn is_empty(&self) -> bool;
    /// Takes whole calls, in order, while their data blocks stay within `max_bytes`; always at least one call if
    /// any waits.
    fn take(&mut self, max_bytes: u64) -> Vec<Call>;
    /// Puts calls taken by [`CallSource::take`] back at the front, in the same order.
    fn put_back(&mut self, calls: Vec<Call>);
    /// The wall clock read after the last [`CallSource::take`], so after every call it took was queued: a batch's
    /// `received_at` is no earlier (`spec.md` §2.2 `received_at`, §2.3 As-of time; Q-1070). A source fed from other
    /// threads must implement it; `None` keeps the step's own read.
    fn taken_at(&self) -> Option<i64> {
        None
    }
}

/// The queue is full: a call must wait (`emit`) or is refused as busy (`try_emit`).
#[derive(Debug)]
pub struct QueueFull(pub Call);

/// A bounded queue of calls, counted in entries (`limits.ingest_queue`, default 65,536) and in data-block bytes
/// (`limits.ingest_queue_bytes`, default 64 MiB, Q-115 (n)).
#[derive(Debug)]
pub struct IngestQueue {
    calls: VecDeque<Call>,
    entries: usize,
    capacity: usize,
    bytes: u64,
    max_bytes: u64,
    next_id: u64,
}

impl IngestQueue {
    /// An empty queue holding at most `capacity` entries and `max_bytes` data-block bytes.
    pub fn new(capacity: usize, max_bytes: u64) -> Self {
        Self {
            calls: VecDeque::new(),
            entries: 0,
            capacity,
            bytes: 0,
            max_bytes,
            next_id: 1,
        }
    }

    /// Queues a call and returns its id, unless it would take the queue past either bound. A call larger than a
    /// whole bound is accepted into an empty queue (calls are limited when made).
    pub fn push(&mut self, mut call: Call) -> Result<u64, QueueFull> {
        if !self.has_room(call.len(), call.data_len()) {
            return Err(QueueFull(call));
        }
        call.id = self.next_id;
        self.next_id += 1;
        self.entries += call.len();
        self.bytes += call.data_len();
        self.calls.push_back(call);
        Ok(self.next_id - 1)
    }

    /// Entries queued.
    pub fn depth(&self) -> usize {
        self.entries
    }

    /// Data-block bytes queued.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Whether a call of `len` entries and `bytes` data-block bytes would be accepted now.
    pub fn has_room(&self, len: usize, bytes: u64) -> bool {
        self.calls.is_empty()
            || (self.entries + len <= self.capacity && self.bytes + bytes <= self.max_bytes)
    }

    /// Whether any call of `len` entries would be accepted now, whatever its bytes (at most [`MAX_CALL_BYTES`]).
    pub fn has_room_for_any(&self, len: usize) -> bool {
        self.has_room(len, MAX_CALL_BYTES.min(self.max_bytes))
    }

    /// Removes every queued call.
    pub fn drain(&mut self) -> Vec<Call> {
        self.entries = 0;
        self.bytes = 0;
        self.calls.drain(..).collect()
    }
}

impl CallSource for IngestQueue {
    fn is_empty(&self) -> bool {
        self.calls.is_empty()
    }

    fn take(&mut self, max_bytes: u64) -> Vec<Call> {
        let mut out = Vec::new();
        let mut bytes = 0u64;
        while let Some(c) = self.calls.front() {
            // A call holding a recovery entry is alone in its batch (`format.md` A.6).
            let alone = c.is_alone() || out.first().is_some_and(Call::is_alone);
            if !out.is_empty() && (alone || bytes + c.data_len() > max_bytes) {
                break;
            }
            bytes += c.data_len();
            self.entries -= c.len();
            self.bytes -= c.data_len();
            out.extend(self.calls.pop_front());
        }
        out
    }

    fn put_back(&mut self, calls: Vec<Call>) {
        for c in calls.into_iter().rev() {
            self.entries += c.len();
            self.bytes += c.data_len();
            self.calls.push_front(c);
        }
    }
}
