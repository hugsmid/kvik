//! The bucket probe a full restore makes before it claims (format A.17 Probe; Q-162, Q-214).

use kvik_sink_api::{BackupSink, SinkError};
use sha2::{Digest, Sha256};

use super::RestoreError;
use super::store::object;
use crate::envelope::{Envelope, EnvelopeError};
use crate::keys::Keys;
use crate::upload::Refused;

/// A checksum probe's content, stored unsealed: its meaning lies in its key (format A.17 Probe; Q-340).
const CHECKSUM_PROBE: &[u8] = b"kvik checksum probe";

/// Draws made for a probe value other than the object already in the bucket.
const PROBE_DRAWS: usize = 4;

fn sha256(b: &[u8]) -> [u8; 32] {
    Sha256::digest(b).into()
}

fn random16(random: &mut (dyn FnMut() -> u64 + Send)) -> [u8; 16] {
    let mut b = [0u8; 16];
    b[..8].copy_from_slice(&random().to_le_bytes());
    b[8..].copy_from_slice(&random().to_le_bytes());
    b
}

/// A fresh probe value whose hash is not `than`. A put of an object's own bytes succeeds on a bucket with
/// conditional writes (a repeat of identical content is accepted), so it proves nothing; nonces from a source that
/// restarts per open repeat an earlier open's.
fn other_than<F>(
    than: Option<[u8; 32]>,
    random: &mut (dyn FnMut() -> u64 + Send),
    fresh: &F,
    key: &str,
) -> Result<Vec<u8>, RestoreError>
where
    F: Fn(&mut (dyn FnMut() -> u64 + Send), &str) -> Result<Vec<u8>, EnvelopeError>,
{
    for _ in 0..PROBE_DRAWS {
        let v = fresh(random, key).map_err(object(key))?;
        if Some(sha256(&v)) != than {
            return Ok(v);
        }
    }
    Err(RestoreError::Sink(SinkError::Failed {
        reason: "the probe's random source repeats the probe object".into(),
    }))
}

fn refused(r: Refused) -> Result<(), RestoreError> {
    Err(RestoreError::Refused(r))
}

fn refusal(e: &SinkError) -> bool {
    matches!(e, SinkError::Exists { .. } | SinkError::HashMismatch { .. })
}

/// Refuses a bucket without conditional writes or checksum checks, or that reports no checksum (Q-12791); another
/// sink fault is `RestoreError::Sink`.
pub(crate) async fn probe<S: BackupSink, E: Envelope>(
    sink: &S,
    env: &E,
    keys: &Keys,
    random: &mut (dyn FnMut() -> u64 + Send),
) -> Result<(), RestoreError> {
    ask(sink, env, keys, random).await.map_err(unreported)
}

/// `e`, or the refusal of a bucket that reports no checksum.
pub(super) fn unreported(e: RestoreError) -> RestoreError {
    match e {
        RestoreError::Sink(SinkError::ChecksumMissing { .. }) => {
            RestoreError::Refused(Refused::NoChecksums)
        }
        e => e,
    }
}

async fn ask<S: BackupSink, E: Envelope>(
    sink: &S,
    env: &E,
    keys: &Keys,
    random: &mut (dyn FnMut() -> u64 + Send),
) -> Result<(), RestoreError> {
    let key = keys.probe();
    let fresh =
        |random: &mut (dyn FnMut() -> u64 + Send), key: &str| env.seal(key, &random16(random));
    let before = sink.stat(&key).await?;
    let first = other_than(before.as_ref().map(|b| b.sha256), random, &fresh, &key)?;
    let expected = match (
        before,
        sink.put(&key, first.clone().into(), sha256(&first)).await,
    ) {
        (None, Ok(_)) => {
            let second = other_than(Some(sha256(&first)), random, &fresh, &key)?;
            match sink.put(&key, second.clone().into(), sha256(&second)).await {
                Ok(_) => return refused(Refused::NoConditionalWrites),
                Err(e) if refusal(&e) => sha256(&first),
                Err(e) => return Err(e.into()),
            }
        }
        (Some(_), Ok(_)) => return refused(Refused::NoConditionalWrites),
        (Some(earlier), Err(e)) if refusal(&e) => earlier.sha256,
        (_, Err(e)) => return Err(e.into()),
    };
    if sink.stat(&key).await?.map(|s| s.sha256) != Some(expected) {
        return refused(Refused::NoConditionalWrites);
    }
    let key = keys.checksum_probe(random16(random));
    let mut wrong = sha256(CHECKSUM_PROBE);
    wrong[0] = !wrong[0];
    match sink.put(&key, CHECKSUM_PROBE.to_vec().into(), wrong).await {
        Ok(_) => return refused(Refused::NoChecksums),
        Err(SinkError::HashMismatch { .. }) => {}
        Err(e) => return Err(e.into()),
    }
    if sink.stat(&key).await?.is_some() {
        return refused(Refused::NoChecksums);
    }
    Ok(())
}
