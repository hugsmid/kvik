//! What a history's oracle knows of it, read from the store's files and the deliveries (Q-13660).

use super::*;

/// Where a batch lies.
pub(super) struct Place {
    pub(super) first: LogPos,
    pub(super) last: LogPos,
    pub(super) file_id: u64,
    pub(super) offset: u64,
}

/// The transitions handed out before a resync still unconfirmed.
#[derive(Clone, Copy, Debug)]
pub(super) enum Bound {
    /// Before a reset point: those below it.
    Below(mt::Position),
    /// Before the resync that ends a resume.
    Through(mg::Frontier),
}

impl Bound {
    pub(super) fn covers(&self, id: &mg::TransitionId) -> bool {
        match self {
            Bound::Below(p) => id.at < *p,
            Bound::Through(f) => f.covers(id),
        }
    }
}

/// Gate states a resync carried, with the durable position and clock then.
pub(super) struct Seen {
    pub(super) head: LogPos,
    pub(super) now: i64,
    pub(super) gates: Vec<GateInstanceState>,
}

/// A history beside its store: what the oracle knows of it, from the files and the deliveries.
pub(super) struct Book {
    pub(super) gauges: [SeriesId; 2],
    pub(super) log: Log,
    pub(super) places: Vec<Place>,
    /// The distinct lost ranges in the manifest.
    pub(super) lost: Vec<LostRange>,
    /// Reset points by id, each with its `forget_above`.
    pub(super) resets: BTreeMap<LogPos, LogPos>,
    /// The checkpoint's instant at the last replay that met each lost range: no reseed there is before it.
    pub(super) met: BTreeMap<LogPos, i64>,
    /// Reset points above the last batch of the start that recorded them: that run's gates pass them by (Q-13661).
    pub(super) passed_by: BTreeSet<LogPos>,
    /// The durable position at a start whose log ends in a loss, and the commit time of the last batch or the
    /// checkpoint's instant: no gate timer fires after it until the next batch (Q-13662).
    pub(super) stalled: Option<(LogPos, i64)>,
    /// The head and instant of the last take that reseeded; nothing after it rests on what was before.
    pub(super) taken: Option<(LogPos, i64)>,
    pub(super) from: From,
    /// The last batch at the start.
    pub(super) start: LogPos,
    pub(super) got: Vec<(Transition, bool)>,
    pub(super) seen: Vec<Seen>,
    /// Every id the consumer holds from an earlier run.
    pub(super) handed: BTreeSet<TransitionId>,
    pub(super) paused: Option<Bound>,
    /// The checkpoint's position and count while a reset point owed for a loss below it is unconfirmed.
    pub(super) owed: Option<(LogPos, u32)>,
    /// The resyncs a reset point is still to be told by, in order: each its position and `forget_above`.
    pub(super) untold: VecDeque<(LogPos, LogPos)>,
    /// The losses recorded when the consumer had confirmed a resume to its end.
    pub(super) settled: Option<usize>,
    pub(super) reach: Reach,
}

pub(super) fn before(p: LogPos) -> LogPos {
    LogPos {
        sequence: p.sequence - 1,
        ..p
    }
}

/// The place of a log position in the judged history, which leaves one after each for a take that reseeded there: the
/// model takes one entry a position.
pub(super) fn place(p: LogPos) -> LogPos {
    LogPos {
        sequence: 2 * p.sequence,
        ..p
    }
}

/// After everything at `f.at`, a take there included.
pub(super) fn placed(f: mg::Frontier) -> mg::Frontier {
    mg::Frontier {
        at: mt::Position::new(f.at.generation, 2 * f.at.sequence + 1),
        ..f
    }
}

pub(super) fn unplaced(p: mt::Position) -> mt::Position {
    mt::Position::new(p.generation, p.sequence / 2)
}

pub(super) fn id_unplaced(id: &mg::TransitionId) -> mg::TransitionId {
    mg::TransitionId {
        at: unplaced(id.at),
        ..*id
    }
}

pub(super) fn transition_unplaced(mut t: mg::Transition) -> mg::Transition {
    t.id = id_unplaced(&t.id);
    match &mut t.cause {
        mg::Cause::Fact { position, .. } | mg::Cause::Entry { position } => {
            *position = unplaced(*position);
        }
        mg::Cause::Timer { .. } => {}
    }
    t
}

pub(super) fn bounds(l: &LostRange) -> (LogPos, LogPos) {
    let p = |(generation, sequence)| LogPos {
        generation,
        sequence,
    };
    (p(l.first), p(l.last))
}

impl Book {
    /// Reads what the files hold of the log and its losses.
    pub(super) fn read(&mut self, r: &Rig) {
        let mut reader = log_reader(&r.dir, &r.config.env).unwrap();
        let events = reader.refresh().unwrap().events;
        let _ = reader.close();
        self.log = Log::default();
        self.places.clear();
        for e in events {
            let b = match e {
                ReadEvent::Batch(b) => b,
                ReadEvent::Corruption { .. } => continue,
                ReadEvent::Hole { .. } => continue,
                e => panic!("{e:?}"),
            };
            self.log.batches.push(b.last);
            self.places.push(Place {
                first: b.first,
                last: b.last,
                file_id: b.file_id,
                offset: b.offset,
            });
            let mut p = b.first;
            for item in b.content.items {
                self.log.items.insert(p, (b.commit_time, item));
                p.sequence += 1;
            }
        }
        let bytes = manifest_bytes(&r.fs, &r.dir);
        let read = read_manifest(&bytes, &descriptor_id_of(r)).unwrap();
        let distinct: HashSet<&LostRange> = read.lost_ranges().collect();
        self.lost = distinct.into_iter().cloned().collect();
        self.resets.clear();
        for (p, (_, i)) in &self.log.items {
            if let Item::Entry(e) = i
                && let Entry::Recovery(rec) = &**e
            {
                let after = LogPos {
                    sequence: rec.after,
                    ..*p
                };
                self.resets.insert(*p, after);
            }
        }
        for l in &self.lost {
            let (first, last) = bounds(l);
            let entry = LogPos {
                sequence: last.sequence + 1,
                ..last
            };
            if self
                .resets
                .get(&entry)
                .is_some_and(|a| describes(entry, *a, l))
            {
                continue;
            }
            let fa = self.resets.entry(last).or_insert(before(first));
            *fa = (*fa).min(before(first));
        }
    }

    /// The losses recorded that begin at or below `k`.
    pub(super) fn lost_at(&self, k: LogPos) -> impl Iterator<Item = (LogPos, LogPos)> {
        self.lost.iter().map(bounds).filter(move |l| l.0 <= k)
    }

    /// The log up to `head` as the gates of `c` read it: a lost range is a reset point at its last position, before the
    /// next entry and at the commit time before it (`Model::gate_history`), and so is a take that reseeded, at the
    /// head and instant it was made.
    pub(super) fn history(&self, head: LogPos) -> Vec<mg::Entry> {
        let reset = |at: LogPos, commit_time| mg::Entry::Reset {
            position: model_pos(at),
            commit_time,
        };
        let mut out: BTreeMap<LogPos, Option<mg::Entry>> = BTreeMap::new();
        for p in self.resets.keys().filter(|p| !self.passed_by.contains(p)) {
            out.insert(place(*p), None);
        }
        for (p, (commit, i)) in &self.log.items {
            let at = place(*p);
            let e = if self.resets.contains_key(p) {
                reset(at, *commit)
            } else {
                judged(at, *commit, i)
            };
            out.insert(at, Some(e));
        }
        if let Some((p, now)) = &self.taken {
            let f = placed(mg::Frontier {
                at: model_pos(*p),
                now: *now,
            });
            let at = LogPos {
                generation: f.at.generation,
                sequence: f.at.sequence,
            };
            out.insert(at, Some(reset(at, *now)));
        }
        let mut last = i64::MIN;
        let end = place(head).sequence.saturating_add(1);
        out.into_iter()
            .take_while(|(p, _)| p.sequence <= end)
            .map(|(p, e)| {
                let e = e.unwrap_or_else(|| {
                    let met = self.met.iter().find(|(m, _)| place(**m) == p);
                    reset(p, met.map_or(last, |(_, now)| last.max(*now)))
                });
                last = e.commit_time();
                e
            })
            .collect()
    }

    /// The gates watched by the end, by id: name and kind.
    pub(super) fn gates(&self) -> BTreeMap<u32, String> {
        self.log
            .watches()
            .filter_map(|(_, _, r)| {
                let g = r.gate.as_ref()?;
                Some((g.id, g.spec.as_ref()?.name.clone()))
            })
            .collect()
    }

    /// What the run handed out by `until`, and every state it was sent, is what the judgement of what is left gives.
    pub(super) fn check(&mut self, until: i64) -> Result<(), TestCaseError> {
        let bound = mg::ReplayBound {
            span: WEEK.as_nanos() as i64,
            facts: 1_000_000,
        };
        let cursor = self.from.cursor.map(|c| match c {
            mg::GatePoint::Transition(id) => {
                let taken = self.taken.iter().any(|(p, _)| model_pos(*p) == id.at);
                let sequence = 2 * id.at.sequence + u64::from(taken);
                let at = mt::Position::new(id.at.generation, sequence);
                mg::GatePoint::Transition(mg::TransitionId { at, ..id })
            }
            mg::GatePoint::Frontier(f) => mg::GatePoint::Frontier(placed(f)),
        });
        // Not judged before the resync, a timer confirmed in an earlier run fires again (Q-13662).
        let again = |id: &mg::TransitionId| {
            let by = self.stalled.map(|(_, by)| by);
            by.is_some_and(|by| id.due.is_some_and(|d| d > by))
        };
        let start = placed(self.from.start);
        let history = self.history(*self.log.batches.last().unwrap());
        let want = mg::resume(&history, until, start, None, bound).unwrap();
        prop_assert!(!want.not_replayed);
        let names = self.gates();
        let want: Vec<Transition> = want
            .replayed
            .into_iter()
            .filter(|t| !cursor.is_some_and(|c| c.covers(&t.id)) || again(&t.id))
            .map(transition_unplaced)
            .filter(|t| self.paused.is_none_or(|b| b.covers(&t.id)))
            .map(|t| transition_out(&t, names[&t.id.condition.0].clone(), None))
            .collect();
        let got = std::mem::take(&mut self.got);
        for (t, replayed) in &got {
            prop_assert!(*replayed || !self.handed.contains(&t.id), "again: {t:?}");
        }
        let got: Vec<Transition> = got.into_iter().map(|(t, _)| t).collect();
        let same = got.iter().zip(&want).take_while(|(g, w)| g == w).count();
        prop_assert!(
            same == got.len() && same == want.len(),
            "after {same} alike: got {:#?}\nwant {:#?}\nresets {:?} takes {:?} from {:?}",
            got.get(same),
            want.get(same),
            self.resets,
            self.taken,
            self.from
        );
        self.handed.extend(got.iter().map(|t| t.id));
        for s in std::mem::take(&mut self.seen) {
            let head = self.log.batches.iter().rev().find(|p| **p <= s.head);
            let j = mg::judge(&self.history(*head.unwrap()), s.now).unwrap();
            let seeded = |id: &mg::TransitionId| {
                id.due.is_none()
                    && (self.resets.keys().any(|p| model_pos(*p) == id.at)
                        || self.taken.iter().any(|(p, _)| model_pos(*p) == id.at))
            };
            let want: Vec<GateInstanceState> = j
                .states
                .iter()
                .map(|((g, series), (state, set_by))| {
                    let id = id_unplaced(set_by);
                    GateInstanceState {
                        condition: GateId(g.0),
                        series: SeriesId(series.0),
                        state: state_out(state, None),
                        set_by: (!seeded(&id)).then(|| id_out(&id)),
                    }
                })
                .collect();
            prop_assert_eq!(
                &s.gates,
                &want,
                "at {:?} {}, resets {:?} takes {:?} from {:?}",
                s.head,
                s.now,
                self.resets,
                self.taken,
                self.from
            );
        }
        Ok(())
    }

    /// The kinds of gate in force.
    pub(super) fn kinds(&self) -> BTreeSet<usize> {
        let mut on = BTreeMap::new();
        for (_, i) in self.log.items.values() {
            if let Item::Entry(e) = i
                && let Entry::Routing(r) = &**e
                && let Some(g) = &r.gate
            {
                on.insert(g.id, g.spec.as_ref().map(|s| s.name.clone()));
            }
        }
        on.into_values()
            .flatten()
            .map(|n| n[1..].parse().unwrap())
            .collect()
    }
}
