//! Both backends in step through crashes: the durable store crashes and the model backend is told what the crash
//! lost, as `log/tests/model_histories.rs` (`World::stop`) tells the log's model, so that what each delivers after
//! the restart can be compared.

use std::time::Duration;

use kvik::env::{Env, ManualClock};
use kvik::{
    Backend, Consumer, ModelFault, Position, Reading, SeriesId, Store, StoreConfig, Value, View,
};

use super::world::World;
use super::{at, block_on, start};

/// A durable store on an in-memory file system and a model store, fed the same calls.
pub struct Pair {
    pub w: World,
    m_config: StoreConfig,
    m_clock: ManualClock,
    pub d: Option<Store>,
    pub m: Option<Store>,
}

/// What a crash did, as the bridge read it from the durable store after its restart.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Told {
    /// The emit the crash interrupted reached the log and was replayed into the model.
    pub emit_kept: bool,
    /// Batches the model was told the power loss took.
    pub lost: usize,
    /// The model was given a power loss: the durable store reset its log.
    pub reset: bool,
}

impl Pair {
    pub fn new(name: &str) -> Pair {
        let w = World::quiet(&format!("bridge-{name}"));
        let m_clock = ManualClock::new(start());
        let mut env = Env::test(m_clock.clone());
        env.background_timers = false;
        let m_config = StoreConfig::new(format!("kvik-test/bridge/{name}"), "Europe/London")
            .create_if_missing(true)
            .backend(Backend::Model)
            .env(env);
        let m = block_on(Store::open(m_config.clone())).unwrap();
        let d = w.open();
        Pair {
            w,
            m_config,
            m_clock,
            d: Some(d),
            m: Some(m),
        }
    }

    pub fn d(&self) -> &Store {
        self.d.as_ref().unwrap()
    }

    pub fn m(&self) -> &Store {
        self.m.as_ref().unwrap()
    }

    pub fn advance(&self, by: Duration) {
        self.w.clock.advance(by);
        self.m_clock.advance(by);
    }

    pub fn reading(&self, id: SeriesId, v: f64) -> Reading {
        Reading::new(id, self.w.clock.wall(), Value::F64(v))
    }

    /// The durable store stops `ops` file operations into an emit of `reading`, the power going too with `power`
    /// (every file back to what was synced). The model is then given the emit if the durable log kept it, and a
    /// power loss of as many batches as the durable store lost, and both open again.
    pub fn crash(
        &mut self,
        consumers: Vec<Consumer>,
        ops: usize,
        reading: Reading,
        power: bool,
        ids: &[SeriesId],
    ) -> Told {
        let before = positions(self.d(), ids).len();
        let losses = self.d().losses().len();
        self.w.fs.crash_after(ops);
        let _ = block_on(self.d().emit(std::slice::from_ref(&reading)));
        let d = self.d.take().unwrap();
        self.w.stop(d, consumers, power.then_some(None));
        self.d = Some(self.w.open());
        let after = positions(self.d(), ids).len();
        let emit_kept = after > before;
        // A torn tail cut at recovery is a reset as a power loss's is, though no synced work was lost.
        let reset = power || self.d().losses().len() > losses;
        if emit_kept {
            block_on(self.m().emit(&[reading])).unwrap();
        }
        let modelled = positions(self.m(), ids).len();
        let lost = modelled.saturating_sub(after);
        drop(self.m.take());
        if reset {
            assert!(kvik::model_fault(
                &self.m_config.dir,
                ModelFault::PowerLossLosing(lost)
            ));
        }
        self.m = Some(block_on(Store::open(self.m_config.clone())).unwrap());
        Told {
            emit_kept,
            lost,
            reset,
        }
    }

    /// Both stores stop cleanly and open again.
    pub fn restart(&mut self) {
        for s in [self.d.take(), self.m.take()].into_iter().flatten() {
            block_on(s.shutdown()).unwrap();
        }
        self.d = Some(self.w.open());
        self.m = Some(block_on(Store::open(self.m_config.clone())).unwrap());
    }
}

/// Every fact position of the series, in order: positions differ between the backends, their order does not.
pub fn positions(s: &Store, ids: &[SeriesId]) -> Vec<Position> {
    let r = s.reader();
    let mut out: Vec<Position> = ids
        .iter()
        .flat_map(|id| {
            r.facts(*id, at(-1_000_000)..at(1_000_000), View::History)
                .unwrap()
                .map(|f| f.unwrap().position)
                .collect::<Vec<_>>()
        })
        .collect();
    out.sort();
    out
}
