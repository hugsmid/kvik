//! The end of a session left uncalled for longer than the reader's `cut_max_age` (Q-1013).

use super::*;
use crate::read::CloseReason;

impl Session {
    /// The batch that closes the session, if it was idle until this call. Judged once a call, before its turns count
    /// as polls: a call that itself waits longer than the age closes nothing. Given ahead of the catch-up, the batch
    /// interval and any wait, as no bell rings for an idle session.
    pub(super) fn close_idle(&mut self) -> Result<Option<UpdateBatch>, QueryError> {
        let Some(sub) = self.sub.filter(|_| !self.reads.is_empty()) else {
            return Ok(None);
        };
        let (r, mono) = (self.reader.clone(), self.mono());
        if !r.hub().polled(sub, mono, r.cut_max_age()) {
            return Ok(None);
        }
        // An error leaves it idle, to be closed by the next call.
        let v = r.snapshot()?;
        let b = closing(&self.reads, &v, r.now());
        r.end(v)?;
        self.reads.clear();
        self.leave();
        self.last_batch = Some(mono);
        Ok(Some(b))
    }
}

/// `Closed(Idle)` for every read, at `v`'s cut.
pub(super) fn closing(reads: &BTreeMap<LiveId, Read>, v: &View, now: i64) -> UpdateBatch {
    UpdateBatch {
        durable: pos(v.state().durable),
        now: Timestamp(now),
        events: reads
            .keys()
            .map(|id| (*id, LiveEvent::Closed(CloseReason::Idle)))
            .collect(),
    }
}
