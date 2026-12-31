//! A reader in another process beside a writer that records a file lost, on the real file system.

use super::*;
use kvik_log::fs::StdFs;
use std::path::Path;

const DIR: &str = "KVIK_SEED_CHILD_DIR";
const WALL: &str = "KVIK_SEED_CHILD_WALL";

/// The process's own environment at `clock`.
fn env(clock: &ManualClock) -> Env {
    Env {
        clock: Arc::new(clock.clone()),
        ..Env::default()
    }
}

/// The files of `r`'s store, copied to a directory of the real file system.
fn copied_out(r: &Rig) -> PathBuf {
    let to = std::env::temp_dir().join(format!("kvik-seed-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&to);
    for p in r.fs.paths() {
        let file = to.join(p.strip_prefix(&r.dir).unwrap());
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, r.fs.read(&p).unwrap()).unwrap();
    }
    to
}

#[test]
fn a_reader_in_another_process_reads_from_the_directory_written_after_a_loss() {
    let (r, w, _, _) = files_of("seed-process", true, &[ONE, TWO], &NESTED);
    let f = widest_first(&w).remove(0);
    damage_rows(&r, &w, &f);
    w.shutdown().unwrap();
    drop(w);
    let dir = copied_out(&r);
    let mut config = r.config.clone();
    config.dir.clone_from(&dir);
    config.env = env(&r.clock);
    let w = Writer::open(&config).unwrap();
    w.record_file_lost(call(&f)).unwrap();
    let (_, name) = module_path!().split_once("::").unwrap();
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "--ignored", "--nocapture"])
        .arg(format!("{name}::reads_beside_the_writer"))
        .env(DIR, &dir)
        .env(WALL, r.clock.wall().0.to_string())
        .output()
        .unwrap();
    let out = String::from_utf8_lossy(&child.stdout);
    let err = String::from_utf8_lossy(&child.stderr);
    assert!(child.status.success(), "{out}\n{err}");
    assert!(out.contains("1 recorded, [None, Some(13)]"), "{out}\n{err}");
    // The writer ran throughout.
    assert_eq!(w.losses().len(), 1);
    w.shutdown().unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
#[ignore = "run as a child process by a_reader_in_another_process_reads_from_the_directory_written_after_a_loss"]
fn reads_beside_the_writer() {
    let Some(dir) = std::env::var_os(DIR).map(PathBuf::from) else {
        return;
    };
    let wall: i64 = std::env::var(WALL).unwrap().parse().unwrap();
    let env = env(&ManualClock::new(Timestamp(wall)));
    let held = StdFs.read_dir(Path::new(&dir)).unwrap();
    assert!(!held.is_empty());
    until("a reader that starts from a series directory", || {
        let next = Arc::new(DurableReader::open(&dir, &env, SEAL, SEAL).unwrap());
        let Ok(losses) = next.losses() else {
            return false;
        };
        if !next.seeded() {
            return false;
        }
        let recorded = losses.iter().filter(|l| l.recorded).count();
        let ids = [ONE, TWO].map(|n| {
            let info = next.with_latest(|v| v.latest().series(&n.into()));
            info.unwrap().id
        });
        let all = ids.map(|id| live(&next, id, wall));
        println!("{recorded} recorded, {all:?}");
        true
    });
}
