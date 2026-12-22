//! The label calls of the engine (spec §2.1 Labels, §2.3 Label views; design
//! series-labels A1.4 item 11): label entries share the log with facts and
//! registry events, and [`LabelLog`] is folded from origin over the kept log.

use std::collections::{BTreeMap, BTreeSet};

use super::{EntryBody, Error, Model};
use crate::labels::{
    Batch, Effective, LabelBody, LabelChange, LabelError, LabelItem, LabelLog, LabelOutcome,
    LabelVersion, LabelView, check_items,
};
use crate::registry::{RegistryEvent, SeriesOptions};
use crate::types::{Kind, Nanos, SeriesId, ValueType};

/// One definition of a [`Model::define_many`] call (`api.md` `SeriesSpec`).
#[derive(Clone, Debug, PartialEq)]
pub struct SeriesSpec {
    name: String,
    kind: Kind,
    value_type: ValueType,
    unit: String,
    staleness: Option<Nanos>,
    options: SeriesOptions,
    labels: Vec<(String, String)>,
}

impl SeriesSpec {
    /// A definition with the default staleness and options and no labels.
    pub fn new(name: &str, kind: Kind, value_type: ValueType, unit: &str) -> Self {
        SeriesSpec {
            name: name.to_string(),
            kind,
            value_type,
            unit: unit.to_string(),
            staleness: None,
            options: SeriesOptions::default(),
            labels: Vec::new(),
        }
    }

    /// Sets the staleness limit.
    pub fn staleness(mut self, staleness: Nanos) -> Self {
        self.staleness = Some(staleness);
        self
    }

    /// Sets the definition fields beyond kind, type and unit.
    pub fn options(mut self, options: SeriesOptions) -> Self {
        self.options = options;
        self
    }

    /// Adds a label, written effective `Always` with the definition.
    pub fn label(mut self, key: &str, value: &str) -> Self {
        self.labels.push((key.to_string(), value.to_string()));
        self
    }
}

/// What [`Model::define_many`] reports for one definition (`api.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Defined {
    /// The new series, or the identical live one.
    pub id: SeriesId,
    /// The series existed and the definition carried labels, which were not
    /// written (Q-884, Q-9997).
    pub labels_ignored: bool,
}

fn is_limit(e: &LabelError) -> bool {
    matches!(
        e,
        LabelError::TooManyKeys { .. }
            | LabelError::SeriesLimit { .. }
            | LabelError::StoreLimit { .. }
    )
}

impl Model {
    /// The label entries of the kept log folded from origin. While a restore
    /// is bringing detail back the fold would be short, so labels are
    /// unavailable (A1.4 item 11).
    pub fn label_log(&self) -> Result<LabelLog, Error> {
        self.vol()?;
        if self.restoring() {
            return Err(Error::LabelsUnavailable);
        }
        Ok(LabelLog::replay(
            self.disk
                .live_entries()
                .into_values()
                .filter_map(|e| match &e.body {
                    EntryBody::Label(b) => Some(b.at(e.position, e.received_at)),
                    _ => None,
                }),
        ))
    }

    fn batch_here(&self) -> Result<Batch, Error> {
        Ok(Batch {
            first: self.vol()?.next_position,
            recorded_at: self.wall,
        })
    }

    /// Appends the entries `next` holds beyond `log` as one batch.
    fn commit_labels(&mut self, log: &LabelLog, next: &LabelLog) -> Result<(), Error> {
        let added: Vec<EntryBody> = next.entries()[log.entries().len()..]
            .iter()
            .map(|e| EntryBody::Label(LabelBody::from(e)))
            .collect();
        if !added.is_empty() {
            self.commit_batch(added)?;
        }
        Ok(())
    }

    /// Records several changes in one batch (`set_labels_many`); one bad
    /// item or a limit passed refuses the whole call, which appends nothing.
    pub fn set_labels_many(
        &mut self,
        changes: &[(SeriesId, Effective, LabelChange)],
    ) -> Result<LabelOutcome, Error> {
        let log = self.label_log()?;
        let batch = self.batch_here()?;
        let mut next = log.clone();
        let outcome = next
            .set_labels_many(
                &self.vol()?.registry,
                &self.config.label_limits,
                changes,
                batch,
            )
            .map_err(Error::Label)?;
        self.commit_labels(&log, &next)?;
        Ok(outcome)
    }

    /// Records one change (`set_labels`).
    pub fn set_labels(
        &mut self,
        series: SeriesId,
        from: Effective,
        change: LabelChange,
    ) -> Result<LabelOutcome, Error> {
        self.set_labels_many(&[(series, from, change)])
    }

    /// The start-up form (`declare_labels`): sets from now each key whose
    /// value in force now differs.
    pub fn declare_labels(
        &mut self,
        series: SeriesId,
        labels: &[(&str, &str)],
    ) -> Result<LabelOutcome, Error> {
        let log = self.label_log()?;
        let batch = self.batch_here()?;
        let mut next = log.clone();
        let outcome = next
            .declare(
                &self.vol()?.registry,
                &self.config.label_limits,
                series,
                labels,
                self.now,
                batch,
            )
            .map_err(Error::Label)?;
        self.commit_labels(&log, &next)?;
        Ok(outcome)
    }

    /// Defines several series in one batch, each new one followed by its
    /// label entry effective `Always` when it carries labels (Q-9997): ids
    /// in call order; a name twice in the call, any refused definition or any
    /// label refusal refuses the whole call (Q-1041), which appends nothing;
    /// an existing series returns its id and appends nothing for it.
    pub fn define_many(&mut self, specs: &[SeriesSpec]) -> Result<Vec<Defined>, Error> {
        let mut names = BTreeSet::new();
        for s in specs {
            if !names.insert(s.name.as_str()) {
                return Err(Error::NameRepeated(s.name.clone()));
            }
        }
        if specs.iter().any(|s| !s.labels.is_empty()) && self.restoring() {
            self.vol()?;
            return Err(Error::LabelsUnavailable);
        }
        let ceiling = self.config.series_ceiling;
        let mut registry = self.vol()?.registry.clone();
        let mut bodies = Vec::new();
        let mut changes = Vec::new();
        let mut defined = Vec::with_capacity(specs.len());
        let mut new = Vec::new();
        for s in specs {
            let plan = registry.plan_define(
                &s.name,
                s.kind,
                s.value_type,
                &s.unit,
                s.staleness,
                s.options,
                ceiling,
            )?;
            // Q-10175: grammar and reservation are checked whether or not the series exists.
            let items: Vec<(String, LabelItem)> = s
                .labels
                .iter()
                .map(|(k, v)| (k.clone(), LabelItem::Set(v.clone())))
                .collect();
            check_items(&items).map_err(Error::DefineLabels)?;
            let ev = match plan {
                Err(id) => {
                    defined.push(Defined {
                        id,
                        labels_ignored: !s.labels.is_empty(),
                    });
                    continue;
                }
                Ok(ev) => ev.resolve_lateness(self.config.lateness_bound),
            };
            let RegistryEvent::Define { id, .. } = ev else {
                unreachable!("plan_define plans a definition")
            };
            registry.apply(&ev);
            bodies.push(EntryBody::Registry(ev));
            defined.push(Defined {
                id,
                labels_ignored: false,
            });
            new.push(id);
            if s.labels.is_empty() {
                continue;
            }
            let change = items
                .iter()
                .fold(LabelChange::new(), |c, (k, item)| c.item(k, item.clone()));
            changes.push((bodies.len(), (id, Effective::Always, change)));
            bodies.push(EntryBody::Label(LabelBody {
                series: id,
                from: Effective::Always,
                items,
            }));
        }
        if !changes.is_empty() {
            let mut log = self.label_log()?;
            let batch = self.batch_here()?;
            let calls: Vec<_> = changes.iter().map(|(_, c)| c.clone()).collect();
            log.set_labels_many(&registry, &self.config.label_limits, &calls, batch)
                .map_err(|e| {
                    if is_limit(&e) {
                        Error::LabelLimit(e)
                    } else {
                        Error::DefineLabels(e)
                    }
                })?;
        }
        if bodies.is_empty() {
            return Ok(defined);
        }
        self.commit_batch(bodies)?;
        for id in new {
            self.start_series(id)?;
        }
        Ok(defined)
    }

    /// The labels of a series now (`labels`).
    pub fn labels(&self, series: SeriesId) -> Result<BTreeMap<String, String>, Error> {
        Ok(self
            .label_log()?
            .labels(&self.vol()?.registry, series, self.now))
    }

    /// The labels of a series at event time `t` under `view` (`labels_at`).
    pub fn labels_at(
        &self,
        series: SeriesId,
        t: Nanos,
        view: LabelView,
    ) -> Result<BTreeMap<String, String>, Error> {
        Ok(self
            .label_log()?
            .labels_at(&self.vol()?.registry, series, t, view))
    }

    /// Every label version of a series (`label_history`).
    pub fn label_history(&self, series: SeriesId) -> Result<Vec<LabelVersion>, Error> {
        Ok(self.label_log()?.history(&self.vol()?.registry, series))
    }

    /// Each key carried now, with its series count (`label_keys`).
    pub fn label_keys(&self) -> Result<BTreeMap<String, u32>, Error> {
        Ok(self
            .label_log()?
            .label_keys(&self.vol()?.registry, self.now))
    }

    /// Each value of `key` carried now, with its series count
    /// (`label_values`).
    pub fn label_values(&self, key: &str) -> Result<BTreeMap<String, u32>, Error> {
        Ok(self
            .label_log()?
            .label_values(&self.vol()?.registry, key, self.now))
    }

    /// Label entries whose series has no definition in the kept log
    /// (`LogStats.orphaned_label_entries`).
    pub fn orphaned_label_entries(&self) -> Result<usize, Error> {
        Ok(self.label_log()?.orphaned_entries(&self.vol()?.registry))
    }
}
