use std::io;
use std::path::Path;

use super::{DirEntry, FaultOp, Fs, FsFile, MemFs, OpenMode, Space, StdFs};
use super::{aside_name, is_aside_name, is_side_name};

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

/// A wrapper that leaves [`Fs::rename_new`] to its default.
#[derive(Debug)]
struct Plain(MemFs);

impl Fs for Plain {
    fn open(&self, p: &Path, m: OpenMode) -> io::Result<Box<dyn FsFile>> {
        self.0.open(p, m)
    }
    fn create_dir_all(&self, p: &Path) -> io::Result<()> {
        self.0.create_dir_all(p)
    }
    fn read_dir(&self, p: &Path) -> io::Result<Vec<DirEntry>> {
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
    fn space(&self, p: &Path) -> io::Result<Space> {
        self.0.space(p)
    }
}

type Rename<'a> = &'a dyn Fn(&Path, &Path) -> io::Result<()>;

fn never_replaces(fs: &dyn Fs, dir: &Path, rename_new: Rename<'_>) {
    let (from, to, empty) = (dir.join("from"), dir.join("to"), dir.join("empty"));
    put(fs, &from, b"new");
    put(fs, &to, b"old");
    put(fs, &empty, b"");
    for taken in [&to, &empty] {
        let e = rename_new(&from, taken).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
    }
    assert_eq!(read(fs, &from), b"new");
    assert_eq!(read(fs, &to), b"old");
    assert_eq!(read(fs, &empty), b"");
    let free = dir.join("free");
    rename_new(&from, &free).unwrap();
    assert_eq!(read(fs, &free), b"new");
    assert_eq!(
        rename_new(&from, &dir.join("x")).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    assert_eq!(fs.read_dir(dir).unwrap().len(), 3);
    for p in [&to, &empty, &free] {
        fs.remove_file(p).unwrap();
    }
}

fn in_temp_dir(what: &str, test: impl FnOnce(&Path)) {
    let dir = std::env::temp_dir().join(format!("kvik-{what}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    test(&dir);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn rename_new_never_replaces_a_file() {
    let mem = MemFs::new();
    never_replaces(&mem, Path::new("d"), &|a, b| mem.rename_new(a, b));
    let plain = Plain(MemFs::new());
    never_replaces(&plain, Path::new("d"), &|a, b| plain.rename_new(a, b));

    in_temp_dir("rename-new", |dir| {
        never_replaces(&StdFs, dir, &|a, b| StdFs.rename_new(a, b));
        never_replaces(&StdFs, dir, &|a, b| super::std_fs::rename_after_look(a, b));
    });
}

#[cfg(unix)]
#[test]
fn a_link_that_leads_nowhere_is_not_replaced_either() {
    in_temp_dir("rename-link", |dir| {
        let (from, to) = (dir.join("from"), dir.join("to"));
        put(&StdFs, &from, b"new");
        std::os::unix::fs::symlink("absent", &to).unwrap();
        for r in [
            StdFs.rename_new(&from, &to),
            super::std_fs::rename_after_look(&from, &to),
        ] {
            assert_eq!(r.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        }
        assert_eq!(std::fs::read_link(&to).unwrap(), Path::new("absent"));
    });
}

#[test]
fn a_name_that_does_not_open_is_taken_for_the_default() {
    let fs = Plain(MemFs::new());
    let (from, to) = (Path::new("d/from"), Path::new("d/to"));
    put(&fs, from, b"new");
    put(&fs, to, b"old");
    fs.0.fail_opens(Some("d/to"));
    let e = fs.rename_new(from, to);
    assert_eq!(e.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(fs.0.read(to).unwrap(), b"old");
}

#[test]
fn a_rename_new_not_synced_is_undone_by_a_power_loss_and_one_synced_stands() {
    let (from, to) = (Path::new("d/from"), Path::new("d/to"));
    for synced in [false, true] {
        let fs = MemFs::new();
        put(&fs, from, b"x");
        fs.sync_dir(Path::new("d")).unwrap();
        fs.rename_new(from, to).unwrap();
        if synced {
            fs.sync_dir(Path::new("d")).unwrap();
        }
        fs.power_loss();
        assert_eq!(fs.read(to).is_some(), synced);
        assert_eq!(fs.read(from).is_some(), !synced);
    }
}

#[test]
fn a_planned_rename_fault_and_a_failed_flush_reach_rename_new() {
    let (from, to) = (Path::new("d/from"), Path::new("d/to"));
    let fs = MemFs::new();
    put(&fs, from, b"x");
    fs.fail_nth(FaultOp::Rename, "d/to", 0, io::ErrorKind::ResourceBusy);
    assert!(fs.rename_new(from, to).is_err());
    assert!(fs.read(from).is_some() && fs.read(to).is_none());
    fs.fail_nth(FaultOp::RenameFlush, "d/to", 0, io::ErrorKind::Other);
    assert!(fs.rename_new(from, to).is_err());
    assert!(fs.read(from).is_none() && fs.read(to).is_some());
}

#[test]
fn an_aside_name_is_a_side_name_and_no_segment() {
    let segment = "00000001-0000000000000004.kvl";
    for n in [0, 7, u32::MAX] {
        let name = aside_name(segment, n);
        assert_eq!(name, format!("{segment}.aside-{n}"));
        assert!(is_aside_name(&name) && is_side_name(&name));
        assert_eq!(crate::name::SegmentName::parse(&name), None);
    }
    for n in [
        segment,
        "00000001-0000000000000004.kvl.aside-",
        "00000001-0000000000000004.kvl.aside-1a",
        "00000001-0000000000000004.open.aside-1",
        "00000001-0000000000000004.kvl.damaged-1",
        "n.aside-1",
        ".aside-1",
    ] {
        assert!(!is_aside_name(n), "{n}");
    }
}

/// Filters come from a path's text, with the separators of Windows there.
#[test]
fn a_fault_filter_with_the_separators_of_windows_finds_the_file() {
    let (fs, path) = (MemFs::new(), Path::new("d/f"));
    put(&fs, path, b"x");
    let open = || fs.open(path, OpenMode::Read);
    fs.fail_opens(Some(r"d\f"));
    assert!(open().is_err());
    fs.fail_opens(None);
    fs.fail_reads(Some(r"d\f"));
    assert!(open().unwrap().read_at(&mut [0], 0).is_err());
}
