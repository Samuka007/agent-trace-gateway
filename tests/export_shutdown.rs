//! Behavior: the v0.4.1 explicit exporter shutdown (zero-downtime
//! retirement): a bounded drain that ships everything accepted — the
//! ≤32-record tail batch included — through the normal flush pool, a hard
//! bound on the wait, drop/fail counting for what cannot ship, and
//! idempotence after completion. Std-only, no gateway and no ambient tokio
//! runtime: `shutdown()` is called from a plain thread, the way the main
//! thread calls it after pingora's `run()` returned.
//! [Requirement: 轨迹导出与故障恢复；Scenario: 导出器有界关停与尾批冲刷]
use agent_trace_gateway::trace::export::Exporter;
use atg_model::TurnRecord;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

/// Records per flush, mirrored from the exporter (unchanged by ATG #13).
const BATCH_MAX: usize = 32;

/// Marker that ends an HTTP request head.
const HEADER_END: &[u8] = b"\r\n\r\n";

#[derive(Default)]
struct SinkStats {
    spans: AtomicU64,
    batches: AtomicU64,
    bodies: Mutex<Vec<String>>,
}

fn record(i: u64) -> TurnRecord {
    TurnRecord {
        protocol: "openai.responses".to_string(),
        session_id: format!("sess-{i}"),
        user_input: format!("turn {i}"),
        ..Default::default()
    }
}

/// Fake OTLP/HTTP sink (std-only): answers 200 with an empty body to every
/// POST, records each request body and counts the spans it received the way
/// export_pool.rs asserts. `connection: close` keeps reqwest from reusing
/// the socket, so every batch is one connection handled on its own thread —
/// concurrent flushes from the pool are accepted in parallel.
fn spawn_sink() -> (String, Arc<SinkStats>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind sink");
    let addr = listener.local_addr().expect("sink addr").to_string();
    let stats = Arc::new(SinkStats::default());
    let loop_stats = Arc::clone(&stats);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let stats = Arc::clone(&loop_stats);
            std::thread::spawn(move || handle_conn(stream, |body| account_post(&stats, body)));
        }
    });
    (format!("http://{addr}/api/public/otel"), stats)
}

/// Read one POST through its content-length, let the sink observe it, then
/// answer 200 and close.
fn handle_conn(mut stream: TcpStream, on_post: impl FnOnce(&[u8])) {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        match stream.read(&mut chunk) {
            Ok(0) => return,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.windows(HEADER_END.len()).position(|w| w == HEADER_END) {
                    break pos;
                }
            }
            Err(_) => return,
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_lowercase();
    let content_length = head
        .lines()
        .find_map(|line| {
            let value = line.strip_prefix("content-length:")?;
            value.trim().parse::<usize>().ok()
        })
        .unwrap_or(0);
    let body_start = head_end + HEADER_END.len();
    while buf.len() < body_start + content_length {
        match stream.read(&mut chunk) {
            Ok(0) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(_) => return,
        }
    }
    on_post(&buf[body_start..body_start + content_length]);
    let _ =
        stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}");
    let _ = stream.flush();
}

fn account_post(stats: &SinkStats, body: &[u8]) {
    // Accounted before the response: the exporter's 200 arrival must imply
    // the sink has already counted this batch.
    stats
        .bodies
        .lock()
        .expect("sink bodies")
        .push(String::from_utf8_lossy(body).into_owned());
    stats.spans.fetch_add(span_count(body), Ordering::Relaxed);
    stats.batches.fetch_add(1, Ordering::Relaxed);
}

fn span_count(body: &[u8]) -> u64 {
    serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|payload| {
            payload
                .pointer("/resourceSpans/0/scopeSpans/0/spans")
                .and_then(|spans| spans.as_array())
                .map(|spans| spans.len() as u64)
        })
        .unwrap_or(0)
}

/// Case 1: everything accepted before the shutdown call ships as the tail —
/// here the whole queue (3 < BATCH_MAX) as exactly one batch whose payload
/// contains all three records.
#[test]
fn shutdown_ships_the_tail_batch_within_budget() {
    let (endpoint, stats) = spawn_sink();
    let exporter = Exporter::start(&endpoint, 4, 2);
    for i in 0..3u64 {
        exporter.submit(Arc::new(record(i)));
    }
    let drained = exporter.shutdown(Duration::from_secs(2));
    assert!(
        drained,
        "shutdown must drain within 2 s: {:?}",
        exporter.health.snapshot()
    );
    assert_eq!(
        stats.batches.load(Ordering::Relaxed),
        1,
        "the tail must ship as one batch"
    );
    assert_eq!(
        stats.spans.load(Ordering::Relaxed),
        3,
        "all 3 records must be in the payload"
    );
    let bodies = stats.bodies.lock().expect("sink bodies");
    assert_eq!(bodies.len(), 1, "exactly one POST");
    for i in 0..3u64 {
        assert!(
            bodies[0].contains(&format!("sess-{i}")),
            "payload must contain record {i}: {}",
            bodies[0]
        );
    }
    drop(bodies);
    let (exported, failed, dropped, panicked) = exporter.health.snapshot();
    assert_eq!(
        (exported, failed, dropped, panicked),
        (3, 0, 0, 0),
        "conservation"
    );
    assert_eq!(exporter.health.inflight(), 0, "pool drained");
}

/// Case 2: export disabled (empty endpoint) — `submit` no-ops (the
/// pre-v0.4 disabled semantics: no queueing, no dropped inflation), so the
/// loop has nothing to drain and the shutdown completes promptly.
#[test]
fn shutdown_with_export_disabled_exits_promptly() {
    let exporter = Exporter::start("", 4, 2);
    exporter.submit(Arc::new(record(0)));
    exporter.submit(Arc::new(record(1)));
    let drained = exporter.shutdown(Duration::from_millis(500));
    assert!(drained, "disabled export must exit the loop within 500 ms");
    let (exported, failed, dropped, panicked) = exporter.health.snapshot();
    assert_eq!(
        (exported, failed, dropped, panicked),
        (0, 0, 0, 0),
        "disabled export books nothing"
    );
}

/// Case 3: a dead endpoint must not stretch the shutdown — the flush fails
/// (fail-open, booked failed) and the wait returns well within the
/// handed-in budget. The return value is not pinned: a failed flush is
/// still a completed drain.
#[test]
fn shutdown_is_bounded_against_a_dead_endpoint() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    drop(listener); // nothing accepts on this port anymore
    let exporter = Exporter::start(&format!("http://127.0.0.1:{port}/api/public/otel"), 4, 2);
    for i in 0..3u64 {
        exporter.submit(Arc::new(record(i)));
    }
    let started = Instant::now();
    let drained = exporter.shutdown(Duration::from_secs(1));
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "shutdown must respect its budget (1 s + 1 s margin), took {elapsed:?}"
    );
    assert!(
        drained,
        "a failed flush is still a completed drain: {:?}",
        exporter.health.snapshot()
    );
    let (exported, failed, dropped, panicked) = exporter.health.snapshot();
    assert_eq!(
        (exported, failed, dropped, panicked),
        (0, 3, 0, 0),
        "conservation on failure"
    );
}

/// Case 4: after a completed shutdown, another call returns immediately —
/// the completion flag is already set, so no second drain is started and
/// no flush wait is repeated.
#[test]
fn shutdown_after_completion_returns_immediately() {
    let (endpoint, stats) = spawn_sink();
    let exporter = Exporter::start(&endpoint, 4, 2);
    exporter.submit(Arc::new(record(0)));
    assert!(
        exporter.shutdown(Duration::from_secs(2)),
        "first shutdown drains"
    );
    let started = Instant::now();
    assert!(
        exporter.shutdown(Duration::from_millis(50)),
        "a completed shutdown is immediately true again"
    );
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "the second call must not wait for another flush"
    );
    assert_eq!(stats.spans.load(Ordering::Relaxed), 1);
}

/// Case 5: more than one batch worth of records (100 > BATCH_MAX). Some
/// batches may already have flushed before the shutdown, the drain ships
/// the rest — every record is delivered exactly once.
#[test]
fn shutdown_delivers_every_record_beyond_batch_max() {
    let (endpoint, stats) = spawn_sink();
    let exporter = Exporter::start(&endpoint, 4, 2);
    for i in 0..100u64 {
        exporter.submit(Arc::new(record(i)));
    }
    assert!(
        exporter.shutdown(Duration::from_secs(5)),
        "shutdown must drain 100 records within 5 s: {:?}",
        exporter.health.snapshot()
    );
    let spans = stats.spans.load(Ordering::Relaxed);
    assert_eq!(spans, 100, "sum of batch counts must be 100");
    let batches = stats.batches.load(Ordering::Relaxed);
    assert!(
        batches as usize >= 100usize.div_ceil(BATCH_MAX),
        "records must be coalesced into full batches: {batches} batches"
    );
    let (exported, failed, dropped, panicked) = exporter.health.snapshot();
    assert_eq!(
        (exported, failed, dropped, panicked),
        (100, 0, 0, 0),
        "conservation"
    );
    assert_eq!(exporter.health.inflight(), 0, "pool drained");
}

/// Observe a plain-thread shutdown without hanging the test if it deadlocks.
fn shutdown_within(exporter: &Exporter, budget: Duration, limit: Duration) -> bool {
    let exporter = exporter.clone();
    let (result_tx, result_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let started = Instant::now();
        let drained = exporter.shutdown(budget);
        let _ = result_tx.send((drained, started.elapsed()));
    });
    let (drained, elapsed) = result_rx.recv_timeout(limit).unwrap_or_else(|err| {
        panic!("shutdown({budget:?}) did not return within {limit:?}: {err}")
    });
    assert!(
        elapsed <= limit,
        "shutdown({budget:?}) took {elapsed:?}, exceeding {limit:?}"
    );
    drained
}

/// Case 6: the tail cannot get a permit while the first POST is stalled.
/// Both the caller's wait and the drain must stop at the deadline.
#[test]
fn shutdown_deadline_with_an_occupied_permit() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind stalled sink");
    let addr = listener.local_addr().expect("stalled sink addr");
    let (posted_tx, posted_rx) = mpsc::channel();
    let (respond_tx, respond_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept stalled POST");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set stalled sink read timeout");
        handle_conn(stream, |body| {
            let _ = posted_tx.send(span_count(body));
            // Hold beyond the caller's test limit, but don't keep a socket
            // open indefinitely if the test fails before releasing it.
            let _ = respond_rx.recv_timeout(Duration::from_secs(3));
        });
    });

    let exporter = Exporter::start(&format!("http://{addr}/api/public/otel"), 1, 1);
    let submitted = (BATCH_MAX + 4) as u64;
    for i in 0..submitted {
        exporter.submit(Arc::new(record(i)));
    }
    let first_batch = posted_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the stalled sink must receive a complete POST");
    assert!(
        (1..submitted).contains(&first_batch),
        "work must remain queued"
    );
    assert_eq!(exporter.health.inflight(), 1, "POST holds the only permit");

    let budget = Duration::from_millis(200);
    assert!(
        !shutdown_within(&exporter, budget, budget + Duration::from_secs(1)),
        "shutdown must time out with the permit occupied"
    );
    // Best-effort: if the sink's own 3 s fallback already fired, its thread
    // is gone and the write below would only target a dropped receiver —
    // either way the settle loop is what proves no deadlock.
    let _ = respond_tx.send(());

    // The drain accounts for the queued tail; cancellation accounts for
    // the in-flight batch. Its booking lowers the gauge before bumping the
    // failure count, so wait for both instead of sampling at the first zero.
    let released = Instant::now();
    loop {
        let inflight = exporter.health.inflight();
        let (exported, failed, dropped, _) = exporter.health.snapshot();
        if inflight == 0 && exported + failed + dropped == submitted {
            break;
        }
        assert!(
            released.elapsed() < Duration::from_secs(5),
            "exporter must settle: {inflight} in flight, {exported} exported, \
             {failed} failed, {dropped} dropped of {submitted}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !shutdown_within(&exporter, Duration::from_secs(5), Duration::from_secs(1)),
        "repeated shutdown must promptly return the cached timeout"
    );
}
