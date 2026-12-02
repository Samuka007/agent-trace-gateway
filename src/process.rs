//! The pid files are the successor evidence a retiring gateway needs before
//! it honours SIGQUIT (`gateway_app`): a candidate publishes its pid at
//! `<pid_file>.pending` before bootstrap and promotes it to `<pid_file>` once
//! it owns the listener. After the transfer, the retiree hands systemd's main
//! pid to the successor. Everything here is Linux-only (the protocol relies
//! on /proc liveness and Unix sockets).

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// The candidate pid file, beside the serving instance's pid file.
pub fn pending_path(path: &Path) -> PathBuf {
    let mut pending = path.as_os_str().to_os_string();
    pending.push(".pending");
    PathBuf::from(pending)
}

pub struct PidFile {
    path: PathBuf,
    pid: u32,
}

impl PidFile {
    /// Write "<pid>\n" atomically: a pid-unique temp file beside the target
    /// (mode 0o640 — deployment evidence stays group-readable) renamed over
    /// `<path>`. The rename is atomic, so the retiring instance's SIGQUIT
    /// gate reads either the old file or the complete new one, never a
    /// partial write. The temp file is truncated, not create_new: a reused
    /// pid after a crash may have left a stale `.tmp-<pid>`, and clobbering
    /// it is safe (one pid = one live writer).
    pub fn write(path: &Path) -> io::Result<Self> {
        let pid = std::process::id();
        let mut temp = path.as_os_str().to_os_string();
        temp.push(format!(".tmp-{pid}"));
        let temp = PathBuf::from(temp);
        let dir = pid_dir(path)?;
        // Directory flock: serializes owner-checked removal against the
        // atomic rename (a lock on the pid file itself would not — that is
        // exactly the inode being replaced).
        dir.lock()?; // lock held by `dir` until it is dropped
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o640)
            .open(&temp)?;
        let written = writeln!(file, "{pid}");
        drop(file);
        if let Err(e) = written.and_then(|()| fs::rename(&temp, path)) {
            let _ = fs::remove_file(&temp);
            return Err(e);
        }
        Ok(Self {
            path: path.to_path_buf(),
            pid,
        })
    }

    /// A candidate becomes the serving instance only once it owns the
    /// listener. Publish its pid at the final path at that point.
    pub fn promote_to(&self, final_path: &Path) -> io::Result<PidFile> {
        let dir = pid_dir(&self.path)?;
        dir.lock()?;
        fs::rename(&self.path, final_path)?;
        Ok(Self {
            path: final_path.to_path_buf(),
            pid: self.pid,
        })
    }

    /// Remove the file only if it still names OUR pid — the successor
    /// replaces the serving pid file once it owns the listener, and
    /// deleting its evidence would break the next upgrade cycle.
    pub fn remove_if_ours(&self) {
        let Ok(dir) = pid_dir(&self.path) else {
            return;
        };
        if dir.lock().is_err() {
            return;
        }
        if read_pid(&self.path) == Some(self.pid) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

// Open the pid file's directory for locking: a stable inode the rename does
// not replace (the pid file itself is atomically swapped, so locking it
// would serialize nothing).
fn pid_dir(path: &Path) -> io::Result<File> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    File::open(parent)
}

fn read_pid(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn process_state(pid: u32) -> Option<u8> {
    // The comm field can contain spaces, parentheses, and non-UTF-8 bytes.
    let stat = fs::read(format!("/proc/{pid}/stat")).ok()?;
    let end_of_comm = stat.windows(2).rposition(|pair| pair == b") ")?;
    stat.get(end_of_comm..)?.get(2).copied()
}

fn process_alive(pid: u32) -> bool {
    // Reading stat requires the proc entry to exist, but existence alone
    // isn't enough: an unreaped zombie still keeps its /proc/<pid> entry.
    process_state(pid).is_some_and(|state| !matches!(state, b'Z' | b'X'))
}

/// The live successor's pid, iff `<path>` parses as a u32 other than our
/// own pid and the process is neither a zombie nor dead.
pub fn successor_pid(path: &Path, self_pid: u32) -> Option<u32> {
    let pid = read_pid(path)?;
    (pid != self_pid && process_alive(pid)).then_some(pid)
}

/// Prefer the serving successor, but also accept a live candidate that has
/// not yet promoted its pid file.
pub fn candidate_pid(pid_file: &Path, self_pid: u32) -> Option<u32> {
    successor_pid(pid_file, self_pid).or_else(|| successor_pid(&pending_path(pid_file), self_pid))
}

/// Hand the unit's main pid to `pid` through $NOTIFY_SOCKET (MAINPID=).
/// Returns false when the socket is unset (not systemd-managed — sd-notify
/// reports that as a no-op Ok) or the send failed; never panics.
pub fn hand_over_main_pid(pid: u32) -> bool {
    std::env::var_os("NOTIFY_SOCKET").is_some()
        && sd_notify::notify(false, &[sd_notify::NotifyState::MainPid(pid)]).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn test_path(n: u32) -> PathBuf {
        std::env::temp_dir().join(format!("atg-proc-test-{}-{n}", std::process::id()))
    }

    #[test]
    fn pid_file_is_written_and_removed_by_its_owner() -> io::Result<()> {
        let path = test_path(1);
        let file = PidFile::write(&path)?;
        assert_eq!(
            fs::read_to_string(&path)?,
            format!("{}\n", std::process::id())
        );
        file.remove_if_ours();
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn retiring_owner_leaves_replacement_pid_file_alone() -> io::Result<()> {
        let path = test_path(2);
        let file = PidFile::write(&path)?;
        let replacement = format!("{}\n", u32::MAX);
        fs::write(&path, &replacement)?;
        file.remove_if_ours();
        let contents = fs::read_to_string(&path)?;
        fs::remove_file(&path)?;
        assert_eq!(contents, replacement);
        Ok(())
    }

    #[test]
    fn ignores_self_dead_and_invalid_pids() -> io::Result<()> {
        let path = test_path(3);
        let self_pid = std::process::id();
        for contents in [self_pid.to_string(), u32::MAX.to_string(), "invalid".into()] {
            fs::write(&path, contents)?;
            assert_eq!(successor_pid(&path, self_pid), None);
        }
        fs::remove_file(&path)?;
        Ok(())
    }

    #[test]
    fn recognizes_a_live_successor() -> io::Result<()> {
        let path = test_path(4);
        let mut child = Command::new("sleep").arg("30").spawn()?;
        let pid = child.id();
        fs::write(&path, format!("{pid}\n"))?;
        let observed = successor_pid(&path, std::process::id());
        // Cleanup before the assertions so a live child never outlives the
        // test even when a step fails.
        let killed = child.kill();
        let reaped = child.wait();
        let unlinked = fs::remove_file(&path);
        killed?;
        reaped?;
        unlinked?;
        assert_eq!(observed, Some(pid));
        Ok(())
    }

    #[test]
    fn pending_path_appends_to_the_pid_file_name() {
        let path = Path::new("/run/atg/gateway.pid");
        assert_eq!(
            pending_path(path),
            Path::new("/run/atg/gateway.pid.pending")
        );
    }

    #[test]
    fn promotion_replaces_the_serving_pid_file_and_moves_ownership() -> io::Result<()> {
        let path = test_path(5);
        let pending = pending_path(&path);
        fs::write(&path, format!("{}\n", u32::MAX))?;
        let file = PidFile::write(&pending)?;
        let promoted = file.promote_to(&path)?;
        assert_eq!(read_pid(&path), Some(std::process::id()));
        assert!(!pending.exists());
        promoted.remove_if_ours();
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn ignores_an_unreaped_zombie() -> io::Result<()> {
        let path = test_path(6);
        let mut child = Command::new("sleep").arg("30").spawn()?;
        let pid = child.id();
        let checked = child.kill().and_then(|()| {
            fs::write(&path, format!("{pid}\n"))?;
            // Observe the dead child before wait() removes its proc entry.
            let mut zombie = false;
            for _ in 0..100 {
                if process_state(pid) == Some(b'Z') {
                    zombie = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            let observed = successor_pid(&path, std::process::id());
            fs::remove_file(&path)?;
            Ok((zombie, observed))
        });
        let reaped = child.wait();
        let (zombie, observed) = checked?;
        reaped?;
        assert!(zombie, "killed child never reached the zombie state");
        assert_eq!(observed, None);
        Ok(())
    }
}
