//! What a restore reads before any record: the bucket's listing, the store it holds, its key and its descriptor.

use std::collections::BTreeSet;

use kvik_log::store::StoreDescriptor;
use kvik_sink_api::{BackupSink, SinkError};

use super::RestoreError;
use super::local::invalid;
use crate::envelope::{Envelope, EnvelopeError};
use crate::keys::Keys;

/// The error of the object under `key`, for a failure of the envelope.
pub(super) fn object(key: &str) -> impl Fn(EnvelopeError) -> RestoreError + '_ {
    |source| RestoreError::Envelope {
        key: key.to_owned(),
        source,
    }
}

/// Opens an object read after [`check_key`] has passed.
pub(super) fn open<E: Envelope>(env: &E, key: &str, bytes: &[u8]) -> Result<Vec<u8>, RestoreError> {
    env.open(key, bytes).map_err(object(key))
}

/// The whole object under `key`; one larger than the sink reads fails with its key.
pub(super) async fn get<S: BackupSink>(sink: &S, key: &str) -> Result<Vec<u8>, RestoreError> {
    sink.get(key, None).await.map_err(|e| match e {
        source @ SinkError::TooLarge { .. } => RestoreError::Object {
            key: key.to_owned(),
            source,
        },
        e => e.into(),
    })
}

pub(super) async fn list_all<S: BackupSink>(
    sink: &S,
    prefix: &str,
) -> Result<Vec<String>, RestoreError> {
    let mut out: Vec<String> = Vec::new();
    loop {
        let after = out.last().cloned();
        let page = sink.list(prefix, after.as_deref()).await?;
        if page.more && page.keys.is_empty() {
            return Err(SinkError::Failed {
                reason: format!("a listing of {prefix:?} made no progress"),
            }
            .into());
        }
        out.extend(page.keys);
        if !page.more {
            return Ok(out);
        }
    }
}

/// The store to restore: `wanted`, if the bucket reports its `STORE`, else the only one listed.
pub(super) async fn find_store<S: BackupSink>(
    sink: &S,
    wanted: Option<[u8; 16]>,
) -> Result<[u8; 16], RestoreError> {
    if let Some(id) = wanted {
        let there = sink.stat(&Keys::new(id).store()).await?.is_some();
        return there.then_some(id).ok_or(RestoreError::NoStore);
    }
    let ids: BTreeSet<[u8; 16]> = list_all(sink, "")
        .await?
        .iter()
        .filter_map(|k| Keys::store_id_of(k))
        .collect();
    let mut it = ids.iter();
    match (it.next(), it.next()) {
        (None, _) => Err(RestoreError::NoStore),
        (Some(id), None) => Ok(*id),
        _ => Err(RestoreError::SeveralStores(ids.into_iter().collect())),
    }
}

/// Q-82: the key is judged by `STORE`'s header before any file.
pub(super) async fn check_key<S: BackupSink, E: Envelope>(
    sink: &S,
    env: &E,
    keys: &Keys,
) -> Result<(), RestoreError> {
    let key = keys.store();
    let header = match sink.get(&key, Some(0..env.header_len())).await {
        Err(SinkError::InvalidRange { .. }) => return Err(object(&key)(EnvelopeError::Truncated)),
        r => r?,
    };
    env.check_header(&header).map_err(|e| match e {
        EnvelopeError::WrongKey => RestoreError::WrongKey,
        e => object(&key)(e),
    })
}

/// `STORE`'s plaintext, which a restore copies unchanged.
pub(super) async fn fetch_store<S: BackupSink, E: Envelope>(
    sink: &S,
    env: &E,
    keys: &Keys,
) -> Result<Vec<u8>, RestoreError> {
    let key = keys.store();
    let plain = open(env, &key, &get(sink, &key).await?)?;
    let d = StoreDescriptor::decode(&plain).map_err(|e| invalid(format!("{key}: {e}")))?;
    if d.store_id != keys.store_id() {
        return Err(invalid(format!("{key} names another store id")));
    }
    Ok(plain)
}
