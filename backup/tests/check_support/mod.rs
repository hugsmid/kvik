//! The rig of the bucket check's tests: a store, uploaded, and the check of its bucket over a sink that notes when each
//! call was made.

#![allow(dead_code)]

use std::collections::BTreeSet;
use std::ops::Range;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::upload_support::*;
use kvik_backup::check::{BucketCheck, CheckConfig, CheckStep};
use kvik_backup::fake::{TestEnvelope, block_on};
use kvik_backup::fetch::Judge;
use kvik_backup::keys::Keys;
use kvik_backup::upload::BackupDriver;
use kvik_files::catalogue::{Catalogue, Tier};
use kvik_files::desc::{FileDescription, FileRef, kind};
use kvik_files::quarantine::{Quarantine, Reason};
use kvik_files::record::Body;
use kvik_log::fs::Fs;
use kvik_log::manifest::LostRange;
use kvik_log::name::SegmentName;
use kvik_sink_api::{BackupSink, ListPage, SinkFuture, Stored};

pub const MIN: Duration = Duration::from_secs(60);
pub const DAY: Duration = Duration::from_secs(86_400);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Call {
    Stat,
    Get,
    List,
}

/// The bucket, with the time of each call.
#[derive(Clone)]
pub struct Timed {
    pub sink: RecSink,
    pub now: Arc<Mutex<Duration>>,
    pub calls: Arc<Mutex<Vec<(Duration, Call, String)>>>,
}

impl Timed {
    fn note(&self, c: Call, key: &str) {
        let at = *lock(&self.now);
        lock(&self.calls).push((at, c, key.into()));
    }
}

impl BackupSink for Timed {
    fn put<'a>(&'a self, _: &'a str, _: Arc<[u8]>, _: [u8; 32]) -> SinkFuture<'a, Stored> {
        panic!("the check writes no object")
    }
    fn stat<'a>(&'a self, key: &'a str) -> SinkFuture<'a, Option<Stored>> {
        self.note(Call::Stat, key);
        self.sink.stat(key)
    }
    fn get<'a>(&'a self, key: &'a str, r: Option<Range<u64>>) -> SinkFuture<'a, Vec<u8>> {
        self.note(Call::Get, key);
        self.sink.get(key, r)
    }
    fn list<'a>(&'a self, prefix: &'a str, after: Option<&'a str>) -> SinkFuture<'a, ListPage> {
        self.note(Call::List, prefix);
        self.sink.list(prefix, after)
    }
}

/// A store, uploaded, and the check of its bucket.
pub struct Run {
    pub h: Harness,
    pub cfg: CheckConfig,
    pub check: Option<BucketCheck<Timed, TestEnvelope>>,
    pub sink: Timed,
    pub now: Duration,
    pub evicted: BTreeSet<FileRef>,
}

/// Lookups of one key spaced evenly by `spacing`.
pub fn every(spacing: Duration) -> Judge {
    Judge {
        lost_tries: 3,
        lost_over: 10 * MIN,
        retry_first: spacing,
        retry_max: spacing,
    }
}

impl Run {
    pub fn of(h: Harness, judge: Judge) -> Self {
        run_idle(&mut h.driver(), &mut Duration::default());
        let sink = Timed {
            sink: h.sink.clone(),
            now: Arc::default(),
            calls: Arc::default(),
        };
        let cfg = CheckConfig {
            judge,
            period: 30 * DAY,
            sample: true,
        };
        let mut r = Self {
            h,
            cfg,
            check: None,
            sink,
            now: Duration::ZERO,
            evicted: BTreeSet::new(),
        };
        r.restart();
        r
    }

    /// `n` sealed segments of ten positions each.
    pub fn new(n: usize, judge: Judge) -> Self {
        let mut h = Harness::new();
        for i in 0..n {
            h.seal(20 + i);
        }
        Self::of(h, judge)
    }

    pub fn restart(&mut self) {
        self.check = Some(BucketCheck::new(
            self.sink.clone(),
            TestEnvelope::new(KEY),
            Keys::new(ID),
            self.h.local(),
            self.cfg,
        ));
    }

    /// Takes file `i` off the local disk.
    pub fn evict(&mut self, i: usize) {
        let d = self.file(i);
        let path = if d.kind == kind::LOG_SEGMENT {
            let name = SegmentName {
                generation: d.generation,
                file_id: d.file_id,
                sealed: true,
            };
            self.h.dir.join("log").join(name.to_string())
        } else {
            let data = self.h.dir.join(kvik_files::name::DATA_DIR);
            data.join(kvik_files::name::compacted(d.generation, d.file_id))
        };
        self.h.fs.remove_file(&path).unwrap();
        self.evicted.insert(d.file_ref());
    }

    pub fn file(&self, i: usize) -> FileDescription {
        self.h.segments[i].0.clone()
    }

    pub fn key(&self, i: usize) -> String {
        Keys::new(ID).file(&self.file(i), 0)
    }

    pub fn step(&mut self) -> CheckStep {
        self.step_at(T0 + self.now.as_nanos() as i64)
    }

    /// One step with the wall clock at `wall`.
    pub fn step_at(&mut self, wall: i64) -> CheckStep {
        *lock(&self.sink.now) = self.now;
        let evicted = &self.evicted;
        let local = |f: FileRef| !evicted.contains(&f);
        let check = self.check.as_mut().unwrap();
        if let Some(s) = block_on(check.ask(&mut self.h.port(), self.now)).did {
            return s;
        }
        block_on(check.step(&mut self.h.port(), self.now, wall, &local))
    }

    /// Steps until the pass ends or `end` passes, waiting as told; what the steps did, apart from waits.
    pub fn until(&mut self, end: Duration) -> Vec<CheckStep> {
        let mut out = Vec::new();
        for _ in 0..10_000 {
            match self.step() {
                CheckStep::Retry { after } if self.now + after > end => return out,
                CheckStep::Retry { after } => {
                    assert!(after > Duration::ZERO);
                    self.now += after;
                }
                s @ CheckStep::Idle { .. } => {
                    out.push(s);
                    return out;
                }
                CheckStep::Failed(e) => panic!("{e}"),
                s => out.push(s),
            }
        }
        panic!("no end to the pass")
    }

    pub fn pass(&mut self) -> Vec<CheckStep> {
        let out = self.until(self.now + DAY);
        assert!(
            matches!(out.last(), Some(CheckStep::Idle { .. })),
            "{out:?}"
        );
        out
    }

    pub fn upload(&self) {
        let mut d = self.h.driver();
        run_idle(&mut d, &mut Duration::default());
        assert_eq!(d.progress().failing_since, None);
    }

    /// When each lookup of `key` was made.
    pub fn stats(&self, key: &str) -> Vec<Duration> {
        let calls = lock(&self.sink.calls);
        let of = calls.iter().filter(|c| c.1 == Call::Stat && c.2 == key);
        of.map(|c| c.0).collect()
    }

    pub fn downloads(&self) -> Vec<String> {
        let calls = lock(&self.sink.calls);
        let gets = calls.iter().filter(|c| c.1 == Call::Get);
        gets.map(|c| c.2.clone()).collect()
    }

    pub fn lists(&self) -> usize {
        let calls = lock(&self.sink.calls);
        calls.iter().filter(|c| c.1 == Call::List).count()
    }

    pub fn snapshot(&self) -> Catalogue {
        lock(&self.h.app()).catalogue().clone()
    }

    pub fn verified(&self, i: usize) -> bool {
        let e = self.snapshot().file(self.file(i).file_ref()).cloned();
        e.unwrap().verified.contains(&Tier::Deep)
    }

    pub fn findings(&self) -> Vec<(FileRef, Reason)> {
        let records = self.h.records();
        let of = records
            .iter()
            .filter_map(|r| Quarantine::from_body(&r.body));
        of.map(|q| q.unwrap())
            .map(|q| (q.file.file_ref(), q.reason))
            .collect()
    }

    pub fn losses(&self) -> Vec<LostRange> {
        let records = self.h.records();
        let of = records.iter().filter_map(|r| match &r.body {
            Body::LostRange(l) => Some(l.clone()),
            _ => None,
        });
        of.collect()
    }

    pub fn lost(&self, i: usize) -> Vec<(FileRef, Reason)> {
        vec![(self.file(i).file_ref(), Reason::LostInBucket)]
    }
}
