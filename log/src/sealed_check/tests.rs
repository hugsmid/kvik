use super::*;
use crate::fs::MemFs;
use crate::header::kind;

const STORE: [u8; 16] = [7; 16];

#[test]
fn a_store_whose_log_cannot_be_listed_fails_the_check() {
    let fs = std::sync::Arc::new(MemFs::new());
    let new = crate::store::NewStore {
        store_id: STORE,
        created_at: 0,
        site_zone: "Etc/UTC".into(),
        tzdata: "2026a".into(),
        software: "test".into(),
    };
    crate::store::StoreDir::open(fs.clone(), Path::new("s"), Some(&new)).unwrap();
    check_store(&*fs, Path::new("s")).unwrap();
    fs.fail_nth(
        crate::fs::FaultOp::ReadDir,
        "s/log",
        0,
        std::io::ErrorKind::PermissionDenied,
    );
    assert!(check_store(&*fs, Path::new("s")).is_err());
}

fn segment(
    fs: &MemFs,
    generation: u32,
    file_id: u64,
    header: (u32, u64),
) -> (SegmentName, PathBuf) {
    let mut h = FileHeader::new(kind::LOG_SEGMENT, header.0, header.1, 0, STORE);
    h.base_sequence = 1;
    let mut b = h.encode().to_vec();
    b.extend_from_slice(&[0xAB; 100]);
    let name = format!("{generation:08x}-{file_id:016x}.kvl");
    let path = PathBuf::from("log").join(&name);
    let f = fs.open(&path, OpenMode::CreateNew).unwrap();
    f.write_at(&b, 0).unwrap();
    (SegmentName::parse(&name).unwrap(), path)
}

#[test]
fn a_copy_in_another_generation_is_set_aside_by_generation_and_file_id() {
    let fs = MemFs::new();
    fs.create_dir_all(Path::new("log")).unwrap();
    let original = segment(&fs, 1, 5, (1, 5));
    let copy_bytes = fs.read(&original.1).unwrap();
    let name = "00000002-0000000000000005.kvl";
    let path = PathBuf::from("log").join(name);
    let f = fs.open(&path, OpenMode::CreateNew).unwrap();
    f.write_at(&copy_bytes, 0).unwrap();
    let copy = (SegmentName::parse(name).unwrap(), path);
    let sealed = vec![copy.clone(), original.clone()];
    let c = check_sealed(&fs, STORE, &sealed, |_| true).unwrap();
    assert_eq!(c.duplicates, vec![(2, 5)]);
    assert!(!c.keeps(&copy.0));
    assert!(c.keeps(&original.0));
}

#[test]
fn a_header_that_cannot_be_read_is_left_to_the_segments_own_checks() {
    let fs = MemFs::new();
    fs.create_dir_all(Path::new("log")).unwrap();
    let a = segment(&fs, 1, 2, (1, 3));
    fs.fail_reads(Some("0000000000000002"));
    assert_eq!(
        check_sealed(&fs, STORE, &[a], |_| true).unwrap(),
        SealedCheck::default()
    );
}

/// A store in the working directory of a new file system, its mark naming segment `file_id` of generation 1.
fn marked(file_id: u64) -> MemFs {
    let fs = MemFs::new();
    let new = crate::store::NewStore {
        store_id: STORE,
        created_at: 0,
        site_zone: "Etc/UTC".into(),
        tzdata: "2026a".into(),
        software: "test".into(),
    };
    crate::store::StoreDir::open(std::sync::Arc::new(fs.clone()), DIR.as_ref(), Some(&new))
        .unwrap();
    let mark = MarkSlot {
        generation: 1,
        store_id: STORE,
        boot_id: [1; 16],
        counter: 1,
        file_id,
        offset: 0,
        last_sequence: 1,
        max_series_id: 0,
        stamp: Default::default(),
    };
    let f = fs.open(&mark_path(), OpenMode::CreateNew).unwrap();
    f.write_at(&crate::mark::encode_mark_file([Some(mark), None]), 0)
        .unwrap();
    fs
}

const DIR: &str = "";

fn mark_path() -> PathBuf {
    Path::new(crate::store::LOG_DIR).join(crate::store::MARK)
}

fn refused(fs: &dyn Fs) -> bool {
    match check_near(fs, DIR.as_ref()) {
        Ok(()) => false,
        Err(StoreError::SegmentMisnamed { .. }) => true,
        Err(e) => panic!("{e:?}"),
    }
}

#[test]
fn a_mark_of_a_far_generation_ends_the_check_at_the_names_a_pass_looks_for() {
    for (above, met) in [(MAX_PROBES - 1, true), (MAX_PROBES, false)] {
        let fs = marked(10);
        segment(&fs, 1, 10, (1, 99));
        let mark = MarkSlot {
            generation: 1 + u32::try_from(above).unwrap(),
            ..read_mark(&fs.read(&mark_path()).unwrap(), &STORE)
                .unwrap()
                .unwrap()
                .1
        };
        fs.poke(
            &mark_path(),
            0,
            &crate::mark::encode_mark_file([Some(mark), None]),
        );
        assert_eq!(refused(&fs), met, "{above}");
    }
}

#[test]
fn a_file_at_the_fourth_id_above_the_mark_is_met_and_one_after_four_absent_ids_is_not() {
    for (file_id, met) in [(14, true), (15, false)] {
        let fs = marked(10);
        segment(&fs, 1, file_id, (1, 99));
        assert_eq!(refused(&fs), met, "{file_id}");
    }
    // A file that is there starts the count of absent ids again.
    let fs = marked(10);
    segment(&fs, 1, 13, (1, 13));
    segment(&fs, 1, 17, (1, 99));
    assert!(refused(&fs));
}

#[test]
fn the_window_below_the_mark_is_of_ids_so_a_hole_does_not_lengthen_it() {
    for (file_id, met) in [(137, true), (136, false)] {
        let fs = marked(200);
        segment(&fs, 1, 200, (1, 200));
        segment(&fs, 0, file_id, (0, 99));
        assert_eq!(refused(&fs), met, "{file_id}");
    }
}

#[test]
fn a_copy_and_a_file_that_does_not_open_are_there_for_the_count_above_the_mark() {
    let fs = marked(10);
    segment(&fs, 1, 9, (1, 9));
    segment(&fs, 1, 13, (1, 9));
    segment(&fs, 1, 17, (1, 99));
    assert!(refused(&fs), "a copy");

    let fs = marked(10);
    segment(&fs, 1, 13, (1, 13));
    segment(&fs, 1, 17, (1, 99));
    fs.fail_opens(Some("000000000000000d"));
    assert!(refused(&fs), "a file that does not open");
}

#[test]
fn the_window_is_looked_at_from_the_marks_generation_and_id_down() {
    // Both generations hold a file at one id.
    let fs = marked(10);
    segment(&fs, 0, 9, (0, 9));
    segment(&fs, 1, 9, (1, 99));
    assert!(refused(&fs), "the later generation first");

    let fs = marked(10);
    segment(&fs, 0, 8, (0, 8));
    segment(&fs, 1, 9, (1, 99));
    assert!(refused(&fs), "the higher id first");
}

#[test]
fn no_later_generation_is_looked_for_below_a_segment_of_an_earlier_one() {
    let fs = marked(10);
    segment(&fs, 0, 9, (0, 9));
    segment(&fs, 1, 8, (1, 99));
    assert!(!refused(&fs));
}

#[test]
fn a_store_with_no_readable_mark_passes_and_is_left_to_the_open() {
    let fs = marked(10);
    segment(&fs, 1, 9, (1, 99));
    assert!(refused(&fs));
    fs.poke(&mark_path(), 0, &[0; crate::mark::MARK_LEN]);
    assert!(!refused(&fs));
    fs.remove_file(&mark_path()).unwrap();
    assert!(!refused(&fs));
}

/// Serves a torn mark at the first open of it.
#[derive(Debug)]
struct TornOnce {
    inner: MemFs,
    whole: Vec<u8>,
    torn: std::sync::atomic::AtomicBool,
}

impl Fs for TornOnce {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>> {
        if path == mark_path() {
            let torn = self.torn.swap(false, std::sync::atomic::Ordering::SeqCst);
            self.inner.poke(path, 0, &self.whole);
            if torn {
                self.inner.poke(path, 0, &[0xFF; 64]);
            }
        }
        self.inner.open(path, mode)
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.inner.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<crate::fs::DirEntry>> {
        self.inner.read_dir(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.inner.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.inner.remove_file(path)
    }
    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        self.inner.sync_dir(path)
    }
    fn space(&self, path: &Path) -> io::Result<crate::fs::Space> {
        self.inner.space(path)
    }
}

#[test]
fn a_mark_torn_on_the_first_read_is_read_again() {
    let inner = marked(10);
    segment(&inner, 1, 9, (1, 99));
    let whole = inner.read(&mark_path()).unwrap();
    let fs = TornOnce {
        inner,
        whole,
        torn: true.into(),
    };
    assert!(refused(&fs));
    assert!(!fs.torn.into_inner());
}

const RELEASED: [(u16, u8); 1] = [(2, 1)];

/// Appends to the manifest beside `log/` a record of `record_type` whose field 1 describes the segment `named` by the
/// hash of `bytes`, with the one-byte fields `more`.
fn record(fs: &MemFs, record_type: u8, named: (u32, u64), bytes: &[u8], more: &[(u16, u8)]) {
    use sha2::Digest;
    let path = Path::new(crate::store::MANIFEST);
    let mut manifest = fs
        .read(path)
        .unwrap_or_else(|| crate::manifest::encode_initial(STORE, 0));
    let epoch = crate::manifest::read_manifest(&manifest, &STORE)
        .unwrap()
        .last_epoch()
        + 1;
    let mut d = [0u8; 80];
    d[0] = kind::LOG_SEGMENT;
    d[4..8].copy_from_slice(&named.0.to_le_bytes());
    d[8..16].copy_from_slice(&named.1.to_le_bytes());
    d[40..72].copy_from_slice(&sha2::Sha256::digest(bytes));
    let mut body = epoch.to_le_bytes().to_vec();
    body.resize(24, 0);
    body.extend_from_slice(&[1, 0, 80, 0]);
    body.extend_from_slice(&d);
    for (id, v) in more {
        body.extend_from_slice(&id.to_le_bytes());
        body.extend_from_slice(&[1, 0, *v, 0, 0, 0]);
    }
    crate::block::encode_block(record_type, 0, &body, &mut manifest).unwrap();
    let _ = fs.remove_file(path);
    put(fs, path, &manifest);
}

fn put(fs: &MemFs, path: &Path, bytes: &[u8]) {
    let f = fs.open(path, OpenMode::CreateNew).unwrap();
    f.write_at(bytes, 0).unwrap();
}

/// The segment `named`, listed, released and unlinked; its bytes.
fn released(fs: &MemFs, named: (u32, u64)) -> Vec<u8> {
    let (_, path) = segment(fs, named.0, named.1, named);
    let bytes = fs.read(&path).unwrap();
    record(fs, crate::manifest::RECORD_SEALED, named, &bytes, &[]);
    record(
        fs,
        crate::manifest::RECORD_RESIDENCE,
        named,
        &bytes,
        &RELEASED,
    );
    fs.remove_file(&path).unwrap();
    bytes
}

/// `bytes` under the sealed name of `(generation, file_id)`.
fn copied(fs: &MemFs, generation: u32, file_id: u64, bytes: &[u8]) -> (SegmentName, PathBuf) {
    let name = SegmentName {
        generation,
        file_id,
        sealed: true,
    };
    let path = PathBuf::from("log").join(name.to_string());
    put(fs, &path, bytes);
    (name, path)
}

fn log_dir() -> MemFs {
    let fs = MemFs::new();
    fs.create_dir_all(Path::new("log")).unwrap();
    fs
}

fn duplicates(fs: &MemFs, sealed: &[(SegmentName, PathBuf)]) -> Vec<(u32, u64)> {
    check_sealed(fs, STORE, sealed, |_| true)
        .unwrap()
        .duplicates
}

fn is_misnamed(fs: &MemFs, sealed: &[(SegmentName, PathBuf)]) -> bool {
    match check_sealed(fs, STORE, sealed, |_| true) {
        Ok(_) => false,
        Err(StoreError::SegmentMisnamed { .. }) => true,
        Err(e) => panic!("{e:?}"),
    }
}

#[test]
fn several_copies_of_one_released_segment_are_all_set_aside() {
    let fs = log_dir();
    let bytes = released(&fs, (1, 3));
    let copies: Vec<_> = [(1, 5), (1, 6), (2, 9)]
        .into_iter()
        .map(|(g, id)| copied(&fs, g, id, &bytes))
        .collect();
    assert_eq!(duplicates(&fs, &copies), [(1, 5), (1, 6), (2, 9)]);
}

#[test]
fn a_changed_copy_of_a_released_segment_is_refused() {
    let fs = log_dir();
    let bytes = released(&fs, (1, 3));
    let mut body = bytes.clone();
    body[HEADER_LEN + 3] ^= 1;
    let mut end = bytes.clone();
    *end.last_mut().unwrap() ^= 1;
    let longer = [&bytes[..], &[0]].concat();
    for (file_id, changed) in (5..).zip([body, end, longer]) {
        let copy = copied(&fs, 1, file_id, &changed);
        assert!(is_misnamed(&fs, &[copy]), "{file_id}");
    }
}

#[test]
fn a_change_past_the_first_part_hashed_is_seen() {
    let fs = log_dir();
    let mut bytes = FileHeader::new(kind::LOG_SEGMENT, 1, 3, 0, STORE)
        .encode()
        .to_vec();
    bytes.resize(2 * HASH_PART + 100, 0xAB);
    record(
        &fs,
        crate::manifest::RECORD_RESIDENCE,
        (1, 3),
        &bytes,
        &RELEASED,
    );
    let same = copied(&fs, 1, 5, &bytes);
    assert_eq!(duplicates(&fs, &[same]), [(1, 5)]);
    bytes[HASH_PART + 7] ^= 1;
    let changed = copied(&fs, 1, 6, &bytes);
    assert!(is_misnamed(&fs, &[changed]));
}

/// Q-13688.
#[test]
fn a_copy_of_an_absent_segment_with_no_recorded_hash_is_refused() {
    let fs = log_dir();
    let bytes = released(&fs, (1, 3));
    let copy = copied(&fs, 1, 5, &bytes);
    fs.remove_file(Path::new(crate::store::MANIFEST)).unwrap();
    assert!(is_misnamed(&fs, std::slice::from_ref(&copy)));
    // Another segment's record with the same hash says nothing of the one the header names.
    record(&fs, crate::manifest::RECORD_SEALED, (1, 4), &bytes, &[]);
    assert!(is_misnamed(&fs, &[copy]));
}

/// Q-13689.
#[test]
fn a_copy_with_the_recorded_hash_of_an_original_since_damaged_is_a_copy() {
    let fs = log_dir();
    let original = segment(&fs, 1, 3, (1, 3));
    let bytes = fs.read(&original.1).unwrap();
    record(&fs, crate::manifest::RECORD_SEALED, (1, 3), &bytes, &[]);
    let copy = copied(&fs, 1, 5, &bytes);
    fs.poke(&original.1, HEADER_LEN + 3, &[0]);
    assert_eq!(duplicates(&fs, &[copy]), [(1, 5)]);
}

#[test]
fn a_copy_under_a_released_segments_name_is_a_copy_and_anything_else_there_is_not_refused() {
    let fs = log_dir();
    let bytes = released(&fs, (1, 3));
    released(&fs, (1, 4));
    let present = segment(&fs, 1, 7, (1, 7));
    let copy = copied(&fs, 1, 4, &bytes);
    assert_eq!(duplicates(&fs, std::slice::from_ref(&copy)), [(1, 4)]);
    fs.remove_file(&copy.1).unwrap();
    let copy = copied(&fs, 1, 4, &fs.read(&present.1).unwrap());
    assert_eq!(duplicates(&fs, std::slice::from_ref(&copy)), [(1, 4)]);
    fs.remove_file(&copy.1).unwrap();
    let other = segment(&fs, 1, 4, (1, 99));
    assert_eq!(duplicates(&fs, &[other]), []);
}

#[test]
fn only_the_bytes_a_record_gives_are_the_released_segment() {
    let fs = log_dir();
    let bytes = released(&fs, (1, 3));
    let is_it = |b: &[u8], id: u64| {
        let (n, p) = copied(&fs, 1, id, b);
        let r = is_released_segment(&fs, &STORE, &n, &p, None);
        fs.remove_file(&p).unwrap();
        r.map_err(|e| e.to_string())
    };
    assert_eq!(is_it(&bytes, 3), Ok(true));
    for i in [0, HEADER_LEN, bytes.len() - 1] {
        let mut changed = bytes.clone();
        changed[i] ^= 1;
        assert_eq!(is_it(&changed, 3), Ok(false), "byte {i}");
    }
    assert_eq!(is_it(&[], 3), Ok(false));
    let mut other = FileHeader::decode(&bytes).unwrap();
    other.store_id[0] ^= 1;
    assert_eq!(is_it(&other.encode(), 3), Ok(false));
    let unrecorded = segment(&fs, 1, 9, (1, 9));
    let own = fs.read(&unrecorded.1).unwrap();
    fs.remove_file(&unrecorded.1).unwrap();
    assert!(is_it(&own, 9).unwrap_err().contains("no record gives"));
    let (n, p) = copied(&fs, 1, 3, &bytes);
    fs.fail_reads(Some(".kvl"));
    assert!(is_released_segment(&fs, &STORE, &n, &p, None).is_err());
}

#[test]
fn a_copy_under_a_live_listed_name_is_left_to_its_own_checks() {
    let fs = log_dir();
    let original = segment(&fs, 1, 3, (1, 3));
    let bytes = fs.read(&original.1).unwrap();
    record(&fs, crate::manifest::RECORD_SEALED, (1, 4), &bytes, &[]);
    let copy = copied(&fs, 1, 4, &bytes);
    assert_eq!(duplicates(&fs, &[copy]), []);
}

#[test]
fn a_release_recorded_after_the_manifest_was_read_is_met_by_a_second_read() {
    let fs = log_dir();
    let manifest = OnDisk::beside(&fs, Path::new("log"), &STORE);
    assert!(manifest.ask(|m| m.listed.is_empty()));
    let bytes = released(&fs, (1, 3));
    let (name, path) = copied(&fs, 1, 5, &bytes);
    let header = header_of(&fs, &path);
    let got = judge(&fs, &STORE, &name, &path, header.as_ref(), &manifest);
    assert!(matches!(got, Named::Copy), "{got:?}");
}

#[test]
fn a_store_with_copies_of_a_released_segment_passes_the_check_of_a_drill_and_of_an_open() {
    let fs = marked(10);
    let bytes = released(&fs, (1, 3));
    released(&fs, (1, 4));
    for file_id in [4, 9, 11] {
        copied(&fs, 1, file_id, &bytes);
    }
    check_store(&fs, DIR.as_ref()).unwrap();
    assert!(!refused(&fs));
    copied(&fs, 1, 8, &[&bytes[..], &[0]].concat());
    assert!(check_store(&fs, DIR.as_ref()).is_err());
    assert!(refused(&fs));
}

/// Q-13688.
#[test]
fn a_live_listed_segment_under_another_name_is_refused_until_its_release_is_recorded() {
    let fs = log_dir();
    let original = segment(&fs, 1, 3, (1, 3));
    let bytes = fs.read(&original.1).unwrap();
    record(&fs, crate::manifest::RECORD_SEALED, (1, 3), &bytes, &[]);
    fs.remove_file(&original.1).unwrap();
    let moved = copied(&fs, 1, 5, &bytes);
    assert!(is_misnamed(&fs, std::slice::from_ref(&moved)));
    // Another segment's copy under the original's name is not the original.
    let other = fs.read(&segment(&fs, 1, 9, (1, 9)).1).unwrap();
    let under = copied(&fs, 1, 3, &other);
    assert!(is_misnamed(&fs, std::slice::from_ref(&moved)));
    fs.remove_file(&under.1).unwrap();
    record(
        &fs,
        crate::manifest::RECORD_RESIDENCE,
        (1, 3),
        &bytes,
        &RELEASED,
    );
    assert_eq!(duplicates(&fs, &[moved]), [(1, 5)]);
}

/// The unsealed segment `(generation, file_id)`.
fn unsealed(fs: &MemFs, generation: u32, file_id: u64) -> PathBuf {
    let name = SegmentName {
        generation,
        file_id,
        sealed: false,
    };
    let path = PathBuf::from("log").join(name.to_string());
    let h = FileHeader::new(kind::LOG_SEGMENT, generation, file_id, 0, STORE);
    put(fs, &path, &h.encode());
    path
}

#[test]
fn any_other_file_beside_the_unsealed_segment_of_its_name_is_a_stray_and_misnamed_without_it() {
    let segment_of = |store: u8, newer: bool| {
        let mut h = FileHeader::new(kind::LOG_SEGMENT, 1, 3, 0, [store; 16]);
        h.format_major += u8::from(newer);
        [&h.encode()[..], &[1; 40]].concat()
    };
    for (what, bytes) in [
        ("a changed copy", segment_of(7, false)),
        ("another store's segment", segment_of(8, false)),
        ("a changed copy of a later version", segment_of(7, true)),
    ] {
        let fs = marked(10);
        segment(&fs, 1, 3, (1, 3));
        for file_id in [10, 11] {
            let open = unsealed(&fs, 1, file_id);
            let file = copied(&fs, 1, file_id, &bytes);
            let sealed = std::slice::from_ref(&file);
            assert_eq!(duplicates(&fs, sealed), [(1, file_id)], "{what}");
            assert!(is_stray(&fs, Path::new("log"), &file.0), "{what}");
            check_near(&fs, DIR.as_ref()).unwrap();
            // A drill passes no such file over.
            assert!(check_store(&fs, DIR.as_ref()).is_err(), "{what}");
            fs.remove_file(&open).unwrap();
            assert!(check_sealed(&fs, STORE, sealed, |_| true).is_err());
            assert!(!is_stray(&fs, Path::new("log"), &file.0), "{what}");
            assert!(check_near(&fs, DIR.as_ref()).is_err(), "{what}");
            fs.remove_file(&file.1).unwrap();
        }
    }
}

#[test]
fn a_file_with_no_valid_header_beside_the_unsealed_segment_of_its_name_is_a_stray() {
    for bytes in [&[][..], &[0xEE; 300]] {
        let fs = marked(10);
        let open = unsealed(&fs, 1, 10);
        let file = copied(&fs, 1, 10, bytes);
        let sealed = std::slice::from_ref(&file);
        assert_eq!(duplicates(&fs, sealed), [(1, 10)]);
        assert!(check_store(&fs, DIR.as_ref()).is_err());
        fs.remove_file(&open).unwrap();
        assert_eq!(duplicates(&fs, sealed), []);
        check_store(&fs, DIR.as_ref()).unwrap();
    }
}

#[test]
fn a_later_version_under_its_own_name_refuses_beside_the_unsealed_segment_too() {
    let fs = log_dir();
    unsealed(&fs, 1, 5);
    let mut h = FileHeader::new(kind::LOG_SEGMENT, 1, 5, 0, STORE);
    h.format_major += 1;
    let file = copied(&fs, 1, 5, &h.encode());
    let r = check_sealed(&fs, STORE, &[file], |_| true);
    assert!(matches!(r, Err(StoreError::Unsupported { .. })), "{r:?}");
}

#[test]
fn a_file_replaced_by_its_segment_while_it_is_judged_is_left_to_its_own_checks() {
    let fs = log_dir();
    // The header read before the seal named another segment; the seal has taken the name since.
    let (name, path) = segment(&fs, 1, 5, (1, 5));
    let before = FileHeader::new(kind::LOG_SEGMENT, 1, 3, 0, STORE);
    let manifest = OnDisk::beside(&fs, Path::new("log"), &STORE);
    let got = judge(&fs, &STORE, &name, &path, Some(&before), &manifest);
    assert!(matches!(got, Named::Unreadable), "{got:?}");
}
