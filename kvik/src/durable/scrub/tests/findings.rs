//! Pending findings and unreadable files: what survives a restart and what ends each (Q-10385, Q-10386).

use super::*;

#[test]
fn an_unreadable_file_is_retried_with_doubling_waits_and_never_marked() {
    let mut r = Rig::new("unreadable");
    r.add(seg(3), 5_000);
    r.add(compacted(9), 5_000);
    r.fs.fail_reads(Some("scrub-unit/unreadable/"));
    let mut s = r.scrub();
    r.run(&mut s, 100);
    r.clock.advance(DAY / 2);
    r.run(&mut s, 100);
    assert_eq!(r.stored().unwrap().next, Key::END, "the pass moves on");
    let mut waits = Vec::new();
    for _ in 0..8 {
        let st = r.handle.stats(r.clock.wall());
        assert_eq!((st.unreadable, st.findings, st.files_checked), (2, 0, 0));
        waits.push(lock(&r.handle.0).unreadable[&seg(3)].wait.as_secs());
        let named = r
            .handle
            .reasons()
            .contains(&Reason::SegmentUnreadable { file_id: 3 });
        assert_eq!(
            named,
            *waits.last().unwrap() == 600,
            "health names the segment at the cap"
        );
        r.clock.advance(RETRY_MAX);
        r.run(&mut s, 100);
    }
    assert_eq!(
        waits,
        [20, 40, 80, 160, 320, 600, 600, 600],
        "10 s after the first failure, doubling"
    );
    assert!(r.latch.damaged().is_empty());
    assert!(
        !r.handle
            .reasons()
            .contains(&Reason::SegmentUnreadable { file_id: 9 }),
        "a compacted file is counted"
    );
    r.fs.fail_reads(None);
    r.clock.advance(RETRY_MAX);
    r.run(&mut s, 100);
    let st = r.handle.stats(r.clock.wall());
    assert_eq!((st.unreadable, st.files_checked), (0, 2));
    assert!(r.handle.reasons().is_empty());
}

#[test]
fn a_retired_unreadable_segment_leaves_health() {
    let mut r = Rig::new("unreadable-retired");
    r.add(seg(3), 5_000);
    r.fs.fail_reads(Some("scrub-unit/unreadable-retired/"));
    let mut s = r.scrub();
    for _ in 0..8 {
        r.run(&mut s, 100);
        r.clock.advance(RETRY_MAX);
    }
    assert_eq!(
        r.handle.reasons(),
        vec![Reason::SegmentUnreadable { file_id: 3 }]
    );
    r.cat.0.lock().unwrap().live.remove(&seg(3));
    r.run(&mut s, 100);
    assert!(r.handle.reasons().is_empty());
    assert_eq!(r.handle.stats(r.clock.wall()).unreadable, 0);
}

#[test]
fn a_finding_made_while_read_only_is_made_again_after_a_restart() {
    let mut r = Rig::new("read-only");
    r.add(seg(1), 2_000);
    r.add(compacted(2), 2_000);
    r.add(compacted(3), 2_000);
    r.damage(compacted(2));
    let mut s = r.scrub();
    r.run(&mut s, 100);
    r.clock.advance(DAY * 9 / 10);
    r.run(&mut s, 100);
    assert_eq!(r.latch.damaged().len(), 1);
    let st = r.stored().unwrap();
    assert_eq!(
        st.pending,
        vec![compacted(2)],
        "the finding is pending in the synced state"
    );
    assert_eq!(st.next, Key::END, "so the cursor passes it");
    drop(s);
    r.latch = Arc::new(Latch::default());
    let mut s = r.scrub();
    r.run(&mut s, 100);
    assert_eq!(
        r.latch.damaged().len(),
        1,
        "read again first after the restart and found again"
    );
    assert_eq!(
        r.read_count(compacted(2)),
        3,
        "two reads in the pass, one at the restart: one mismatch suffices"
    );
    assert_eq!(r.read_count(seg(1)), 1, "nothing else is read again");
}

#[test]
fn a_finding_leaves_the_synced_state_only_by_a_record_a_retirement_or_a_clean_read() {
    let mut r = Rig::new("pending");
    for i in 1..=4 {
        r.add(compacted(i), 1_000);
        r.damage(compacted(i));
    }
    let mut s = r.scrub();
    r.run(&mut s, 200);
    r.clock.advance(DAY - Duration::from_secs(1));
    r.run(&mut s, 200);
    let all: Vec<Key> = (1..=4).map(compacted).collect();
    assert_eq!(r.stored().unwrap().pending, all);
    for _ in 0..2 {
        drop(s);
        s = r.scrub();
        r.run(&mut s, 200);
        assert_eq!(
            r.stored().unwrap().pending,
            all,
            "restarts keep every pending finding"
        );
    }
    r.cat.0.lock().unwrap().quarantined.push(compacted(1));
    r.cat.0.lock().unwrap().live.remove(&compacted(2));
    r.repair(compacted(3));
    r.handle.suspect(kind::COMPACTED, 3);
    r.run(&mut s, 200);
    assert_eq!(r.stored().unwrap().pending, vec![compacted(4)]);
}

#[test]
fn a_full_pending_list_pins_the_cursor() {
    let mut r = Rig::new("pending-full");
    let n = state::PENDING_CAP as u64 + 2;
    for i in 1..=n {
        r.add(compacted(i), 100);
        r.damage(compacted(i));
    }
    let mut s = r.scrub();
    r.run(&mut s, 2_000);
    r.clock.advance(DAY - Duration::from_secs(1));
    r.run(&mut s, 2_000);
    let st = r.stored().unwrap();
    assert_eq!(st.pending.len(), state::PENDING_CAP);
    assert_eq!(
        st.next,
        compacted(state::PENDING_CAP as u64 + 1),
        "the first finding past the cap holds it"
    );
    assert_eq!(
        r.latch.damaged().len() as u64,
        n,
        "every finding is marked in memory"
    );
}

#[test]
fn the_state_synced_for_the_last_file_past_the_cap_holds_it() {
    let mut r = Rig::new("pending-cap-last");
    let n = state::PENDING_CAP as u64 + 1;
    for i in 1..=n {
        r.add(compacted(i), 100);
        r.damage(compacted(i));
    }
    let mut s = r.scrub();
    r.run(&mut s, 2_000);
    r.clock.advance(DAY - Duration::from_secs(1));
    r.run(&mut s, 2_000);
    let st = r.stored().unwrap();
    assert_eq!(st.pending.len(), state::PENDING_CAP);
    assert_eq!(
        st.next,
        compacted(n),
        "the last file past the cap holds the cursor"
    );
}

#[test]
fn a_quarantine_record_clears_an_unreadable_segment_before_its_retry() {
    let mut r = Rig::new("unreadable-quarantined");
    r.add(seg(1), 100);
    r.add(seg(3), 5_000);
    let name = r
        .path(seg(3))
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    r.fs.fail_reads(Some(&name));
    let mut s = r.scrub();
    for _ in 0..16 {
        r.run(&mut s, 100);
        r.clock.advance(RETRY_MAX);
        r.run(&mut s, 100);
    }
    assert_eq!(
        r.handle.reasons(),
        vec![Reason::SegmentUnreadable { file_id: 3 }]
    );
    r.cat.0.lock().unwrap().quarantined.push(seg(3));
    r.handle.suspect(kind::LOG_SEGMENT, 1);
    r.run(&mut s, 100);
    assert!(
        r.handle.reasons().is_empty(),
        "cleared at the next record, before a retry is due"
    );
    assert_eq!(r.handle.stats(r.clock.wall()).unreadable, 0);
}

#[test]
fn a_pending_finding_on_a_file_live_under_another_hash_is_dropped_and_read_again_at_the_next_pass()
{
    let mut r = Rig::new("pending-restated");
    for i in 1..=3 {
        r.add(seg(i), 1_000);
        r.damage(seg(i));
    }
    let mut s = r.scrub();
    r.run(&mut s, 200);
    r.clock.advance(DAY - Duration::from_secs(1));
    r.run(&mut s, 200);
    assert_eq!(r.stored().unwrap().pending, vec![seg(1), seg(2), seg(3)]);
    // A rebuild in place restates segment 2: the catalogue now describes the bytes under its name (Q-10754).
    let now = sha(&r.fs.read(&r.path(seg(2))).unwrap());
    r.cat.0.lock().unwrap().live.insert(seg(2), now);
    r.repair(seg(3));
    r.handle.suspect(kind::LOG_SEGMENT, 3);
    r.run(&mut s, 200);
    assert_eq!(r.stored().unwrap().pending, vec![seg(1)]);
    // The next pass reads it under its new hash: clean, no finding.
    r.clock.advance(DAY);
    r.run(&mut s, 400);
    assert_eq!(r.stored().unwrap().pending, vec![seg(1)]);
}
