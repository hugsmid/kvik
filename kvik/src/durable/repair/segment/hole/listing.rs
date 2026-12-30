//! A damaged segment that holds back the listing, described as it stands after its losses (`docs/spec.md` §8 Corrupt
//! block, Q-13841).

use sha2::{Digest, Sha256};

use super::super::describe::{held, unsaid};
use super::*;
use crate::durable::repair::segment::loss::LostSpan;

impl Direct {
    /// Lists what can be listed, as the lister does, and names the segment that holds the rest back; the mark's is
    /// left out.
    pub(in super::super) fn list_up(&self) -> Option<u64> {
        let mut d = self.slot.0.get().unwrap().wait().unwrap();
        let of = |&(f, _): &(u64, (u64, u64))| f;
        for f in self.b.segments.iter().map(of) {
            let held = self.b.bytes(f).is_some_and(|b| !b.is_empty());
            let file = kvik_files::desc::FileRef {
                kind: kind::LOG_SEGMENT,
                file_id: f,
            };
            if !held || d.appender().catalogue().file(file).is_some() {
                continue;
            }
            let log = self.b.dir.join(LOG_DIR);
            match kvik_log::writer::describe_sealed(&self.b.fs, &log, &self.b.id(f)) {
                Ok(s) => {
                    let s = manifest::listing::description(&s);
                    d.append(Body::Sealed(vec![s]), 10).unwrap();
                }
                Err(_) => {
                    self.block(f);
                    return Some(f);
                }
            }
        }
        None
    }

    fn block(&self, file_id: u64) {
        self.blocks.publish([(0, file_id)].into());
    }

    /// Two looks at the segment named, 10 s apart.
    fn examine(&mut self) {
        self.run();
        self.wait(10);
    }
}

/// A record of a loss or a description, in the order of the manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in super::super) enum Told {
    Lost(u64, (u64, u64)),
    Listed(u64, Option<(u64, u64)>, [u8; 32]),
}

impl Base {
    pub(in super::super) fn told(&self) -> Vec<Told> {
        let bytes = self.fs.read(&self.dir.join(MANIFEST)).unwrap();
        let image = read_image(&bytes, &self.store_id).unwrap();
        let of = |b: &Body| match b {
            Body::LostRange(l) => vec![Told::Lost(l.file_id, (l.first.1, l.last.1))],
            Body::Sealed(d) => d
                .iter()
                .map(|d| {
                    let range = d.range.map(|(a, z)| (a.1, z.1));
                    Told::Listed(d.file_id, range, d.hash)
                })
                .collect(),
            _ => Vec::new(),
        };
        let bodies = image.records.iter().map(|p| &p.record.body);
        bodies.flat_map(of).collect()
    }

    fn sha(&self, file_id: u64) -> [u8; 32] {
        Sha256::digest(self.bytes(file_id).unwrap()).into()
    }

    /// The description of segment `file_id` as its bytes stand.
    fn listed(&self, file_id: u64, range: Option<(u64, u64)>) -> Told {
        Told::Listed(file_id, range, self.sha(file_id))
    }

    pub(in super::super) fn batches(&self, file_id: u64) -> Ranges {
        let bytes = self.bytes(file_id).unwrap();
        let id = self.id(file_id);
        let s = scan(&bytes, &id, ScanLimit::End).unwrap();
        let of = s.batches.iter().map(|b| &b.commit);
        of.map(|c| (c.first_sequence, c.last_sequence)).collect()
    }

    /// The offset of each batch.
    fn offsets(&self, file_id: u64) -> Vec<usize> {
        let bytes = self.bytes(file_id).unwrap();
        let id = self.id(file_id);
        let s = scan(&bytes, &id, ScanLimit::End).unwrap();
        s.batches.iter().map(|b| b.offset as usize).collect()
    }

    /// At every record, each position of a described range is in a verified batch of the file described or in a
    /// loss recorded before.
    pub(in super::super) fn assert_no_silent_position(&self) {
        let mut lost = Vec::new();
        for t in self.told() {
            match t {
                Told::Lost(_, l) => lost.push(l),
                Told::Listed(f, Some(range), _) => {
                    let left = minus(minus(vec![range], &self.batches(f)), &lost);
                    assert_eq!(left, [], "segment {f}, described before its losses");
                }
                Told::Listed(_, None, _) => {}
            }
        }
    }

    pub(in super::super) fn flip(&self, file_id: u64, at: usize) {
        let b = self.bytes(file_id).unwrap()[at];
        self.fs.poke(&self.path(file_id), at, &[!b]);
    }

    /// One byte of the end marker, so that no trailer reads.
    pub(in super::super) fn harm_trailer(&self, file_id: u64) {
        self.flip(file_id, self.bytes(file_id).unwrap().len() - 1);
    }

    fn harm_header(&self, file_id: u64) {
        let last = self.bytes(file_id).unwrap().len() - 1;
        self.flip(file_id, last.min(8));
    }

    /// Neither end says which positions the segment had.
    pub(in super::super) fn harm_ends(&self, file_id: u64) {
        self.harm_trailer(file_id);
        self.harm_header(file_id);
    }
}

/// A started store whose segment `i` holds back the listing.
fn blocked(b: &Base, i: usize) -> Direct {
    let d = b.start(false);
    assert_eq!(d.list_up(), Some(b.segments[i].0));
    d
}

/// The segment with three batches or more, the first and the last of them bad.
fn two_regions() -> (Base, u64, Vec<(u64, u64)>) {
    let b = base("two-regions", Kept::Unlisted);
    let f = b.segments[0].0;
    let (held, at) = (b.batches(f), b.offsets(f));
    assert!(held.len() >= 3, "{held:?}");
    b.flip(f, at[0] + 8);
    b.flip(f, at[held.len() - 1] + 8);
    (b, f, vec![held[0], held[held.len() - 1]])
}

#[test]
fn the_loss_is_recorded_before_the_description() {
    let (b, f, lost) = two_regions();
    let range = b.segments[0].1;
    let mut want: Vec<Told> = lost.iter().map(|l| Told::Lost(f, *l)).collect();
    want.push(b.listed(f, Some(range)));
    let whole = b.fork();
    let mut d = blocked(&whole, 0);
    d.run();
    assert_eq!(whole.told(), [], "one look records nothing");
    d.wait(9);
    assert_eq!(whole.told(), []);
    d.wait(1);
    assert_eq!(whole.told(), want);
    assert_eq!(d.blocks.named(), []);

    // The append that fails is the first, the second or the description's.
    for op in [FaultOp::Write, FaultOp::Sync] {
        for n in 0..=lost.len() {
            let b = b.fork();
            let mut d = blocked(&b, 0);
            d.run();
            b.fs.fail_nth(op, MANIFEST, n, std::io::ErrorKind::Other);
            d.wait(10);
            assert_eq!(d.blocks.named(), [(0, f)], "{op:?} {n}");
            b.fs.restart();
            let told = b.told();
            assert!(told.len() <= n + 1, "{op:?} {n}: {told:?}");
            assert_eq!(told[..n.min(told.len())], want[..n], "{op:?} {n}");
            let mut d = b.start(false);
            if d.list_up() == Some(f) {
                d.examine();
            }
            assert_eq!(b.told()[..want.len()], want, "{op:?} {n}");
        }
    }
}

#[test]
fn a_bad_trailer_alone_lists_with_no_loss() {
    let b = base("trailer", Kept::Unlisted);
    let (f, range) = b.segments[2];
    b.harm_trailer(f);
    let mut d = blocked(&b, 2);
    d.examine();
    assert_eq!(b.told().last(), Some(&b.listed(f, Some(range))));
    assert_eq!(d.list_up(), None);
    d.assert_no_loss();
    b.assert_no_silent_position();
}

/// A byte that no batch holds fails `file_crc32c` alone.
#[test]
fn a_bad_byte_between_batches_lists_with_no_loss() {
    let b = base("padding", Kept::Unlisted);
    let (f, range) = b.segments[2];
    b.flip(f, harmless(&b, f));
    let mut d = blocked(&b, 2);
    d.examine();
    assert_eq!(b.told().last(), Some(&b.listed(f, Some(range))));
    d.assert_no_loss();
}

#[test]
fn an_io_error_makes_no_description() {
    let b = base("describe-io", Kept::Unlisted);
    let (f, lost) = b.segments[2];
    let above = b.segments[3].0;
    b.zero(f);
    let name = |f| {
        let p = b.path(f);
        p.file_name().unwrap().to_str().unwrap().to_owned()
    };
    let mut d = blocked(&b, 2);
    let before = b.told();
    d.run();
    // The next segment says where this one ends.
    for file in [f, above] {
        d.b.fs.fail_opens(Some(&name(file)));
        for _ in 0..4 {
            d.wait(600);
        }
        assert_eq!(d.latch.unreadable_holes(), [file].into());
        d.b.fs.fail_opens(None);
        d.b.fs.fail_reads(Some(&name(file)));
        for _ in 0..4 {
            d.wait(600);
        }
        assert_eq!(d.latch.unreadable_holes(), [file].into());
        d.b.fs.fail_reads(None);
        assert_eq!(b.told(), before);
    }
    d.b.fs.without_cache_drop(true);
    for _ in 0..4 {
        d.wait(600);
    }
    assert!(d.latch.unreadable_holes().is_empty(), "the device is well");
    d.b.fs.without_cache_drop(false);
    d.assert_no_loss();
    d.wait(600);
    assert_eq!(b.told(), before, "one look after the errors");
    d.wait(10);
    assert_eq!(b.lost(), [lost]);
    assert_eq!(b.told().last(), Some(&b.listed(f, Some(lost))));
}

/// A segment that could not be asked for is not taken for gone.
#[test]
fn an_io_error_below_one_without_header_or_trailer_makes_no_description() {
    let b = base("describe-io-below", Kept::Part);
    b.list(2);
    let (gone, lost) = b.segments[2];
    let f = b.segments[3].0;
    b.remove(gone);
    b.harm_ends(f);
    let mut d = blocked(&b, 3);
    let before = b.told();
    let path = b.path(gone);
    let name = path.file_name().unwrap().to_str();
    d.b.fs.fail_opens(name);
    d.run();
    for _ in 0..4 {
        d.wait(600);
    }
    assert_eq!(b.told(), before);
    assert_eq!(d.latch.unreadable_holes(), [gone].into());
    d.b.fs.fail_opens(None);
    d.wait(600);
    d.wait(10);
    assert_eq!(b.lost(), [lost]);
    assert!(d.latch.unreadable_holes().is_empty());
}

/// The writer may still write to the segment that would say where this one ends.
#[test]
fn an_unreadable_header_of_a_segment_on_the_way_makes_no_description() {
    let b = base("describe-way", Kept::Unlisted);
    let (f, range) = b.segments[2];
    let above = b.segments[3].0;
    b.harm_trailer(f);
    b.harm_header(above);
    let mut d = blocked(&b, 2);
    let before = b.told();
    d.way.lock().unwrap().as_mut().unwrap().insert(above);
    d.run();
    for _ in 0..4 {
        d.wait(600);
    }
    assert_eq!(b.told(), before);
    d.way.lock().unwrap().as_mut().unwrap().remove(&above);
    d.wait(600);
    d.wait(10);
    assert_eq!(b.told()[before.len()..], [b.listed(f, Some(range))]);
}

/// The looks stand while the mark is not synced so far: one more is enough once it is.
#[test]
fn a_description_above_the_synced_mark_waits_with_its_looks() {
    let b = base("describe-mark", Kept::Unlisted);
    let (f, range) = b.segments[2];
    b.harm_trailer(f);
    let mut d = blocked(&b, 2);
    let before = b.told();
    let sync = |d: &Direct, through: u64| {
        let mut m = d.slot.0.get().unwrap().wait().unwrap();
        m.set_synced(Box::new(move || (0, through)));
    };
    sync(&d, range.1 - 1);
    d.examine();
    sync(&d, range.1);
    d.wait(19);
    assert_eq!(b.told(), before);
    d.wait(1);
    assert_eq!(b.told()[before.len()..], [b.listed(f, Some(range))]);
}

/// Where a byte that no check but `file_crc32c` sees lies in sealed segment `file_id`.
fn harmless(b: &Base, file_id: u64) -> usize {
    let held = b.batches(file_id);
    let sealed = |at: &usize| {
        let c = b.fork();
        c.flip(file_id, *at);
        let bytes = c.bytes(file_id).unwrap();
        let id = c.id(file_id);
        let s = scan(&bytes, &id, ScanLimit::End).unwrap();
        let bad = s.seal.is_some_and(|s| !s.file_crc_matches(&bytes));
        bad && c.batches(file_id) == held
    };
    let mut all = HEADER_LEN..b.bytes(file_id).unwrap().len();
    all.find(sealed).expect("a byte of padding or of the index")
}

/// It passes its checks both times, so only the hash tells that the looks were at other bytes.
#[test]
fn a_file_changed_after_the_second_look_is_not_described() {
    use kvik_log::block::{block_type, encode_block};
    let b = base("describe-swapped", Kept::Unlisted);
    let (f, range) = b.segments[0];
    let mut other = b.bytes(f).unwrap();
    let id = b.id(f);
    let seal = scan(&other, &id, ScanLimit::End).unwrap().seal.unwrap();
    let at = seal.trailer_offset as usize;
    let byte = harmless(&b, f);
    other[byte] = !other[byte];
    let trailer = kvik_log::body::Trailer {
        file_crc32c: kvik_log::crc::crc32c(&other[..at]),
        ..seal.trailer
    };
    let mut block = Vec::new();
    encode_block(
        block_type::TRAILER,
        other[at + 1],
        &trailer.encode(),
        &mut block,
    )
    .unwrap();
    other[at..at + block.len()].copy_from_slice(&block);

    let mut d = b.start(false);
    d.block(f);
    d.run();
    d.b.clock.advance(Duration::from_secs(10));
    while d.e.next() != Next::Device(0) {
        d.e.step();
    }
    b.fs.poke(&b.path(f), 0, &other);
    d.run();
    assert_eq!(b.told(), []);
    assert_eq!(d.latch.unreadable_holes(), [f].into());
    d.wait(600);
    d.wait(10);
    assert_eq!(b.told(), [b.listed(f, Some(range))]);
}

/// Bytes that no batch holds before the index are no gap that a recovery entry left.
#[test]
fn no_position_of_a_bad_batch_is_held() {
    let (b, f, _) = two_regions();
    let (bytes, id) = (b.bytes(f).unwrap(), b.id(f));
    let s = scan(&bytes, &id, ScanLimit::End).unwrap();
    assert!(s.seal.is_some());
    let range = b.segments[0].1;
    assert_eq!(held(&s, range), b.batches(f));
    assert_eq!(unsaid(&s, range.0), None, "its bytes name the first one");
}

#[test]
fn a_doubtful_listing_makes_no_description() {
    let b = base("describe-doubt", Kept::Unlisted);
    let f = b.segments[2].0;
    b.zero(f);
    let mut d = blocked(&b, 2);
    let before = b.told();
    let settles = |d: &mut Direct| {
        for _ in 0..4 {
            d.wait(600);
        }
        assert_eq!(b.told(), before);
    };
    let copy = crate::durable::side_names::copy_tmp(&b.path(f));
    drop(b.fs.open(&copy, OpenMode::CreateNew).unwrap());
    settles(&mut d);
    b.fs.remove_file(&copy).unwrap();
    // The writer has still to act on it, or cannot write.
    d.way.lock().unwrap().as_mut().unwrap().insert(f);
    settles(&mut d);
    let way = d.way.lock().unwrap().take();
    settles(&mut d);
    *d.way.lock().unwrap() = way;
    // Without the newest file it is not the log's directory.
    d.way.lock().unwrap().as_mut().unwrap().insert(u64::MAX);
    settles(&mut d);
    *d.way.lock().unwrap() = Some([b.mark].into());
    d.wait(600);
    d.wait(10);
    assert_eq!(b.told().last(), Some(&b.listed(f, Some(b.segments[2].1))));
}

#[test]
fn two_reads_that_differ_make_no_description() {
    // The same positions lost, by other bytes; and other positions.
    for other in [false, true] {
        let b = base("describe-differ", Kept::Unlisted);
        let (f, range) = b.segments[2];
        let at = b.offsets(f)[0];
        if other {
            b.harm_trailer(f);
        } else {
            b.flip(f, at + 8);
        }
        let mut d = blocked(&b, 2);
        let before = b.told();
        d.run();
        b.flip(f, at + 9);
        d.wait(10);
        assert_eq!(b.told(), before);
        d.wait(9);
        assert_eq!(b.told(), before);
        d.wait(1);
        let want = [Told::Lost(f, range), b.listed(f, Some(range))];
        assert_eq!(
            b.told()[before.len()..],
            want,
            "the later look is the first"
        );
    }
}

#[test]
fn a_segment_that_reads_clean_is_listed_with_no_loss() {
    let b = base("clean", Kept::Unlisted);
    let (f, range) = b.segments[0];
    let mut d = b.start(false);
    d.block(f);
    d.run();
    assert_eq!(b.told(), []);
    d.wait(10);
    assert_eq!(b.told(), [b.listed(f, Some(range))]);
    assert_eq!(d.blocks.named(), []);
    d.assert_no_loss();
    assert_eq!(d.latch.withdrawn_since(&mut 0), [f]);
}

/// What was found in it stands: only one that reads clean takes that back.
#[test]
fn a_description_as_it_stands_withdraws_no_loss() {
    let b = base("withdraw", Kept::Unlisted);
    let f = b.segments[2].0;
    b.zero(f);
    let mut d = blocked(&b, 2);
    d.examine();
    assert_eq!(d.blocks.named(), []);
    assert_eq!(d.latch.withdrawn_since(&mut 0), []);
    assert_eq!(d.latch.found_segments(), [f]);
}

#[test]
fn a_segment_listed_meanwhile_is_not_described_again() {
    let b = base("meanwhile", Kept::Unlisted);
    let f = b.segments[0].0;
    let mut d = b.start(false);
    d.list_up();
    let before = b.told();
    d.block(f);
    d.examine();
    assert_eq!(b.told(), before);
    assert_eq!(d.blocks.named(), []);
}

/// Neither header reads, nor any trailer.
#[test]
fn two_damaged_neighbours_split_at_a_verified_batch() {
    let b = base("neighbours", Kept::Unlisted);
    let ((f, x), (g, y)) = (b.segments[2], b.segments[3]);
    for i in [f, g] {
        b.harm_ends(i);
    }
    // `f` may hold a batch or none: what `g` holds says where `f` ends.
    for (zeroed, lost) in [(false, vec![]), (true, vec![x])] {
        let b = b.fork();
        if zeroed {
            b.zero(f);
        }
        let mut d = blocked(&b, 2);
        d.examine();
        assert_eq!(b.told().last(), Some(&b.listed(f, Some(x))));
        assert_eq!(d.list_up(), Some(g));
        d.examine();
        assert_eq!(b.told().last(), Some(&b.listed(g, Some(y))));
        assert_eq!(d.list_up(), None);
        assert_eq!(b.lost(), lost);
        b.assert_no_silent_position();
    }
}

#[test]
fn of_two_neighbours_without_a_batch_the_lower_takes_every_position() {
    let b = base("neighbours-zeroed", Kept::Unlisted);
    let ((f, x), (g, y)) = (b.segments[2], b.segments[3]);
    for i in [f, g] {
        b.zero(i);
        b.harm_header(i);
    }
    let mut d = blocked(&b, 2);
    d.examine();
    let both = (x.0, y.1);
    assert_eq!(b.lost(), [both]);
    assert_eq!(b.told().last(), Some(&b.listed(f, Some(both))));
    assert_eq!(d.list_up(), Some(g));
    d.examine();
    assert_eq!(b.told().last(), Some(&b.listed(g, None)));
    assert_eq!(d.list_up(), None);
    assert_eq!(b.lost(), [both]);
}

#[test]
fn a_description_as_it_stands_is_never_a_copy_candidate() {
    for attached in [true, false] {
        for zeroed in [true, false] {
            let b = base("no-candidate", Kept::Unlisted);
            let f = b.segments[2].0;
            if zeroed {
                b.zero(f);
            } else {
                b.harm_trailer(f);
            }
            let mut d = b.start(attached);
            assert_eq!(d.list_up(), Some(f));
            d.examine();
            assert_eq!(d.list_up(), None);
            for _ in 0..4 {
                d.read(false);
                d.wait(600);
            }
            assert_eq!(d.quarantines(), 0, "attached {attached}");
            assert_eq!(b.lost().len(), usize::from(zeroed));
        }
    }
}

/// The record of the segment below ends short of its batch, as where a recovery entry left positions out between two
/// segments: they may be a possible loss that no lost range names (Q-13841).
#[test]
fn a_recovery_gap_below_a_damaged_segment_is_not_recorded_lost() {
    let mut b = base("recovery-gap", Kept::Unlisted);
    b.segments[1].1.1 -= 1;
    b.list(2);
    let (f, range) = b.segments[2];
    b.zero(f);
    let mut d = blocked(&b, 2);
    d.examine();
    assert_eq!(b.lost(), [range]);
    assert_eq!(b.told().last(), Some(&b.listed(f, Some(range))));
    // The trailer says it as well as the header.
    let b = b.fork();
    let (g, range) = b.segments[3];
    b.harm_header(g);
    let mut d = b.start(false);
    d.block(g);
    d.examine();
    assert_eq!(b.told().last(), Some(&b.listed(g, Some(range))));
    assert_eq!(b.lost().len(), 1);
}

/// Nothing of the segment says where it begins: what lies between it and the one described below may have been a
/// segment's that is gone, or emptied, and is recorded lost before the description claims it.
#[test]
fn a_gone_segment_below_one_without_header_or_trailer_is_recorded_lost_first() {
    for emptied in [false, true] {
        for listed in [0, 2] {
            let b = base("gone-below", Kept::Part);
            b.list(listed);
            let (gone, lost) = b.segments[listed];
            let (f, (_, last)) = b.segments[listed + 1];
            if emptied {
                b.cut(gone, 0);
            } else {
                b.remove(gone);
            }
            b.harm_ends(f);
            let mut d = blocked(&b, listed + 1);
            d.examine();
            let want = [Told::Lost(f, lost), b.listed(f, Some((lost.0, last)))];
            assert_eq!(b.told()[listed..], want, "emptied {emptied}, {listed}");
            b.assert_no_silent_position();
        }
    }
}

/// No segment was between the two, so no segment held them.
#[test]
fn a_recovery_gap_right_below_one_without_header_or_trailer_is_not_recorded_lost() {
    let mut b = base("recovery-gap-ends", Kept::Unlisted);
    b.segments[1].1.1 -= 1;
    b.list(2);
    let (f, (first, last)) = b.segments[2];
    b.harm_ends(f);
    let mut d = blocked(&b, 2);
    d.examine();
    assert_eq!(b.told()[2..], [b.listed(f, Some((first - 1, last)))]);
    d.assert_no_loss();
}

/// Its header says that the segment began below its first batch, whatever else is gone below it.
#[test]
fn a_recovery_gap_that_the_header_names_is_not_recorded_lost() {
    use kvik_log::header::FileHeader;
    let b = base("recovery-gap-header", Kept::Part);
    b.list(1);
    b.remove(b.segments[1].0);
    let (f, (first, last)) = b.segments[2];
    let bytes = b.bytes(f).unwrap();
    let mut h = FileHeader::decode(bytes[..HEADER_LEN].try_into().unwrap()).unwrap();
    h.base_sequence = first - 1;
    b.fs.poke(&b.path(f), 0, &h.encode());
    b.harm_trailer(f);
    let mut d = blocked(&b, 2);
    d.examine();
    assert_eq!(b.told()[1..], [b.listed(f, Some((first - 1, last)))]);
    d.assert_no_loss();
}

/// A description whose lost positions neither a batch nor a record names is refused, whoever asks.
#[test]
fn a_silent_position_refuses_the_description() {
    let b = base("silent", Kept::Unlisted);
    let (f, (first, last)) = b.segments[0];
    let slot = b.slot();
    let mut d = slot.wait().unwrap();
    let lost = LostSpan {
        first,
        last,
        start: 0,
        end: 1,
        cause: kvik_log::manifest::LossCause::Corruption,
        time_before: None,
        time_after: None,
    };
    // As if a span were dropped on the way: the range claims more than the spans and the batches do.
    let s = Stands {
        generation: 0,
        file_id: f,
        hash: b.sha(f),
        range: Some((first, last)),
        held: Vec::new(),
        spans: Vec::new(),
        sound: false,
    };
    let ask = |d: &mut manifest::StoreManifest, s: &Stands| {
        let by = Recorder::default();
        d.describe_as_it_stands(s, Default::default(), by, 11, &|_| {})
            .unwrap()
    };
    assert_eq!(ask(&mut d, &s), Described::Refused);
    assert_eq!(b.told(), []);
    let spans = vec![lost];
    assert_eq!(ask(&mut d, &Stands { spans, ..s }), Described::Listed);
    assert_eq!(b.told().len(), 2);
}

/// Lists and examines until nothing holds the listing back.
pub(in super::super) fn list_all(d: &mut Direct) {
    for _ in 0..=d.b.segments.len() {
        if d.list_up().is_none() {
            return;
        }
        d.examine();
        for secs in [20, 40, 80] {
            if d.blocks.named().is_empty() {
                break;
            }
            d.wait(secs);
        }
    }
    panic!("held back at {:?}", d.blocks.named());
}

#[test]
fn a_kill_at_each_manifest_append_ends_listed_with_its_losses() {
    let (b, _, lost) = two_regions();
    let whole = b.fork();
    list_all(&mut whole.start(false));
    let want = whole.told();
    let mut kills = 0;
    for power in [false, true] {
        for n in 0.. {
            let b = b.fork();
            let mut d = blocked(&b, 0);
            d.run();
            b.fs.crash_after(n);
            d.wait(10);
            let killed = b.fs.crashed();
            if power {
                b.fs.power_loss();
            }
            b.fs.restart();
            b.assert_no_silent_position();
            list_all(&mut b.start(false));
            assert_eq!(b.told(), want, "kill {n}, power lost: {power}");
            if !killed {
                break;
            }
            kills += 1;
        }
    }
    // A write and a sync for each loss and for the description.
    assert!(kills >= 2 * 2 * (lost.len() + 1), "{kills}");
}
