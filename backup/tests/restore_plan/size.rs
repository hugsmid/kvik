//! What the upload driver reports as the size of a restore (Q-13746), against the record a restore writes.

use kvik_files::restore::{MarkerFallback, PART_BODY_MAX, RestoreFindings, record_bytes};
use kvik_log::header::HEADER_LEN;

use super::*;

/// The length of the manifest a restore of `p` writes, with both findings.
fn written(p: &RestorePlan) -> u64 {
    let mut bodies = p.record.to_bodies(PART_BODY_MAX);
    RestoreFindings {
        unnamed: 1,
        marker_fallback: Some(MarkerFallback {
            generation: 0,
            used: 1,
            passed_over: 1,
        }),
    }
    .push(&mut bodies[0]);
    let blocks = (1..).zip(bodies).map(|(e, b)| {
        let r = Record::new(e, p.record.generation, 0, b);
        r.encode().unwrap().len()
    });
    (HEADER_LEN + blocks.sum::<usize>()) as u64
}

/// The restore record of `r`, with `n` of each entry a generated history has none of.
fn enriched(mut r: RestoreRecord, n: u64) -> RestoreRecord {
    for i in 1..=n {
        r.entry_losses.push(lost((0, i * 100), (0, i * 100 + 1)));
        r.file_losses
            .push(file_loss((0, i * 100), (0, i * 100 + 1), 90 + i));
    }
    for l in r.file_losses.iter().step_by(2) {
        r.file_loss_acks.push((l.identity, l.file_id));
    }
    for (i, f) in r.files.iter_mut().enumerate().step_by(2) {
        f.copy.restatement = i as u32 + 1;
    }
    r.check().unwrap();
    r
}

proptest! {
    #[test]
    fn restore_bytes_is_never_below_the_record_a_restore_writes(g in history(), more in history(), n in 0u64..4) {
        let first = catalogue(records_to_read(&g.history.records()));
        let p = plan(&input(&first, &g.after)).unwrap();
        prop_assert!(record_bytes(&first) >= written(&p));

        let mut second = History::new(1);
        second.push(enriched(p.record, n).to_body());
        for (i, (b, _)) in more.history.bodies.iter().enumerate() {
            if let Body::Sealed(d) = b {
                let mut d = d[0].clone();
                d.generation = 1;
                d.file_id += 50;
                d.range = d.range.map(|(a, b)| ((1, a.1), (1, b.1)));
                second.seal(d.clone());
                if i % 2 == 0 {
                    second.copy(d.file_id);
                }
            }
        }
        let c = catalogue(&second.records());
        let of = PlanInput { generation: 2, source_generation: 1, ..input(&c, &g.after) };
        let p = plan(&of).unwrap();
        prop_assert_eq!(p.record.file_losses.len() as u64, n);
        let (bytes, wrote) = (record_bytes(&c), written(&p));
        prop_assert!(bytes >= wrote, "{} below {}", bytes, wrote);
        // Beside what is not copied yet: the fixed part twice at most, and 24 bytes an entry it cannot know.
        let entries = c.closings().count() as u64 + n;
        let uncopied = c.live().count() as u64 - p.record.files.len() as u64;
        prop_assert!(bytes <= wrote + 400 + 40 * entries + 148 * uncopied, "{} for {}", bytes, wrote);
    }
}
