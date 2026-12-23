//! A publish held for its retry beside a due release step, and under a settle (Q-7400).

use super::*;

fn with_releaser(job: &mut Compactor) {
    let rules = kvik_files::release::Rules {
        release_after: Some(Duration::from_secs(24 * 3_600)),
        grace: GRACE,
    };
    job.releaser = Some(Releaser::new(job.env_clock.monotonic(), rules));
}

fn held_publish(name: &str) -> (Rig, Arc<Writer>, Compactor) {
    let r = listed_store(name);
    let w = r.open(Job::ListOnly);
    let (mut job, slot) = by_hand(&r, &w, system());
    with_releaser(&mut job);
    to_publish(&r, &mut job);
    let d = drive_slot(&slot);
    job.step();
    drop(d);
    assert!(matches!(job.state, State::Publish(..)));
    assert_eq!(job.publish_due(), Some(false));
    (r, w, job)
}

#[test]
fn a_held_publish_beside_a_due_release_runs_the_release_step_not_empty_steps() {
    let (_r, w, mut job) = held_publish("held-release");
    for _ in 0..1_000 {
        if job.next() == Next::Idle {
            break;
        }
        job.step();
    }
    assert!(job.release_at.is_some(), "the release step never ran");
    assert_eq!(job.next(), Next::Idle, "steps without work until the retry");
    assert!(matches!(job.state, State::Publish(..)));
    w.shutdown().unwrap();
}

#[test]
fn a_settle_does_not_wait_out_a_held_publish() {
    let (r, w, mut job) = held_publish("held-settle");
    job.settle_begin();
    let mut target = Target::new(job.sealed_now().unwrap());
    let mut reached = false;
    for _ in 0..10_000 {
        match job.settle_step(&mut target) {
            SettleStep::Reached => {
                reached = true;
                break;
            }
            SettleStep::More => {}
            SettleStep::Idle => break,
            SettleStep::Failed(e) => panic!("{e}"),
        }
    }
    assert!(reached, "the settle waited on the publish retry");
    assert!(r.data().iter().any(|n| !n.ends_with(".tmp")));
    w.shutdown().unwrap();
}
