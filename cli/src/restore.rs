//! `kvik restore` (restore-83 §2.5): `Store::restore_in` into the store directory, on a sink the caller gives
//! (Q-10262).

use std::io::Write;
use std::path::Path;

use kvik::env::{Env, Fs, OpenMode};
use kvik::{BackupError, BackupSink, Encryption, RestoreMode, SinkError, Store};

use crate::{Args, Command, EXIT_TEMPFAIL, Error};

/// Runs `restore` from `a` on `sink`, writing the restored end to `out`.
pub fn run<S: BackupSink + 'static>(
    a: &Args,
    sink: S,
    env: &Env,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let Command::Restore {
        key_file, drill, ..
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
    let end = crate::block_on(Store::restore_in(
        &a.store,
        sink,
        Encryption::Key(key),
        mode,
        env.clone(),
    ))
    .map_err(Error::Restore)?;
    let what = if *drill { "drill" } else { "restore" };
    writeln!(
        out,
        "{what} of {} done: restored end {}:{}",
        a.store.display(),
        end.generation,
        end.sequence
    )?;
    Ok(())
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

/// The key in `path`: 32 bytes, or 64 hexadecimal digits with surrounding white space.
fn key(fs: &dyn Fs, path: &Path) -> Result<[u8; 32], Error> {
    let unreadable =
        |e: &dyn std::fmt::Display| Error::Usage(format!("key file {}: {e}", path.display()));
    // `Fs::open` follows no link, and a key file may be one; a path the system does not know is `fs`'s to judge.
    let real = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let f = fs.open(&real, OpenMode::Read).map_err(|e| unreadable(&e))?;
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
    let bad = || unreadable(&"not 32 bytes or 64 hexadecimal digits");
    if text.len() != 64 || !text.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(bad());
    }
    let mut k = [0u8; 32];
    for (i, byte) in k.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[2 * i..2 * i + 2], 16).map_err(|_| bad())?;
    }
    Ok(k)
}
