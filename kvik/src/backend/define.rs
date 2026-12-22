//! Series definitions on the model backend (spec §2.1), compared and resolved by the durable backend's rules, so that
//! both accept the same definitions.

use super::convert::{self, msid, sid};
use super::{Error, Result, Slot};
use crate::durable::registry::{definition_of, difference, spec_of};
use crate::series::{RetentionClass, SeriesSpec};
use crate::types::SeriesId;

impl Slot {
    pub(crate) fn define(&mut self, epoch: u64, spec: SeriesSpec) -> Result<SeriesId> {
        self.writable(epoch)?;
        convert::check_name(&spec.name)?;
        let lateness = convert::dur(i128::from(self.model.config.lateness_bound));
        let new = definition_of(&spec, 1, lateness)?;
        if let Some((id, stored)) = self.live_named(&spec.name)? {
            // A stored specification is resolved, so the default given here is never taken.
            let old = definition_of(stored, 1, lateness)?;
            return match difference(&spec, &new, &old) {
                None => Ok(id),
                Some(field) => Err(Error::Conflict(field)),
            };
        }
        let d = convert::definition(&spec)?;
        let id = self
            .model
            .define_with(
                &spec.name,
                d.kind,
                d.value_type,
                &spec.unit,
                d.staleness,
                d.options,
            )
            .map(sid)
            .map_err(convert::error)?;
        if spec.retention != RetentionClass::LongTerm {
            self.model
                .set_retention(msid(id), d.retention)
                .map_err(convert::error)?;
        }
        self.specs.insert(id, spec_of(&new));
        self.reroute_patterns()?;
        self.wake_all();
        Ok(id)
    }

    /// The live series that carries `name`, with its stored specification.
    fn live_named(&self, name: &str) -> Result<Option<(SeriesId, &SeriesSpec)>> {
        let registry = self.model.registry().map_err(convert::error)?;
        Ok(registry
            .resolve(name)
            .map(|d| sid(d.id))
            .and_then(|id| self.specs.get(&id).map(|s| (id, s))))
    }
}
