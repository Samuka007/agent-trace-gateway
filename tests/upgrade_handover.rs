// Drive the real binary on both ends of the upgrade: the successor inherits
// the listening socket while the retiring instance finishes an accepted SSE
// request. Health identifies which process accepted each fresh connection.
#[path = "common/cfg.rs"]
mod cfg;

use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const GW_PORT: u16 = 24670;
const UPSTREAM_PORT: u16 = 24671;
const POLL: Duration = Duration::from_millis(10);
const GRACE_SECONDS: u64 = 5;
const RETIREMENT_TIMEOUT: Duration = Duration::from_secs(60);
const CHUNKS: usize = 17;
const CHUNK: &str = concat!(
    "event: content_block_delta\n",
    "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\n"
);

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Own the child so a panic cannot leave a listener behind, and a reaped PID
/// is never signalled if it has since been recycled.
struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if self.0.kill().is_ok() {
            let deadline = Instant::now() + Duration::from_secs(2);
            while matches!(self.0.try_wait(), Ok(None)) && Instant::now() < deadline {
                thread::sleep(POLL);
            }
        }
    }
}

fn spawn_gateway(path: &Path, upgrade: bool) -> KillOnDrop {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_gateway"));
    if upgrade {
        cmd.arg("--upgrade");
    }
    KillOnDrop(
        cmd.arg("--config")
            .arg(path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn gateway binary"),
    )
}

fn assert_child_alive(child: &mut Child) {
    if let Some(status) = child.try_wait().expect("poll gateway status") {
        panic!("gateway {} exited early: {status}", child.id());
    }
}

fn read_head(stream: &mut impl BufRead) -> (String, Option<usize>) {
    let mut start = String::new();
    assert_ne!(stream.read_line(&mut start).expect("HTTP start line"), 0);
    let mut line = String::new();
    let mut length = None;
    loop {
        line.clear();
        assert_ne!(stream.read_line(&mut line).expect("HTTP header"), 0);
        if line == "\r\n" {
            return (start, length);
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = Some(value.trim().parse().expect("numeric content length"));
            }
        }
    }
}

fn slow_upstream(release: mpsc::Receiver<()>) -> thread::JoinHandle<()> {
    let listener =
        TcpListener::bind(("127.0.0.1", UPSTREAM_PORT)).expect("bind mock streaming upstream");
    listener.set_nonblocking(true).expect("nonblocking accept");
    thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(40);
        let mut socket = loop {
            match listener.accept() {
                Ok((socket, _)) => break socket,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline,
                        "upstream never received the POST"
                    );
                    thread::sleep(POLL);
                }
                Err(e) => panic!("accept upstream connection: {e}"),
            }
        };
        socket
            .set_nonblocking(false)
            .expect("blocking upstream socket");
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("upstream read timeout");
        socket
            .set_write_timeout(Some(Duration::from_secs(5)))
            .expect("upstream write timeout");
        let mut request = BufReader::new(&mut socket);
        let (line, length) = read_head(&mut request);
        assert!(
            line.starts_with("POST /v1/messages HTTP/"),
            "unexpected request: {line}"
        );
        let mut body = vec![0; length.expect("POST content length")];
        request.read_exact(&mut body).expect("read POST body");

        // The relay buffers length-delimited responses. Chunked framing
        // models live SSE and lets the client observe the first event now.
        socket
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n")
            .expect("write SSE head");
        let frame = format!("{:x}\r\n{CHUNK}\r\n", CHUNK.len());
        for n in 0..CHUNKS {
            if n == 1 {
                // Keep the request in flight even if B is slow to start.
                release
                    .recv_timeout(Duration::from_secs(20))
                    .expect("test never sent SIGQUIT to the retiring instance");
            }
            if n != 0 {
                // Sixteen events over 6.4 s keep the request open past A's
                // 5 s accept cutoff but finish before its grace ends (~10 s).
                thread::sleep(Duration::from_millis(400));
            }
            socket.write_all(frame.as_bytes()).expect("write SSE chunk");
        }
        socket
            .write_all(b"0\r\n\r\n")
            .expect("end chunked SSE body");
    })
}

fn connect_gateway() -> io::Result<TcpStream> {
    TcpStream::connect_timeout(
        &SocketAddr::from(([127, 0, 0, 1], GW_PORT)),
        Duration::from_millis(500),
    )
}

fn http_status(head: &str) -> Option<u16> {
    head.split_ascii_whitespace().nth(1)?.parse().ok()
}

fn read_chunked_body(response: &mut impl BufRead, started: mpsc::Sender<()>) -> usize {
    let mut line = String::new();
    let mut bytes = Vec::new();
    let mut total = 0;
    loop {
        line.clear();
        response.read_line(&mut line).expect("read SSE chunk size");
        let size =
            usize::from_str_radix(line.strip_suffix("\r\n").expect("SSE chunk size line"), 16)
                .expect("hex SSE chunk size");
        if size == 0 {
            assert_ne!(total, 0, "SSE response ended without an event");
            return total;
        }
        bytes.resize(size, 0);
        response.read_exact(&mut bytes).expect("read SSE chunk");
        let mut ending = [0; 2];
        response
            .read_exact(&mut ending)
            .expect("read SSE chunk ending");
        assert_eq!(&ending, b"\r\n", "invalid SSE chunk ending");
        if total == 0 {
            assert_eq!(
                bytes,
                CHUNK.as_bytes(),
                "first SSE event did not arrive intact"
            );
            started.send(()).expect("report stream start");
        }
        total += size;
    }
}

fn stream_response(started: mpsc::Sender<()>) -> (u16, usize) {
    let mut socket = connect_gateway().expect("connect streaming client");
    socket
        .set_read_timeout(Some(Duration::from_secs(20)))
        .expect("stream read timeout");
    socket
        .set_write_timeout(Some(Duration::from_secs(1)))
        .expect("stream write timeout");
    let body = r#"{"model":"claude-test","max_tokens":16,"messages":[{"role":"user","content":"hi"}],"stream":true}"#;
    write!(
        socket,
        "POST /v1/messages HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
    .expect("write streaming POST");
    let mut response = BufReader::new(socket);
    let (head, _) = read_head(&mut response);
    let status = http_status(&head).expect("HTTP status for streaming POST");
    assert_eq!(status, 200, "stream did not start: {head}");
    (status, read_chunked_body(&mut response, started))
}

fn health_pid() -> Result<u32, String> {
    let mut socket = connect_gateway().map_err(|e| format!("connect: {e}"))?;
    let timeout = Some(Duration::from_secs(1));
    socket
        .set_read_timeout(timeout)
        .map_err(|e| e.to_string())?;
    socket
        .set_write_timeout(timeout)
        .map_err(|e| e.to_string())?;
    socket
        .write_all(b"GET /__atg/health HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n")
        .map_err(|e| format!("write health request: {e}"))?;
    let mut response = String::new();
    socket
        .read_to_string(&mut response)
        .map_err(|e| format!("read health response: {e}"))?;
    let (head, body) = response
        .split_once("\r\n\r\n")
        .ok_or_else(|| format!("incomplete HTTP response: {response:?}"))?;
    if http_status(head) != Some(200) {
        return Err(format!("non-200 health response: {head}"));
    }
    let json: serde_json::Value =
        serde_json::from_str(body).map_err(|e| format!("invalid health JSON: {e}: {body}"))?;
    json["pid"]
        .as_u64()
        .and_then(|pid| u32::try_from(pid).ok())
        .ok_or_else(|| format!("invalid health pid: {json}"))
}

fn wait_for(child: &mut Child, f: impl Fn(u32) -> bool) -> u32 {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        assert_child_alive(child);
        let health = health_pid();
        if let Ok(pid) = health.as_ref() {
            if f(*pid) {
                return *pid;
            }
        }
        assert!(
            Instant::now() < deadline,
            "health condition timed out: {health:?}"
        );
        thread::sleep(POLL);
    }
}

fn read_pid(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn wait_for_successor(
    child: &mut Child,
    pid_a: u32,
    pid_file: &Path,
    pending_pid_file: &Path,
    upgrade_sock: &Path,
) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert_child_alive(child);
        if pid_file.exists() {
            assert_eq!(
                read_pid(pid_file),
                Some(pid_a),
                "B published its serving PID before the listener transfer"
            );
        }
        let pending_pid = read_pid(pending_pid_file);
        let socket_exists = upgrade_sock.exists();
        if pending_pid == Some(child.id()) && socket_exists {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "successor {} did not publish its pending PID and socket: pending PID={pending_pid:?}, socket exists={socket_exists}",
            child.id()
        );
        thread::sleep(POLL);
    }
}

#[derive(Default)]
struct Probe {
    failures: usize,
    first_failure: Option<String>,
    switched: bool,
}

fn probe_handover(
    pid_a: u32,
    pid_b: u32,
    started: mpsc::Sender<()>,
    stop: mpsc::Receiver<Instant>,
) -> Probe {
    let deadline = Instant::now() + RETIREMENT_TIMEOUT + Duration::from_secs(10);
    let mut probe = Probe::default();
    let mut stop_at = None;
    let mut started = Some(started);
    loop {
        let result = match health_pid() {
            Ok(pid) if pid == pid_a => Ok(()),
            Ok(pid) if pid == pid_b => {
                probe.switched = true;
                Ok(())
            }
            Ok(pid) => Err(format!("unexpected health PID: {pid}")),
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            probe.failures += 1;
            probe.first_failure.get_or_insert(error);
        }
        if let Some(started) = started.take() {
            started.send(()).expect("report first handover probe");
        }
        if stop_at.is_none() {
            match stop.try_recv() {
                Ok(at) => stop_at = Some(at),
                Err(mpsc::TryRecvError::Disconnected) => return probe,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        let now = Instant::now();
        if stop_at.is_some_and(|at| now >= at) {
            return probe;
        }
        assert!(
            now < deadline,
            "A was not reaped in time to stop health probes"
        );
        thread::sleep(POLL);
    }
}

fn join_within<T>(thread: thread::JoinHandle<T>, name: &str) -> T {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !thread.is_finished() {
        assert!(Instant::now() < deadline, "{name} did not finish");
        std::thread::sleep(POLL);
    }
    thread
        .join()
        .unwrap_or_else(|e| std::panic::resume_unwind(e))
}

#[test]
fn upgrade_inherits_the_listener_and_finishes_in_flight_sse() {
    let dir = std::env::temp_dir().join(format!("atg-upgrade-{}", std::process::id()));
    fs::create_dir(&dir).expect("create isolated upgrade directory");
    let dir = TempDir(dir);
    let upgrade_sock = dir.0.join("upgrade.sock");
    let pid_file = dir.0.join("atg.pid");
    let pending_pid_file = dir.0.join("atg.pid.pending");
    let config = dir.0.join("atg.toml");
    fs::write(
        &config,
        cfg::build(
            &format!("127.0.0.1:{GW_PORT}"),
            &format!("127.0.0.1:{UPSTREAM_PORT}"),
            &[
                (
                    "server.upgrade_sock",
                    cfg::q(upgrade_sock.to_str().unwrap()),
                ),
                ("server.pid_file", cfg::q(pid_file.to_str().unwrap())),
                ("server.grace_period_seconds", GRACE_SECONDS.to_string()),
            ],
        ),
    )
    .expect("write upgrade config");

    let (release_tx, release_rx) = mpsc::channel();
    let upstream = slow_upstream(release_rx);
    let mut a = spawn_gateway(&config, false);
    let pid_a = wait_for(&mut a.0, |_| true);
    assert_eq!(pid_a, a.0.id(), "initial listener must belong to A");
    assert_eq!(read_pid(&pid_file), Some(pid_a), "A must own the PID file");

    let (stream_started, stream_ready) = mpsc::channel();
    let stream = thread::spawn(move || stream_response(stream_started));
    // A must already have delivered a body byte before B can accept anything.
    stream_ready
        .recv_timeout(Duration::from_secs(10))
        .expect("A did not start the SSE response");

    let mut b = spawn_gateway(&config, true);
    let pid_b = b.0.id();
    wait_for_successor(&mut b.0, pid_a, &pid_file, &pending_pid_file, &upgrade_sock);
    let (probe_started, probe_ready) = mpsc::channel();
    let (stop_probes, stop) = mpsc::channel();
    let prober = thread::spawn(move || probe_handover(pid_a, pid_b, probe_started, stop));
    probe_ready
        .recv_timeout(Duration::from_secs(5))
        .expect("health prober did not start");

    let shutdown = Instant::now();
    let signal = Command::new("kill")
        .args(["-QUIT", &pid_a.to_string()])
        .output()
        .expect("send SIGQUIT to A");
    assert!(signal.status.success(), "kill -QUIT failed: {signal:?}");
    release_tx
        .send(())
        .expect("release the remainder of A's SSE stream");

    let status = loop {
        if let Some(status) = a.0.try_wait().expect("poll retiring gateway status") {
            break status;
        }
        assert!(
            shutdown.elapsed() < RETIREMENT_TIMEOUT,
            "A did not exit after SIGQUIT"
        );
        thread::sleep(POLL);
    };
    let reaped = Instant::now();
    stop_probes
        .send(reaped + Duration::from_millis(500))
        .expect("keep probing past A's exit");
    let elapsed = reaped.duration_since(shutdown);
    assert_eq!(status.code(), Some(0), "A did not retire cleanly: {status}");
    assert!(
        elapsed >= Duration::from_secs(GRACE_SECONDS),
        "A exited before its drain window"
    );
    assert!(
        elapsed <= RETIREMENT_TIMEOUT,
        "A took too long to retire: {elapsed:?}"
    );
    assert_eq!(
        read_pid(&pid_file),
        Some(pid_b),
        "A must leave B's pid file intact"
    );
    assert!(!pending_pid_file.exists(), "B must promote its pending PID");

    let probe = join_within(prober, "handover prober");
    assert_eq!(
        probe.failures, 0,
        "health probes failed during handover; first: {:?}",
        probe.first_failure
    );
    assert!(probe.switched, "health never switched to B");
    join_within(upstream, "mock upstream");
    let (status, bytes) = join_within(stream, "in-flight SSE request");
    let expected = CHUNKS * CHUNK.len();
    assert_eq!(
        (status, bytes),
        (200, expected),
        "A truncated the in-flight SSE response"
    );

    for check in 0..3 {
        if check > 0 {
            thread::sleep(Duration::from_millis(500));
        }
        assert_eq!(health_pid(), Ok(pid_b), "B stopped serving after A exited");
    }
}
