//! `RestoreLimitNear` (Q-13746): a backup near the size past which no restore of this version takes it.

use kvik_files::restore::record_bytes;

use super::*;

fn near(s: &Store) -> Option<(u64, u64)> {
    let reasons = match s.health() {
        crate::Health::Degraded { reasons } | crate::Health::ReadOnly { reasons, .. } => reasons,
        _ => return None,
    };
    reasons.into_iter().find_map(|r| match r {
        Reason::RestoreLimitNear { bytes, limit } => Some((bytes, limit)),
        _ => None,
    })
}

fn limit(s: &Store, bytes: u64) {
    lock(&w(s).backup.tuning).restore_limit = bytes;
}

#[test]
fn a_backup_near_the_restore_limit_is_said_in_health_before_a_restore_fails() {
    let r = Rig::new();
    let s = open(&r);
    ingest(&r, &s, 4, 2);
    limit(&s, 1);
    assert_eq!(near(&s), None, "no backup is attached");
    let sink = Arc::new(MemSink::new());
    attach(&s, sink.clone()).unwrap();
    wait_idle(&s);
    let bytes = record_bytes(&catalogue(&s));
    until("the size was never published", || {
        near(&s) == Some((bytes, 1))
    });

    // Three quarters of 4 n is 3 n.
    let n = bytes / 3 + 1;
    limit(&s, 4 * n);
    assert!(bytes < 3 * n);
    assert_eq!(near(&s), None, "just below three quarters");
    assert!(matches!(s.health(), crate::Health::Ok));
    let n = bytes / 3;
    limit(&s, 4 * n);
    assert_eq!(near(&s), Some((bytes, 4 * n)), "from three quarters on");
    assert!(s.health().needs_attention());
    let text = Reason::RestoreLimitNear {
        bytes,
        limit: 4 * n,
    }
    .to_string();
    assert!(
        text.contains("too large to restore") && text.contains(&format!("over {} bytes", 4 * n)),
        "{text}"
    );

    // Said while a restore still works: what it writes is no longer than the size given, and that is in the limit.
    let restored = r.restore("restored", sink.clone());
    assert!(restored.is_ok(), "{restored:?}");
    let written = r.fs.read(&Path::new("restored").join(kvik_files::MANIFEST));
    assert!(written.unwrap().len() as u64 <= bytes && bytes < 4 * n);
    shut(s);
}

/// Beside the stall, not in place of it, and counted while the bucket never answers.
#[test]
fn a_stalled_backup_near_the_restore_limit_gives_both_reasons() {
    let r = Rig::new();
    let s = open(&r);
    let sink = Arc::new(MemSink::new());
    attach(&s, sink.clone()).unwrap();
    wait_idle(&s);
    sink.kill_at(Some(sink.ops()));
    limit(&s, 400);
    ingest(&r, &s, 4, 2);
    until("uploads never failed", || {
        let shared = w(&s).backup.shared().unwrap();
        let failing = lock(&shared).progress.failing_since.is_some();
        failing && near(&s).is_some()
    });
    r.clock.advance(Duration::from_secs(3_600));
    assert!(matches!(
        backup_reason(&s),
        Some(Reason::BackupStalled { .. })
    ));
    assert!(near(&s).is_some_and(|(bytes, limit)| bytes >= 300 && limit == 400));
    shut(s);
}
