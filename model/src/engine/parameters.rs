//! Parameter changes (spec §2.1): the entry, the summaries folded again under a new staleness limit, and the running
//! stale-for conditions that hold it.

use super::{
    CalendarFile, Error, Funnel, Model, RegistryError, SeriesId, build_tree, routes_in_force,
};
use crate::condition::Condition;
use crate::registry::{Parameters, Registry, RegistryEvent, RetentionClass};
use crate::types::Nanos;

impl Model {
    /// Changes a series' parameters. A new staleness limit holds for the whole series, so `effective` is then the
    /// least time (Q-13266); a change of nothing writes nothing.
    pub fn set_parameters(
        &mut self,
        id: SeriesId,
        effective: Nanos,
        change: Parameters,
    ) -> Result<(), Error> {
        let d = self
            .vol()?
            .registry
            .get(id)
            .ok_or(RegistryError::Unknown(id))?;
        let stale = change.staleness.is_some_and(|s| d.staleness != Some(s));
        if change == Parameters::default() {
            return Ok(());
        }
        let positive = |v: Option<Nanos>| v.is_none_or(|n| n > 0);
        if !positive(change.expected_interval) || !positive(change.lateness_bound) {
            return Err(RegistryError::BadInterval.into());
        }
        if !positive(change.staleness) {
            return Err(RegistryError::BadStaleness.into());
        }
        if matches!(change.retention, Some(RetentionClass::Diagnostic { period }) if period <= 0) {
            return Err(RegistryError::BadRetention.into());
        }
        if stale && effective != Nanos::MIN {
            return Err(RegistryError::DatedStaleness.into());
        }
        if stale && self.restoring() {
            return Err(Error::Restoring);
        }
        self.commit_registry(RegistryEvent::Parameters {
            id,
            effective,
            change,
        })?;
        if stale {
            self.refold(id)?;
            self.refresh_conditions(id)?;
        }
        Ok(())
    }

    /// Folds a series' tree and calendar file again under the parameters in force.
    fn refold(&mut self, id: SeriesId) -> Result<(), Error> {
        let v = self.vol()?;
        let d = v.registry.get(id).ok_or(RegistryError::Unknown(id))?;
        let tree = build_tree(d, &v.current);
        let zoning = self.zoning(&v.registry);
        let file = CalendarFile::build(&tree, &zoning, &v.calendar_tzdb)?;
        let v = self.vol_mut()?;
        v.trees.insert(id, tree);
        v.calendars.insert(id, file);
        Ok(())
    }

    /// Gives the running conditions over a series the staleness limit in force.
    fn refresh_conditions(&mut self, id: SeriesId) -> Result<(), Error> {
        let v = self.vol_mut()?;
        for c in &mut v.consumers {
            for (f, funnel) in routes_in_force(&c.decl, &v.routes, None) {
                if funnel.series() == Some(id)
                    && let Some(cond) = condition_in_force(&v.registry, &funnel)
                    && let Some(r) = c.runners.get_mut(&f)
                {
                    r.cond = cond;
                }
            }
        }
        Ok(())
    }
}

/// A funnel's condition, a stale-for one with the staleness limit its series has now.
pub(super) fn condition_in_force(registry: &Registry, f: &Funnel) -> Option<Condition> {
    let cond = f.condition.clone()?;
    let Condition::StaleFor { staleness, n } = cond else {
        return Some(cond);
    };
    let now = f
        .series()
        .and_then(|s| registry.get(s))
        .and_then(|d| d.staleness);
    Some(Condition::StaleFor {
        staleness: now.unwrap_or(staleness),
        n,
    })
}
