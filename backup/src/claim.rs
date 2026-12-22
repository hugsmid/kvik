//! The claim marker of a generation in the bucket (format A.17 Claim marker, `spec.md` §8 Generations; Q-13036). A
//! generation is taken once any object lies under its claim's key; only a claim that opens says that a restore took it.

use kvik_sink_api::{BackupSink, SinkError};
use sha2::{Digest, Sha256};

use crate::envelope::{Envelope, EnvelopeError};
use crate::keys::{ClaimMarker, Keys};
use crate::plan::PlanError;
use crate::restore::RestoreError;

/// Tries of one generation's claim that fail with `HashMismatch` while no marker is stored, before the restore fails.
const CLAIM_TRIES: u32 = 3;

/// The object of `marker`: its bytes sealed under its generation's claim key.
pub fn seal<E: Envelope + ?Sized>(
    env: &E,
    keys: &Keys,
    marker: &ClaimMarker,
) -> Result<Vec<u8>, EnvelopeError> {
    env.seal(&keys.claim(marker.generation), &marker.encode())
}

/// The claim `object` holds, if it opens under the claim key of `g` and names `g`.
pub fn open<E: Envelope + ?Sized>(
    env: &E,
    keys: &Keys,
    g: u32,
    object: &[u8],
) -> Option<ClaimMarker> {
    let plain = env.open(&keys.claim(g), object).ok()?;
    ClaimMarker::decode(&plain).filter(|m| m.generation == g)
}

/// The highest generation taken at or above `from`: any object under a claim's key counts. Read by `stat` in
/// ascending order (Q-163), since claims leave no gap (Q-305).
pub async fn highest_taken<S: BackupSink + ?Sized>(
    sink: &S,
    keys: &Keys,
    from: u32,
) -> Result<u32, SinkError> {
    let mut g = from;
    while let Some(next) = g.checked_add(1) {
        if sink.stat(&keys.claim(next)).await?.is_none() {
            break;
        }
        g = next;
    }
    Ok(g)
}

/// The objects under the claim keys above a generation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Above {
    /// The highest generation whose claim opens.
    pub claimed: Option<u32>,
    /// The lowest generation whose object is no claim of this store.
    pub foreign: Option<u32>,
}

/// Whether an object of `size` bytes under `g`'s claim key can be its claim: a claim's plaintext has one length, and so
/// has its envelope.
fn sized<E: Envelope + ?Sized>(
    env: &E,
    keys: &Keys,
    g: u32,
    size: u64,
) -> Result<bool, EnvelopeError> {
    let marker = ClaimMarker {
        generation: g,
        nonce: 0,
    };
    Ok(u64::try_from(seal(env, keys, &marker)?.len()) == Ok(size))
}

/// Reads the claims above `g` in ascending order, up to the first key without an object; with none there it costs
/// one `stat`. An object of another size than a claim's is none, unread (Q-13036); one that is gone once it is read is a
/// transient fault.
pub async fn above<S: BackupSink + ?Sized, E: Envelope + ?Sized>(
    sink: &S,
    env: &E,
    keys: &Keys,
    g: u32,
) -> Result<Above, SinkError> {
    let mut found = Above::default();
    let mut at = g;
    while let Some(next) = at.checked_add(1) {
        let key = keys.claim(next);
        let Some(stored) = sink.stat(&key).await? else {
            break;
        };
        at = next;
        let sized = sized(env, keys, next, stored.size).map_err(|e| SinkError::Failed {
            reason: format!("{key}: {e}"),
        })?;
        if !sized {
            found.foreign.get_or_insert(next);
            continue;
        }
        let object = match sink.get(&key, None).await {
            Err(SinkError::NotFound { .. }) => Err(SinkError::Transient {
                reason: format!("{key}: reported by the bucket and then not found"),
            }),
            r => r,
        }?;
        match open(env, keys, next, &object) {
            Some(_) => found.claimed = Some(next),
            None => {
                found.foreign.get_or_insert(next);
            }
        }
    }
    Ok(found)
}

/// Claims the first free generation above `highest` (`spec.md` §8 Generations; Q-161: another marker's content
/// takes the next). A `HashMismatch` takes the next only if `stat` then reports a marker; with none stored the same
/// generation is tried again, so no unclaimed gap is left below the claim (Q-305).
pub async fn claim<S: BackupSink + ?Sized, E: Envelope + ?Sized>(
    sink: &S,
    env: &E,
    keys: &Keys,
    highest: u32,
    nonce: u64,
) -> Result<u32, RestoreError> {
    let mut generation = highest
        .checked_add(1)
        .ok_or(PlanError::GenerationsExhausted)?;
    let mut tries = 0;
    loop {
        let key = keys.claim(generation);
        let object = seal(env, keys, &ClaimMarker { generation, nonce }).map_err(|source| {
            RestoreError::Envelope {
                key: key.clone(),
                source,
            }
        })?;
        let sha = Sha256::digest(&object).into();
        let taken = match sink.put(&key, object.into(), sha).await {
            Ok(_) => return Ok(generation),
            Err(SinkError::Exists { .. }) => true,
            Err(e @ SinkError::HashMismatch { .. }) => {
                let stored = sink.stat(&key).await?.is_some();
                tries += 1;
                if !stored && tries >= CLAIM_TRIES {
                    return Err(e.into());
                }
                stored
            }
            Err(e) => return Err(e.into()),
        };
        if taken {
            generation = generation
                .checked_add(1)
                .ok_or(PlanError::GenerationsExhausted)?;
            tries = 0;
        }
    }
}
