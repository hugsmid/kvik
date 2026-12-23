//! What the bucket holds for a damaged file no copy record names (repair design A1.4, last row; Q-12781): asked by
//! key, in a step of its own that needs no pass and no schedule, as the file waits for the answer. The answers last for
//! the process (Q-10422).

use std::collections::BTreeMap;
use std::time::Duration;

use kvik_files::catalogue::{Catalogue, FileEntry, Tier};
use kvik_files::desc::{FileRef, kind};
use kvik_files::restore::RestoredFile;
use kvik_files::tier::{CopyVerified, DeepCopy};
use kvik_sink_api::BackupSink;

use super::{BucketCheck, CheckError, CheckStep, retry};
use crate::envelope::Envelope;
use crate::fetch::{FetchState, LookedUp, Tried, fetch, reported};
use crate::port::ManifestPort;

/// What one [`BucketCheck::ask`] did.
#[derive(Debug)]
pub struct AskStep {
    /// One lookup, download or record; `None` with no file due.
    pub did: Option<CheckStep>,
    /// How long until a file is due, if one is asked for.
    pub next: Option<Duration>,
    /// The file the bucket answered about: absent, other content, or a download whole or bad. An object whose
    /// download then gets no answer, or that the key does not open, is no answer.
    pub answered: Option<FileRef>,
}

/// One file under the key its next upload would use.
type Key = (FileRef, u32);

#[derive(Debug, Default)]
pub(super) struct Asked {
    tries: FetchState,
    answer: Option<Answer>,
}

#[derive(Debug)]
enum Answer {
    /// No object, or none that verifies, by the thresholds.
    NoCopy,
    /// An object is there; that of a file recorded lost gets no copy record (Q-600).
    Present,
    /// The object's plaintext is the file's; its copy record is still to be written.
    Verified(DeepCopy),
}

/// The files to ask for: live and damaged on hot, or lost under a loss still open; with no copy recorded.
fn wanted(c: &Catalogue) -> Vec<&FileEntry> {
    let hot = c
        .quarantined()
        .keys()
        .filter(|f| c.damaged_on_hot(**f))
        .filter_map(|f| c.file(*f).filter(|e| e.is_live()));
    let lost = c
        .losses()
        .filter(|l| !l.acknowledged)
        .flat_map(|l| l.files.iter())
        .filter_map(|l| c.file(l.file));
    hot.chain(lost)
        .filter(|e| e.deep.is_none())
        .filter(|e| matches!(e.description.kind, kind::LOG_SEGMENT | kind::COMPACTED))
        .collect()
}

fn key(e: &FileEntry) -> Key {
    (e.description.file_ref(), e.restatement)
}

impl<S: BackupSink, E: Envelope> BucketCheck<S, E> {
    /// The files with no copy recorded for which the bucket holds none, or none that verifies.
    pub fn no_copies(&self) -> impl Iterator<Item = FileRef> + '_ {
        self.asked
            .iter()
            .filter(|(_, a)| matches!(a.answer, Some(Answer::NoCopy)))
            .map(|((f, _), _)| *f)
    }

    /// One step, at `mono` on the monotonic clock, for a file that is due, if any is; nothing while the port holds
    /// uploads back. A record that fails is tried again by the next call.
    pub async fn ask<M: ManifestPort>(&mut self, port: &mut M, mono: Duration) -> AskStep {
        if port.holds() {
            return AskStep {
                did: None,
                next: None,
                answered: None,
            };
        }
        let snap = port.snapshot();
        let mut answered = None;
        let did = match self.ask_one(port, &snap, mono, &mut answered).await {
            Ok(s) => s,
            Err(e) => Some(CheckStep::Failed(e)),
        };
        let due = |a: &Asked| match &a.answer {
            None => Some(a.tries.not_before()),
            Some(Answer::Verified(_)) => Some(mono),
            Some(Answer::NoCopy | Answer::Present) => None,
        };
        let next = self.asked.values().filter_map(due).min();
        AskStep {
            did,
            next: next.map(|t| t.saturating_sub(mono)),
            answered,
        }
    }

    async fn ask_one<M: ManifestPort>(
        &mut self,
        port: &mut M,
        snap: &Catalogue,
        mono: Duration,
        answered: &mut Option<FileRef>,
    ) -> Result<Option<CheckStep>, CheckError> {
        let files: BTreeMap<Key, &FileEntry> =
            wanted(snap).into_iter().map(|e| (key(e), e)).collect();
        self.asked.retain(|k, _| files.contains_key(k));
        for (k, e) in &files {
            let a = self.asked.entry(*k).or_default();
            if let Some(Answer::Verified(copy)) = &a.answer {
                let c = CopyVerified {
                    file: e.description.clone(),
                    tier: Tier::Deep,
                    copy: copy.clone(),
                };
                port.append(c.to_body())?;
                return Ok(Some(CheckStep::Found { file: k.0 }));
            }
        }
        let due = self
            .asked
            .iter_mut()
            .filter(|(_, a)| a.answer.is_none() && a.tries.not_before() <= mono)
            .min_by_key(|(k, a)| (a.tries.not_before(), **k));
        let Some((k, a)) = due else {
            return Ok(None);
        };
        let (e, state, judge) = (files[k], &mut a.tries, &self.cfg.judge);
        let no_copy = CheckStep::NoCopy { file: k.0 };
        let object = self.keys.file(&e.description, e.restatement);
        self.figures.lookups += 1;
        let stored = match reported(&self.sink, &self.keys, judge, &object, state, mono).await {
            Ok(s) => s,
            Err(LookedUp::Lost) => {
                *answered = Some(k.0);
                a.answer = Some(Answer::NoCopy);
                return Ok(Some(no_copy));
            }
            Err(LookedUp::Unanswered) => return Ok(Some(retry(state, mono))),
            Err(LookedUp::Failed(e)) => {
                state.transient(judge, mono, e.to_string());
                return Err(e.into());
            }
            Err(_) => {
                *answered = Some(k.0);
                return Ok(Some(CheckStep::LookedUp));
            }
        };
        if !e.is_live() {
            *answered = Some(k.0);
            a.answer = Some(Answer::Present);
            return Ok(Some(CheckStep::LookedUp));
        }
        let file = RestoredFile {
            description: e.description.clone(),
            tier: Tier::Deep,
            copy: DeepCopy {
                size: stored.size,
                sha256: stored.sha256,
                restatement: e.restatement,
            },
        };
        let env = &self.envelope;
        let tried = fetch(&self.sink, env, &self.keys, judge, &file, state, mono).await;
        if matches!(tried, Tried::Plain(_) | Tried::Retry(_) | Tried::Lost(_)) {
            *answered = Some(k.0);
        }
        match tried {
            Tried::Plain(_) => a.answer = Some(Answer::Verified(file.copy)),
            Tried::Retry(_) => {}
            Tried::Unanswered => return Ok(Some(retry(state, mono))),
            Tried::Lost(_) => {
                a.answer = Some(Answer::NoCopy);
                return Ok(Some(no_copy));
            }
            Tried::WrongKey => {
                state.transient(judge, mono, "wrong key".into());
                return Err(CheckError::WrongKey { file: k.0 });
            }
            Tried::Failed(e) => {
                state.transient(judge, mono, e.to_string());
                return Err(e.into());
            }
        }
        Ok(Some(CheckStep::LookedUp))
    }
}
