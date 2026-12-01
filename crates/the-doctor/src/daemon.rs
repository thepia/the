//! thepiad control-socket client + lifecycle actions for `the doctor daemon` (SPEC-0007 DOC2).
//!
//! Dep-free of `the-daemon` (keeps the CLI lean): it speaks the control socket directly (4-byte
//! big-endian length prefix + JSON body, matching `the-daemon::socket`) and resolves the `thepiad`
//! binary by path. Unix-only (the daemon is unix); non-unix callers see "not running / unsupported".

use std::path::{Path, PathBuf};

/// The binary that hosts the daemon.
pub const BINARY: &str = "thepiad";

/// thepiad's default control socket. MUST match `thepiad`'s own default (`temp_dir/thepiad.sock`); the
/// alignment to `~/.thepia/run/lsp.sock` is a tracked parity gap (SPEC-0007 / ADR-0008).
pub fn socket_path() -> PathBuf {
    // An env override (honored by `thepiad` too) isolates the socket for a test or dev run.
    if let Some(p) = std::env::var_os("THEPIA_DAEMON_SOCKET") {
        return PathBuf::from(p);
    }
    std::env::temp_dir().join("thepiad.sock")
}

/// Resolve the `thepiad` binary: a sibling of the running `the` executable, else the `thepia use`
/// install at `~/.thepia/bin/thepiad`, else `$PATH`.
pub fn resolve_thepiad() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe()
        && let Some(sibling) = exe.parent().map(|d| d.join(BINARY))
        && sibling.is_file()
    {
        return Some(sibling);
    }
    if let Some(home) = std::env::var_os("HOME") {
        let installed = PathBuf::from(home).join(".thepia").join("bin").join(BINARY);
        if installed.is_file() {
            return Some(installed);
        }
    }
    which(BINARY)
}

fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|p| p.is_file())
}

/// A content-hash build id of the file at `path` (mirrors `the-daemon::build::exe_id`, dep-free). Used
/// to compare the on-disk binary against a resident daemon's reported id (the stale / ensure-fresh
/// signal). `None` if unreadable.
pub fn exe_id(path: &Path) -> Option<String> {
    use std::hash::{Hash, Hasher};
    let bytes = std::fs::read(path).ok()?;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    Some(format!("{:016x}", h.finish()))
}

/// The resident daemon's reported identity + liveness (from the `status` edge).
#[derive(Debug, Clone)]
pub struct Status {
    pub name: String,
    pub version: String,
    pub build_id: String,
    pub pid: u64,
    pub uptime_secs: u64,
}

impl Status {
    /// Whether the on-disk `thepiad` differs from this resident build (ensure-fresh: a restart is due).
    pub fn is_stale(&self) -> bool {
        match resolve_thepiad().as_deref().and_then(exe_id) {
            Some(on_disk) if self.build_id != "unknown" && !self.build_id.is_empty() => {
                on_disk != self.build_id
            }
            _ => false, // indeterminate is never a mismatch
        }
    }
}

// ---- unix control-socket client ----

#[cfg(unix)]
mod sock {
    use super::{Status, socket_path};
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    /// Send one framed JSON `{"op":...}` request and return the parsed reply. `None` if unreachable.
    fn request(op: &str) -> Option<serde_json::Value> {
        let mut s = UnixStream::connect(socket_path()).ok()?;
        s.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
        let body = format!("{{\"op\":\"{op}\"}}");
        let b = body.as_bytes();
        s.write_all(&(b.len() as u32).to_be_bytes()).ok()?;
        s.write_all(b).ok()?;
        s.flush().ok()?;
        let mut len = [0u8; 4];
        s.read_exact(&mut len).ok()?;
        let n = u32::from_be_bytes(len) as usize;
        if n > (1 << 20) {
            return None;
        }
        let mut buf = vec![0u8; n];
        s.read_exact(&mut buf).ok()?;
        serde_json::from_slice(&buf).ok()
    }

    pub fn is_running() -> bool {
        UnixStream::connect(socket_path()).is_ok()
    }

    pub fn status() -> Option<Status> {
        let v = request("status")?;
        let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("?").to_string();
        let n = |k: &str| v.get(k).and_then(|x| x.as_u64()).unwrap_or(0);
        Some(Status {
            name: v
                .get("name")
                .and_then(|x| x.as_str())
                .unwrap_or("thepiad")
                .to_string(),
            version: s("version"),
            build_id: s("build_id"),
            pid: n("pid"),
            uptime_secs: n("uptime_secs"),
        })
    }

    /// Ask the daemon to shut down gracefully (the `shutdown` edge; never a hard kill).
    pub fn shutdown() -> bool {
        request("shutdown").is_some()
    }
}

#[cfg(not(unix))]
mod sock {
    use super::Status;
    pub fn is_running() -> bool {
        false
    }
    pub fn status() -> Option<Status> {
        None
    }
    pub fn shutdown() -> bool {
        false
    }
}

pub use sock::{is_running, status};

/// The outcome of a lifecycle verb: a one-line operational note for stderr.
pub enum Outcome {
    Noted(String),
    Failed(String),
}

/// Start the daemon if not already running; wait briefly for it to listen.
pub fn start() -> Outcome {
    if sock::is_running() {
        return Outcome::Noted("thepiad already running".into());
    }
    let Some(bin) = resolve_thepiad() else {
        return Outcome::Failed(
            "cannot find `thepiad` to start (install with `the use +language-server`)".into(),
        );
    };
    match spawn_detached(&bin) {
        Ok(()) => {
            if wait_until(true) {
                Outcome::Noted(format!("started thepiad ({})", bin.display()))
            } else {
                Outcome::Failed("started thepiad but it did not begin listening in time".into())
            }
        }
        Err(e) => Outcome::Failed(format!("could not start thepiad: {e}")),
    }
}

/// Gracefully stop the daemon over the control socket (never a hard kill); wait for it to release.
pub fn stop() -> Outcome {
    if !sock::is_running() {
        return Outcome::Noted("thepiad not running".into());
    }
    if !sock::shutdown() {
        return Outcome::Failed("could not reach thepiad to request shutdown".into());
    }
    if wait_until(false) {
        Outcome::Noted("stopped thepiad".into())
    } else {
        Outcome::Failed("requested shutdown but thepiad is still listening".into())
    }
}

/// Stop (if running) then start.
pub fn restart() -> Outcome {
    if sock::is_running()
        && let Outcome::Failed(e) = stop()
    {
        return Outcome::Failed(e);
    }
    match start() {
        Outcome::Noted(_) => Outcome::Noted("restarted thepiad".into()),
        other => other,
    }
}

/// Spawn `thepiad` detached (its own process group), stdio silenced. Unix; a no-op error elsewhere.
fn spawn_detached(bin: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};
        Command::new(bin)
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = bin;
        Err(std::io::Error::other("daemon control is unix-only"))
    }
}

/// Poll up to ~5s until `is_running()` matches `want`.
fn wait_until(want: bool) -> bool {
    for _ in 0..100 {
        if sock::is_running() == want {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    sock::is_running() == want
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exe_id_is_deterministic_and_content_sensitive() {
        let dir = std::env::temp_dir().join(format!("the-doctor-exe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b) = (dir.join("a"), dir.join("b"));
        std::fs::write(&a, b"xy").unwrap();
        std::fs::write(&b, b"xy").unwrap();
        assert_eq!(exe_id(&a), exe_id(&b));
        std::fs::write(&b, b"zz").unwrap();
        assert_ne!(exe_id(&a), exe_id(&b));
        assert_eq!(exe_id(&dir.join("absent")), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_is_indeterminate_safe() {
        // An unknown/empty resident id is never treated as a mismatch (churn-guard).
        let s = Status {
            name: "thepiad".into(),
            version: "0.5.0".into(),
            build_id: "unknown".into(),
            pid: 1,
            uptime_secs: 1,
        };
        assert!(!s.is_stale());
    }
}
