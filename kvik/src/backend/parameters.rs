//! Parameter changes (spec §2.1): what both backends accept, and the model backend's call.

use kvik_model::registry::Parameters;

use super::convert::{self, dur, msid, positive, staleness_of};
use super::{Error, Result, Slot};
use crate::series::{ParameterChange, SeriesSpec};
use crate::time::Timestamp;
use crate::types::SeriesId;

/// The values a change writes, checked against `stored`, the resolved definition in force. Refused as a whole.
pub(crate) fn plan(
    change: &ParameterChange,
    effective_from: Timestamp,
    stored: &SeriesSpec,
) -> Result<Parameters> {
    // Q-13268.
    if change.staleness.is_some() || change.counter.is_some() {
        return Err(Error::NotSupportedYet(
            "changes of a series' staleness limit or counter rules",
        ));
    }
    let mut new = Parameters {
        retention: change.retention.map(convert::retention).transpose()?,
        ..Parameters::default()
    };
    if let Some(d) = change.lateness_bound {
        new.lateness_bound = Some(positive(d, "lateness_bound")?);
    }
    if let Some(d) = change.expected_interval {
        let every = positive(d, "expected_interval")?;
        new.expected_interval = Some(every);
        new.staleness = Some(match stored.staleness {
            Some(set) => positive(set, "staleness")?,
            None => staleness_of(every, "expected_interval")?,
        });
        // Q-13266.
        if stored.staleness.is_none() && effective_from != Timestamp::MIN {
            return Err(Error::NotSupportedYet(
                "a new expected interval from a later time: the staleness limit follows it, so give Timestamp::MIN",
            ));
        }
    }
    Ok(new)
}

impl Slot {
    pub(crate) fn set_parameters(
        &mut self,
        epoch: u64,
        id: SeriesId,
        effective_from: Timestamp,
        change: ParameterChange,
    ) -> Result<()> {
        self.writable(epoch)?;
        let new = plan(&change, effective_from, self.spec(id)?)?;
        let dated = new.expected_interval.is_some() || new.lateness_bound.is_some();
        match new.retention {
            Some(class) if !dated => self.model.set_retention(msid(id), class),
            _ => self.model.set_parameters(msid(id), effective_from.0, new),
        }
        .map_err(convert::error)?;
        if let Some(s) = self.specs.get_mut(&id) {
            s.expected_interval = change.expected_interval.or(s.expected_interval);
            s.retention = change.retention.unwrap_or(s.retention);
            if let Some(b) = new.lateness_bound {
                s.lateness_bound = Some(dur(i128::from(b)));
            }
        }
        self.wake_all();
        Ok(())
    }
}
