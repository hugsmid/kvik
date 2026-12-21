//! The [`LiveSession`] handle (`docs/api.md` Live reads).

use std::time::Duration;

use super::reader::{Reader, ReaderInner};
use crate::error::QueryError;
use crate::read::{LiveId, LiveOptions, Query, Resolution, SessionOptions, UpdateBatch, View};
use crate::types::Position;

/// Where a `Tail` of `q` delivers above, resolved by `reader`; `None` for every other read and `Start::Now`.
fn tail_start(reader: &Reader, q: &Query) -> Result<Option<Position>, QueryError> {
    match q {
        Query::Tail { start, .. } => reader.tail_start(*start),
        _ => Ok(None),
    }
}

/// Live reads sharing cuts (the query design's section 3.6): each [`Query`] opened gets the result at the cut of its
/// `Opened`, then the changes as new data becomes durable, every live read of the session at one cut per batch.
/// There is no thread and no queue: [`LiveSession::next`] computes the batch when called. Dropping the session
/// cancels every live read.
#[derive(Debug)]
pub struct LiveSession {
    inner: Inner,
}

#[derive(Debug)]
enum Inner {
    Model(crate::backend::live::Session, Box<Reader>),
    Durable(Box<Durable>),
}

/// The store's own reader is opened at the first batch, so reads opened before it wait here.
#[derive(Debug)]
struct Durable {
    reader: Reader,
    opts: SessionOptions,
    pending: Vec<(LiveId, Query, LiveOptions, Option<Position>)>,
    session: Option<crate::durable::read::live::Session>,
    last_id: u64,
    #[cfg(test)]
    every: bool,
}

impl LiveSession {
    pub(crate) fn new(reader: &Reader, opts: SessionOptions) -> Result<Self, QueryError> {
        opts.check()?;
        let inner = match &reader.inner {
            ReaderInner::Model(s) => Inner::Model(
                crate::backend::live::Session::new(s.clone()),
                Box::new(reader.clone()),
            ),
            _ => Inner::Durable(Box::new(Durable {
                reader: reader.clone(),
                opts,
                pending: Vec::new(),
                session: None,
                last_id: 0,
                #[cfg(test)]
                every: false,
            })),
        };
        Ok(LiveSession { inner })
    }

    /// Opens a live read; its `Opened` comes with the next batch, at that batch's cut. A selection by a pattern
    /// outside the routing grammar, or `max_rows` of 0, is [`QueryError::Invalid`]. A `Tail` from a start other
    /// than `Now` is resolved here, so a time is taken as of this call; it opens only before the session's first
    /// batch, else [`QueryError::Invalid`], and a saved point the resets since leave unknown is
    /// [`QueryError::UnknownPoint`] (Q-10781, Q-10782).
    pub fn open(&mut self, query: Query, options: LiveOptions) -> Result<LiveId, QueryError> {
        if options.max_rows == 0 {
            return Err(QueryError::Invalid {
                reason: "max_rows is 0".into(),
            });
        }
        // An `At` of a series the store does not know is refused now, never by every later batch.
        check(&query)?;
        let reader = match &self.inner {
            Inner::Model(_, r) => &**r,
            Inner::Durable(d) => &d.reader,
        };
        match &query {
            Query::At { series, .. } | Query::Buckets { series, .. } => {
                reader.series(*series)?;
            }
            // Its aggregate and zone are checked by the static read, so that no batch fails on them (Q-11502).
            Query::Calendar { .. } => {
                reader.snapshot()?.read(&query)?;
            }
            Query::Window { .. } => too_large(reader, reader.snapshot()?.read(&query)?)?,
            _ => {}
        }
        match &mut self.inner {
            Inner::Model(s, reader) => {
                let start = tail_start(reader, &query)?;
                s.open(query, start)
            }
            Inner::Durable(d) => {
                check(&query)?;
                let start = tail_start(&d.reader, &query)?;
                match &mut d.session {
                    Some(s) => s.open(LiveId(d.last_id + 1), query, options, start)?,
                    None => d
                        .pending
                        .push((LiveId(d.last_id + 1), query, options, start)),
                }
                d.last_id += 1;
                Ok(LiveId(d.last_id))
            }
        }
    }

    /// Ends a live read: nothing more is sent for it. Returns whether it was open.
    pub fn cancel(&mut self, id: LiveId) -> bool {
        match &mut self.inner {
            Inner::Model(s, _) => s.cancel(id),
            Inner::Durable(d) => match &mut d.session {
                Some(s) => s.cancel(id),
                None => {
                    let n = d.pending.len();
                    d.pending.retain(|(k, ..)| *k != id);
                    d.pending.len() != n
                }
            },
        }
    }

    /// The next batch, waiting up to `timeout` for one: `None` if nothing changed by then. A batch comes when new
    /// data became durable, a live read was opened, or a result changes with `now` alone, and at least
    /// `min_batch_interval` after the previous one. An error of the shared tail read ([`QueryError::NotAvailable`]
    /// for a segment that cannot be read, Q-951) is returned at every call it lasts, never passed over.
    pub fn next(&mut self, timeout: Duration) -> Result<Option<UpdateBatch>, QueryError> {
        match &mut self.inner {
            Inner::Model(s, _) => s.next(timeout),
            Inner::Durable(d) => {
                if d.session.is_none() {
                    let r = d.reader.durable().expect("a durable reader")?;
                    let mut s =
                        crate::durable::read::live::Session::new(r, d.reader.progress(), d.opts);
                    for (id, q, o, start) in d.pending.drain(..) {
                        s.open(id, q, o, start)?;
                    }
                    #[cfg(test)]
                    {
                        s.every = d.every;
                    }
                    d.session = Some(s);
                }
                d.session.as_mut().expect("opened above").next(timeout)
            }
        }
    }
}

#[cfg(test)]
impl LiveSession {
    /// Has the durable session rung by every round, as before Q-1118; called before its first `next`.
    pub(crate) fn every_round(&mut self) {
        if let Inner::Durable(d) = &mut self.inner {
            d.every = true;
        }
    }

    /// The durable session, once a `next` opened it.
    pub(crate) fn durable_mut(&mut self) -> Option<&mut crate::durable::read::live::Session> {
        match &mut self.inner {
            Inner::Durable(d) => d.session.as_mut(),
            Inner::Model(..) => None,
        }
    }

    /// Calls of the durable session's `try_batch`.
    pub(crate) fn turns(&self) -> u64 {
        match &self.inner {
            Inner::Durable(d) => d.session.as_ref().map_or(0, |s| s.turns),
            Inner::Model(..) => 0,
        }
    }
}

pub(crate) fn check(q: &Query) -> Result<(), QueryError> {
    match q {
        Query::Latest(sel) | Query::Tail { sel, .. } => sel.check(),
        // A read as of a position or time is fixed by definition (the query design's section 2.1).
        Query::Facts {
            sel,
            view: View::Current | View::History,
            ..
        } => sel.check(),
        Query::At {
            view: View::Current | View::History,
            ..
        } => Ok(()),
        Query::Buckets {
            range, resolution, ..
        } => {
            let q = |e: crate::backend::Error| e.query();
            let (a, b) = crate::rules::chart_range(*range).map_err(q)?;
            if let Resolution::Step(d) = resolution {
                crate::rules::fixed_step(*d, a, b).map_err(q)?;
            }
            Ok(())
        }
        Query::Calendar { .. } => Ok(()),
        Query::Window { window, .. }
            if crate::durable::read::live::rolling_width(window).is_some() =>
        {
            Ok(())
        }
        q => Err(QueryError::NotLive {
            shape: q.shape(),
            how: "live",
        }),
    }
}

/// A live `Window` whose readings at open would not fit the reader's idle grant, the source's bound, is refused (Q-8339).
fn too_large(reader: &Reader, a: crate::read::ReadAnswer) -> Result<(), QueryError> {
    let crate::read::ReadAnswer::Window(w) = a else {
        return Ok(());
    };
    let Some(r) = reader.durable() else {
        return Ok(());
    };
    let grant = crate::durable::windows::sourced::room(r?.memory().idle_rows());
    let each = std::mem::size_of::<crate::fold::Reading>() as u64;
    let bytes = w.count.saturating_mul(each);
    if bytes > grant {
        return Err(QueryError::WindowTooLarge {
            readings: usize::try_from(w.count).unwrap_or(usize::MAX),
            bytes: usize::try_from(bytes).unwrap_or(usize::MAX),
        });
    }
    Ok(())
}
