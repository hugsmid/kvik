//! The clock of `repair.copy_wait` (Q-13022): how long nobody has had an answer about a damaged file's copy. An answer
//! restarts it and nothing stops it, so the wait ends though the backup thread is stalled or has ended. In memory: a
//! restart starts it again.

use super::super::repair::copy::CopyAnswer;
use super::*;

/// What bears on every file's clock.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Attaches {
    /// The first attach of this run that got past its first checks, whatever became of it (Q-13024).
    tried: Option<Duration>,
    /// The attach that passed.
    passed: Option<Duration>,
    /// The last turn that found the manifest held.
    held: Option<Duration>,
    /// Whether the last turn found it held.
    holding: bool,
}

/// What is left of a file's wait.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Left {
    /// No attach was tried in this run: the wait has not begun and has no end.
    Unbegun,
    For(Duration),
    Passed,
}

impl State {
    /// What is left at `now` of the wait of `f`, known damaged since `since`.
    fn left(&self, f: FileRef, since: Duration, now: Duration) -> Left {
        let a = &self.attaches;
        let Some(attach) = a.passed.or(a.tried) else {
            return Left::Unbegun;
        };
        let heard = self.files.get(&f).and_then(|t| t.heard);
        let from = [Some(since), heard, a.held]
            .into_iter()
            .flatten()
            .fold(attach, Duration::max);
        match self.copy_wait.saturating_sub(now.saturating_sub(from)) {
            Duration::ZERO => Left::Passed,
            left => Left::For(left),
        }
    }

    /// Why the copy of `f` has not replaced it yet.
    fn why(&self, f: FileRef) -> &str {
        let t = self.files.get(&f);
        let said = t.and_then(|t| t.status.as_deref());
        if self.attaches.passed.is_none() {
            "no attach of the backup has passed in this run"
        } else if let Some(s) = said.filter(|_| t.is_some_and(|t| t.out.is_some())) {
            s
        } else if self.source.is_none() {
            "repairs from a copy have ended for this run"
        } else if self.attaches.holding {
            "repair from a copy waits: the manifest is held"
        } else if let Some(s) = said {
            s
        } else if t.is_some_and(|t| t.copy.is_some()) {
            "a copy was fetched and waits to replace the file"
        } else {
            "repair from a copy waits for an answer from the bucket"
        }
    }
}

impl Shared {
    /// An attach got past its first checks.
    pub(crate) fn attach_tried(&self, now: Duration) {
        self.lock().attaches.tried.get_or_insert(now);
    }

    /// The attach that passed, or none after all.
    pub(crate) fn attach_passed(&self, at: Option<Duration>) {
        self.lock().attaches.passed = at;
    }

    /// Notes whether a turn found the manifest held.
    pub(super) fn turn(&self, held: bool, now: Duration) {
        let a = &mut self.lock().attaches;
        a.holding = held;
        if held {
            a.held = Some(now);
        }
    }

    /// The bucket answered about `f`, or a kept copy of it that still serves was tried.
    pub(crate) fn heard(&self, f: FileRef, now: Duration) {
        self.lock().files.entry(f).or_default().heard = Some(now);
    }

    /// Whether recording `f` lost is refused as `LostRefusal::Backup`: a copy may still come and nobody has gone
    /// `repair.copy_wait` without an answer about it. `f` is live and taken as damaged; one that neither this run nor a
    /// finding knows as damaged is damaged from `now`.
    pub(crate) fn refuses_loss(&self, c: &Catalogue, f: FileRef, now: Duration) -> bool {
        self.driver.refresh(c, self.no_copies());
        if self.driver.copy_answer(f) != CopyAnswer::MayCome {
            return false;
        }
        let found = || c.damaged_on_hot(f).then_some(Duration::ZERO);
        let since = self.latch.damaged_since(f.file_id).or_else(found);
        self.lock().left(f, since.unwrap_or(now), now) != Left::Passed
    }

    /// The repair's state of `f` for health (Q-10862): why its copy has not replaced it, and what is left of the wait.
    /// Of a file no longer marked it names no wait: [`Shared::refuses_loss`] alone says when that one begins.
    pub(crate) fn status(&self, f: FileRef, now: Duration) -> Option<String> {
        match self.driver.copy_answer(f) {
            CopyAnswer::NoBackup => return None,
            CopyAnswer::NoCopy => {
                let s = self.lock();
                let said = s.files.get(&f).and_then(|t| t.status.clone());
                return Some(said.unwrap_or_else(|| NO_COPY.into()));
            }
            CopyAnswer::MayCome => {}
        }
        let since = self.latch.damaged_since(f.file_id)?;
        let s = self.lock();
        Some(match s.left(f, since, now) {
            Left::Unbegun => {
                "attach the backup first: recording the file lost is refused until an attach is tried"
                    .into()
            }
            Left::For(left) => format!(
                "{}; recording the file lost is refused for {}s more",
                s.why(f),
                left.as_secs()
            ),
            Left::Passed => format!(
                "{}; the copy wait has passed, so the file may be recorded lost",
                s.why(f)
            ),
        })
    }
}
