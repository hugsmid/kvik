//! One try of one file's copy in the bucket, and the judge of its failures (Q-82). The restore and the repair from a
//! copy judge an object by this one piece of code (restore-83 2.4).

use std::time::Duration;

use kvik_files::restore::RestoredFile;
use kvik_sink_api::{BackupSink, SinkError, Stored};
use sha2::{Digest, Sha256};

use crate::envelope::{Envelope, EnvelopeError};
use crate::keys::Keys;

/// The thresholds and back-off of the judge (Q-82).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Judge {
    /// Failed fetches of one file before it is lost.
    pub lost_tries: u32,
    /// How long one file's absent tries must span before it is lost.
    pub lost_over: Duration,
    /// The first retry delay.
    pub retry_first: Duration,
    /// The longest retry delay.
    pub retry_max: Duration,
}

/// What to do with a file after a failed try.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// Try it again, not before `now + after`.
    Retry(Duration),
    /// The Q-82 thresholds are met.
    Lost,
}

/// One file's tries in this run; a restart starts them again (Q-82).
#[derive(Clone, Debug, Default)]
pub struct FetchState {
    /// No try before this.
    pub(crate) not_before: Duration,
    /// Why the last try failed.
    pub(crate) reason: String,
    failures: u32,
    absent: u32,
    first_absent: Option<Duration>,
    bad_downloads: u32,
}

fn backoff(cfg: &Judge, failures: u32) -> Duration {
    let factor = 1u32
        .checked_shl(failures.saturating_sub(1))
        .unwrap_or(u32::MAX);
    cfg.retry_first.saturating_mul(factor).min(cfg.retry_max)
}

impl FetchState {
    fn retry(&mut self, cfg: &Judge, now: Duration, reason: String) -> Verdict {
        self.failures = self.failures.saturating_add(1);
        self.reason = reason;
        let after = backoff(cfg, self.failures);
        self.not_before = now.saturating_add(after);
        Verdict::Retry(after)
    }

    /// A fault that says nothing about the object: retried, never counted.
    pub(crate) fn transient(&mut self, cfg: &Judge, now: Duration, reason: String) -> Verdict {
        self.retry(cfg, now, reason)
    }

    /// `stat` found the object absent while the store descriptor answered: lost after `lost_tries` such tries
    /// spanning at least `lost_over`.
    pub(crate) fn absent(&mut self, cfg: &Judge, now: Duration) -> Verdict {
        self.absent = self.absent.saturating_add(1);
        let first = *self.first_absent.get_or_insert(now);
        let elapsed = now.saturating_sub(first);
        if self.absent >= cfg.lost_tries && elapsed >= cfg.lost_over {
            return Verdict::Lost;
        }
        let v = self.retry(cfg, now, "the bucket reports the object absent".into());
        if self.absent >= cfg.lost_tries {
            let rest = cfg.lost_over.saturating_sub(elapsed);
            self.not_before = now.saturating_add(rest);
            return Verdict::Retry(rest);
        }
        v
    }

    /// The object is present again: absent tries start again.
    pub(crate) fn present(&mut self) {
        self.absent = 0;
        self.first_absent = None;
    }

    /// A download that fails with the right key (its bytes, its authentication or its plaintext hash): lost after
    /// `lost_tries` such downloads.
    pub(crate) fn bad_download(&mut self, cfg: &Judge, now: Duration, reason: String) -> Verdict {
        self.bad_downloads = self.bad_downloads.saturating_add(1);
        if self.bad_downloads >= cfg.lost_tries {
            return Verdict::Lost;
        }
        self.retry(cfg, now, reason)
    }
}

impl FetchState {
    /// No try before this.
    pub fn not_before(&self) -> Duration {
        self.not_before
    }

    /// Why the last try failed.
    pub fn reason(&self) -> &str {
        &self.reason
    }
}

/// Why a file counts as lost.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LostBy {
    /// No object under its key, by the Q-82 thresholds.
    Absence,
    /// The bucket reports other content, or enough downloads failed to verify.
    Content,
}

/// The outcome of one lookup by `stat`.
#[derive(Debug)]
pub(crate) enum LookedUp {
    /// The bucket reports the copy's size and hash.
    Present,
    /// Absent under the thresholds; look again after this.
    Absent(Duration),
    /// The Q-82 thresholds for an absent object are met.
    Lost,
    /// The bucket reports an object with other content.
    OtherContent,
    /// As [`Tried::Unanswered`].
    Unanswered,
    /// As [`Tried::Failed`].
    Failed(SinkError),
}

/// The outcome of one try.
#[derive(Debug)]
pub(crate) enum Tried {
    /// The verified plaintext.
    Plain(Vec<u8>),
    /// The object answered and failed; try again after this.
    Retry(Duration),
    /// The bucket did not answer: a transient fault, or the store descriptor absent too. Never counts towards a loss.
    Unanswered,
    /// The Q-82 thresholds are met, or the bucket reports a different object.
    Lost(LostBy),
    /// The envelope's key does not open the object.
    WrongKey,
    /// A fault that is neither transient nor about the object.
    Failed(SinkError),
}

fn sha256(b: &[u8]) -> [u8; 32] {
    Sha256::digest(b).into()
}

fn retry(v: Verdict) -> Tried {
    match v {
        Verdict::Retry(after) => Tried::Retry(after),
        Verdict::Lost => Tried::Lost(LostBy::Content),
    }
}

/// One lookup of `key`: what the bucket reports, or why it is no answer yet. Where the key is absent the store
/// descriptor is looked up too, without which the absence counts for nothing (Q-82).
pub(crate) async fn reported<S: BackupSink>(
    sink: &S,
    keys: &Keys,
    cfg: &Judge,
    key: &str,
    state: &mut FetchState,
    now: Duration,
) -> Result<Stored, LookedUp> {
    let unanswered = |state: &mut FetchState, reason: String| {
        state.transient(cfg, now, reason);
        LookedUp::Unanswered
    };
    Err(match sink.stat(key).await {
        Err(e) if e.is_transient() => unanswered(state, e.to_string()),
        Err(e) => LookedUp::Failed(e),
        Ok(None) => match sink.stat(&keys.store()).await {
            Ok(Some(_)) => match state.absent(cfg, now) {
                Verdict::Retry(after) => LookedUp::Absent(after),
                Verdict::Lost => LookedUp::Lost,
            },
            Ok(None) => unanswered(
                state,
                "the bucket reports the store descriptor absent too".into(),
            ),
            Err(e) if e.is_transient() => unanswered(state, e.to_string()),
            Err(e) => LookedUp::Failed(e),
        },
        Ok(Some(s)) => return Ok(s),
    })
}

/// One lookup of one file's copy, by [`reported`].
pub(crate) async fn look_up<S: BackupSink>(
    sink: &S,
    keys: &Keys,
    cfg: &Judge,
    f: &RestoredFile,
    state: &mut FetchState,
    now: Duration,
) -> LookedUp {
    let key = keys.file(&f.description, f.copy.restatement);
    match reported(sink, keys, cfg, &key, state, now).await {
        Ok(s) if s.size != f.copy.size || s.sha256 != f.copy.sha256 => LookedUp::OtherContent,
        Ok(_) => {
            state.present();
            LookedUp::Present
        }
        Err(l) => l,
    }
}

/// One try of one file (Q-82): `stat`, `get`, the reported and downloaded hashes, then the envelope and the plaintext
/// hash.
pub(crate) async fn fetch<S: BackupSink, E: Envelope>(
    sink: &S,
    env: &E,
    keys: &Keys,
    cfg: &Judge,
    f: &RestoredFile,
    state: &mut FetchState,
    now: Duration,
) -> Tried {
    match look_up(sink, keys, cfg, f, state, now).await {
        LookedUp::Present => {}
        LookedUp::Absent(after) => return Tried::Retry(after),
        LookedUp::Lost => return Tried::Lost(LostBy::Absence),
        LookedUp::OtherContent => return Tried::Lost(LostBy::Content),
        LookedUp::Unanswered => return Tried::Unanswered,
        LookedUp::Failed(e) => return Tried::Failed(e),
    }
    let key = keys.file(&f.description, f.copy.restatement);
    let bytes = match sink.get(&key, None).await {
        Ok(b) => b,
        Err(SinkError::HashMismatch { .. }) => {
            return retry(state.bad_download(
                cfg,
                now,
                "the download does not match the reported SHA-256".into(),
            ));
        }
        Err(e) if e.is_transient() || matches!(e, SinkError::NotFound { .. }) => {
            state.transient(cfg, now, e.to_string());
            return Tried::Unanswered;
        }
        Err(e) => return Tried::Failed(e),
    };
    if u64::try_from(bytes.len()).ok() != Some(f.copy.size) || sha256(&bytes) != f.copy.sha256 {
        return retry(state.bad_download(cfg, now, "the downloaded bytes are not the copy".into()));
    }
    match env.open(&key, &bytes) {
        Err(EnvelopeError::WrongKey) => Tried::WrongKey,
        Err(e) => retry(state.bad_download(cfg, now, e.to_string())),
        Ok(p) if sha256(&p) != f.description.hash => {
            retry(state.bad_download(cfg, now, "the plaintext hash is not the file's".into()))
        }
        Ok(p) => Tried::Plain(p),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: Duration = Duration::from_secs(60);

    fn cfg() -> Judge {
        Judge {
            lost_tries: 3,
            lost_over: 10 * MIN,
            retry_first: Duration::from_secs(1),
            retry_max: Duration::from_secs(120),
        }
    }

    #[test]
    fn backoff_doubles_up_to_its_ceiling() {
        let c = cfg();
        let got: Vec<u64> = (1..=10).map(|n| backoff(&c, n).as_secs()).collect();
        assert_eq!(got, [1, 2, 4, 8, 16, 32, 64, 120, 120, 120]);
        assert_eq!(backoff(&c, u32::MAX), c.retry_max);
    }

    #[test]
    fn three_absent_tries_within_ten_minutes_are_not_a_loss() {
        let (c, mut s) = (cfg(), FetchState::default());
        assert!(matches!(s.absent(&c, Duration::ZERO), Verdict::Retry(_)));
        assert!(matches!(s.absent(&c, MIN), Verdict::Retry(_)));
        assert_eq!(s.absent(&c, 2 * MIN), Verdict::Retry(8 * MIN));
        assert_eq!(s.not_before, 10 * MIN);
        assert_eq!(s.absent(&c, 10 * MIN), Verdict::Lost);
    }

    #[test]
    fn two_absent_tries_over_ten_minutes_are_not_a_loss() {
        let (c, mut s) = (cfg(), FetchState::default());
        s.absent(&c, Duration::ZERO);
        assert!(matches!(s.absent(&c, 20 * MIN), Verdict::Retry(_)));
        assert_eq!(s.absent(&c, 21 * MIN), Verdict::Lost);
    }

    #[test]
    fn an_object_seen_again_starts_its_absent_tries_again() {
        let (c, mut s) = (cfg(), FetchState::default());
        s.absent(&c, Duration::ZERO);
        s.absent(&c, MIN);
        s.present();
        s.absent(&c, 11 * MIN);
        s.absent(&c, 12 * MIN);
        assert!(matches!(s.absent(&c, 13 * MIN), Verdict::Retry(_)));
        assert_eq!(s.absent(&c, 21 * MIN), Verdict::Lost);
    }

    #[test]
    fn transient_faults_never_make_a_loss() {
        let (c, mut s) = (cfg(), FetchState::default());
        for n in 0..1000u64 {
            assert!(matches!(
                s.transient(&c, Duration::from_secs(n * 600), "x".into()),
                Verdict::Retry(_)
            ));
        }
    }

    #[test]
    fn the_third_bad_download_is_a_loss() {
        let (c, mut s) = (cfg(), FetchState::default());
        assert!(matches!(
            s.bad_download(&c, Duration::ZERO, "x".into()),
            Verdict::Retry(_)
        ));
        assert!(matches!(
            s.bad_download(&c, Duration::ZERO, "x".into()),
            Verdict::Retry(_)
        ));
        assert_eq!(
            s.bad_download(&c, Duration::ZERO, "x".into()),
            Verdict::Lost
        );
    }
}
