//! The tool writes only under `leases/` (the query design's section 6, Q-727): every call of its file system that
//! could change a file or take a lock names a path there, with the writer running and with it shut; with it shut,
//! no other file changes; and the tool leaves no lease behind.

mod common;

use std::path::PathBuf;
use std::sync::Arc;

use common::{Fixture, Recording};

const COMMANDS: &[&str] = &[
    "series",
    "latest",
    "latest --live --for 0ms",
    "tail --for 100ms",
    "range site/meter/power --from 2025-12-31T23:58:00Z --to 2026-01-01T00:00:01Z",
    "at site/meter/power 2026-01-01T00:00:00Z",
    "summary --from 2025-12-31T23:58:00Z --to 2026-01-01T00:00:01Z --every 1m",
    "summary --from 2025-12-31T00:00:00Z --to 2026-01-01T00:00:01Z --calendar day",
    "health",
    "info --format jsonl",
    "verify",
    "verify --quick",
];

fn leases_of(f: &Fixture, v: &[(PathBuf, Vec<u8>)]) -> Vec<PathBuf> {
    let leases = f.dir.join("leases");
    v.iter()
        .filter(|(p, _)| p.starts_with(&leases) && p.extension().is_some_and(|e| e == "lease"))
        .map(|(p, _)| p.clone())
        .collect()
}

fn only_leases_written(f: &Fixture, writer_running: bool) {
    let leases = f.dir.join("leases");
    for cmd in COMMANDS {
        let rec = Recording::new(f.env.fs.clone());
        let mut env = f.env.clone();
        env.fs = Arc::new(rec.clone());
        let before = f.files();
        match f.run_in(cmd, env) {
            // What it says of the store is not this test's (`Fixture::health`).
            Err(kvik_cli::Error::Unhealthy { .. }) => {}
            done => drop(done.unwrap()),
        }
        let after = f.files();
        let log = rec.log.lock().unwrap().clone();
        assert!(
            log.iter().any(|(_, p)| p.starts_with(&leases)),
            "{cmd}: no lease written"
        );
        let outside: Vec<_> = log
            .iter()
            .filter(|(_, p)| !p.starts_with(&leases))
            .collect();
        assert!(outside.is_empty(), "{cmd}: {outside:?}");
        // The writer rewrites its own files while it runs (its status file, A.18).
        if !writer_running {
            let changed: Vec<_> = before
                .iter()
                .filter(|b| !after.contains(b))
                .chain(after.iter().filter(|a| !before.contains(a)))
                .map(|(p, _)| p.clone())
                .filter(|p| !p.starts_with(&leases))
                .collect();
            assert!(changed.is_empty(), "{cmd}: {changed:?}");
        }
        assert_eq!(
            leases_of(f, &before),
            leases_of(f, &after),
            "{cmd}: its lease is left"
        );
    }
}

#[test]
fn the_tool_writes_only_under_leases_with_the_writer_running_and_shut() {
    let mut f = Fixture::new();
    only_leases_written(&f, true);
    f.shut();
    only_leases_written(&f, false);
}

#[test]
fn the_tool_holds_a_lease_while_it_runs() {
    let f = Fixture::new();
    f.await_status();
    let before = leases_of(&f, &f.files()).len();
    let out = f.health();
    let held = out
        .lines()
        .find(|l| l.starts_with("leases"))
        .and_then(|l| l.split_whitespace().last())
        .unwrap();
    assert_eq!(held, (before + 1).to_string(), "{out}");
}

#[test]
fn verify_with_no_lease_makes_no_writes_at_all() {
    let mut f = Fixture::new();
    for running in [true, false] {
        if !running {
            f.shut();
        }
        for cmd in ["verify --no-lease", "verify --quick --no-lease"] {
            let rec = Recording::new(f.env.fs.clone());
            let mut env = f.env.clone();
            env.fs = Arc::new(rec.clone());
            let before = f.files();
            let (out, done) = f.run_both(cmd, env);
            assert!(done.is_ok(), "{cmd} (running={running}): {out}");
            let after = f.files();
            let log = rec.log.lock().unwrap().clone();
            assert!(log.is_empty(), "{cmd} (running={running}): {log:?}");
            if !running {
                assert_eq!(before, after, "{cmd}: modified store files");
            }
        }
    }
}

#[derive(Debug)]
struct ReadOnlyFs(Arc<dyn kvik::env::Fs>);

impl kvik::env::Fs for ReadOnlyFs {
    fn open(
        &self,
        path: &std::path::Path,
        mode: kvik::env::OpenMode,
    ) -> std::io::Result<Box<dyn kvik::env::FsFile>> {
        if mode != kvik::env::OpenMode::Read {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "read-only filesystem",
            ));
        }
        self.0.open(path, mode)
    }
    fn create_dir_all(&self, _: &std::path::Path) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "read-only filesystem",
        ))
    }
    fn read_dir(&self, path: &std::path::Path) -> std::io::Result<Vec<kvik::env::DirEntry>> {
        self.0.read_dir(path)
    }
    fn rename(&self, _: &std::path::Path, _: &std::path::Path) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "read-only filesystem",
        ))
    }
    fn remove_file(&self, _: &std::path::Path) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "read-only filesystem",
        ))
    }
    fn sync_dir(&self, _: &std::path::Path) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "read-only filesystem",
        ))
    }
    fn space(&self, path: &std::path::Path) -> std::io::Result<kvik_log::fs::Space> {
        self.0.space(path)
    }
}

#[test]
fn verify_no_lease_works_on_a_read_only_store() {
    let mut f = Fixture::new();
    f.shut();
    let mut ro_env = f.env.clone();
    ro_env.fs = Arc::new(ReadOnlyFs(f.env.fs.clone()));

    f.run_in("verify --no-lease", ro_env.clone()).unwrap();
    f.run_in("verify --quick --no-lease", ro_env.clone())
        .unwrap();

    let err = f.run_in("verify", ro_env).unwrap_err();
    assert!(
        matches!(
            err,
            kvik_cli::Error::Verify {
                warnings: 0,
                errors: 1
            }
        ),
        "a lease that cannot be written is one error row (Q-7725), got {err:?}"
    );
}

/// Q-13041: a reading command's lease must be readable by a writer under another account.
#[test]
fn only_the_commands_that_write_run_with_private_files() {
    let fs = |c: &str| {
        let args: Vec<String> = c.split_whitespace().map(String::from).collect();
        let env = kvik_cli::environment(&args, Some("store".into()));
        kvik_cli::Args::parse(&args, Some("store".into())).unwrap();
        format!("{:?}", env.fs)
    };
    for c in COMMANDS.iter().chain(&["lost-check 1 1"]) {
        assert_eq!(fs(c), "SharedFs", "{c}");
    }
    for c in [
        "rebuild",
        "record-lost 1 1",
        "restore --bucket mem --key-file key",
    ] {
        assert_eq!(fs(c), "StdFs", "{c}");
    }
}

/// Q-13157: the tool's account is the writer's, and the readers' stay able to read.
#[cfg(unix)]
#[test]
fn what_rebuild_writes_follows_the_mode_of_the_stores_descriptor() {
    use std::os::unix::fs::PermissionsExt;
    fn files(p: &std::path::Path, out: &mut Vec<(PathBuf, u32)>) {
        for e in std::fs::read_dir(p).unwrap() {
            let p = e.unwrap().path();
            let m = std::fs::metadata(&p).unwrap();
            if m.is_dir() {
                files(&p, out);
            }
            out.push((p, m.permissions().mode() & 0o777));
        }
    }
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("rebuild-modes-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let f = Fixture::new();
    let c = kvik::StoreConfig::new(&dir, "Etc/UTC").create_if_missing(true);
    let s = common::block_on(kvik::Store::open(c)).unwrap();
    common::block_on(s.shutdown()).unwrap();
    let mut before = Vec::new();
    files(&dir, &mut before);
    for (p, _) in &before {
        let m = if p.is_dir() { 0o755 } else { 0o644 };
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
    }
    let args = format!("rebuild --store {}", dir.display());
    let parsed: Vec<String> = args.split_whitespace().map(String::from).collect();
    f.run_in(&args, kvik_cli::environment(&parsed, None))
        .unwrap();
    let mut after = Vec::new();
    files(&dir, &mut after);
    assert!(
        after
            .iter()
            .any(|(p, _)| before.iter().all(|(b, _)| b != p))
    );
    for (p, m) in after {
        let want = if p.is_dir() { 0o755 } else { 0o644 };
        assert_eq!(m, want, "{} is {m:o}", p.display());
    }
    std::fs::remove_dir_all(&dir).unwrap();
}
