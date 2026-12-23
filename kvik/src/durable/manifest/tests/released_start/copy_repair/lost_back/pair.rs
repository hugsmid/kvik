//! Two files of one run lost under one loss: their ranges meet, so the reports fold them (Q-12879, Q-12880).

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

/// Both files recorded lost before the bucket was attached.
fn both_lost(r: &Rig, files: &[(FileDescription, Vec<u8>)]) -> (Arc<Writer>, Arc<Each>) {
    let source = Arc::new(Each::default());
    let w = Writer::open(&r.config).unwrap();
    for (f, _) in files {
        damage(r, f);
        w.latch
            .mark_damaged((f.generation, f.file_id), "a read failed".into());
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
