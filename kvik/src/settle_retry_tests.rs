use crate::SettleError;
use crate::settle_retry::settle_retrying;

#[test]
fn settle_retrying_calls_again_after_failed_and_returns_on_ok() {
    let mut fails = 3;
    settle_retrying(|| {
        if fails == 0 {
            return Ok(());
        }
        fails -= 1;
        Err(SettleError::Failed {
            cause: "the tree's pass lost its cut".into(),
        })
    });
    assert_eq!(fails, 0);
}

#[test]
#[should_panic(expected = "Closed")]
fn settle_retrying_panics_on_closed_without_retrying() {
    settle_retrying(|| Err(SettleError::Closed));
}
