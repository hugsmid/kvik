//! Taking a handle for a consumer (`docs/api.md` `Store::consumer`): the position before its start, a saved point
//! judged against the resets since, and how a new, a lost and a known consumer start.

use kvik_log::writer::Position as LogPos;

use super::cursors::Due;
use super::{Ctx, Deliverer, StartRead, next};
use crate::backend::Error;
use crate::consume::{ResyncCause, Start};
use crate::durable::index::log_pos;
use crate::durable::saved;
use crate::types::{PointCheck, ResetStamp, SavedPoint};

impl Deliverer {
    /// The position before a start (`spec.md` §4 New consumer, Resync): the last position for `start: now`, the
    /// last position committed before `T` for `start: time` (the position before the first fact at or after `T`),
    /// and for `start: position` the saved point judged against the resets since it was read: kept, its position;
    /// void above X, X. An unknown point refuses the registration.
    fn start_point(&self, start: Start, read: Option<&StartRead>) -> Result<LogPos, Error> {
        match start {
            Start::Now => Ok(self.head),
            Start::Time(t) => Ok(self.position_before(t, read)?.min(self.head)),
            Start::Position(p) => self.judge(p),
        }
    }

    /// A saved point judged against the current mark (`spec.md` §7 Readers): kept, its position; void above X, X;
    /// both lowered to the last position (Q-1401). The same answer as `Reader::check`.
    fn judge(&self, point: SavedPoint) -> Result<LogPos, Error> {
        let reader = self.reader.borrow();
        let (current, lost) = reader
            .as_ref()
            .map_or((ResetStamp::default(), &[][..]), |r| {
                let st = r.state().stamp;
                (
                    ResetStamp {
                        sequence: st.sequence,
                        nonce: st.nonce,
                    },
                    r.lost_ranges(),
                )
            });
        let entries = self.entries.iter().map(|(p, e)| (*p, e));
        let x = match saved::check(point, self.head.generation, current, entries, lost) {
            PointCheck::Kept => log_pos(point.position),
            PointCheck::VoidAbove(x) => log_pos(x),
            PointCheck::Unknown => return Err(Error::UnknownPoint),
        };
        Ok(x.min(self.head))
    }

    /// Whether `name` would be a new consumer; refused while a handle for it is live or being taken, and with no slot
    /// free for a new one.
    fn slot(&self, name: &str) -> Result<bool, Error> {
        let known = self.consumers.get(name);
        if known.is_some_and(|rt| rt.handle) || self.taking.contains(name) {
            return Err(Error::ConsumerInUse(name.to_string()));
        }
        let taking = self.taking.iter();
        let coming = taking.filter(|n| !self.consumers.contains_key(*n)).count();
        if known.is_none() && self.consumers.len() + coming >= self.max_consumers {
            return Err(Error::TooManyConsumers(self.max_consumers));
        }
        Ok(known.is_none())
    }

    /// The position before the start of a consumer that is new or has no cursor file; `None` for one that resumes.
    fn first_point(
        &self,
        name: &str,
        new: bool,
        start: Start,
        read: Option<&StartRead>,
    ) -> Result<Option<LogPos>, Error> {
        if new || self.consumers[name].dormant {
            self.start_point(start, read).map(Some)
        } else {
            Ok(None)
        }
    }

    /// Checks all that [`Deliverer::take`] refuses, with `read` as [`Deliverer::start_job`] asked for it, and holds
    /// the slot and the name until
    /// [`Deliverer::end_taking`], while the take commits its routing change.
    pub(crate) fn begin_taking(
        &mut self,
        name: &str,
        start: Start,
        read: Option<&StartRead>,
    ) -> Result<(), Error> {
        let new = self.slot(name)?;
        self.first_point(name, new, start, read)?;
        self.taking.insert(name.to_string());
        Ok(())
    }

    pub(crate) fn end_taking(&mut self, name: &str) {
        self.taking.remove(name);
    }

    /// Takes a handle for a consumer (`docs/api.md` `Store::consumer`; Q-131, Q-95):
    /// - a new consumer starts after the position before its start, with no resync (it has nothing to forget), its
    ///   cursor file written at once naming that position; facts after it up to the last position are replayed;
    /// - one whose cursor file was missing or unreadable at the start is first sent a resync of cause `NoCursor`
    ///   whose `forget_above` is the position before its start, carrying each funnel's state (its latches are lost),
    ///   then continues from there;
    /// - one taken again before it confirmed that resync is sent it again, with the same `forget_above` (Q-1450);
    /// - one taken again in this run resumes from its confirmed cursor, and one with a cursor file as set up at the
    ///   start, whatever `start`;
    /// - in a restored store, the resync of one with no cursor to resume is of cause `GenerationChanged`, not
    ///   `NoCursor`, and follows a `GenerationChanged` delivery each time (Q-8960, Q-9182).
    ///
    /// `read` is the read [`Deliverer::start_job`] asked for in this turn or before it. Returns when the cursor file is
    /// due to be written.
    pub(super) fn take(
        &mut self,
        name: &str,
        start: Start,
        read: Option<&StartRead>,
        ctx: &Ctx<'_>,
    ) -> Result<Option<Due>, Error> {
        let new = self.slot(name)?;
        let head = self.head;
        let lost = !new && self.consumers[name].dormant;
        let point = self.first_point(name, new, start, read)?;
        let rt = self.consumers.entry(name.to_string()).or_default();
        let retake = rt.attached;
        let again = rt.attached.then_some(rt.forget).flatten();
        if rt.attached {
            // The consumer process restarted (Q-95 (b)): what it was handed is dropped and it resumes from its
            // confirmed cursor, with its latches, as after downtime.
            rt.queue.clear();
            rt.parts.clear();
            rt.unconfirmed.clear();
            rt.gate = None;
            rt.runners.clear();
            rt.emitted.clear();
            rt.evaluated.clear();
            rt.reset_open = false;
            rt.passes_from = None;
            rt.paused = false;
            rt.read_failed = None;
            rt.closing = None;
            rt.view = None;
            rt.behind = Some(next(rt.cursor));
            rt.resume = Some(head);
        }
        rt.handle = true;
        rt.attached = true;
        self.gate_take(name, retake, ctx);
        self.queue_gate_loss(name);
        let rt = self.consumers.get_mut(name).expect("inserted above");
        let Some(point) = point.or(again) else {
            return Ok(None);
        };
        rt.dormant = false;
        rt.resume = None;
        rt.cursor = point;
        rt.behind = (point < head).then(|| next(point));
        if lost || again.is_some() {
            rt.latches.clear();
            rt.forget = Some(point);
            // Nothing is read from the log until the resync is confirmed, as the model's `awaiting` (Q-1450): a fact
            // committed meanwhile is caught up after it, replayed.
            rt.paused = true;
            let cause = if self.restored.is_some() {
                ResyncCause::GenerationChanged
            } else {
                ResyncCause::NoCursor
            };
            self.issue_resync(name, cause, Some(point), point, false, ctx);
            return Ok(None);
        }
        rt.touch();
        self.sync_runners(name, ctx.mono);
        Ok(Some(Due::Now))
    }
}
