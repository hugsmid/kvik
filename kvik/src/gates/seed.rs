//! A starting instance's hold seeded from history (Q-1145 (b), Q-1390, Q-1560).

use kvik_model::gate::{ConditionId, Gate, Input, Selector};
use kvik_model::types::{DAY, Nanos, Position, SeriesId};

use super::look_back::LookBack;
use super::rules::{Inst, longest_hold};
use super::windows::Window;
use super::{Body, Core, CoreError, History, Item, Windows};

/// What a seed gives a start: the instance, and its window's fold when the starting core can go on with it.
pub(super) struct Seeded {
    pub inst: Inst,
    pub window: Option<Window>,
}

/// The instance a gate starting at `now` (entry at `at`) has after being judged, emitting nothing, as the
/// same gate watched at the look-back's start `now − min(2L, 24 h)`: from the series' state there, then
/// over the facts committed inside the look-back. `None` when `L` is 0; an error only from a history read.
/// `held` are the starting core's folds: the seed's is given only where they have neither a fold nor shed one.
pub(super) fn seed(
    gate: &Gate,
    id: ConditionId,
    s: SeriesId,
    now: Nanos,
    at: Position,
    held: &Windows,
    history: &dyn History,
) -> Result<Option<Seeded>, CoreError> {
    let longest = longest_hold(&gate.kind);
    if longest == 0 {
        return Ok(None);
    }
    let from = now.saturating_sub(longest.saturating_mul(2).min(DAY));
    let mut core = Core::unseeded();
    core.series.insert(s, history.at_look_back(s, from, at)?);
    let watch = Item {
        position: Position::ORIGIN,
        body: Body::Watch {
            id,
            gate: Gate {
                selector: Selector::Series(s),
                ..gate.clone()
            },
        },
    };
    let inside = history.facts_since(s, from, at)?;
    core.floor = inside.first().map_or(at, |f| below(f.1));
    let width = match &gate.input {
        Input::Window(w) if !plain() => Some(w.width),
        _ => None,
    };
    let look = match width {
        Some(_) => LookBack::new(history, s, core.floor, at, &inside)?,
        None => None,
    };
    let source = look.as_ref().map_or(history, |l| l as &dyn History);
    core.apply_batch(from, &[watch], source)?;
    if let Some(l) = &look {
        l.seeded();
    }
    for (commit, position, fact, outranked) in &inside {
        let item = Item {
            position: *position,
            body: Body::Fact {
                fact: fact.clone(),
                outranked: *outranked,
            },
        };
        core.apply_batch(*commit, &[item], source)?;
    }
    core.advance(now, source)?;
    let window = match width.map(|w| (s, w)).filter(|k| held.lacks(*k)) {
        Some(key) => core.windows.take(key, &history.params(s, at)?),
        None => None,
    };
    let inst = core.instances.remove(&(id, s));
    Ok(inst.map(|inst| Seeded { inst, window }))
}

/// Whether seeds run as before Q-13449, for the tests' oracle.
fn plain() -> bool {
    #[cfg(test)]
    return crate::wfold::present::on();
    #[cfg(not(test))]
    false
}

/// The last position before `p`.
fn below(p: Position) -> Position {
    match p.sequence.checked_sub(1) {
        Some(q) => Position::new(p.generation, q),
        None => Position::new(p.generation.saturating_sub(1), u64::MAX),
    }
}
