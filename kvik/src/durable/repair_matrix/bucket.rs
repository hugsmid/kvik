//! The backup of a case: a bucket in memory, and the upload driver, the check of the bucket and the source of copies
//! stepped by hand over the open store. No thread of [`attach`](crate::durable::backup::attach) runs (Q-13126).

use std::ops::Range;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use kvik_backup::LocalStore;
use kvik_backup::check::{BucketCheck, CheckConfig, CheckStep};
use kvik_backup::fake::{MemSink, TestEnvelope, block_on};
use kvik_backup::fetch::Judge;
use kvik_backup::keys::Keys;
use kvik_backup::port::ManifestPort;
use kvik_backup::repair::SinkSource;
use kvik_backup::upload::{BackupDriver, Step as Upload, UploadConfig, UploadError, Uploader};
use kvik_sink_api::{BackupSink, ListPage, SinkError, SinkFuture, Stored, VerifyError};

use super::seen::role;
use super::*;
use crate::durable::backup::port::StorePort;
use crate::durable::release_executor::segment_path;
use crate::durable::repair_copy::COPY_WAIT;

/// The objects of a bucket by key.
pub(super) type Objects = BTreeMap<String, Vec<u8>>;

/// The least there is: a try is due again as soon as the clock moves.
const RETRY: Duration = TICK;

#[derive(Default)]
pub(super) struct Bucket {
    mem: MemSink,
    away: AtomicBool,
    /// The keys looked up since the last [`Bucket::looked_up`].
    stats: Mutex<Vec<String>>,
    /// The bytes of each object taken out by [`Bucket::lose`].
    lost: Mutex<Objects>,
}

impl Bucket {
    pub(super) fn holding(objects: &Objects) -> Self {
        let b = Self::default();
        for (key, bytes) in objects {
            b.mem.set(key, bytes);
        }
        b
    }

    pub(super) fn objects(&self) -> Objects {
        self.mem.objects()
    }

    pub(super) fn holds(&self, key: &str) -> bool {
        block_on(self.mem.stat(key)).unwrap().is_some()
    }

    pub(super) fn set_away(&self, on: bool) {
        self.away.store(on, Ordering::SeqCst);
    }

    pub(super) fn is_away(&self) -> bool {
        self.away.load(Ordering::SeqCst)
    }

    pub(super) fn lose(&self, key: &str) {
        let bytes = block_on(self.mem.get(key, None)).unwrap();
        self.mem.remove(key);
        lock(&self.lost).insert(key.into(), bytes);
    }

    pub(super) fn find(&self, key: &str) {
        let bytes = lock(&self.lost).remove(key).unwrap();
        self.mem.set(key, &bytes);
    }

    pub(super) fn looked_up(&self) -> Vec<String> {
        std::mem::take(&mut lock(&self.stats))
    }

    fn answer<'a, T: Send + 'a>(&self, f: impl FnOnce() -> SinkFuture<'a, T>) -> SinkFuture<'a, T> {
        if !self.is_away() {
            return f();
        }
        let reason = "the bucket is away".to_string();
        Box::pin(async move { Err(SinkError::Transient { reason }) })
    }
}

impl BackupSink for Bucket {
    fn put<'a>(&'a self, key: &'a str, bytes: Arc<[u8]>, sha: [u8; 32]) -> SinkFuture<'a, Stored> {
        self.answer(|| self.mem.put(key, bytes, sha))
    }
    fn stat<'a>(&'a self, key: &'a str) -> SinkFuture<'a, Option<Stored>> {
        lock(&self.stats).push(key.into());
        self.answer(|| self.mem.stat(key))
    }
    fn get<'a>(&'a self, key: &'a str, r: Option<Range<u64>>) -> SinkFuture<'a, Vec<u8>> {
        self.answer(|| self.mem.get(key, r))
    }
    fn list<'a>(&'a self, prefix: &'a str, after: Option<&'a str>) -> SinkFuture<'a, ListPage> {
        self.answer(|| self.mem.list(prefix, after))
    }
}

/// The parts of one open store's backup.
pub(super) struct Copies {
    pub(super) bucket: Arc<Bucket>,
    uploader: Box<dyn BackupDriver>,
    check: BucketCheck<Arc<Bucket>, TestEnvelope>,
    port: StorePort,
    keys: Keys,
    /// The role of the file whose copy the next step swaps in.
    pub(super) fetched: Option<usize>,
}

impl Copies {
    pub(super) fn new(w: &Arc<Writer>, bucket: Arc<Bucket>) -> Self {
        let m = w.manifest.as_ref().unwrap();
        let slot = m.slot.clone().unwrap();
        let port = || StorePort::new(slot.clone(), w, m.rebuilds.clone());
        let local = || LocalStore {
            fs: w.env.fs.clone(),
            dir: w.dir.clone(),
        };
        let (envelope, keys) = (TestEnvelope::new([7; 32]), Keys::new(w.store_id));
        let limits = UploadConfig {
            max_object: 5 << 30,
            retry_first: RETRY,
            retry_max: RETRY,
        };
        let uploader = Uploader::new(
            bucket.clone(),
            envelope.clone(),
            keys.clone(),
            local(),
            port(),
            limits,
        );
        let schedule = CheckConfig {
            judge: judge(w),
            period: MIN,
            sample: false,
        };
        let check = BucketCheck::new(bucket.clone(), envelope, keys.clone(), local(), schedule);
        Self {
            bucket,
            uploader: Box::new(uploader),
            check,
            port: port(),
            keys,
            fetched: None,
        }
    }

    /// What an attach sets on the store, and on the chunk job of `tasks`.
    pub(super) fn attach(&self, w: &Writer, tasks: &mut Tasks) {
        w.backup.gauge.attached.store(true, Ordering::SeqCst);
        self.refresh(w);
        let envelope = TestEnvelope::new([7; 32]);
        let source = SinkSource::new(self.bucket.clone(), envelope, w.store_id, judge(w));
        w.copy_shared().attach_tried(w.mono());
        w.copy_shared().attach_passed(Some(w.mono()));
        w.set_copy_source(Arc::new(source), COPY_WAIT);
        tasks.job.copy = w.copy_shared().clone();
    }

    /// Brings the answers up to the manifest and to what this run judged, as the store's backup thread does.
    pub(super) fn refresh(&self, w: &Writer) {
        let judged = w.copy_shared().no_copies();
        let judged = judged.into_iter().chain(self.check.no_copies());
        w.backup
            .gauge
            .answers
            .refresh(&self.port.snapshot(), judged);
    }

    pub(super) fn key(&self, f: FileRef) -> String {
        let c = self.port.snapshot();
        self.keys.file(&c.file(f).unwrap().description, 0)
    }

    /// Uploads until nothing is queued, the bucket is away, or the file returned stops the queue: it fails its hash,
    /// or its object is gone before the record of its copy was uploaded (Q-10414).
    pub(super) fn upload(&mut self, w: &Writer) -> Option<FileRef> {
        for _ in 0..1_000 {
            match block_on(self.uploader.step(w.mono())) {
                Upload::Progress => {}
                Upload::Idle => return None,
                Upload::Failed(UploadError::LocalHash { file }) => return Some(file),
                Upload::Failed(UploadError::Verify(VerifyError::Reported {
                    key,
                    reported: None,
                    ..
                })) => {
                    assert!(!self.bucket.holds(&key));
                    let c = self.port.snapshot();
                    let mut files = c.files().map(|e| e.description.file_ref());
                    return Some(files.find(|f| self.key(*f) == key).unwrap());
                }
                Upload::Retry { .. } if self.bucket.is_away() => return None,
                s => panic!("{s:?}"),
            }
        }
        panic!("the uploads never end");
    }

    /// Checks the bucket until nothing more is due; returns the files judged lost, those that answer
    /// again, and whether its pass ended.
    pub(super) fn check(&mut self, w: &Writer) -> (Vec<FileRef>, Vec<FileRef>, bool) {
        let (fs, dir) = (w.env.fs.clone(), w.dir.clone());
        let c = self.port.snapshot();
        let local = move |f: FileRef| {
            let generation = c.file(f).unwrap().description.generation;
            let path = if f.kind == kind::COMPACTED {
                final_path(&dir, generation, f.file_id)
            } else {
                segment_path(&dir, generation, f.file_id)
            };
            fs.open(&path, kvik_log::fs::OpenMode::Read).is_ok()
        };
        let (mut judged, mut found) = (Vec::new(), Vec::new());
        for _ in 0..1_000 {
            let wall = w.env.clock.wall().0;
            let step = self.check.step(&mut self.port, w.mono(), wall, &local);
            match block_on(step) {
                CheckStep::Listed | CheckStep::LookedUp => {}
                CheckStep::Judged { file, .. } => judged.push(file),
                CheckStep::Found { file } => found.push(file),
                CheckStep::Idle { .. } => return (judged, found, true),
                CheckStep::Retry { .. } => return (judged, found, false),
                s => panic!("{s:?}"),
            }
        }
        panic!("the check never ends");
    }
}

fn judge(w: &Writer) -> Judge {
    Judge {
        lost_tries: w.repair.lost_tries,
        lost_over: w.repair.lost_over,
        retry_first: RETRY,
        retry_max: RETRY,
    }
}

impl Pair {
    pub(super) fn file_ref(&self, role: usize) -> FileRef {
        FileRef {
            kind: kind::COMPACTED,
            file_id: self.file(role).file_id,
        }
    }

    fn copies(&self) -> &Copies {
        self.copies.as_ref().unwrap()
    }

    /// The epoch of the manifest's last record.
    pub(super) fn epoch(&self) -> u64 {
        self.catalogue().last_epoch()
    }

    pub(super) fn catalogue(&self) -> kvik_files::catalogue::Catalogue {
        crate::durable::acks::catalogue(&self.fs, Path::new(DIR), &self.w.store_id).unwrap()
    }

    /// Whether the bucket answers no call.
    pub(super) fn away(&mut self, on: bool) {
        self.copies().bucket.set_away(on);
        self.twin.model.disk.bucket.reachable = !on;
        self.compare();
    }

    pub(super) fn lose_object(&mut self, role: usize) {
        let key = self.copies().key(self.file_ref(role));
        self.copies().bucket.lose(&key);
        self.twin.lose(self.file(role).twin);
        self.compare();
    }

    pub(super) fn find_object(&mut self, role: usize) {
        let key = self.copies().key(self.file_ref(role));
        self.copies().bucket.find(&key);
        let twin = self.file(role).twin;
        self.twin.find(twin);
        self.compare();
    }

    /// Uploads what is queued; returns the roles whose copy was judged lost and is there again.
    pub(super) fn uploads(&mut self) -> Vec<usize> {
        let stopped = self.copies.as_mut().unwrap().upload(&self.w);
        let by = stopped.map(|f| role(&self.twin, f.file_id));
        assert!(by.is_none_or(|r| self.damaged.contains(&r) || !self.held(r)));
        self.twin.model.upload();
        let mut held: Vec<usize> = (0..self.twin.files.len())
            .filter(|r| self.live(*r) && self.held(*r))
            .filter(|r| self.twin.judged.contains(&self.file(*r).twin))
            .collect();
        if stopped.is_some() || self.copies().bucket.is_away() {
            held.clear();
        }
        for r in &held {
            self.twin.answers_again(self.file(*r).twin);
        }
        self.compare();
        held
    }

    /// Whether the store refuses to record `role`'s file lost because its copy may come; the twin is not told.
    pub(super) fn refuses_a_copied_file(&self, role: usize) -> bool {
        use crate::lost::{LostRefusal::Backup, LostRefusal::ReadsClean, RecordLostError::Refused};
        let call = self.call(role);
        if self.copies.is_none() || self.w.lost_check(call.file, false) != Err(Backup) {
            return false;
        }
        let at = self.epoch();
        let refused = self.w.record_file_lost(call);
        // A file not known damaged is read first.
        match refused {
            Err(Refused(Backup)) => {}
            Err(Refused(ReadsClean { cleared: false })) if !self.damaged.contains(&role) => {}
            r => panic!("{r:?}"),
        }
        assert_eq!(self.epoch(), at, "a refused call wrote a record");
        self.compare();
        true
    }

    /// Whether the bucket holds the object of `role`'s file.
    pub(super) fn held(&self, role: usize) -> bool {
        let c = self.copies();
        c.bucket.holds(&c.key(self.file_ref(role)))
    }

    pub(super) fn live(&self, role: usize) -> bool {
        let twin = self.file(role).twin;
        let lost = self.twin.model.disk.lost_files();
        !lost.iter().any(|(f, ..)| *f == twin)
    }

    /// One look of the check at every object that is due; returns the roles judged lost.
    pub(super) fn bucket_check(&mut self) -> Vec<usize> {
        self.copies().bucket.looked_up();
        let (judged, found, ended) = self.copies.as_mut().unwrap().check(&self.w);
        let role_of = |f: &FileRef| role(&self.twin, f.file_id);
        let judged: Vec<usize> = judged.iter().map(role_of).collect();
        let found: Vec<usize> = found.iter().map(role_of).collect();
        let bucket = self.copies().bucket.clone();
        let looked_up = bucket.looked_up();
        let (mut twins, mut again) = (Vec::new(), Vec::new());
        for r in (0..self.twin.files.len()).filter(|_| !bucket.is_away()) {
            let key = self.copies().key(self.file_ref(r));
            let twin = self.file(r).twin;
            for _ in looked_up.iter().filter(|k| **k == key) {
                if bucket.holds(&key) {
                    if self.twin.judged.contains(&twin) {
                        again.push(r);
                    }
                    self.twin.looked_up_present(twin);
                } else if self.twin.looked_up_absent(twin) {
                    twins.push(r);
                }
            }
        }
        let sides = "the store on the left, the model on the right";
        assert_eq!(judged, twins, "judged lost: {sides}");
        assert_eq!(found, again, "judged lost and there again: {sides}");
        for r in found {
            self.twin.answers_again(self.file(r).twin);
        }
        if ended {
            self.twin.pass_ended();
        }
        self.compare();
        judged
    }

    /// One step of the repair from a copy.
    pub(super) fn copy_step(&mut self) -> CopyStep {
        let step = self.copy_step_alone();
        self.compare();
        step
    }

    /// The one place that drives the copy; the twin is not told.
    pub(super) fn copy_step_on_the_store(&self) -> CopyStep {
        block_on(self.w.repair_step())
    }

    /// The twin follows the step, and nothing is compared.
    fn copy_step_alone(&mut self) -> CopyStep {
        let step = self.copy_step_on_the_store();
        self.copies.as_mut().unwrap().fetched = None;
        let (file, answered) = match &step {
            CopyStep::Idle => return step,
            CopyStep::Waiting { file, .. } => (*file, !self.copies().bucket.is_away()),
            CopyStep::Fetched { file }
            | CopyStep::Swapped { file, .. }
            | CopyStep::NoCopy { file }
            | CopyStep::Refused { file, .. } => (*file, true),
        };
        let role = role(&self.twin, file.file_id);
        let twin = self.file(role).twin;
        // The first phase writes the finding when nothing has.
        self.found_in_twin(role);
        match step {
            CopyStep::Swapped { .. } => {
                assert!(self.twin.restore(twin), "the model swaps nothing");
                self.damaged.remove(&role);
            }
            CopyStep::NoCopy { .. } => {
                self.twin.no_copy(twin);
            }
            CopyStep::Fetched { .. } => {
                assert!(self.held(role), "a copy the bucket does not hold");
                self.copies.as_mut().unwrap().fetched = Some(role);
                self.twin.tried(twin, answered);
            }
            _ => self.twin.tried(twin, answered),
        }
        step
    }

    /// Swaps the copy of `role`'s lost file in and stops the store before the closing record of its loss, so that the
    /// next turn finds the loss restored and open. Not to be compared before that turn: the model closes it at once.
    pub(super) fn swap_held_open(&mut self, role: usize) {
        let file = self.file_ref(role);
        assert_eq!(self.copy_step(), CopyStep::Fetched { file });
        self.hold_open(role);
    }

    /// The second step of [`Self::swap_held_open`].
    pub(super) fn hold_open(&mut self, role: usize) {
        let file = self.file_ref(role);
        let (syncs, fault) = (Arc::new(Mutex::new(0)), self.w.own_fault.clone());
        let manifest = Path::new(DIR).join(kvik_files::MANIFEST);
        let hook = move |p: &Path| {
            if p != manifest {
                return;
            }
            let mut n = lock(&syncs);
            *n += 1;
            // The record that lists the file again, then the one that clears its finding.
            if *n == 2 {
                *lock(&fault) = Some(disk_gone());
            }
        };
        self.fs.set_sync_hook(Some(Arc::new(hook)));
        let step = self.copy_step_alone();
        self.fs.set_sync_hook(None);
        assert!(matches!(step, CopyStep::Swapped { file: f, .. } if f == file));
        assert!(lock(&self.w.own_fault).take().is_some());
        self.copies().refresh(&self.w);
    }
}
