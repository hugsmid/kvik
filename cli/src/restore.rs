//! `kvik restore`: `Store::restore_in` into the store directory, on a sink the caller gives, and what to do next
//! when it fails (`docs/api.md` Restore, Q-10262).

use std::io::Write;
use std::path::Path;

use kvik::env::{Env, Fs, OpenMode};
use kvik::{
    BackupError, BackupRefusal, BackupSink, Encryption, RestoreMode, RestoreOptions, RestoreReport,
    SinkError, Store,
};
use kvik_files::record::Body;
use kvik_log::header::FileHeader;
use kvik_log::manifest::LostRange;

use crate::show::{Clock, position};
use crate::{Args, Command, EXIT_TEMPFAIL, Error};

/// Runs `restore` from `a` on `sink`, writing what it restored to `out`.
pub fn run<S: BackupSink + 'static>(
    a: &Args,
    sink: S,
    env: &Env,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let Command::Restore {
        key_file,
        store_id,
        drill,
        ..
    } = &a.command
    else {
        return Err(Error::Usage("not a restore command".into()));
    };
    let key = key(&*env.fs, key_file)?;
    let mode = if *drill {
        RestoreMode::Drill
    } else {
        RestoreMode::Full
    };
    let mut options = RestoreOptions::new(mode);
    options.store_id = *store_id;
    let report = crate::block_on(Store::restore_in(
        &a.store,
        sink,
        Encryption::Key(key),
        options,
        env.clone(),
    ))
    .map_err(Error::Restore)?;
    let lost = lost(&*env.fs, &a.store).map_err(Error::Restore)?;
    let wrote = say(&a.store, &report, &lost, out);
    // Before a failed write, which ends as success for an output nobody reads.
    if !lost.is_empty() {
        return Err(Error::RestoredWithLosses(lost.len()));
    }
    wrote
}

/// What `r` restored, a line each; the last three before the losses only when they have something to say (Q-13038).
fn say(
    dir: &Path,
    r: &RestoreReport,
    lost: &[LostRange],
    out: &mut dyn Write,
) -> Result<(), Error> {
    let what = if r.drill { "drill" } else { "restore" };
    let with = match lost.len() {
        0 => String::new(),
        1 => " with 1 range lost".into(),
        n => format!(" with {n} ranges lost"),
    };
    let end = position(r.restored_end);
    writeln!(
        out,
        "{what} of {} done{with}: restored end {end}",
        dir.display()
    )?;
    writeln!(
        out,
        "read generation {}, restored into generation {}",
        r.source_generation, r.generation
    )?;
    match r.last_commit {
        Some(t) => writeln!(
            out,
            "last fact committed at {}: check that this is the time you expect",
            Clock::new(None)?.time(t)
        )?,
        None => writeln!(
            out,
            "no log segment was restored: the time of the last fact is unknown"
        )?,
    }
    if r.claims_passed_over > 0 {
        writeln!(
            out,
            "claimed generations without records passed over: {}",
            r.claims_passed_over
        )?;
    }
    if let Some(m) = &r.marker_fallback {
        writeln!(
            out,
            "generation {}: the latest {} last-uploaded markers could not be read, marker {} was checked: facts \
             after it may be missing",
            m.generation, m.passed_over, m.used
        )?;
    }
    if r.unnamed_files > 0 {
        writeln!(
            out,
            "files in the bucket that no record names, left out: {}",
            r.unnamed_files
        )?;
    }
    for l in lost {
        writeln!(
            out,
            "lost {}:{}..{}:{}",
            l.first.0, l.first.1, l.last.0, l.last.1
        )?;
    }
    writeln!(out, "next: kvik verify --store {}", dir.display())?;
    Ok(())
}

/// The lost ranges the restore in `dir` recorded, in this run or an earlier one. Those its source had recorded are
/// carried inside the restore record (`docs/format.md` A.14), so they are not among them.
fn lost(fs: &dyn Fs, dir: &Path) -> Result<Vec<LostRange>, BackupError> {
    let path = dir.join(kvik_files::MANIFEST);
    let bytes = read(fs, &path).map_err(|e| BackupError::Io {
        op: "read",
        path,
        kind: e.kind(),
    })?;
    let unreadable = |reason: String| BackupError::RestoreFailed { file_id: 0, reason };
    let header = FileHeader::decode(&bytes)
        .ok_or_else(|| unreadable("the restored manifest has no valid header".into()))?;
    let image = kvik_files::image::read(&bytes, &header.store_id)
        .map_err(|e| unreadable(format!("the restored manifest: {e}")))?;
    let of = image.records().filter_map(|r| match &r.body {
        Body::LostRange(l) => Some(l.clone()),
        _ => None,
    });
    Ok(of.collect())
}

fn read(fs: &dyn Fs, path: &Path) -> std::io::Result<Vec<u8>> {
    let f = fs.open(path, OpenMode::Read)?;
    let mut b = vec![0u8; usize::try_from(f.len()?).map_err(std::io::Error::other)?];
    let mut at = 0;
    while at < b.len() {
        match f.read_at(&mut b[at..], at as u64)? {
            0 => b.truncate(at),
            n => at += n,
        }
    }
    Ok(b)
}

/// The exit status of a failed restore: 75 where running it again may succeed (`Locked`, a transient or busy sink),
/// else 1.
pub(crate) fn exit_code(e: &BackupError) -> u8 {
    match e {
        BackupError::Locked
        | BackupError::Sink(SinkError::Transient { .. } | SinkError::Busy { .. }) => EXIT_TEMPFAIL,
        _ => 1,
    }
}

/// What to do about a failed restore, where the error alone does not say.
pub(crate) fn advice(e: &BackupError) -> Option<&'static str> {
    Some(match e {
        BackupError::NoStore => {
            "check --bucket: it must name the bucket the store backs up to; and --store-id, if it was given"
        }
        BackupError::WrongKey | BackupError::Refused(BackupRefusal::WrongKey) => {
            "check --key-file: it must hold the key the store was backed up with"
        }
        BackupError::NotEmpty => "give --store a new or empty directory",
        BackupError::SeveralStores { .. } => {
            "check --bucket, or say which of these stores to restore with --store-id <id>"
        }
        BackupError::Refused(BackupRefusal::OtherStore) => {
            "a bucket must hold one store: check --bucket"
        }
        BackupError::Refused(BackupRefusal::NoConditionalWrites | BackupRefusal::NoChecksums) => {
            "the bucket lacks what a full restore needs, conditional writes and SHA-256 checksums; a drill (--drill) \
             does not probe for them"
        }
        // Past its record a restore keeps its generation, so running it again there is superseded again.
        BackupError::Superseded { .. } => {
            "another restore of this store is newer: keep that one, or retire it by running this again with an \
             empty --store directory"
        }
        BackupError::Locked => {
            "another process holds the directory: stop it, then run the same command again"
        }
        BackupError::RestoreFailed { reason, .. } if reason.contains("other mode") => {
            "give --store an empty directory: a drill and a full restore cannot share one"
        }
        BackupError::RestoreFailed { reason, .. } if reason.contains("another store id") => {
            "give --store an empty directory, or the --store-id it was begun with"
        }
        BackupError::BrokenChain { .. } => {
            "running it again gives the same answer: the bucket lacks a record"
        }
        BackupError::Sink(SinkError::Transient { .. } | SinkError::Busy { .. }) => {
            "check the endpoint and the network, then run the same command again: it resumes"
        }
        BackupError::Sink(SinkError::Failed { reason }) => return refused(reason),
        _ => return None,
    })
}

/// What to do about the sink's `status <n> <code> <message>`; only the code is read, as the message is free text
/// (Q-12989).
fn refused(reason: &str) -> Option<&'static str> {
    const REGION: &str = "the region is wrong for this bucket: check --region";
    const BUCKET: &str = "no such bucket there: check --bucket, --region and --endpoint";
    if reason.starts_with("bucket ") && reason.ends_with(" not found") {
        return Some(BUCKET);
    }
    if reason.starts_with("the bucket reported no whole-object SHA-256") {
        return Some(
            "running it again gives the same answer: the service at the endpoint must return the SHA-256 checksum of \
             each object (x-amz-checksum-sha256)",
        );
    }
    let mut words = reason.strip_prefix("status ")?.split(' ');
    Some(match (words.next()?, words.next().unwrap_or_default()) {
        (_, "InvalidAccessKeyId" | "SignatureDoesNotMatch") => {
            "check AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY, which must be one pair, and --region"
        }
        (_, "RequestTimeTooSkewed") => "check this machine's clock: it differs from the server's",
        (_, "ExpiredToken" | "InvalidToken") => {
            "renew the temporary credentials: AWS_SESSION_TOKEN and the key pair issued with it"
        }
        (_, "NoSuchBucket") => BUCKET,
        (_, "AuthorizationHeaderMalformed") | ("301" | "307", _) => REGION,
        (_, "AccessDenied") => {
            "the credentials lack a permission this needs on the bucket: see `Restore drill` in cli/README.md"
        }
        // The reply to a HEAD has no body, so no code.
        ("403", "") => {
            "the credentials lack a permission this needs on the bucket (see `Restore drill` in cli/README.md), or \
             the key pair is wrong: check AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY"
        }
        _ => return None,
    })
}

/// The key in `path`: 32 bytes, or 64 hexadecimal digits with surrounding white space.
fn key(fs: &dyn Fs, path: &Path) -> Result<[u8; 32], Error> {
    let unreadable =
        |e: &dyn std::fmt::Display| Error::Usage(format!("key file {}: {e}", path.display()));
    let f = fs.open(path, OpenMode::Read).map_err(|e| unreadable(&e))?;
    let len = usize::try_from(f.len().map_err(|e| unreadable(&e))?)
        .ok()
        .filter(|n| *n <= 256)
        .ok_or_else(|| unreadable(&"longer than a key"))?;
    let mut b = vec![0u8; len];
    let mut at = 0;
    while at < len {
        match f
            .read_at(&mut b[at..], at as u64)
            .map_err(|e| unreadable(&e))?
        {
            0 => break,
            n => at += n,
        }
    }
    b.truncate(at);
    if let Ok(k) = <[u8; 32]>::try_from(b.as_slice()) {
        return Ok(k);
    }
    let text = std::str::from_utf8(&b).map(str::trim).unwrap_or_default();
    crate::files::unhex(text).ok_or_else(|| unreadable(&"not 32 bytes or 64 hexadecimal digits"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn says(e: BackupError, want: &str) {
        let text = Error::Restore(e).to_string();
        let (first, next) = text.split_once("\nnext: ").expect("advice");
        assert!(first.starts_with("restore: "), "{text}");
        assert!(next.contains(want), "{text}");
    }

    fn failed(reason: &str) -> BackupError {
        BackupError::Sink(SinkError::Failed {
            reason: reason.into(),
        })
    }

    #[test]
    fn a_failed_restore_says_what_to_do_next() {
        says(BackupError::NoStore, "--bucket");
        says(BackupError::WrongKey, "--key-file");
        says(BackupError::NotEmpty, "new or empty directory");
        let store_ids = vec![[1; 16], [2; 16]];
        says(BackupError::SeveralStores { store_ids }, "--store-id");
        says(
            BackupError::Refused(BackupRefusal::OtherStore),
            "hold one store",
        );
        let refusal = BackupRefusal::NoConditionalWrites;
        says(BackupError::Refused(refusal), "does not probe");
        says(
            BackupError::Refused(BackupRefusal::NoChecksums),
            "does not probe",
        );
        says(
            BackupError::Superseded { generation: 2 },
            "empty --store directory",
        );
        says(BackupError::Locked, "another process");
        let other = BackupError::RestoreFailed {
            file_id: 0,
            reason: "the directory holds a restore of the other mode".into(),
        };
        says(other, "empty directory");
        let id = BackupError::RestoreFailed {
            file_id: 0,
            reason: "the directory holds a restore of another store id".into(),
        };
        says(id, "--store-id");
        let chain = BackupError::BrokenChain {
            generation: 1,
            epoch: 2,
        };
        says(chain, "same answer");
        let reason = "timed out".into();
        says(BackupError::Sink(SinkError::Transient { reason }), "again");
        says(BackupError::Sink(SinkError::Busy { queued: 1 }), "again");
    }

    #[test]
    fn a_refused_request_is_advised_by_its_code() {
        for (reason, want) in [
            ("status 403 InvalidAccessKeyId x", "AWS_ACCESS_KEY_ID"),
            ("status 403 SignatureDoesNotMatch x", "--region"),
            ("status 403 RequestTimeTooSkewed x", "clock"),
            ("status 400 ExpiredToken x", "AWS_SESSION_TOKEN"),
            ("status 400 InvalidToken x", "AWS_SESSION_TOKEN"),
            ("status 403 AccessDenied x", "permission"),
            ("status 403", "permission"),
            ("status 403", "AWS_SECRET_ACCESS_KEY"),
            (
                "the bucket reported no whole-object SHA-256 for k",
                "same answer",
            ),
            ("status 404 NoSuchBucket x", "--bucket"),
            ("bucket b not found", "--bucket"),
            ("status 301", "the region is wrong"),
            ("status 301 PermanentRedirect x", "the region is wrong"),
            ("status 307 TemporaryRedirect x", "the region is wrong"),
            (
                "status 400 AuthorizationHeaderMalformed x",
                "the region is wrong",
            ),
        ] {
            says(failed(reason), want);
        }
    }

    #[test]
    fn a_code_named_in_a_message_or_an_unknown_failure_gets_no_advice() {
        for reason in [
            "status 400 InvalidRequest not AccessDenied",
            "status 403 Unheard x",
            "bucket b is full",
            "object k not found",
            "x",
        ] {
            let text = Error::Restore(failed(reason)).to_string();
            assert!(!text.contains("next:"), "{text}");
        }
        let marker = BackupError::Marker {
            generation: 1,
            reason: "missing".into(),
        };
        for e in [
            marker,
            BackupError::Refused(BackupRefusal::ReleasedLog),
            BackupError::Refused(BackupRefusal::BackupMissing),
        ] {
            let text = Error::Restore(e).to_string();
            assert!(!text.contains("next:"), "{text}");
        }
    }
}
