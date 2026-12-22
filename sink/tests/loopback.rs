//! The real HTTP transport against the fake bucket served by an in-process
//! HTTP/1.1 server on the loopback interface: headers and signatures as they
//! go over the wire, `HEAD` replies without a body, and timeouts. No request
//! leaves the machine.

use std::sync::Arc;
use std::time::Duration;

use kvik_sink::fake::{FakeBucket, FakeOp};
use kvik_sink::verify::{self, sha256};
use kvik_sink::{RetryPolicy, S3Sink, block_on};
use kvik_sink_api::{BackupSink, SinkError};

#[path = "support/server.rs"]
mod server;
use server::{Mode, serve};

fn sink_for(bucket: &FakeBucket, port: u16, retry: RetryPolicy, timeout: Duration) -> S3Sink {
    let mut config = bucket
        .config()
        .with_retry(retry)
        .with_timeouts(Duration::from_secs(5), timeout);
    config.endpoint = format!("http://127.0.0.1:{port}");
    S3Sink::new(config).unwrap()
}

#[test]
fn the_http_transport_speaks_the_subset() {
    let bucket = FakeBucket::new();
    let port = serve(bucket.clone(), Mode::Serve);
    let sink = sink_for(
        &bucket,
        port,
        RetryPolicy::default(),
        Duration::from_secs(30),
    );
    let data: Arc<[u8]> = (0..=255u8).cycle().take(100_000).collect::<Vec<_>>().into();
    let copy = block_on(verify::upload(&sink, "log/a b+c", data.clone())).unwrap();
    assert_eq!(copy.stored().size, 100_000);
    assert!(matches!(
        block_on(sink.put("log/a b+c", Arc::from(&b"x"[..]), sha256(b"x"))),
        Err(SinkError::Exists { .. })
    ));
    assert_eq!(
        block_on(verify::download(&sink, "log/a b+c", sha256(&data))).unwrap(),
        &data[..]
    );
    assert_eq!(
        block_on(sink.get("log/a b+c", Some(1000..1010))).unwrap(),
        &data[1000..1010]
    );
    assert_eq!(
        block_on(sink.list("log/", None)).unwrap().keys,
        vec!["log/a b+c"]
    );
    assert_eq!(block_on(sink.stat("log/none")).unwrap(), None);
    assert_eq!(bucket.count(FakeOp::Put), 2);
}

#[test]
fn a_silent_server_times_out_as_a_transient_fault() {
    let bucket = FakeBucket::new();
    let port = serve(bucket.clone(), Mode::Silent);
    let sink = sink_for(
        &bucket,
        port,
        RetryPolicy::new(2, Duration::from_millis(1), Duration::from_millis(1)),
        Duration::from_millis(300),
    );
    let started = std::time::Instant::now();
    let r = block_on(sink.stat("log/x"));
    assert!(matches!(r, Err(SinkError::Transient { .. })), "{r:?}");
    assert!(started.elapsed() < Duration::from_secs(10));
}

fn capped_sink(bucket: &FakeBucket, port: u16, max_object_size: u64) -> S3Sink {
    let mut config = bucket.config().with_max_object_size(max_object_size);
    config.endpoint = format!("http://127.0.0.1:{port}");
    S3Sink::new(config).unwrap()
}

#[test]
fn the_http_transport_holds_object_bodies_to_max_object_size() {
    let bucket = FakeBucket::new();
    let sized = serve(bucket.clone(), Mode::Serve);
    let chunked = serve(bucket.clone(), Mode::Chunked);
    let sink = capped_sink(&bucket, sized, 1 << 20);
    for (key, b) in [("log/eight", &b"01234567"[..]), ("log/ten", b"0123456789")] {
        block_on(sink.put(key, Arc::from(b), sha256(b))).unwrap();
    }
    // A declared length is refused before the body is read; a chunked body when it passes the cap.
    for (port, size) in [(sized, 10), (chunked, 9)] {
        let small = capped_sink(&bucket, port, 8);
        assert_eq!(
            block_on(small.get("log/ten", None)),
            Err(SinkError::TooLarge { size, limit: 8 }),
            "port {port}"
        );
        assert_eq!(block_on(small.get("log/eight", None)).unwrap(), b"01234567");
        assert_eq!(
            block_on(small.get("log/none", None)),
            Err(SinkError::NotFound {
                key: "log/none".into()
            })
        );
    }
}
