//! The generated calls made on a store of each backend, side by side.

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use kvik::env::ManualClock;
use kvik::{
    Aggregate, Consumer, ConsumerError, DefineError, EmitError, Health, Intent, LiveOptions,
    OpenError, Outcome, ParameterChange, Position, QueryError, Resolution, RetentionClass, Select,
    SeriesId, SeriesSpec, Start, Store, StoreConfig, Timestamp, View, Window, ZoneName,
};
use proptest::prelude::*;
use proptest::test_runner::TestRunner;

use super::calls::{Emit, Read, Step, steps};
use super::deliveries::{Opened, refused, told};
use crate::common::{BACKENDS, block_on, config_on, forget_env, start};

/// The most buckets a generated chart asks for, unless it asks for more than the limit.
const BUCKETS: i128 = 200;

/// How often a value of each field was taken and refused, over all cases, on both backends.
static SEEN: Mutex<BTreeMap<String, [u64; 2]>> = Mutex::new(BTreeMap::new());

fn saw(field: &str, taken: bool) {
    let mut seen = SEEN.lock().unwrap();
    seen.entry(field.to_string()).or_default()[usize::from(!taken)] += 1;
}

/// The error's variant: its name in the `Debug` text, which holds paths and wording that may differ.
fn variant(e: &impl Debug) -> String {
    let text = format!("{e:?}");
    text.split([' ', '{', '(']).next().unwrap_or("").to_string()
}

fn defined<T: Debug>(r: Result<T, DefineError>) -> String {
    match r {
        Err(DefineError::Invalid { field, .. }) => format!("invalid {field}"),
        Err(DefineError::Conflict { field }) => format!("conflict {field}"),
        Err(e) => variant(&e),
        Ok(v) => format!("{v:?}"),
    }
}

fn queried<T: Debug>(r: Result<T, QueryError>) -> String {
    r.map_or_else(|e| variant(&e), |v| format!("{v:?}"))
}

fn emitted<T: Debug>(r: Result<T, EmitError>) -> String {
    r.map_or_else(|e| variant(&e), |v| format!("{v:?}"))
}

/// What a store shows after a definition or change it took: each value given, exactly.
fn shown(s: &Store, id: SeriesId, given: &SeriesSpec) {
    let info = s.series(id).unwrap();
    let kept = |name: &str, given: Option<Duration>, shown: Option<Duration>| {
        assert!(
            given.is_none() || given == shown,
            "{name}: {given:?} is shown as {shown:?}"
        );
    };
    kept(
        "expected_interval",
        given.expected_interval,
        info.spec.expected_interval,
    );
    kept("staleness", given.staleness, info.staleness);
    kept(
        "lateness_bound",
        given.lateness_bound,
        info.spec.lateness_bound,
    );
    if given.staleness.is_none()
        && let Some(e) = given.expected_interval
    {
        assert_eq!(info.staleness, e.checked_mul(3));
    }
    assert!(given.counter.is_none() || given.counter == info.spec.counter);
    assert_eq!(
        (&given.kind, given.retention),
        (&info.spec.kind, info.spec.retention)
    );
}

/// Counts the fields of a definition or change: each one given was taken, or the one named refused.
fn saw_fields<T>(got: &Result<T, DefineError>, given: &ParameterChange, kind: bool) {
    if let Err(DefineError::Invalid { field, .. }) = got {
        saw(field, false);
    }
    if got.is_err() {
        return;
    }
    let period = matches!(given.retention, Some(RetentionClass::Diagnostic { .. }));
    for (field, given) in [
        ("expected_interval", given.expected_interval.is_some()),
        ("staleness", given.staleness.is_some()),
        ("lateness_bound", given.lateness_bound.is_some()),
        ("counter", given.counter.is_some()),
        ("retention", period),
        ("kind", kind),
    ] {
        if given {
            saw(field, true);
        }
    }
}

/// The refusal's name, with its text where both backends share it.
fn consumed<T: Debug>(what: &str, r: Result<T, ConsumerError>) -> String {
    let text = match r {
        Ok(v) => {
            saw(what, true);
            return format!("{v:?}");
        }
        Err(e) => refused(e),
    };
    let shared = ["the ", "invalid ", "Gate(", "not supported yet"];
    if shared.iter().any(|s| text.starts_with(s)) {
        saw(&text, false);
        text
    } else {
        "refused".into()
    }
}

struct Run {
    config: StoreConfig,
    store: Store,
    clock: ManualClock,
    consumer: Consumer,
    /// The series defined, with the definition that made each.
    known: Vec<(SeriesId, SeriesSpec)>,
    /// The positions of the facts recorded, in order: the model's definitions may take two positions, so facts are
    /// compared by their place in this list.
    recorded: Vec<Position>,
}

impl Run {
    fn series(&self, i: &prop::sample::Index) -> SeriesId {
        match self.known.as_slice() {
            [] => SeriesId(1),
            known => i.get(known).0,
        }
    }

    fn step(&mut self, step: &Step) -> String {
        let s = &self.store;
        match step {
            Step::Define(spec) => {
                let got = block_on(s.define_series(spec.clone()));
                let mut given = ParameterChange::default();
                given.expected_interval = spec.expected_interval;
                given.staleness = spec.staleness;
                given.lateness_bound = spec.lateness_bound;
                given.counter = spec.counter;
                given.retention = Some(spec.retention);
                let interval = matches!(spec.kind, kvik::Kind::Interval { .. });
                saw_fields(&got, &given, interval);
                if let Ok(id) = got {
                    if self.known.iter().all(|(k, _)| *k != id) {
                        self.known.push((id, spec.clone()));
                        shown(s, id, spec);
                    }
                    return format!("{id:?} {:?}", s.series(id).unwrap());
                }
                defined(got)
            }
            Step::Change(i, from, change) => {
                let id = self.series(i);
                let before = queried(s.series(id));
                let got = block_on(s.set_parameters(id, Timestamp(*from), change.clone()));
                saw_fields(&got, change, false);
                if got.is_ok() {
                    let info = s.series(id).unwrap();
                    let mut given = info.spec.clone();
                    given.staleness = info.staleness;
                    given.expected_interval = change.expected_interval.or(given.expected_interval);
                    given.lateness_bound = change.lateness_bound.or(given.lateness_bound);
                    given.retention = change.retention.unwrap_or(given.retention);
                    shown(s, id, &given);
                } else {
                    assert_eq!(queried(s.series(id)), before, "a refused change");
                }
                format!("{} {}", defined(got), queried(s.series(id)))
            }
            Step::Retire(i, t) => defined(block_on(s.retire(self.series(i), Timestamp(*t)))),
            Step::Zone(z, t) => defined(block_on(
                s.set_site_zone(&ZoneName::from(*z), Timestamp(*t)),
            )),
            Step::Emit(drafts, how) => {
                let rs: Vec<_> = drafts.iter().map(|d| d.reading(&self.known)).collect();
                let ack = match how {
                    Emit::Normal => block_on(s.emit(&rs)),
                    Emit::Revise => block_on(s.emit_with(&rs, Intent::Revise)),
                    Emit::Try => s.try_emit(&rs).and_then(block_on),
                };
                for o in ack.iter().flat_map(|a| &a.outcomes) {
                    if let Outcome::Recorded { position, .. } = o {
                        self.recorded.push(*position);
                    }
                }
                emitted(ack)
            }
            Step::Advance(d) => {
                self.clock.advance(*d);
                String::new()
            }
            Step::Read(i, read) => self.read(self.series(i), read),
            Step::Route(i, r) => {
                let f = r.on(self.series(i));
                let got = block_on(self.consumer.route(f.clone()));
                if let Ok(id) = got {
                    let kept = self.consumer.routes().unwrap();
                    assert!(kept.contains(&(id, f)), "{kept:?}");
                }
                consumed("route", got)
            }
            Step::Unroute(i) => match self.consumer.routes().unwrap().as_slice() {
                [] => String::new(),
                routes => consumed("unroute", block_on(self.consumer.unroute(i.get(routes).0))),
            },
            Step::Watch(i, n, w) => {
                let (name, g) = (format!("g{n}"), w.on(self.series(i)));
                let got = block_on(self.consumer.watch(&name, g.clone()));
                if let Ok(id) = got {
                    let kept = self.consumer.gates().unwrap();
                    assert!(kept.contains(&(id, name, g)), "{kept:?}");
                }
                consumed("watch", got)
            }
            Step::Unwatch(n) => {
                consumed("unwatch", block_on(self.consumer.unwatch(&format!("g{n}"))))
            }
            Step::Poll(confirm) => {
                let mut ready = Vec::new();
                while let Some(d) = self.consumer.try_next().unwrap() {
                    ready.push(d);
                }
                if let (Some(i), false) = (confirm, ready.is_empty()) {
                    block_on(self.consumer.confirm(i.get(&ready).id)).unwrap();
                }
                for d in &ready {
                    saw(variant(&d.kind).as_str(), true);
                }
                ready.iter().map(told).collect::<Vec<_>>().join("\n")
            }
            Step::Live(i, (what, options)) => self.live(self.series(i), what, *options),
            Step::Reopen(later) => {
                let before = self.kept();
                block_on(s.shutdown()).unwrap();
                self.clock.advance(*later);
                self.store = match block_on(Store::open(self.config.clone())) {
                    Err(OpenError::SiteZoneMismatch { in_force, .. }) => {
                        self.config.time_zone = in_force;
                        block_on(Store::open(self.config.clone())).unwrap()
                    }
                    opened => opened.unwrap(),
                };
                self.consumer = taken(&self.store);
                assert_eq!(self.kept(), before, "after a restart");
                String::new()
            }
        }
    }

    /// What a restart keeps, exactly.
    fn kept(&self) -> impl PartialEq + Debug + use<> {
        let info = |(id, _): &(SeriesId, SeriesSpec)| self.store.series(*id).unwrap();
        (
            self.known.iter().map(info).collect::<Vec<_>>(),
            self.consumer.routes().unwrap(),
            self.consumer.gates().unwrap(),
        )
    }

    /// The first batch of a session with one live read.
    fn live(&self, id: SeriesId, what: &Opened, options: LiveOptions) -> String {
        let mut session = self.store.reader().session();
        if let Err(e) = session.open(what.on(id), options) {
            return variant(&e);
        }
        let first = session.next(Duration::MAX);
        queried(first.map(|b| b.expect("a new read opens at once").events))
    }

    fn read(&self, id: SeriesId, read: &Read) -> String {
        let r = self.store.reader();
        let range = |a: &i64, b: &i64| Timestamp(*a)..Timestamp(*b);
        match read {
            Read::Live => queried(r.live(id)),
            Read::Series => queried(r.series(id)),
            Read::At(t, view) => queried(r.at(id, Timestamp(*t), self.view(*view))),
            Read::Facts(a, b, view) => queried(
                r.facts(id, range(a, b), self.view(*view))
                    .and_then(Iterator::collect::<Result<Vec<_>, _>>),
            ),
            Read::Window(w, a) => queried(r.window(id, w.clone(), a.clone())),
            Read::Auto(a, b, max_points) => {
                let max_points = *max_points;
                queried(r.buckets(id, range(a, b), Resolution::Auto { max_points }))
            }
            Read::Step(a, b, d) => {
                let wide = (i128::from(*b) - i128::from(*a)).max(0);
                let few = wide / BUCKETS;
                let d = match d.as_nanos() as i128 {
                    n if n > 0 && n < few && wide / n <= 1_000_000 => {
                        Duration::from_nanos(few as u64)
                    }
                    _ => *d,
                };
                queried(r.buckets(id, range(a, b), Resolution::Step(d)))
            }
            Read::Interval(t) => queried(r.interval(id, Timestamp(*t))),
        }
    }

    /// `text` with each position of a recorded fact as its place in the order.
    fn placed(&self, text: &str) -> String {
        let mut out = text.to_string();
        for (i, p) in self.recorded.iter().enumerate() {
            out = out.replace(&format!("{p:?}"), &format!("fact {i}"));
        }
        out
    }

    /// The view, with a small sequence as the position of that recorded fact.
    fn view(&self, v: View) -> View {
        match v {
            View::AsOf(p) if (1..100).contains(&p.sequence) => {
                let fact = self.recorded.get(p.sequence as usize - 1);
                View::AsOf(fact.map_or(Position::new(p.generation, u64::MAX), |f| {
                    Position::new(p.generation, f.sequence)
                }))
            }
            v => v,
        }
    }

    /// Everything recorded, read back over all of time.
    fn all(&self) -> Vec<String> {
        let all = [
            Read::Live,
            Read::Series,
            Read::At(i64::MAX, View::Current),
            Read::Facts(i64::MIN, i64::MAX, View::History),
            Read::Window(
                Window::absolute(Timestamp::MIN..Timestamp(i64::MAX)),
                Aggregate::Count,
            ),
        ];
        let of = |(id, _): &(SeriesId, SeriesSpec)| {
            all.iter().map(|r| self.read(*id, r)).collect::<Vec<_>>()
        };
        self.known.iter().flat_map(of).collect()
    }
}

/// A store's name; its file system is dropped with it, also after a failed case, of which shrinking makes hundreds.
struct Name(String);

impl Drop for Name {
    fn drop(&mut self) {
        forget_env(&self.0);
    }
}

fn taken(s: &Store) -> Consumer {
    block_on(s.consumer("c", Start::Now, Select::None)).unwrap()
}

/// Runs the steps on a new store of each backend, side by side: no call panics, every value taken is shown as given,
/// both give the same answers, and both stop cleanly.
pub fn check(steps: &[Step]) {
    static CASE: AtomicU64 = AtomicU64::new(0);
    let case = CASE.fetch_add(1, Ordering::Relaxed);
    let names = BACKENDS.map(|b| Name(format!("edge-case-{case}-{b:?}")));
    let mut runs = [0, 1].map(|i| {
        let clock = ManualClock::new(start());
        let mut config = config_on(BACKENDS[i], &names[i].0, &clock);
        // Timers run when a step calls the store, so that both backends see the same evaluations.
        config.env.background_timers = false;
        let store = block_on(Store::open(config.clone())).unwrap();
        Run {
            consumer: taken(&store),
            config,
            store,
            clock,
            known: Vec::new(),
            recorded: Vec::new(),
        }
    });
    let mut both = |what: &dyn Debug, call: &dyn Fn(&mut Run) -> Vec<String>| {
        let [model, durable] = [0, 1].map(|i| {
            let run = &mut runs[i];
            let got = catch_unwind(AssertUnwindSafe(|| call(run)))
                .unwrap_or_else(|_| panic!("{:?} panicked at {what:?} of {steps:?}", BACKENDS[i]));
            got.iter().map(|text| run.placed(text)).collect::<Vec<_>>()
        });
        assert_eq!(
            model, durable,
            "model, then durable, at {what:?} of {steps:?}"
        );
    };
    for step in steps {
        both(step, &|run| vec![run.step(step)]);
    }
    both(&"the reads of everything", &|run| run.all());
    both(&"the stop", &|run| {
        let writes = !matches!(run.store.health(), Health::ReadOnly { .. });
        vec![format!("{writes} {:?}", block_on(run.store.shutdown()))]
    });
}

/// What a run of 256 cases and more must have seen taken, and refused.
const TAKEN: [&str; 9] = [
    "expected_interval",
    "staleness",
    "lateness_bound",
    "retention",
    "kind",
    "route",
    "watch",
    "Transition",
    "Resync",
];
const REFUSED: [&str; 11] = [
    "expected_interval",
    "staleness",
    "lateness_bound",
    "retention",
    "kind",
    "invalid n: a time of at most 292 years",
    "invalid width: a time of at most 292 years",
    "the window width is zero",
    "the dead-band is negative",
    "Gate(Duration)",
    "Gate(Coverage)",
];

#[test]
fn edge_calls_neither_panic_nor_differ() {
    // The model backend keeps each case's store in memory for the life of the process.
    let cases = (ProptestConfig::default().cases / 4).clamp(16, 1_024);
    let config = ProptestConfig {
        cases,
        failure_persistence: None,
        ..ProptestConfig::default()
    };
    let ran = TestRunner::new(config).run(&steps(), |steps| {
        check(&steps);
        Ok(())
    });
    ran.unwrap_or_else(|e| panic!("{e}"));
    let seen = SEEN.lock().unwrap().clone();
    println!("taken and refused: {seen:?}");
    if cases >= 256 {
        let count = |field: &str, i: usize| seen.get(field).map_or(0, |n| n[i]);
        assert!(TAKEN.iter().all(|f| count(f, 0) > 0), "{seen:?}");
        assert!(REFUSED.iter().all(|f| count(f, 1) > 0), "{seen:?}");
    }
}
