//! Model reads that need only the model and the specs: a live store's and a snapshot's clone answer them alike
//! (the query design's P12).

use super::*;

/// An owned clone of the model and the specs, taken when a snapshot is made.
#[derive(Debug)]
pub(crate) struct Frozen {
    pub(crate) model: Model,
    pub(crate) specs: BTreeMap<SeriesId, SeriesSpec>,
}

impl Frozen {
    /// The reads of the clone.
    pub(crate) fn reads(&self) -> Reads<'_> {
        Reads {
            model: &self.model,
            specs: &self.specs,
        }
    }
}

/// The model and the specs a read borrows.
pub(crate) struct Reads<'a> {
    pub(crate) model: &'a Model,
    pub(crate) specs: &'a BTreeMap<SeriesId, SeriesSpec>,
}

impl Reads<'_> {
    fn spec(&self, id: SeriesId) -> Result<&SeriesSpec> {
        self.specs
            .get(&id)
            .ok_or_else(|| Error::UnknownSeries(id.to_string()))
    }

    fn model_aggregate(&self, id: SeriesId, agg: &Aggregate) -> Result<km::summary::Aggregate> {
        let spec = self.spec(id)?;
        let kind = self
            .model
            .registry()
            .map_err(convert::error)?
            .get(msid(id))
            .map(|d| d.kind)
            .ok_or_else(|| Error::UnknownSeries(id.to_string()))?;
        aggregate_for(spec, kind, agg)
    }

    pub(crate) fn window(
        &self,
        id: SeriesId,
        window: &Window,
        agg: &Aggregate,
    ) -> Result<WindowResult> {
        let a = self.model_aggregate(id, agg)?;
        let spec = self.specs.get(&id);
        let Some(span) = plain_span(window, self.model.now)? else {
            let Window::Calendar { window, zone } = window else {
                unreachable!("a window without a plain span is a calendar window")
            };
            let ans = self
                .model
                .calendar_window(
                    msid(id),
                    calendar_window(window)?,
                    zone.as_ref().map(|z| z.as_str()),
                )
                .map_err(convert::error)?;
            return Ok(window_result(
                spec,
                &ans.node,
                &a,
                (ans.from, ans.to),
                ans.restoring,
                ans.summary_stale,
            ));
        };
        let ans = self
            .model
            .query_window(msid(id), span.0, span.1)
            .map_err(convert::error)?;
        Ok(window_result(
            spec,
            &ans.node,
            &a,
            span,
            ans.restoring,
            ans.summary_stale,
        ))
    }

    pub(crate) fn buckets(
        &self,
        id: SeriesId,
        range: TimeRange,
        resolution: Resolution,
    ) -> Result<ChartData> {
        let spec = self.spec(id)?.clone();
        let (a, b) = chart_range(range)?;
        let s = msid(id);
        let step = match resolution {
            Resolution::Auto { max_points } => {
                let current = self.model.current().map_err(convert::error)?;
                let raw: Vec<Fact> = current
                    .range((s, a)..(s, b))
                    .map(|(_, f)| fact_out(f, Some(&spec)))
                    .collect();
                if raw.len() <= max_points.max(1) {
                    return Ok(ChartData::Facts(raw));
                }
                auto_step(a, b, max_points)
            }
            Resolution::Step(d) => fixed_step(d, a, b)?,
        };
        let mut buckets = Vec::new();
        for (lo, hi) in bucket_spans(a, b, step) {
            let node = self.model.window(s, lo, hi).map_err(convert::error)?;
            buckets.push(bucket(&spec, &node, lo, hi, self.model.restoring()));
        }
        Ok(ChartData::Buckets {
            step: dur(i128::from(step)),
            buckets,
        })
    }

    /// The last position whose batch commit time, max(`received_at`,
    /// previous commit time), is at or before `at` (spec §2.3).
    pub(crate) fn position_at(&self, at: i64) -> Result<km::types::Position> {
        let mut commit_time = i64::MIN;
        let mut last = km::types::Position::ORIGIN;
        for e in self.model.entries().map_err(convert::error)? {
            commit_time = commit_time.max(e.received_at);
            if commit_time > at {
                break;
            }
            last = e.position;
        }
        Ok(last)
    }

    /// The facts of a series in a view, in `t` then position order: one per
    /// key, or every fact for [`View::History`].
    fn view_facts(&self, s: km::types::SeriesId, view: View) -> Result<Vec<km::types::Fact>> {
        let as_of = |p| -> Result<Vec<km::types::Fact>> {
            let facts = self.model.facts().map_err(convert::error)?;
            Ok(
                km::view::as_of_position(facts.iter().filter(|f| f.series == s), p)
                    .into_values()
                    .collect(),
            )
        };
        Ok(match view {
            View::Current => self
                .model
                .current()
                .map_err(convert::error)?
                .range((s, i64::MIN)..=(s, i64::MAX))
                .map(|(_, f)| f.clone())
                .collect(),
            View::History => {
                let mut all: Vec<km::types::Fact> = self
                    .model
                    .facts()
                    .map_err(convert::error)?
                    .into_iter()
                    .filter(|f| f.series == s)
                    .collect();
                all.sort_by_key(|f| (f.t, f.position));
                all
            }
            View::AsOf(p) => as_of(mpos(p))?,
            View::AsOfTime(at) => as_of(self.position_at(nanos(at))?)?,
        })
    }

    pub(crate) fn facts(&self, id: SeriesId, range: TimeRange, view: View) -> Result<Facts> {
        let spec = self.spec(id)?.clone();
        let (a, b) = (nanos(range.from), nanos(range.to));
        Ok(Facts::new(
            self.view_facts(msid(id), view)?
                .iter()
                .filter(|f| (a..b).contains(&f.t))
                .map(|f| fact_out(f, Some(&spec)))
                .collect(),
        ))
    }

    /// The latest fact at or before `t` that a window can credit (not bad
    /// quality; the model has no displaced readings), in a view, ignoring
    /// the staleness limit.
    pub(crate) fn at(&self, id: SeriesId, t: Timestamp, view: View) -> Result<Option<Fact>> {
        let spec = self.spec(id)?.clone();
        let t = nanos(t);
        let facts = self.view_facts(msid(id), view)?;
        Ok(facts
            .iter()
            .rev()
            .filter(|f| f.t <= t && f.summarised())
            // In the history view, the latest recorded fact at the greatest
            // such `t`.
            .max_by_key(|f| (f.t, f.position))
            .map(|f| fact_out(f, Some(&spec))))
    }
}
