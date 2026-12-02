// Forwarding is sacred (方案 C contract): SIGQUIT without a live successor
// — no foreign serving or pending PID, no upgrade socket — must not
// disturb health answers. SIGTERM must preempt the candidate wait and
// exit cleanly, removing the process's own PID file.
#[path = "common/cfg.rs"]
mod cfg;

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const GW_PORT: u16 = 24680;
const UPSTREAM_PORT: u16 = 24681;
const POLL: Duration = Duration::from_millis(10);

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Last-resort SIGKILL on every path (A must already be reaped on the happy
/// path, so the guard is a no-op there).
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

/// Health/config probes never touch the mock, but the config must name a
/// valid upstream (same shape as config_sighup.rs).
fn counting_upstream() {
    let listener = TcpListener::bind(("127.0.0.1", UPSTREAM_PORT)).expect("bind mock upstream");
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { continue };
            thread::spawn(move || {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 8192];
                loop {
                    match s.read(&mut tmp) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => {
                            buf.extend_from_slice(&tmp[..n]);
                            let t = String::from_utf8_lossy(&buf);
                            if let Some(hdr_end) = t.find("\r\n\r\n") {
                                if let Some(len) = t[..hdr_end].lines().find_map(|l| {
                                    l.to_ascii_lowercase()
                                        .strip_prefix("content-length: ")
                                        .map(|v| v.to_string())
                                }) {
                                    let want: usize = len.trim().parse().unwrap_or(0);
                                    if buf.len() >= hdr_end + 4 + want {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
                let body = r#"{"output":[]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes());
            });
        }
    });
}

fn spawn_gateway(path: &Path) -> KillOnDrop {
    KillOnDrop(
        Command::new(env!("CARGO_BIN_EXE_gateway"))
            .arg("--config")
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

/// (status, pid) from `/__atg/health`, or the reason the probe failed.
fn health() -> Result<(u16, u32), String> {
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
    let status = head
        .split_ascii_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("unparsable health response: {head}"))?;
    let json: serde_json::Value =
        serde_json::from_str(body).map_err(|e| format!("invalid health JSON: {e}: {body}"))?;
    let pid = json["pid"]
        .as_u64()
        .and_then(|pid| u32::try_from(pid).ok())
        .ok_or_else(|| format!("invalid health pid: {json}"))?;
    Ok((status, pid))
}

fn connect_gateway() -> std::io::Result<std::net::TcpStream> {
    let addr = SocketAddr::from(([127, 0, 0, 1], GW_PORT));
    std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(500))
}

fn read_pid(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn wait_for_health(child: &mut Child) -> u32 {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        assert_child_alive(child);
        let health = health();
        if let Ok((200, pid)) = health {
            return pid;
        }
        assert!(
            Instant::now() < deadline,
            "health never answered 200: {health:?}"
        );
        thread::sleep(POLL);
    }
}

fn signal(pid: u32, sig: &str) {
    let out = Command::new("kill")
        .args([sig, &pid.to_string()])
        .output()
        .unwrap_or_else(|e| panic!("run kill {sig}: {e}"));
    assert!(out.status.success(), "kill {sig} failed: {out:?}");
}

#[test]
fn stray_sigquit_is_ignored_and_sigterm_still_shuts_down() {
    let dir = std::env::temp_dir().join(format!("atg-stray-quit-{}", std::process::id()));
    fs::create_dir(&dir).expect("create isolated stray-quit directory");
    let dir = TempDir(dir);
    // The socket path never comes into existence: there is no successor.
    let upgrade_sock = dir.0.join("upgrade.sock");
    let pid_file = dir.0.join("atg.pid");
    counting_upstream();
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
                ("server.grace_period_seconds", "1".to_string()),
            ],
        ),
    )
    .expect("write stray-quit config");

    let mut a = spawn_gateway(&config);
    let pid_a = wait_for_health(&mut a.0);
    assert_eq!(pid_a, a.0.id(), "listener must belong to A");
    assert_eq!(read_pid(&pid_file), Some(pid_a), "A must own the pid file");

    // The stray QUIT: no successor PID or upgrade socket, so A keeps serving.
    signal(pid_a, "-QUIT");
    thread::sleep(Duration::from_secs(2));
    assert_child_alive(&mut a.0);
    assert_eq!(
        health(),
        Ok((200, pid_a)),
        "a stray SIGQUIT must not disturb the serving instance"
    );
    assert_eq!(
        read_pid(&pid_file),
        Some(pid_a),
        "pid file must still name A"
    );

    // The eight-second candidate wait can still be active. TERM must begin
    // the one-second grace period without waiting for that search to finish.
    let shutdown = Instant::now();
    signal(pid_a, "-TERM");
    let status = loop {
        if let Some(status) = a.0.try_wait().expect("poll gateway status") {
            break status;
        }
        assert!(
            shutdown.elapsed() < Duration::from_secs(12),
            "A did not exit promptly after SIGTERM"
        );
        thread::sleep(POLL);
    };
    let reaped = Instant::now();
    let elapsed = reaped.duration_since(shutdown);
    assert!(
        (Duration::from_secs(1)..Duration::from_secs(12)).contains(&elapsed),
        "A must honor grace but exit promptly after SIGTERM: {elapsed:?}"
    );
    assert_eq!(
        status.code(),
        Some(0),
        "SIGTERM retirement must exit 0: {status}"
    );
    assert!(!pid_file.exists(), "A must remove its own PID file on exit");
}
