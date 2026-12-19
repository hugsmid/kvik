use std::io;
use std::path::Path;

#[cfg(unix)]
use super::StdFs;
use super::{Fs, MemFs, OpenMode, same_file};

fn put(fs: &dyn Fs, p: &Path, b: &[u8]) {
    let f = fs.open(p, OpenMode::CreateNew).unwrap();
    f.write_at(b, 0).unwrap();
    f.sync_all().unwrap();
}

fn read(fs: &dyn Fs, p: &Path) -> Vec<u8> {
    let f = fs.open(p, OpenMode::Read).unwrap();
    let mut b = vec![0; usize::try_from(f.len().unwrap()).unwrap()];
    assert_eq!(f.read_at(&mut b, 0).unwrap(), b.len());
    b
}

/// The swap's names (restore-83 2.4 S4, S5): the link keeps the damaged bytes once the copy is renamed over `N`.
fn exercise_links(fs: &dyn Fs, dir: &Path) {
    let (n, kept, tmp, other) = (
        dir.join("n"),
        dir.join("n.damaged-7"),
        dir.join("n.copy.tmp"),
        dir.join("other"),
    );
    put(fs, &n, b"damaged");
    fs.hard_link(&n, &kept).unwrap();
    fs.hard_link(&n, &kept).unwrap();
    assert!(same_file(fs, &n, &kept).unwrap());
    put(fs, &other, b"other");
    assert_eq!(
        fs.hard_link(&n, &other).unwrap_err().kind(),
        io::ErrorKind::AlreadyExists
    );
    assert_eq!(
        fs.hard_link(&dir.join("absent"), &dir.join("x"))
            .unwrap_err()
            .kind(),
        io::ErrorKind::NotFound
    );
    put(fs, &tmp, b"copy");
    fs.rename(&tmp, &n).unwrap();
    fs.sync_dir(dir).unwrap();
    assert_eq!(read(fs, &n), b"copy");
    assert_eq!(read(fs, &kept), b"damaged");
    assert!(!same_file(fs, &n, &kept).unwrap());
    assert_eq!(
        fs.hard_link(&n, &kept).unwrap_err().kind(),
        io::ErrorKind::AlreadyExists
    );
    for p in [&n, &kept, &other] {
        fs.remove_file(p).unwrap();
    }
    assert!(fs.read_dir(dir).unwrap().is_empty());
}

#[test]
fn mem_fs_links_a_second_name_idempotently_by_identity() {
    exercise_links(&MemFs::new(), Path::new("store"));
}

#[cfg(unix)]
#[test]
fn std_fs_links_a_second_name_idempotently_by_identity() {
    let dir = std::env::temp_dir().join(format!("kvik-link-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    exercise_links(&StdFs, &dir);
    std::fs::remove_dir(&dir).unwrap();
}

#[test]
fn a_file_system_without_links_refuses_as_unsupported() {
    #[derive(Debug)]
    struct Plain(MemFs);
    impl Fs for Plain {
        fn open(&self, p: &Path, m: OpenMode) -> io::Result<Box<dyn super::FsFile>> {
            self.0.open(p, m)
        }
        fn create_dir_all(&self, p: &Path) -> io::Result<()> {
            self.0.create_dir_all(p)
        }
        fn read_dir(&self, p: &Path) -> io::Result<Vec<super::DirEntry>> {
            self.0.read_dir(p)
        }
        fn rename(&self, a: &Path, b: &Path) -> io::Result<()> {
            self.0.rename(a, b)
        }
        fn remove_file(&self, p: &Path) -> io::Result<()> {
            self.0.remove_file(p)
        }
        fn sync_dir(&self, p: &Path) -> io::Result<()> {
            self.0.sync_dir(p)
        }
        fn space(&self, p: &Path) -> io::Result<super::Space> {
            self.0.space(p)
        }
    }
    let fs = Plain(MemFs::new());
    put(&fs, Path::new("d/n"), b"x");
    assert_eq!(
        fs.hard_link(Path::new("d/n"), Path::new("d/m"))
            .unwrap_err()
            .kind(),
        io::ErrorKind::Unsupported
    );
}

#[test]
fn power_loss_undoes_a_link_not_made_durable_and_keeps_a_synced_one() {
    let fs = MemFs::new();
    let d = Path::new("d");
    put(&fs, &d.join("n"), b"x");
    fs.sync_dir(d).unwrap();
    fs.hard_link(&d.join("n"), &d.join("a")).unwrap();
    fs.power_loss();
    assert_eq!(fs.read(&d.join("a")), None);
    assert_eq!(fs.read(&d.join("n")), Some(b"x".to_vec()));
    fs.hard_link(&d.join("n"), &d.join("a")).unwrap();
    fs.sync_dir(d).unwrap();
    fs.power_loss();
    assert_eq!(fs.read(&d.join("a")), Some(b"x".to_vec()));
}

#[test]
fn a_second_name_costs_no_space_and_the_bytes_are_freed_with_the_last_name() {
    let fs = MemFs::new();
    fs.set_free_space(1000);
    let d = Path::new("d");
    put(&fs, &d.join("n"), &[1; 100]);
    let free = |fs: &MemFs| fs.space(d).unwrap().free;
    assert_eq!(free(&fs), 900);
    fs.hard_link(&d.join("n"), &d.join("k")).unwrap();
    assert_eq!(free(&fs), 900);
    put(&fs, &d.join("t"), &[2; 50]);
    fs.rename(&d.join("t"), &d.join("n")).unwrap();
    assert_eq!(
        free(&fs),
        850,
        "the replaced bytes are still named by the link"
    );
    fs.remove_file(&d.join("k")).unwrap();
    assert_eq!(free(&fs), 950);
    fs.remove_file(&d.join("n")).unwrap();
    assert_eq!(free(&fs), 1000);
}

#[test]
fn a_handle_stays_linked_while_any_name_holds_its_file() {
    let fs = MemFs::new();
    let d = Path::new("d");
    put(&fs, &d.join("n"), b"x");
    let h = fs.open(&d.join("n"), OpenMode::Read).unwrap();
    fs.hard_link(&d.join("n"), &d.join("k")).unwrap();
    put(&fs, &d.join("t"), b"y");
    fs.rename(&d.join("t"), &d.join("n")).unwrap();
    assert!(h.linked().unwrap());
    fs.remove_file(&d.join("k")).unwrap();
    assert!(!h.linked().unwrap());
}

#[test]
fn an_undone_rename_over_a_linked_name_puts_the_file_back_under_both_names() {
    let fs = MemFs::new();
    fs.set_free_space(1000);
    let d = Path::new("d");
    put(&fs, &d.join("n"), &[1; 100]);
    fs.hard_link(&d.join("n"), &d.join("k")).unwrap();
    fs.sync_dir(d).unwrap();
    put(&fs, &d.join("t"), &[2; 50]);
    fs.rename(&d.join("t"), &d.join("n")).unwrap();
    fs.power_loss();
    assert_eq!(fs.read(&d.join("n")), Some(vec![1; 100]));
    assert_eq!(fs.read(&d.join("k")), Some(vec![1; 100]));
    assert_eq!(fs.read(&d.join("t")), None);
    assert_eq!(fs.space(d).unwrap().free, 900);
}

#[test]
fn side_names_are_a_copy_in_progress_and_a_kept_damaged_file_only() {
    for n in [
        "00000001-0000000000000004.kvl.copy.tmp",
        "00000001-0000000000000004.kvl.damaged-0",
        "c.damaged-18446744073709551615",
    ] {
        assert!(super::is_side_name(n), "{n}");
    }
    for n in [
        "00000001-0000000000000004.kvl",
        ".copy.tmp",
        ".damaged-3",
        "n.damaged-",
        "n.damaged-3a",
        "n.damaged--3",
        "n.copy.tmp.x",
        "n.tmp",
        "MANIFEST",
    ] {
        assert!(!super::is_side_name(n), "{n}");
    }
}

#[test]
fn files_that_report_no_identity_are_never_one_file() {
    #[derive(Debug)]
    struct Anonymous(Box<dyn super::FsFile>);
    impl super::FsFile for Anonymous {
        fn read_at(&self, b: &mut [u8], o: u64) -> io::Result<usize> {
            self.0.read_at(b, o)
        }
        fn write_at(&self, b: &[u8], o: u64) -> io::Result<()> {
            self.0.write_at(b, o)
        }
        fn sync_data(&self) -> io::Result<()> {
            self.0.sync_data()
        }
        fn sync_all(&self) -> io::Result<()> {
            self.0.sync_all()
        }
        fn set_len(&self, n: u64) -> io::Result<()> {
            self.0.set_len(n)
        }
        fn len(&self) -> io::Result<u64> {
            self.0.len()
        }
        fn try_lock_exclusive(&self) -> io::Result<bool> {
            self.0.try_lock_exclusive()
        }
    }
    #[derive(Debug)]
    struct NoIdentity(MemFs);
    impl Fs for NoIdentity {
        fn open(&self, p: &Path, m: OpenMode) -> io::Result<Box<dyn super::FsFile>> {
            Ok(Box::new(Anonymous(self.0.open(p, m)?)))
        }
        fn create_dir_all(&self, p: &Path) -> io::Result<()> {
            self.0.create_dir_all(p)
        }
        fn read_dir(&self, p: &Path) -> io::Result<Vec<super::DirEntry>> {
            self.0.read_dir(p)
        }
        fn rename(&self, a: &Path, b: &Path) -> io::Result<()> {
            self.0.rename(a, b)
        }
        fn remove_file(&self, p: &Path) -> io::Result<()> {
            self.0.remove_file(p)
        }
        fn sync_dir(&self, p: &Path) -> io::Result<()> {
            self.0.sync_dir(p)
        }
        fn space(&self, p: &Path) -> io::Result<super::Space> {
            self.0.space(p)
        }
        fn hard_link(&self, a: &Path, b: &Path) -> io::Result<()> {
            self.0.hard_link(a, b)
        }
    }
    let fs = NoIdentity(MemFs::new());
    let (n, k, other) = (Path::new("d/n"), Path::new("d/k"), Path::new("d/o"));
    put(&fs, n, b"x");
    put(&fs, other, b"y");
    fs.hard_link(n, k).unwrap();
    assert!(!same_file(&fs, n, n).unwrap());
    assert!(!same_file(&fs, n, k).unwrap());
    assert!(!same_file(&fs, n, other).unwrap());
}
