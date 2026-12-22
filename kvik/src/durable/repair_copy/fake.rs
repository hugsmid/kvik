//! A [`DeepSource`] for tests, which answers as it is told.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kvik_backup::DriverFuture;
use kvik_backup::fetch::FetchState;
use kvik_backup::repair::{DeepSource, Fetched, Looked};
use kvik_files::restore::RestoredFile;

use crate::durable::lock;

/// What the fake bucket answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Answer {
    Copy,
    /// The copy, cut short: it passes the fake's own check and fails the device read-back (S3).
    Torn,
    Unreachable,
    Retry,
    Lost,
}

/// A [`DeepSource`] holding one file's plaintext; three bad downloads are a loss (Q-82).
#[derive(Debug)]
pub(crate) struct Fake {
    plain: Vec<u8>,
    answer: Mutex<Answer>,
    bad: AtomicU32,
    pub(crate) fetches: AtomicU32,
    pub(crate) lookups: AtomicU32,
}

impl Fake {
    pub(crate) fn new(plain: Vec<u8>) -> Arc<Self> {
        Arc::new(Self {
            plain,
            answer: Mutex::new(Answer::Copy),
            bad: AtomicU32::new(0),
            fetches: AtomicU32::new(0),
            lookups: AtomicU32::new(0),
        })
    }

    pub(crate) fn set(&self, a: Answer) {
        *lock(&self.answer) = a;
    }
}

impl DeepSource for Fake {
    fn look_up<'a>(
        &'a self,
        _file: &'a RestoredFile,
        _state: &'a mut FetchState,
        _now: Duration,
    ) -> DriverFuture<'a, Looked> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        let a = *lock(&self.answer);
        Box::pin(async move {
            match a {
                Answer::Copy | Answer::Torn => Looked::Present,
                Answer::Unreachable => Looked::Unreachable {
                    reason: "no answer".into(),
                },
                Answer::Retry => Looked::Retry {
                    after: Duration::ZERO,
                    reason: "absent".into(),
                },
                Answer::Lost => Looked::Lost,
            }
        })
    }

    fn fetch<'a>(
        &'a self,
        _file: &'a RestoredFile,
        _state: &'a mut FetchState,
        _now: Duration,
    ) -> DriverFuture<'a, Fetched> {
        self.fetches.fetch_add(1, Ordering::SeqCst);
        let a = *lock(&self.answer);
        Box::pin(async move {
            match a {
                Answer::Copy => Fetched::Plain(self.plain.clone()),
                Answer::Torn => Fetched::Plain(self.plain[..self.plain.len() / 2].to_vec()),
                Answer::Unreachable => Fetched::Unreachable {
                    reason: "no answer".into(),
                },
                Answer::Retry => Fetched::Retry {
                    after: Duration::ZERO,
                    reason: "absent".into(),
                },
                Answer::Lost => Fetched::Lost,
            }
        })
    }

    fn bad_download(&self, _state: &mut FetchState, _now: Duration, reason: String) -> Fetched {
        if self.bad.fetch_add(1, Ordering::SeqCst) + 1 >= 3 {
            Fetched::Lost
        } else {
            Fetched::Retry {
                after: Duration::ZERO,
                reason,
            }
        }
    }
}
