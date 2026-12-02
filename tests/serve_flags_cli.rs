// Binary flag validation (方案 C contract): unknown arguments, a bare
// `--upgrade` without `server.upgrade_sock`, a bare `--daemon` without
// `server.pid_file`, and a missing `--config` path all print one stderr
// line and exit 2 — the process never starts serving.
#[path = "common/cfg.rs"]
mod cfg;

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const POLL: Duration = Duration::from_millis(20);
const RUN_TIMEOUT: Duration = Duration::from_secs(10);
const REAP_TIMEOUT: Duration = Duration::from_secs(2);

fn wait_within(child: &mut Child, timeout: Duration) -> io::Result<Option<ExitStatus>> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }
        thread::sleep(POLL.min(remaining));
    }
}

fn kill_and_reap(child: &mut Child) {
    let _ = child.kill();
    // try_wait reaps the child, so wait only reads its cached status here.
    if matches!(wait_within(child, REAP_TIMEOUT), Ok(Some(_))) {
        let _ = child.wait();
    }
}

fn capture(path: &Path) -> Vec<u8> {
    let file = File::open(path).expect("open captured output");
    let len = file.metadata().expect("stat captured output").len();
    let mut bytes = Vec::new();
    // A stray daemon can still append; read only the bytes already present.
    file.take(len)
        .read_to_end(&mut bytes)
        .expect("read captured output");
    bytes
}

struct Case {
    dir: PathBuf,
    config: PathBuf,
    pid_file: PathBuf,
}

impl Case {
    fn new(name: &str) -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("get fixture timestamp")
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("atg-flags-{name}-{}-{stamp}", std::process::id()));
        fs::create_dir(&dir).expect("create isolated flag test directory");
        Self {
            config: dir.join("atg.toml"),
            pid_file: dir.join("atg.pid"),
            dir,
        }
    }

    fn write_config(&self, overrides: &[(&str, String)]) -> &str {
        fs::write(
            &self.config,
            cfg::build("127.0.0.1:24690", "127.0.0.1:24691", overrides),
        )
        .expect("write flag test config");
        self.config.to_str().expect("UTF-8 config path")
    }

    fn run(&self, args: &[&str]) -> String {
        let stdout = self.dir.join("stdout");
        let stderr = self.dir.join("stderr");
        // A regressed --daemon guard can leave an orphan holding these files
        // open. Unlike pipes, regular files do not wait for the writer to exit.
        let mut child = Command::new(env!("CARGO_BIN_EXE_gateway"))
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::from(
                File::create(&stdout).expect("create stdout capture"),
            ))
            .stderr(Stdio::from(
                File::create(&stderr).expect("create stderr capture"),
            ))
            .spawn()
            .expect("spawn gateway binary");
        let status = match wait_within(&mut child, RUN_TIMEOUT) {
            Ok(Some(status)) => status,
            result => {
                kill_and_reap(&mut child);
                let reason = match result {
                    Err(err) => format!("could not poll gateway: {err}"),
                    _ => "gateway did not exit within 10 s".to_owned(),
                };
                panic!(
                    "{reason}; stdout: {}, stderr: {}",
                    stdout.display(),
                    stderr.display()
                );
            }
        };

        let stdout = capture(&stdout);
        let stderr = String::from_utf8(capture(&stderr))
            .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned());
        assert_eq!(
            status.code(),
            Some(2),
            "stdout: {}\nstderr: {stderr}",
            String::from_utf8_lossy(&stdout)
        );
        stderr
    }

    fn kill_detached(&self, pid: i32) -> bool {
        if pid <= 1 {
            return false;
        }
        // Match the unique config argument as well as the PID: a PID file
        // alone might name a process that has already exited and been recycled.
        let Ok(cmdline) = fs::read(format!("/proc/{pid}/cmdline")) else {
            return false;
        };
        let config = self.config.as_os_str().as_encoded_bytes();
        if !cmdline.split(|&byte| byte == 0).any(|arg| arg == config) {
            return false;
        }
        let Ok(mut kill) = Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            return false;
        };
        if let Ok(Some(status)) = wait_within(&mut kill, REAP_TIMEOUT) {
            return status.success();
        }
        kill_and_reap(&mut kill);
        false
    }
}

impl Drop for Case {
    fn drop(&mut self) {
        let killed = fs::read_to_string(&self.pid_file)
            .ok()
            .and_then(|text| text.trim().parse().ok())
            .is_some_and(|pid| self.kill_detached(pid));
        if thread::panicking() {
            // The --daemon negative case deliberately has no pid_file. On a
            // regression we can still identify its orphan by the config path.
            if !killed && self.config.is_file() {
                if let Ok(entries) = fs::read_dir("/proc") {
                    for entry in entries.flatten() {
                        if let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse().ok()) {
                            self.kill_detached(pid);
                        }
                    }
                }
            }
            // Preserve the capture paths from timeout and assertion failures.
        } else {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

#[test]
fn unknown_flag_is_a_usage_error() {
    // A complete valid file (defaults: upgrade_sock = "", pid_file = "").
    let case = Case::new("unknown");
    let ok = case.write_config(&[]);
    let stderr = case.run(&["--config", ok, "--bogus"]);
    assert!(
        stderr.contains("usage:"),
        "unknown flag prints the usage block: {stderr}"
    );
    // The good config alone must not be dragged into the failure: the reject
    // is about the unknown flag, so no config-error line may appear.
    assert!(
        !stderr.contains("config error:"),
        "the config itself is valid: {stderr}"
    );
}

#[test]
fn upgrade_flag_requires_an_upgrade_sock() {
    // Configure the PID file so the socket is the only missing requirement.
    let case = Case::new("upgrade");
    let ok = case.write_config(&[("server.pid_file", cfg::q(case.pid_file.to_str().unwrap()))]);
    let stderr = case.run(&["--upgrade", "--config", ok]);
    assert!(
        stderr.contains("--upgrade requires"),
        "the one-line reason must name the missing requirement: {stderr}"
    );
}

#[test]
fn daemon_flag_requires_a_pid_file() {
    let case = Case::new("daemon");
    let ok = case.write_config(&[]);
    let stderr = case.run(&["--daemon", "--config", ok]);
    assert!(
        stderr.contains("--daemon requires"),
        "the one-line reason must name the missing requirement: {stderr}"
    );
}

#[test]
fn config_flag_without_a_path_is_a_usage_error() {
    let case = Case::new("missing-config");
    let stderr = case.run(&["--config"]);
    assert!(
        stderr.contains("usage:"),
        "missing path prints the usage block: {stderr}"
    );
}
