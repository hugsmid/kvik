//! What a batch is computed at, and what can give a session its next batch.

use super::*;

/// What can give the session its next batch: the members of its `Latest`s and the series its `Tail`s select, by
/// the registry at `v` or at a `Tail`'s position, and the members alone, whose staleness a refresh changes; anything
/// while a read is not yet opened.
pub(super) fn reach(reads: &BTreeMap<LiveId, Read>, v: &View) -> (Reach, Reach) {
    let registry = latest::registry(v);
    let mut ids = BTreeSet::new();
    let mut members = BTreeSet::new();
    for r in reads.values() {
        match r {
            Read::Latest(l) if l.opened => members.extend(l.members.iter().map(|s| s.0)),
            Read::Tail(t) if t.opened => {
                for s in registry.iter().chain(t.names.iter()) {
                    let id = s.def.id;
                    if selects(&t.sel, registry, id) || selects(&t.sel, &t.names, id) {
                        ids.insert(id);
                    }
                }
            }
            Read::Facts(f) if f.opened => ids.extend(f.members.iter().map(|s| s.0)),
            Read::At(a) if a.shown.is_some() => {
                ids.insert(a.series.0);
            }
            Read::Buckets(b) if b.shown.is_some() => {
                ids.insert(b.series.0);
            }
            Read::Calendar(c) if c.shown.is_some() => {
                ids.insert(c.series.0);
            }
            Read::Window(w) if w.shown.is_some() => {
                ids.insert(w.series.0);
            }
            _ => return (Reach::All, Reach::All),
        }
    }
    ids.extend(&members);
    (Reach::Series(ids), Reach::Series(members))
}

/// What a batch is computed at: the view, the cut (its durable position, or one inside its round) and `now`.
pub(super) struct At<'a> {
    pub(super) r: &'a Arc<DurableReader>,
    pub(super) v: &'a Arc<View>,
    pub(super) cut: LogPos,
    pub(super) inside: bool,
    pub(super) now: i64,
    /// When a state that cannot tell is judged again: a batch cannot come sooner than the interval.
    pub(super) unsure: i64,
}

impl At<'_> {
    pub(super) fn registry(&self) -> Cow<'_, Registry> {
        if self.inside {
            Cow::Owned(self.v.latest().registry_at(self.cut))
        } else {
            Cow::Borrowed(latest::registry(self.v))
        }
    }

    pub(super) fn live(&self, id: SeriesId) -> Result<Live, QueryError> {
        if self.inside {
            latest::live_upto(self.r, self.v, id, (self.now, self.cut))
        } else {
            latest::live(self.r, self.v, id, self.now)
        }
    }

    /// When series `id`, whose live state is `live`, may change with no new fact: a fact falling due or its
    /// staleness passing.
    pub(super) fn due(&self, registry: &Registry, id: SeriesId, live: &Live) -> Option<i64> {
        let s = registry.get(id.0)?;
        let p = windows::params(&s.def);
        let versioned = s.def.versioning != Versioning::None;
        let state = self
            .v
            .latest()
            .due(id.0, versioned, &p, (self.now, self.unsure));
        let stale = match (live, p.staleness) {
            (Live::Value(v), Some(limit)) if !v.stale => Some(
                match (p.timing, self.r.clocks().since_refresh(id.0)) {
                    (KmTiming::Observed, Some(d)) => self.now.saturating_add(limit - d.min(limit)),
                    (KmTiming::Observed, None) => v.fact.received_at.0.saturating_add(limit),
                    _ => v.fact.t.0.saturating_add(limit),
                }
                .saturating_add(1),
            ),
            _ => None,
        };
        state.into_iter().chain(stale).min()
    }

    pub(super) fn resolve(&self, sel: &Selection, registry: &Registry) -> Vec<SeriesId> {
        let known: Vec<(SeriesId, &[String], bool)> = registry
            .iter()
            .map(|s| (SeriesId(s.def.id), s.names.as_slice(), s.retired()))
            .collect();
        sel.resolve(&known)
    }
}
