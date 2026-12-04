//! Parent-CLI helpers for `rad-artifact node start`.
//!
//! The daemon itself lives in the separate `rad-artifact-node` binary
//! (from the `radicle-artifact-node` crate). The parent CLI:
//! 1. rotates `<home>/artifacts/node.log`
//! 2. spawns `rad-artifact-node` (sibling of the current executable, or
//!    from `$PATH`), redirecting stdout/stderr to the log file
//! 3. polls [`Client::is_running`] for ~6 s to confirm a healthy start
//!
//! No PID file. The socket alone is the lifecycle marker; the parent
//! decides "is a node up?" via the socket probe. No passphrase either:
//! the node uses its own Endpoint Key, not the radicle keystore.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use radicle_artifact_client::sync::Client;
use radicle_artifact_core::ARTIFACTS_DIR;

/// Name of the daemon binary this CLI spawns.
pub const NODE_BIN: &str = "rad-artifact-node";

/// How long the parent CLI waits for the child to come online before
/// surfacing a "see node logs" error.
pub const STARTUP_TIMEOUT: Duration = Duration::from_secs(6);

/// Polling interval inside [`wait_until_running`].
pub const POLL_INTERVAL: Duration = Duration::from_millis(60);

/// Failure modes for parent-side lifecycle operations.
#[derive(Debug, thiserror::Error)]
pub enum LifecycleError {
    /// Local I/O failure (mkdir, file open, spawn).
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// Child exited or never bound the socket within [`STARTUP_TIMEOUT`].
    #[error("node did not come online within {0:?}; see `{1}` or run `rad-artifact node start --foreground` to diagnose")]
    StartupTimeout(Duration, PathBuf),
    /// The daemon binary could not be located.
    #[error("{NODE_BIN} not found next to the CLI or on PATH\n  hint: install it with `cargo install radicle-artifact-node`")]
    NodeBinNotFound,
}

/// Locate the daemon binary: prefer a sibling of the current executable
/// (the common case for packaged installs), then fall back to `$PATH`.
pub fn find_node_bin() -> Result<PathBuf, LifecycleError> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join(NODE_BIN);
            if sibling.is_file() {
                return Ok(sibling);
            }
        }
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(NODE_BIN);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Err(LifecycleError::NodeBinNotFound)
}

/// Path to the node's log file: `<home>/artifacts/node.log`.
pub fn log_path(home: &Path) -> PathBuf {
    home.join(ARTIFACTS_DIR).join("node.log")
}

/// Path to the rotated previous log: `<home>/artifacts/node.log.1`.
pub fn rotated_log_path(home: &Path) -> PathBuf {
    home.join(ARTIFACTS_DIR).join("node.log.1")
}

/// Rotate the log on each restart: `node.log` → `node.log.1`. Drops
/// the previous rotation if one exists. No-op when the current log
/// doesn't exist.
pub fn rotate_log(home: &Path) -> Result<(), LifecycleError> {
    let current = log_path(home);
    let rotated = rotated_log_path(home);
    if let Some(parent) = current.parent() {
        fs::create_dir_all(parent)?;
    }
    if current.exists() {
        // Discard any prior rotation, then move current → .1.
        let _ = fs::remove_file(&rotated);
        fs::rename(&current, &rotated)?;
    }
    Ok(())
}

/// Open the log file for the detached child's stdout/stderr in append
/// mode. Append (rather than truncate) preserves any text the user
/// directed into the file out-of-band.
fn open_log_file(home: &Path) -> Result<fs::File, LifecycleError> {
    let path = log_path(home);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(LifecycleError::Io)
}

/// Spawn the `rad-artifact-node` daemon detached from the current
/// process.
///
/// The child inherits no stdin, gets stdout/stderr redirected to
/// `<home>/artifacts/node.log`.
///
/// Returns the child handle so the caller can kill it if the node never
/// comes online (otherwise a child stuck mid-bind would be orphaned).
/// On a healthy start the caller drops the handle and the daemon keeps
/// running — on parent exit it reparents to init, which reaps it.
pub fn spawn_detached(home: &Path) -> Result<std::process::Child, LifecycleError> {
    let exe = find_node_bin()?;
    let log = open_log_file(home)?;
    // The Command takes ownership of the writer; clone the fd so both
    // stdout and stderr land in the same file.
    let stderr_dup = log.try_clone()?;

    let mut cmd = std::process::Command::new(exe);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::from(log));
    cmd.stderr(Stdio::from(stderr_dup));
    Ok(cmd.spawn()?)
}

/// Poll the control socket until the node answers a [`Client::is_running`]
/// probe, or `deadline` elapses.
pub fn wait_until_running(socket: &Path, deadline: Duration) -> bool {
    let client = Client::new(socket.to_path_buf());
    let start = Instant::now();
    while start.elapsed() < deadline {
        if client.is_running() {
            return true;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    false
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn rotate_log_moves_current_to_dot_one() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let log = log_path(home);
        let rotated = rotated_log_path(home);

        // First rotation with no log present is a no-op.
        rotate_log(home).unwrap();
        assert!(!log.exists());
        assert!(!rotated.exists());

        // Create a log, rotate — should land at .1.
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        fs::write(&log, b"first run").unwrap();
        rotate_log(home).unwrap();
        assert!(!log.exists());
        assert_eq!(fs::read(&rotated).unwrap(), b"first run");

        // Second rotation drops the older .1 and replaces with the new one.
        fs::write(&log, b"second run").unwrap();
        rotate_log(home).unwrap();
        assert_eq!(fs::read(&rotated).unwrap(), b"second run");
    }

    #[test]
    fn log_path_is_under_artifacts_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let path = log_path(tmp.path());
        let parent = path.parent().unwrap().file_name().unwrap();
        assert_eq!(parent, ARTIFACTS_DIR);
        assert_eq!(path.file_name().unwrap(), "node.log");
    }
}
