//! Two files of one run lost under one loss: their ranges meet, so the reports fold them (Q-12879, Q-12880).

use kvik_backup::DriverFuture;
use kvik_backup::fetch::FetchState;
use kvik_backup::repair::{DeepSource, Fetched, Looked};
use kvik_files::restore::RestoredFile;
use kvik_log::fs::FaultOp;

use super::*;

/// The bucket's answer for each file.
#[derive(Debug, Default)]
struct Each(Mutex<Vec<(FileRef, Option<Vec<u8>>)>>);

impl Each {
    fn answer(&self, f: &FileDescription, plain: Option<&[u8]>) {
        let mut v = self.0.lock().unwrap();
        v.retain(|(g, _)| *g != f.file_ref());
        v.push((f.file_ref(), plain.map(<[u8]>::to_vec)));
    }
}

impl DeepSource for Each {
    fn look_up<'a>(
        &'a self,
        file: &'a RestoredFile,
        state: &'a mut FetchState,
        now: Duration,
    ) -> DriverFuture<'a, Looked> {
        Box::pin(async move {
            match self.fetch(file, state, now).await {
                Fetched::Plain(_) => Looked::Present,
                _ => Looked::Unreachable {
                    reason: "no answer".into(),
                },
            }
        })
    }

    fn fetch<'a>(
        &'a self,
        file: &'a RestoredFile,
        _state: &'a mut FetchState,
        _now: Duration,
    ) -> DriverFuture<'a, Fetched> {
        let v = self.0.lock().unwrap();
        let found = v
            .iter()
            .find(|(g, _)| *g == file.description.file_ref())
            .and_then(|(_, p)| p.clone());
        Box::pin(async move {
            found.map_or(
                Fetched::Unreachable {
                    reason: "no answer".into(),
                },
                Fetched::Plain,
            )
        })
    }

    fn bad_download(&self, _state: &mut FetchState, _now: Duration, reason: String) -> Fetched {
        Fetched::Unreachable { reason }
    }
}

/// A released store whose lower two segments each hold a fact and its revision, and the current and revision files of
/// their run, with their clean bytes.
fn revised(name: &str) -> (Rig, [(FileDescription, Vec<u8>); 2]) {
    let (r, w, id) = sealed_store(name, 0);
    for k in 0..3u64 {
        emit(&w, id, 10 * k as i64, &format!("SEG-{k}"));
        emit(&w, id, 10 * k as i64, &format!("AGAIN-{k}"));
        r.clock.advance(SEAL + Duration::from_secs(1));
        emit(&w, id, 10 * k as i64 + 1, &format!("NEXT-{k}"));
        until("a segment sealed", || {
            r.clock.advance(Duration::from_millis(100));
            w.log().as_ref().unwrap().stats().sealed_segments > k
        });
    }
    let gone = compact_and_release(&r, &w, 2, true);
    emit(&w, id, 1_000, "ABOVE");
    let mut files = live_compacted(&w);
    w.shutdown().unwrap();
    drop(w);
    unlink(&r, &gone);
    let c = records(&r);
    files.retain(|f| c.layout(f.file_ref()).is_some_and(|l| l.fact_count > 0));
    let [a, b]: [FileDescription; 2] = files.try_into().expect("a current and a revision file");
    let meets = |x: &FileDescription, y: &FileDescription| x.range.unwrap().0 <= y.range.unwrap().1;
    assert!(meets(&a, &b) && meets(&b, &a), "{a:?} {b:?}");
    let with = |f: FileDescription| {
        let plain = r.fs.read(&n_path(&r, &f)).unwrap();
        let cv = CopyVerified {
            file: f.clone(),
            tier: Tier::Deep,
            copy: DeepCopy {
                restatement: 0,
                size: plain.len() as u64 + 40,
                sha256: [7; 32],
            },
        };
        appender(&r).append(cv.to_body(), 11).unwrap();
        (f, plain)
    };
    let files = [with(a), with(b)];
    (r, files)
}

/// Both files recorded lost before the bucket was attached, once the wait of a first attach that failed has passed
/// (Q-13024).
fn both_lost(r: &Rig, files: &[(FileDescription, Vec<u8>)]) -> (Arc<Writer>, Arc<Each>) {
    let source = Arc::new(Each::default());
    let w = Writer::open(&r.config).unwrap();
    for (f, _) in files {
        damage(r, f);
        w.latch
            .mark_damaged((f.generation, f.file_id), "a read failed".into());
    }
    let refused = |what: &str| {
        for (f, _) in files {
            let r = w.record_file_lost(call(f));
            let backup = matches!(r, Err(RecordLostError::Refused(LostRefusal::Backup)));
            assert!(backup, "{what}: {r:?}");
        }
    };
    refused("no attach tried");
    w.copy_shared().attach_tried(w.mono());
    refused("the wait begins");
    r.clock.advance(COPY_WAIT);
    for (f, _) in files {
        assert!(w.record_file_lost(call(f)).unwrap().report.recorded);
    }
    w.set_copy_source(source.clone(), COPY_WAIT);
    (w, source)
}

/// Steps until `f` is swapped in, the other file's bucket silent between.
fn swap_among(w: &Writer, f: &FileDescription) {
    let swapped = |s| matches!(s, CopyStep::Swapped { file, .. } if file == f.file_ref());
    assert!((0..10).any(|_| swapped(step(w))), "never swapped");
}

/// The one loss both files are reported as.
fn only(w: &Writer) -> LossReport {
    let mut v = w.losses();
    v.retain(|l| l.kind == LossKind::DataLost);
    assert_eq!(v.len(), 1, "{v:?}");
    v.remove(0)
}

#[test]
fn a_loss_of_two_files_closes_only_when_both_are_back() {
    let (r, files) = revised("back-two");
    let facts_whole = facts(&open_reader(&r)).unwrap();
    for (first, second) in [(0, 1), (1, 0)] {
        let run = on(&r, r.fs.snapshot());
        let (w, source) = both_lost(&run, &files);
        let whole = only(&w);
        let n: u64 = files
            .iter()
            .map(|(f, _)| positions(&records(&run), f))
            .sum();
        let (f, plain) = &files[first];
        if first == 0 {
            source.answer(f, Some(plain));
            swap_among(&w, f);
        } else {
            // The bucket tries the lower file first and this one has no back-off, so its swap is done by hand.
            let epoch = quarantine_epoch(&w, f).unwrap();
            run.fs.poke(&n_path(&run, f), 0, plain);
            let mut d = slot(&w).wait().unwrap();
            for b in back_records(f, epoch) {
                d.append(b, 20).unwrap();
            }
        }
        assert!(!records(&run).is_lost_file(f.file_ref()));
        assert_eq!(w.drive_repair(), 0);
        assert_eq!(
            records(&run).closings().count(),
            0,
            "one file is still lost"
        );
        assert!(has_data_lost(&w));
        assert!(matches!(
            only(&w).state,
            Some(LossState::AwaitingResend { .. })
        ));

        let (g, plain) = &files[second];
        source.answer(g, Some(plain));
        assert!(matches!(swap(&w), CopyStep::Swapped { file, .. } if file == g.file_ref()));
        let l = only(&w);
        assert_eq!(
            l.state,
            Some(LossState::Closed(Closed::Restored { positions: n })),
            "the count of both"
        );
        assert_eq!(
            (l.identity, l.first, l.last, l.absorbed.clone()),
            (whole.identity, whole.first, whole.last, whole.absorbed)
        );
        let c = records(&run);
        let ids = 1 + l.absorbed.len();
        assert_eq!(restored_closings(&c), vec![(Some(n), false); ids]);
        assert!(!has_data_lost(&w));
        assert_eq!(facts(&open_reader(&run)).unwrap(), facts_whole);
        w.shutdown().unwrap();
        drop(w);
        let w = Writer::open(&run.config).unwrap();
        assert_eq!(only(&w).state, l.state);
        assert_eq!(records(&run).closings().count(), ids);
        w.shutdown().unwrap();
    }
}

/// The first file's rows are served from its listing on, while the loss is still open (Q-12880).
#[test]
fn the_rows_of_the_first_file_back_are_served_while_the_other_is_still_lost() {
    let (r, files) = revised("back-first");
    let (w, source) = both_lost(&r, &files);
    let none = facts(&open_reader(&r)).unwrap();
    let (f, plain) = &files[0];
    source.answer(f, Some(plain));
    swap_among(&w, f);
    let some = facts(&open_reader(&r)).unwrap();
    assert!(some.len() > none.len(), "{some:?} {none:?}");
    w.acknowledge_losses(&[only(&w).identity]).unwrap();
    assert_eq!(only(&w).state, Some(LossState::Closed(Closed::Operator)));
    assert_eq!(facts(&open_reader(&r)).unwrap(), some, "still served");
    let (g, plain) = &files[1];
    source.answer(g, Some(plain));
    assert_eq!(step(&w), CopyStep::Idle, "Q-246");
    w.shutdown().unwrap();
}

/// Per file: a swap that waits for its next try keeps no other file from its own.
#[test]
fn one_file_in_back_off_does_not_hold_another() {
    let (r, files) = revised("back-off-apart");
    let (w, source) = both_lost(&r, &files);
    let [(f, _), (g, _)] = &files;
    for (f, plain) in &files {
        source.answer(f, Some(plain));
    }
    let name = n_path(&r, f);
    let name = name.file_name().unwrap().to_str().unwrap();
    for _ in 0..100 {
        let other = std::io::ErrorKind::Other;
        r.fs.fail_nth(FaultOp::Rename, name, 0, other);
    }
    swap_among(&w, g);
    let c = records(&r);
    assert!(c.is_lost_file(f.file_ref()) && !c.is_lost_file(g.file_ref()));
    w.shutdown().unwrap();
}

/// A live file that is damaged and a lost one are repaired in one run, each under its own records.
#[test]
fn a_live_and_a_lost_candidate_are_both_repaired_in_one_run() {
    let (r, files) = revised("back-live-and-lost");
    let whole = facts(&open_reader(&r)).unwrap();
    for (lost, live) in [(0, 1), (1, 0)] {
        let run = on(&r, r.fs.snapshot());
        let (w, source) = both_lost(&run, &files[lost..=lost]);
        let (g, _) = &files[live];
        damage(&run, g);
        w.latch
            .mark_damaged((g.generation, g.file_id), "a read failed".into());
        for (f, plain) in &files {
            source.answer(f, Some(plain));
        }
        let mut swapped: Vec<FileRef> = (0..8)
            .filter_map(|_| match step(&w) {
                CopyStep::Swapped { file, .. } => Some(file),
                _ => None,
            })
            .collect();
        swapped.sort();
        let mut want: Vec<FileRef> = files.iter().map(|(f, _)| f.file_ref()).collect();
        want.sort();
        assert_eq!(swapped, want);
        let c = records(&run);
        assert!(
            files
                .iter()
                .all(|(f, _)| c.file(f.file_ref()).unwrap().is_live())
        );
        assert_eq!(restored_closings(&c).len(), 1, "one loss was recorded");
        assert_eq!(facts(&open_reader(&run)).unwrap(), whole);
        w.shutdown().unwrap();
    }
}

/// With two copies kept a step swaps one, whose records and names are all it makes under the job's lock and the
/// slot; the slot is free while a copy is written.
#[test]
fn a_seal_waits_for_at_most_one_swaps_local_calls() {
    let (r, files) = revised("back-one-swap");
    let (w, source) = both_lost(&r, &files);
    for (f, plain) in &files {
        source.answer(f, Some(plain));
    }
    let (s, written) = (slot(&w), Arc::new(Mutex::new(0)));
    let (held, n) = (s.clone(), written.clone());
    r.fs.set_sync_hook(Some(Arc::new(move |p: &Path| {
        if p.to_string_lossy().ends_with(".copy.tmp") {
            assert!(held.drive().is_ok(), "the slot is held");
            *n.lock().unwrap() += 1;
        }
    })));
    for (f, _) in &files {
        let name = n_path(&r, f);
        let name = name.file_name().unwrap().to_str().unwrap().to_owned();
        let other = std::io::ErrorKind::Other;
        r.fs.fail_nth(FaultOp::Rename, &name, 0, other);
    }
    for _ in &files {
        assert!(matches!(step(&w), CopyStep::Fetched { .. }));
        assert!(matches!(step(&w), CopyStep::Waiting { .. }));
    }
    assert!(*written.lock().unwrap() >= 2);
    r.fs.set_sync_hook(None);
    r.clock.advance(Duration::from_secs(1));
    // A swap reads no byte of a compacted file.
    r.fs.fail_reads(Some(".kvc"));
    for left in [1, 0] {
        r.fs.clear_ops();
        assert!(matches!(step(&w), CopyStep::Swapped { .. }));
        let mut ops = r.fs.ops();
        ops.retain(|o| o.path.starts_with(r.dir.join(DATA_DIR)));
        let renames = ops.iter().filter(|o| o.op == FaultOp::Rename);
        assert_eq!(renames.count(), 1, "{ops:#?}");
        let bytes = |o: &&kvik_log::fs::MemOp| matches!(o.op, FaultOp::Write | FaultOp::Sync);
        assert_eq!(ops.iter().filter(bytes).count(), 0, "{ops:#?}");
        let c = records(&r);
        let lost = files.iter().filter(|(f, _)| c.is_lost_file(f.file_ref()));
        assert_eq!(lost.count(), left);
    }
    r.fs.fail_reads(None);
    w.shutdown().unwrap();
}
