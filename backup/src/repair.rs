//! The source of a verified copy for the repair of a damaged local file (restore-83 2.4). The repair judges an object
//! as a restore does: one try at a time through [`crate::fetch`], with the thresholds of Q-82.

use std::time::Duration;

use kvik_files::restore::RestoredFile;
use kvik_sink_api::BackupSink;

use crate::DriverFuture;
use crate::envelope::Envelope;
use crate::fetch::{FetchState, Judge, Tried, Verdict, fetch};
use crate::keys::Keys;

/// What one try at a file's copy gave.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fetched {
    /// The plaintext, its hash checked against the file's description.
    Plain(Vec<u8>),
    /// The object answered and failed under the thresholds: try again after `after`.
    Retry {
        /// No try before this.
        after: Duration,
        /// Why this try failed.
        reason: String,
    },
    /// The copy is lost or corrupted by the thresholds of Q-82.
    Lost,
    /// The bucket did not answer, or failed in a way that says nothing about the object; never counts towards a
    /// loss (Q-10580). No try before the state's [`FetchState::not_before`].
    Unreachable {
        /// Why.
        reason: String,
    },
}

/// Fetches one file's verified copy.
pub trait DeepSource: Send + Sync {
    /// One try at `file`'s copy, judged as a restore judges it (Q-82); `state` carries the tries of this run.
    fn fetch<'a>(
        &'a self,
        file: &'a RestoredFile,
        state: &'a mut FetchState,
        now: Duration,
    ) -> DriverFuture<'a, Fetched>;
    /// Counts a copy that came back whole and then failed its read-back from the local device as a bad download
    /// (restore-83 A.4 S3): [`Fetched::Retry`] under the thresholds, [`Fetched::Lost`] once they are met.
    fn bad_download(&self, state: &mut FetchState, now: Duration, reason: String) -> Fetched;
}

/// A [`DeepSource`] over the backup's sink and envelope.
pub struct SinkSource<S, E> {
    sink: S,
    envelope: E,
    keys: Keys,
    judge: Judge,
}

impl<S: BackupSink, E: Envelope> SinkSource<S, E> {
    /// A source for the store `store_id`, its objects opened by `envelope`.
    pub fn new(sink: S, envelope: E, store_id: [u8; 16], judge: Judge) -> Self {
        Self {
            sink,
            envelope,
            keys: Keys::new(store_id),
            judge,
        }
    }
}

impl<S, E> SinkSource<S, E> {
    /// A fault that says nothing about the object paces the next try like a transient one (Q-10580).
    fn back_off(&self, state: &mut FetchState, now: Duration, reason: String) -> Fetched {
        state.transient(&self.judge, now, reason);
        Fetched::Unreachable {
            reason: state.reason().to_owned(),
        }
    }
}

impl<S: BackupSink, E: Envelope> DeepSource for SinkSource<S, E> {
    fn fetch<'a>(
        &'a self,
        file: &'a RestoredFile,
        state: &'a mut FetchState,
        now: Duration,
    ) -> DriverFuture<'a, Fetched> {
        Box::pin(async move {
            let got = fetch(
                &self.sink,
                &self.envelope,
                &self.keys,
                &self.judge,
                file,
                state,
                now,
            )
            .await;
            match got {
                Tried::Plain(p) => Fetched::Plain(p),
                Tried::Retry(after) => Fetched::Retry {
                    after,
                    reason: state.reason().to_owned(),
                },
                Tried::Lost(_) => Fetched::Lost,
                Tried::Unanswered => Fetched::Unreachable {
                    reason: state.reason().to_owned(),
                },
                Tried::WrongKey => {
                    self.back_off(state, now, "the backup's key does not open the copy".into())
                }
                Tried::Failed(e) => self.back_off(state, now, e.to_string()),
            }
        })
    }

    fn bad_download(&self, state: &mut FetchState, now: Duration, reason: String) -> Fetched {
        match state.bad_download(&self.judge, now, reason) {
            Verdict::Lost => Fetched::Lost,
            Verdict::Retry(after) => Fetched::Retry {
                after,
                reason: state.reason().to_owned(),
            },
        }
    }
}

#[cfg(test)]
#[path = "repair_tests.rs"]
mod tests;
