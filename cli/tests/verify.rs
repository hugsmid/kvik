//! `kvik verify` output formats, `--quick`, exit codes and the table snapshots.

mod verify_support;

use verify_support::*;

#[test]
fn golden_store_verifies_cleanly_and_matches_table_snapshot() {
    let g = GoldenStore::new();
    let (table_out, res) = g.run("verify --no-lease");
    assert!(
        res.is_ok(),
        "golden store failed verify:\n{table_out}\nerr={res:?}"
    );
    insta::assert_snapshot!("verify_clean_table", table_out);
}

#[test]
fn snapshot_of_damaged_store_with_warnings_and_errors() {
    let g = GoldenStore::new();
    g.write("leftover.tmp", b"temp");
    let mut kvl2 = g.read("log/00000000-0000000000000002.kvl");
    kvl2[0] = b'X';
    g.write("log/00000000-0000000000000002.kvl", &kvl2);

    let (table_out, res) = g.run("verify --no-lease");
    assert!(matches!(
        res,
        Err(kvik_cli::Error::Verify {
            warnings: 1,
            errors: 2
        })
    ));
    insta::assert_snapshot!("verify_findings_table", table_out);
}

/// Q-11304: the names a repair from a copy leaves beside a file have a kind of their own.
#[test]
fn a_kept_damaged_file_is_a_warning_and_a_copy_being_written_is_not_judged() {
    let g = GoldenStore::new();
    let seg = "log/00000000-0000000000000002.kvl";
    let bytes = g.read(seg);
    g.write(&format!("{seg}.damaged-7"), &bytes);
    g.write(&format!("{seg}.copy.tmp"), &bytes);
    let (out, res) = g.run("verify --no-lease --format csv");
    assert!(
        matches!(
            res,
            Err(kvik_cli::Error::Verify {
                warnings: 1,
                errors: 0
            })
        ),
        "{out}"
    );
    let row = |name: &str| {
        out.lines()
            .find(|l| l.starts_with(&format!("{seg}{name},")))
            .unwrap_or_else(|| panic!("{name}: {out}"))
            .to_owned()
    };
    assert!(row(".damaged-7").starts_with(&format!("{seg}.damaged-7,kept,warning,A.12,")));
    assert!(row(".copy.tmp").starts_with(&format!("{seg}.copy.tmp,copy,ok,")));
}

/// `format.md` A.14 `0x25` field 19: parts not all there are never passed as a torn tail or as no restore record.
#[test]
fn a_manifest_that_ends_inside_a_restore_record_in_parts_is_an_error() {
    use kvik_files::catalogue::Tier;
    use kvik_files::desc::{FileClass, FileDescription, kind};
    use kvik_files::record::Record;
    use kvik_files::restore::{RestoreRecord, RestoredFile};
    use kvik_files::tier::DeepCopy;
    let file = |file_id: u64| RestoredFile {
        description: FileDescription {
            kind: kind::LOG_SEGMENT,
            class: FileClass::None,
            generation: 0,
            file_id,
            range: Some(((0, file_id), (0, file_id))),
            hash: [4; 32],
            inputs: Vec::new(),
        },
        tier: Tier::Hot,
        copy: DeepCopy {
            size: 1,
            sha256: [9; 32],
            restatement: 0,
        },
    };
    let bodies = RestoreRecord {
        generation: 1,
        stamp: kvik_log::mark::ResetStamp {
            sequence: 1,
            nonce: 9,
        },
        source_generation: 0,
        restored_end: (0, 1),
        carried_ends: Vec::new(),
        losses: Vec::new(),
        acknowledgements: Vec::new(),
        entry_losses: Vec::new(),
        files: vec![file(900), file(901)],
        file_losses: Vec::new(),
        file_loss_acks: Vec::new(),
        log_loss_acks: Vec::new(),
        drill: false,
    }
    .to_bodies(200);
    let row = |parts: usize, torn: usize| {
        let g = GoldenStore::new();
        let mut man = g.read("MANIFEST");
        for (e, b) in (1_000..).zip(&bodies).take(parts) {
            man.extend(Record::new(e, 1, 0, b.clone()).encode().unwrap());
        }
        man.truncate(man.len() - torn);
        g.write("MANIFEST", &man);
        let (out, _) = g.run("verify --no-lease --format csv");
        out.lines()
            .find(|l| l.starts_with("MANIFEST,"))
            .unwrap()
            .to_owned()
    };
    let ends = "ends inside a restore record in parts";
    assert_eq!(bodies.len(), 2);
    assert!(row(2, 0).starts_with("MANIFEST,manifest,ok,"));
    for (parts, torn) in [(1, 0), (2, 16)] {
        let r = row(parts, torn);
        assert!(r.starts_with("MANIFEST,manifest,error,A.14,"), "{r}");
        assert!(r.contains(ends), "{r}");
    }
}

#[test]
fn csv_and_jsonl_emit_one_row_per_file() {
    let g = GoldenStore::new();
    let (csv_out, r1) = g.run("verify --no-lease --format csv");
    r1.unwrap();
    let (json_out, r2) = g.run("verify --no-lease --format jsonl");
    r2.unwrap();
    let csv_lines: Vec<_> = csv_out.lines().collect();
    let json_lines: Vec<_> = json_out.lines().collect();
    assert_eq!(csv_lines[0], "path,kind,result,clause,detail");
    assert_eq!(csv_lines.len() - 1, json_lines.len());
    for l in json_lines {
        assert_eq!(json_str_field(l, "result").as_deref(), Some("ok"));
    }
}

#[test]
fn quick_skips_sha256_and_cross_file_checks() {
    let g = GoldenStore::new();
    let mut man = g.read("MANIFEST");
    let idx = man
        .windows(32)
        .position(|w| w == g.kvl1_hash)
        .expect("kvl1 sha256 in manifest");
    man[idx] ^= 0xFF;
    let mut off = HEADER_LEN;
    while off < man.len() {
        let raw_hdr: [u8; 16] = man[off..off + 16].try_into().unwrap();
        let body_len = u32::from_le_bytes(raw_hdr[4..8].try_into().unwrap()) as usize;
        let next = (off + 16 + body_len).div_ceil(8) * 8;
        if idx >= off + 16 && idx < off + 16 + body_len {
            let new_crc = crc32c(&man[off + 16..off + 16 + body_len]);
            let mut h = BlockHeader::decode(&raw_hdr).unwrap();
            h.body_crc32c = new_crc;
            man[off..off + 16].copy_from_slice(&h.encode());
            break;
        }
        off = next;
    }
    g.write("MANIFEST", &man);

    let (quick_out, quick_res) = g.run("verify --quick --no-lease");
    assert!(
        quick_res.is_ok(),
        "quick should skip SHA-256 checks:\n{quick_out}"
    );

    let (full_out, full_res) = g.run("verify --no-lease --format jsonl");
    assert_row(
        &full_out,
        full_res,
        "log/00000000-0000000000000001.kvl",
        "error",
        "A.14",
    );
}

#[test]
fn binary_exit_codes_are_0_clean_1_warnings_2_errors() {
    let g = GoldenStore::new();
    struct RemoveOnDrop(PathBuf);
    impl Drop for RemoveOnDrop {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let tmp = std::env::temp_dir().join(format!("kvik-verify-exit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let _cleanup = RemoveOnDrop(tmp.clone());
    for (p, bytes) in
        g.fs.paths()
            .into_iter()
            .map(|p| (p.clone(), g.fs.read(&p).unwrap()))
    {
        let rel = p.strip_prefix(&g.dir).unwrap();
        let target = tmp.join(rel);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&target, &bytes).unwrap();
    }

    let bin = env!("CARGO_BIN_EXE_kvik");
    let st0 = Command::new(bin)
        .args(["verify", "--store"])
        .arg(&tmp)
        .arg("--no-lease")
        .output()
        .unwrap();
    assert_eq!(
        st0.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&st0.stderr)
    );

    std::fs::write(tmp.join("stray.tmp"), b"x").unwrap();
    let st1 = Command::new(bin)
        .args(["verify", "--store"])
        .arg(&tmp)
        .arg("--no-lease")
        .output()
        .unwrap();
    assert_eq!(
        st1.status.code(),
        Some(1),
        "stderr={}",
        String::from_utf8_lossy(&st1.stderr)
    );

    let mut kvr = std::fs::read(tmp.join("tree/root-0000000000000001.kvr")).unwrap();
    kvr[0] ^= 0xFF;
    std::fs::write(tmp.join("tree/root-0000000000000001.kvr"), kvr).unwrap();
    let st2 = Command::new(bin)
        .args(["verify", "--store"])
        .arg(&tmp)
        .arg("--no-lease")
        .output()
        .unwrap();
    assert_eq!(
        st2.status.code(),
        Some(2),
        "stderr={}",
        String::from_utf8_lossy(&st2.stderr)
    );

    let _ = std::fs::remove_dir_all(tmp.join("leases"));
    std::fs::write(tmp.join("leases"), b"x").unwrap();
    let st3 = Command::new(bin)
        .args(["verify", "--store"])
        .arg(&tmp)
        .output()
        .unwrap();
    assert_eq!(st3.status.code(), Some(2), "lease cannot be written");

    let st4 = Command::new(bin)
        .args(["verify", "--store"])
        .arg(tmp.join("no-such-store"))
        .arg("--no-lease")
        .output()
        .unwrap();
    assert_eq!(st4.status.code(), Some(2), "store cannot be listed");
}

#[derive(Debug)]
struct UnlistableLog(Arc<dyn Fs>);

impl Fs for UnlistableLog {
    fn open(
        &self,
        path: &std::path::Path,
        mode: OpenMode,
    ) -> std::io::Result<Box<dyn kvik::env::FsFile>> {
        self.0.open(path, mode)
    }
    fn create_dir_all(&self, p: &std::path::Path) -> std::io::Result<()> {
        self.0.create_dir_all(p)
    }
    fn read_dir(&self, path: &std::path::Path) -> std::io::Result<Vec<kvik::env::DirEntry>> {
        if path.ends_with("log") {
            return Err(std::io::Error::other("injected listing failure"));
        }
        self.0.read_dir(path)
    }
    fn rename(&self, a: &std::path::Path, b: &std::path::Path) -> std::io::Result<()> {
        self.0.rename(a, b)
    }
    fn remove_file(&self, p: &std::path::Path) -> std::io::Result<()> {
        self.0.remove_file(p)
    }
    fn sync_dir(&self, p: &std::path::Path) -> std::io::Result<()> {
        self.0.sync_dir(p)
    }
    fn space(&self, p: &std::path::Path) -> std::io::Result<kvik_log::fs::Space> {
        self.0.space(p)
    }
}

#[test]
fn q7725_subdirectory_that_cannot_be_listed_is_an_error_row() {
    let g = GoldenStore::new();
    let mut env = g.env.clone();
    env.fs = Arc::new(UnlistableLog(g.fs.clone()));
    let args: Vec<String> = ["verify", "--no-lease", "--format", "jsonl"]
        .map(String::from)
        .to_vec();
    let mut out = Vec::new();
    let res = kvik_cli::run(&args, Some(g.dir.clone()), env, &mut out);
    let out = String::from_utf8(out).unwrap();
    assert_row(&out, res, "log", "error", "A.12");
}
