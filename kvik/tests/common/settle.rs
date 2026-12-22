use std::time::{Duration, Instant};

use kvik::SettleError;

const DEADLINE: Duration = Duration::from_secs(120);

/// Calls `settle` until it succeeds. `SettleError::Failed` (a release landing during the tree's pass) is for the
/// caller to call again (its rustdoc); `Closed`, or `Failed` past the deadline, panics.
pub fn settle_retrying(mut settle: impl FnMut() -> Result<(), SettleError>) {
    let deadline = Instant::now() + DEADLINE;
    loop {
        match settle() {
            Ok(()) => return,
            Err(SettleError::Failed { cause }) if Instant::now() < deadline => {
                eprintln!("settle failed, calling again: {cause}");
                std::thread::yield_now();
            }
            Err(e) => panic!("settle: {e:?}"),
        }
    }
}
