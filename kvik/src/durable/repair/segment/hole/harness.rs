//! A closed store of sealed segments, harmed and then examined by hand.

use super::*;

/// What the records say of the segments below the harm.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(in super::super) enum Kept {
    /// No segment is listed: neither the chunk job nor compaction runs.
    Unlisted,
    Listed,
    /// The first three are compacted; the later ones listed.
    Compacted,
    /// The lowest are listed, as many as [`Base::list`] is then told: those above wait for the chunk job.
    Part,
}

/// A closed store of seven sealed segments, one batch of two readings each but the first.
#[derive(Clone)]
pub(in super::super) struct Base {
    pub(in super::super) fs: MemFs,
    pub(in super::super) clock: ManualClock,
    pub(in super::super) env: Env,
    pub(in super::super) dir: PathBuf,
    pub(in super::super) config: crate::StoreConfig,
    pub(in super::super) store_id: [u8; 16],
    pub(in super::super) series: Vec<u32>,
    /// Each sealed segment with its positions, but the mark's.
    pub(in super::super) segments: Vec<(u64, (u64, u64))>,
    /// The mark's segment.
    pub(in super::super) mark: u64,
}

pub(in super::super) fn base(name: &str, kept: Kept) -> Base {
    base_with(name, kept, |_| {})
}

/// As [`base`], `set_up` run before the first reading.
pub(in super::super) fn base_with(name: &str, kept: Kept, set_up: impl FnOnce(&ChunkRig)) -> Base {
    let mut rig = ChunkRig::with_config(&format!("hole-{name}-{kept:?}"), 2, |c| {
        c.tree.enabled = false;
    });
    set_up(&rig);
    for k in 0..7 {
        rig.emit_and_seal(&[(0, k * 10, k as f64), (1, k * 10 + 1, 0.5)]);
        if k == 2 && kept == Kept::Compacted {
            assert!(rig.compact() > 0);
        }
    }
    rig.w.shutdown().unwrap();
    let mut b = Base {
        fs: rig.fs.snapshot(),
        clock: rig.clock.clone(),
        env: rig.config.env.clone(),
        dir: rig.dir.clone(),
        config: rig.config.clone(),
        store_id: rig.w.store_id,
        series: rig.ids.iter().map(|s| s.0).collect(),
        segments: Vec::new(),
        mark: 0,
    };
    b.env.fs = Arc::new(b.fs.clone());
    b.segments = b.sealed();
    b.mark = b.segments.pop().unwrap().0;
    assert!(b.segments.len() >= 5, "{:?}", b.segments);
    if matches!(kept, Kept::Listed | Kept::Compacted) {
        b.list(b.segments.len());
    }
    b
}

impl Base {
    /// The same store on files of its own.
    pub(in super::super) fn fork(&self) -> Base {
        let mut b = self.clone();
        b.fs = self.fs.snapshot();
        b.clock = ManualClock::new(crate::env::Clock::wall(&self.clock));
        b.env.fs = Arc::new(b.fs.clone());
        b.env.clock = Arc::new(b.clock.clone());
        b
    }

    pub(in super::super) fn path(&self, file_id: u64) -> PathBuf {
        crate::durable::release_executor::segment_path(&self.dir, 0, file_id)
    }

    pub(in super::super) fn id(&self, file_id: u64) -> SegmentIdentity {
        SegmentIdentity {
            store_id: self.store_id,
            file_id,
            generation: 0,
        }
    }

    /// The last sequence of the newest sealed segment, if it is whole.
    pub(super) fn newest_sealed_end(&self) -> Option<u64> {
        let of = |p: PathBuf| SegmentName::parse(p.file_name()?.to_str()?);
        let names = self.fs.paths().into_iter().filter_map(of);
        let f = names.filter(|n| n.sealed).map(|n| n.file_id).max()?;
        let bytes = self.fs.read(&self.path(f))?;
        let s = scan(&bytes, &self.id(f), ScanLimit::End).ok()?;
        Some(s.seal?.trailer.last_sequence)
    }

    pub(in super::super) fn sealed(&self) -> Vec<(u64, (u64, u64))> {
        let names = self.fs.paths().into_iter().filter_map(|p| {
            let n = SegmentName::parse(p.file_name()?.to_str()?)?;
            n.sealed.then_some(n.file_id)
        });
        names
            .map(|f| {
                let bytes = self.fs.read(&self.path(f)).unwrap();
                let s = scan(&bytes, &self.id(f), ScanLimit::End).unwrap();
                let t = s.seal.unwrap().trailer;
                (f, (t.first_sequence, t.last_sequence))
            })
            .collect()
    }

    /// Lists the lowest `n` sealed segments that no record lists, never the mark's.
    pub(in super::super) fn list(&self, n: usize) {
        let slot = self.slot();
        let mut d = slot.wait().unwrap();
        for &(f, (first, last)) in self.segments.iter().take(n) {
            let file =
                kvik_log::writer::describe_sealed(&self.fs, &self.dir.join(LOG_DIR), &self.id(f));
            let desc = FileDescription {
                kind: kind::LOG_SEGMENT,
                class: FileClass::None,
                generation: 0,
                file_id: f,
                range: Some(((0, first), (0, last))),
                hash: file.unwrap().sha256,
                inputs: Vec::new(),
            };
            let c = d.appender().catalogue();
            if c.file(desc.file_ref()).is_none() {
                d.append(Body::Sealed(vec![desc]), 10).unwrap();
            }
        }
    }

    /// Releases the lowest `n` segments without a copy, their files still there.
    pub(in super::super) fn release(&self, n: usize) {
        let slot = self.slot();
        let mut d = slot.wait().unwrap();
        let live = d.appender().catalogue().live().map(|e| &e.description);
        let of = |s: &&FileDescription| self.segments[..n].iter().any(|(f, _)| *f == s.file_id);
        let segments: Vec<_> = live
            .filter(|d| d.kind == kind::LOG_SEGMENT)
            .filter(of)
            .cloned()
            .collect();
        assert_eq!(segments.len(), n);
        let record = kvik_files::residence::Residence {
            segments,
            residence: kvik_files::residence::RELEASED_NO_COPY,
        };
        d.append(record.to_body(), 10).unwrap();
    }

    /// Records positions of segment `file_id` lost.
    pub(in super::super) fn lose(&self, file_id: u64, (first, last): (u64, u64)) {
        let lost = LostRange {
            identity: (0, first),
            first: (0, first),
            last: (0, last),
            file_id,
            offset: 0,
            length: 0,
            cause: kvik_log::manifest::LossCause::Corruption,
            boot_id: [0; 16],
            id_floor: 0,
            positions: None,
            time_before: None,
            time_after: None,
            extends: false,
            stamp: None,
        };
        let slot = self.slot();
        let mut d = slot.wait().unwrap();
        d.append(Body::LostRange(lost), 10).unwrap();
    }

    pub(in super::super) fn slot(&self) -> Arc<Slot> {
        let opening = match manifest::open(&self.fs, &self.dir, self.store_id) {
            Ok(o) => o,
            Err(e) => panic!("{e:?}"),
        };
        opening
            .start(
                Box::new(|| (0, u64::MAX)),
                Default::default(),
                kvik_log::published::Published::new(),
                Default::default(),
                Default::default(),
            )
            .slot
            .unwrap()
    }

    pub(in super::super) fn bytes(&self, file_id: u64) -> Option<Vec<u8>> {
        self.fs.read(&self.path(file_id))
    }

    pub(in super::super) fn zero(&self, file_id: u64) {
        let len = self.fs.read(&self.path(file_id)).unwrap().len();
        let body = vec![0; len.saturating_sub(HEADER_LEN)];
        self.fs.poke(&self.path(file_id), HEADER_LEN, &body);
    }

    pub(in super::super) fn cut(&self, file_id: u64, len: u64) {
        let f = self.fs.open(&self.path(file_id), OpenMode::ReadWrite);
        let f = f.unwrap();
        f.set_len(len).unwrap();
        f.sync_all().unwrap();
    }

    pub(in super::super) fn remove(&self, file_id: u64) -> Vec<u8> {
        let bytes = self.fs.read(&self.path(file_id)).unwrap();
        self.fs.remove_file(&self.path(file_id)).unwrap();
        self.fs.sync_dir(&self.dir.join(LOG_DIR)).unwrap();
        bytes
    }

    pub(in super::super) fn put(&self, file_id: u64, bytes: &[u8]) {
        let f = self.fs.open(&self.path(file_id), OpenMode::CreateNew);
        let f = f.unwrap();
        f.write_at(bytes, 0).unwrap();
        f.sync_all().unwrap();
        self.fs.sync_dir(&self.dir.join(LOG_DIR)).unwrap();
    }

    /// Opens the store's repair on these files, as a start of the process does.
    pub(in super::super) fn start(&self, attached: bool) -> Direct {
        let latch: Arc<Latch> = Arc::default();
        let gauge: Arc<crate::durable::backup::Gauge> = Arc::default();
        gauge
            .attached
            .store(attached, std::sync::atomic::Ordering::SeqCst);
        let slot = SlotSource::default();
        let _ = slot.0.set(self.slot());
        let segments = SlotSegments {
            slot: slot.clone(),
            attached: gauge.clone(),
            latch: latch.clone(),
            by: Recorder::default(),
            driver: Arc::new(RepairDriver::new(gauge)),
        };
        let way = Arc::new(Mutex::new(Some(BTreeSet::from([self.mark]))));
        let log = LogCell::default();
        let told = way.clone();
        let _ = log.set(Box::new(move || told.lock().unwrap().clone().map(Arc::new)));
        let parts = Parts {
            fs: Arc::new(self.fs.clone()),
            dir: self.dir.clone(),
            store_id: self.store_id,
            clock: Arc::new(self.clock.clone()),
            segments: Box::new(segments.clone()),
            latch: latch.clone(),
            check: None,
            rebuild: None,
        };
        let blocks: Arc<Blocks> = Arc::default();
        let records = SlotRecords {
            segments,
            log,
            blocks: blocks.clone(),
        };
        Direct {
            b: self.clone(),
            slot,
            latch,
            blocks,
            way,
            e: Examination::new(parts, records),
        }
    }

    pub(in super::super) fn sealed_names(&self) -> Vec<u64> {
        let of = |p: PathBuf| Some(SegmentName::parse(p.file_name()?.to_str()?)?.file_id);
        self.fs.paths().into_iter().filter_map(of).collect()
    }

    /// Every `0x23`, in order.
    pub(in super::super) fn records(&self) -> Vec<LostRange> {
        let image = read_image(
            &self.fs.read(&self.dir.join(MANIFEST)).unwrap(),
            &self.store_id,
        );
        let of = |b: &Body| match b {
            Body::LostRange(l) => Some(l.clone()),
            _ => None,
        };
        let image = image.unwrap();
        let bodies = image.records.iter().map(|p| &p.record.body);
        bodies.filter_map(of).collect()
    }

    pub(in super::super) fn quarantines(&self) -> usize {
        let image = read_image(
            &self.fs.read(&self.dir.join(MANIFEST)).unwrap(),
            &self.store_id,
        );
        let image = image.unwrap();
        let bodies = image.records.iter().map(|p| &p.record.body);
        bodies
            .filter(|b| kvik_files::quarantine::Quarantine::from_body(b).is_some())
            .count()
    }

    /// The positions recorded lost.
    pub(in super::super) fn lost(&self) -> Vec<(u64, u64)> {
        self.records()
            .iter()
            .map(|l| (l.first.1, l.last.1))
            .collect()
    }

    /// The positions that verified batches hold.
    pub(in super::super) fn held(&self) -> Ranges {
        let mut out = Vec::new();
        for f in self.sealed_names() {
            let Some(bytes) = self.fs.read(&self.path(f)) else {
                continue;
            };
            let id = self.id(f);
            let s = scan(&bytes, &id, ScanLimit::End).unwrap();
            let of = s.batches.iter().map(|b| &b.commit);
            out.extend(of.map(|c| (c.first_sequence, c.last_sequence)));
        }
        out
    }
}

/// A started store's examination and what its readers note.
pub(in super::super) struct Direct {
    pub(in super::super) b: Base,
    pub(in super::super) slot: SlotSource,
    pub(in super::super) latch: Arc<Latch>,
    pub(in super::super) blocks: Arc<Blocks>,
    pub(in super::super) way: Arc<Mutex<Option<BTreeSet<u64>>>>,
    pub(in super::super) e: Examination,
}

impl Direct {
    /// Reads the whole log as a start does: with a seed, by the scan below it.
    pub(in super::super) fn read(&self, seeded: bool) {
        if seeded {
            let through = LogPos {
                generation: 0,
                sequence: self.b.segments.last().unwrap().1.1,
            };
            let stop = AtomicBool::new(false);
            scan_below(&self.b.dir, &self.b.env, through, &self.latch, &stop).unwrap();
        } else {
            let first = log_reader(&self.b.dir, &self.b.env).unwrap();
            read_origin(first, &self.b.dir, &self.b.env, usize::MAX, &self.latch).unwrap();
        }
    }

    /// Reads every fact by a lookup that notes the hole it meets; whether it was complete.
    pub(in super::super) fn lookup(&self) -> bool {
        let mut r = log_reader(&self.b.dir, &self.b.env).unwrap();
        let of = |&series_id: &u32| Wanted {
            series_id,
            from: i64::MIN,
            to: i64::MAX,
        };
        let wanted: Vec<_> = self.b.series.iter().map(of).collect();
        let recorded = r.lost_ranges().to_vec();
        let lost = |f, a, z| crate::durable::loss::recorded_holds(&recorded, f, a, z);
        let l = r.lookup(&wanted, &lost).unwrap();
        if let Some(h) = l.hole {
            self.latch.note_hole(h.into());
        }
        l.complete.iter().all(|c| *c)
    }

    /// Steps until nothing is left to do at this instant.
    pub(in super::super) fn run(&mut self) {
        for _ in 0..10_000 {
            // Idle once is a turn put off; twice is no work.
            if self.e.next() == Next::Idle && self.e.next() == Next::Idle {
                return;
            }
            self.e.step();
        }
        panic!("no end");
    }

    pub(in super::super) fn wait(&mut self, secs: u64) {
        self.b.clock.advance(Duration::from_secs(secs));
        self.run();
    }

    pub(in super::super) fn quarantines(&self) -> usize {
        self.b.quarantines()
    }

    /// No position is lost, by the records and by what the process shows.
    pub(in super::super) fn assert_no_loss(&self) {
        assert_eq!(self.b.lost(), []);
        assert_eq!(self.latch.found(), []);
    }
}
