//! Property tests whose cases take too long for the count the deep shards ask for.

use proptest::test_runner::{Config, TestRunner};

/// Runs `PROPTEST_CASES` cases, at most `most`, and 32 without it. `proptest!` puts the variable back over a count that
/// its config names.
pub(in crate::durable) fn capped(most: u32) -> TestRunner {
    let asked = std::env::var("PROPTEST_CASES").ok();
    let asked = asked.and_then(|v| v.parse().ok()).unwrap_or(32);
    TestRunner::new(Config {
        cases: most.min(asked),
        failure_persistence: None,
        ..Config::default()
    })
}
