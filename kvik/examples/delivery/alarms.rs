//! L6, missed alarms: a child process owns the store, sends W1's load and three scripted signals and keeps a consumer
//! with threshold, held-for and stale-for funnels and level gates. The parent kills it at drawn times and starts it
//! again, keeps the journal, and scores it ([`super::score`]).
//!
//! A process kill leaves the machine's page cache: it says nothing about a power loss.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use kvik::{
    Condition, Consumer, Funnel, Gate, Input, Level, Outcome, Reading, Select, SeriesId, Start,
    Store, Timestamp, Value,
};

use super::common::{
    Lcg, Schedule, Scratch, block_on, define_w1, gauge, next_before, open, raw, w1_rate, wall_ns,
};
use super::journal::{self, Event, Key, Rule, write};
use super::score::{Score, score};

/// The variable that holds a child's orders.
pub const ORDERS: &str = "KVIK_DELIVERY_CHILD";

const NAME: &str = "alarms";
const THRESHOLDS: usize = 4;
const HELD: usize = 2;
const STALE: usize = 2;
const ON: f64 = 60.0;
const CLEAR: f64 = 50.0;
const HOLD: Duration = Duration::from_millis(100);
const LIMIT: Duration = Duration::from_millis(150);
const BEYOND: Duration = Duration::from_millis(50);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Task {
    /// Defines the series, routes and gates, and ends.
    Setup,
    /// Runs until killed.
    Run,
    /// Runs until the consumer was taken this many times, then drains and ends.
    Finish(u64),
}

/// What a child is told to do.
#[derive(Clone, Debug, PartialEq)]
pub struct Orders {
    pub dir: PathBuf,
    pub seed: u64,
    pub task: Task,
    /// Readings the run before never had acknowledged.
    pub resend: Vec<(Key, f64)>,
}

impl Orders {
    pub fn encode(&self) -> String {
        let task = match self.task {
            Task::Setup => "setup".into(),
            Task::Run => "run".into(),
            Task::Finish(n) => n.to_string(),
        };
        let resend: Vec<String> = self
            .resend
            .iter()
            .map(|((s, t), v)| format!("{s}:{t}:{v}"))
            .collect();
        let dir = self.dir.display();
        format!("{}|{task}|{}|{dir}", self.seed, resend.join(","))
    }

    pub fn decode(s: &str) -> Orders {
        let mut it = s.splitn(4, '|');
        let mut next = || it.next().expect("four parts");
        let seed = next().parse().unwrap();
        let task = match next() {
            "setup" => Task::Setup,
            "run" => Task::Run,
            n => Task::Finish(n.parse().unwrap()),
        };
        let resend = next()
            .split(',')
            .filter(|s| !s.is_empty())
            .map(|s| {
                let f: Vec<&str> = s.split(':').collect();
                (
                    (f[0].parse().unwrap(), f[1].parse().unwrap()),
                    f[2].parse().unwrap(),
                )
            })
            .collect();
        Orders {
            dir: next().into(),
            seed,
            task,
            resend,
        }
    }
}

/// Sends one reading and journals it before and after.
fn send(store: &Store, id: SeriesId, t: i64, value: f64) {
    let key = (id.0, t);
    write(&[Event::Intent {
        key,
        value,
        wall: wall_ns(),
    }]);
    let r = Reading::new(id, Timestamp(t), Value::F64(value));
    let ack = block_on(store.emit(&[r])).unwrap();
    let position = match ack.outcomes[0] {
        Outcome::Recorded { position, .. } => Some((position.generation, position.sequence)),
        Outcome::Duplicate => None,
        ref o => panic!("a reading was refused: {o:?}"),
    };
    write(&[Event::Acked {
        key,
        position,
        wall: wall_ns(),
    }]);
}

struct Signals {
    threshold: Vec<SeriesId>,
    held: Vec<SeriesId>,
    stale: Vec<SeriesId>,
}

fn define_signals(store: &Store) -> Signals {
    let define = |kind: &str, n: usize, limit: Duration| -> Vec<SeriesId> {
        (0..n)
            .map(|i| {
                let spec = gauge(format!("alarm/{kind}{i}/power"))
                    .expected_interval(limit / 3)
                    .staleness(limit);
                block_on(store.define_series(spec)).unwrap()
            })
            .collect()
    };
    Signals {
        threshold: define("threshold", THRESHOLDS, Duration::from_secs(60)),
        held: define("held", HELD, Duration::from_secs(60)),
        stale: define("stale", STALE, LIMIT),
    }
}

fn setup(store: &Store) {
    define_w1(store);
    let s = define_signals(store);
    let mut c = block_on(store.consumer(NAME, Start::Now, Select::None)).unwrap();
    write(&[Event::Take { wall: wall_ns() }]);
    block_on(c.route(Funnel::facts(Select::All))).unwrap();
    // Each gate starts from a value, so that every later change is a transition between levels.
    for id in s.threshold.iter().chain(&s.held).chain(&s.stale) {
        send(store, *id, wall_ns(), 0.0);
    }
    let route = |id: &SeriesId, condition: Condition, rule: Rule| {
        let f = Funnel {
            condition: Some(condition),
            ..Funnel::facts(Select::Ids(vec![*id]))
        };
        let funnel = block_on(c.route(f)).unwrap().0;
        write(&[Event::Watch {
            rule,
            id: funnel,
            series: id.0,
        }]);
    };
    for id in &s.threshold {
        let rule = Rule::Threshold {
            on: ON,
            clear: CLEAR,
        };
        route(id, Condition::above(ON).clear_below(CLEAR), rule);
    }
    for id in &s.held {
        let n = HOLD.as_nanos() as i64;
        route(
            id,
            Condition::held_for(ON, HOLD),
            Rule::Held { above: ON, n },
        );
    }
    for id in &s.stale {
        let after = (LIMIT + BEYOND).as_nanos() as i64;
        route(id, Condition::stale_for(BEYOND), Rule::Stale { after });
    }
    for (i, id) in s.threshold.iter().chain(&s.held).enumerate() {
        let gate = Gate::levels(Input::value(*id), [Level::above(ON).clear(CLEAR)]);
        let g = block_on(c.watch(&format!("level{i}"), gate)).unwrap();
        write(&[Event::Watch {
            rule: Rule::Level {
                at: ON,
                clear: CLEAR,
            },
            id: g.0,
            series: id.0,
        }]);
    }
    drain(&mut c, Duration::from_millis(300));
}

/// Takes and confirms until nothing came for `quiet`.
fn drain(c: &mut Consumer, quiet: Duration) {
    while let Some(d) = next_before(c, Instant::now() + quiet) {
        journal::deliver(c, &d, wall_ns(), Duration::ZERO);
    }
}

/// The child: runs `orders` to their end, or until it is killed.
pub fn child(orders: &Orders) {
    let store = open(&orders.dir, None);
    if orders.task == Task::Setup {
        setup(&store);
        block_on(store.shutdown()).unwrap();
        write(&[Event::Ended { wall: wall_ns() }]);
        return;
    }
    let (w1, signals) = (define_w1(&store), define_signals(&store));
    let stop = AtomicBool::new(false);
    let going = || !stop.load(Ordering::Relaxed);
    // Nothing else goes out on a series before what the run before left open on it.
    for ((s, t), v) in &orders.resend {
        send(&store, SeriesId(*s), *t, *v);
    }
    thread::scope(|s| {
        let (store, going) = (&store, &going);
        for k in 0..2 {
            let w1 = &w1;
            s.spawn(move || {
                let mut schedule = Schedule::new(w1_rate(), orders.seed, k, 2);
                let origin = Instant::now();
                while going() {
                    let (at, i) = schedule.pop();
                    let due = Duration::from_nanos(at);
                    while going() && origin.elapsed() < due {
                        thread::sleep(
                            due.saturating_sub(origin.elapsed())
                                .min(Duration::from_millis(20)),
                        );
                    }
                    if going() {
                        send(store, w1[i], wall_ns(), i as f64);
                    }
                }
            });
        }
        let signals = &signals;
        s.spawn(move || {
            let mut g = Lcg(orders.seed ^ 1);
            while going() {
                let id = signals.threshold[g.within(0, THRESHOLDS as u64) as usize];
                let v = [10.0, 55.0, 90.0][g.within(0, 3) as usize];
                send(store, id, wall_ns(), v);
                thread::sleep(Duration::from_millis(g.within(2, 30)));
            }
            for id in &signals.threshold {
                send(store, *id, wall_ns(), 90.0);
            }
        });
        s.spawn(move || {
            let mut g = Lcg(orders.seed ^ 2);
            while going() {
                let id = signals.held[g.within(0, HELD as u64) as usize];
                let v = [10.0, 90.0, 90.0][g.within(0, 3) as usize];
                send(store, id, wall_ns(), v);
                thread::sleep(Duration::from_millis(g.within(20, 120)));
            }
            for id in &signals.held {
                send(store, *id, wall_ns(), 90.0);
            }
        });
        s.spawn(move || {
            let mut g = Lcg(orders.seed ^ 3);
            while going() {
                let id = signals.stale[g.within(0, STALE as u64) as usize];
                send(store, id, wall_ns(), 1.0);
                thread::sleep(Duration::from_millis(g.within(20, 200)));
            }
            for id in &signals.stale {
                send(store, *id, wall_ns(), 1.0);
            }
        });
        consume(store, orders, &stop);
    });
    block_on(store.shutdown()).unwrap();
    write(&[Event::Ended { wall: wall_ns() }]);
}

/// Takes the consumer again and again, away for a while before each time; the load goes on meanwhile.
fn consume(store: &Store, orders: &Orders, stop: &AtomicBool) {
    let mut g = Lcg(orders.seed ^ 4);
    let mut taken = 0;
    loop {
        thread::sleep(Duration::from_millis(g.within(0, 300)));
        write(&[Event::Take { wall: wall_ns() }]);
        let mut c = block_on(store.consumer(NAME, Start::Now, Select::None)).unwrap();
        taken += 1;
        if orders.task == Task::Finish(taken) {
            stop.store(true, Ordering::Relaxed);
            // Longer than any hold or staleness limit, and than the deliver thread's timer.
            drain(&mut c, Duration::from_millis(1_500));
            journal::counts(store);
            return;
        }
        let until = Instant::now() + Duration::from_millis(g.within(50, 600));
        while let Some(d) = next_before(&mut c, until) {
            // Some alarms take a while to act on, so that kills fall before their confirmation too.
            let work = Duration::from_millis([0, 0, 0, 20][g.within(0, 4) as usize]);
            if journal::deliver(&c, &d, wall_ns(), work) {
                journal::counts(store);
            }
        }
    }
}

/// How to start a child of this program: the command, before its orders are set.
pub type Spawn<'a> = &'a dyn Fn() -> Command;

/// Runs a child, kills it after `kill` if given, and appends its journal.
fn run_child(spawn: Spawn<'_>, orders: &Orders, kill: Option<Duration>, events: &mut Vec<Event>) {
    let mut child = spawn()
        .env(ORDERS, orders.encode())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let pipe = BufReader::new(child.stderr.take().unwrap());
    let reader = thread::spawn(move || {
        let (mut events, mut other) = (Vec::new(), Vec::new());
        for line in pipe.lines().map_while(Result::ok) {
            match journal::parse(&line) {
                Some(e) => events.push(e),
                None => other.push(line),
            }
        }
        (events, other)
    });
    if let Some(after) = kill {
        thread::sleep(after);
        child.kill().unwrap();
    }
    let status = child.wait().unwrap();
    let (got, other) = reader.join().unwrap();
    let ended = matches!(got.last(), Some(Event::Ended { .. }));
    // A child that ended on its own before its kill failed, unless it was told to end.
    let failed = other.iter().any(|l| l.contains("panicked"));
    assert!(
        !failed && (kill.is_some() || (ended && status.success())),
        "the child failed ({status}): {other:?}"
    );
    events.extend(got);
    if kill.is_some() {
        events.push(Event::Killed);
    }
}

/// `kills` kills of the store's process at drawn times, then a run that drains. Returns the journal.
pub fn killed(dir: &Path, spawn: Spawn<'_>, kills: usize, seed: u64) -> Vec<Event> {
    let scratch = Scratch::new(dir, "alarms");
    let mut g = Lcg(seed);
    let mut events = Vec::new();
    let mut orders = Orders {
        dir: scratch.0.clone(),
        seed,
        task: Task::Setup,
        resend: Vec::new(),
    };
    run_child(spawn, &orders, None, &mut events);
    for _ in 0..kills {
        orders.task = Task::Run;
        orders.seed = g.next();
        orders.resend = journal::unacknowledged(&events);
        // A quarter falls into the start and the resume.
        let after = if g.within(0, 4) == 0 {
            g.within(0, 150)
        } else {
            g.within(150, 1_200)
        };
        run_child(
            spawn,
            &orders,
            Some(Duration::from_millis(after)),
            &mut events,
        );
    }
    finish(spawn, orders, 1, &mut events, &mut g);
    events
}

/// The consumer alone stopped `stops` times while the load goes on in one run. Returns the journal.
pub fn stopped(dir: &Path, spawn: Spawn<'_>, stops: u64, seed: u64) -> Vec<Event> {
    let scratch = Scratch::new(dir, "stops");
    let mut events = Vec::new();
    let orders = Orders {
        dir: scratch.0.clone(),
        seed,
        task: Task::Setup,
        resend: Vec::new(),
    };
    run_child(spawn, &orders, None, &mut events);
    finish(spawn, orders, stops + 1, &mut events, &mut Lcg(seed));
    events
}

fn finish(spawn: Spawn<'_>, orders: Orders, takes: u64, events: &mut Vec<Event>, g: &mut Lcg) {
    let orders = Orders {
        seed: g.next(),
        task: Task::Finish(takes),
        resend: journal::unacknowledged(events),
        ..orders
    };
    run_child(spawn, &orders, None, events);
}

fn row(what: &str, seed: u64, s: &Score) {
    println!(
        "\n{what}, seed {seed}\n\n| figure | condition funnels | gates | facts |\n|---|---:|---:|---:|"
    );
    let line = |name: &str, cells: [Option<usize>; 3]| {
        let c = cells.map(|c| c.map_or("-".into(), |c| c.to_string()));
        println!("| {name} | {} | {} | {} |", c[0], c[1], c[2]);
    };
    line(
        "became true, or changed, while the consumer was away: delivered on resume",
        [Some(s.on_resume), Some(s.gates_on_resume), None],
    );
    line("delivered live", [Some(s.live), Some(s.gates_live), None]);
    line(
        "delivered again, not confirmed before (allowed)",
        [Some(s.resent), Some(s.gates_resent), Some(s.facts_again)],
    );
    line(
        "delivered twice, though confirmed",
        [Some(s.twice), Some(s.gates_twice), None],
    );
    line(
        "**lost**",
        [Some(s.lost), Some(s.gates_lost), Some(s.facts_lost)],
    );
    line(
        "cleared before the resume (not promised for funnels)",
        [Some(s.cleared), None, None],
    );
    line(
        "cleared during the catch-up after the resume (not promised for funnels)",
        [Some(s.cleared_catching_up), None, None],
    );
    line(
        "between the levels at the resume, reported false (spec §6)",
        [Some(s.between), None, None],
    );
    line(
        "dropped by a reset point, told by the resync's state alone (Q-2170)",
        [None, Some(s.gates_reseeded), None],
    );
    line(
        "state the readings do not give",
        [Some(s.wrong), Some(s.gates_wrong), None],
    );
    println!(
        "\nKills {}; handles taken {}, resumes completed {}; reset points {}. Gate transitions expected {}; readings \
         {}. From before the take without `replayed`: {}; live with it: {}. The store's own counts: transitions not \
         delivered {}, resumes not replayed {}, gates reseeded {}.",
        s.kills,
        s.taken,
        s.resumed,
        s.reset_points,
        s.gates_expected,
        s.facts,
        s.unflagged,
        s.flagged_live,
        s.counts[0],
        s.counts[1],
        s.counts[2],
    );
    for p in &s.problems {
        println!("- seed {seed}: {p}");
    }
}

/// The command: both cells `runs` times; returns the failures.
pub fn command(
    dir: &Path,
    runs: usize,
    kills: usize,
    seed: u64,
    raw_file: Option<&Path>,
    spawn: Spawn<'_>,
) -> usize {
    let mut failures = 0;
    raw(raw_file, std::iter::once("cell,run,event".into()));
    for r in 0..runs {
        let seed = seed + r as u64;
        let cells = [
            ("Process killed", killed(dir, spawn, kills, seed)),
            (
                "Consumer stopped, ingest going on",
                stopped(dir, spawn, kills as u64, seed),
            ),
        ];
        for (what, events) in cells {
            raw(raw_file, events.iter().map(|e| format!("{what},{r},{e}")));
            let s = score(&events);
            row(what, seed, &s);
            failures += s.failures();
        }
    }
    println!(
        "\nA process kill does not test a power loss: the page cache survives it. The power-loss differential \
         (`kvik/tests/consumer_crash_differential.rs`) covers that in memory; a power-cut rig is roadmap work."
    );
    failures
}
