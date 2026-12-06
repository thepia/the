//! Lifecycle actions for `the doctor daemon` (SPEC-0007 DOC2): status / start / stop / restart.
//!
//! The socket connection is **not** hand-rolled here: it goes through `thepiad-client`, the single,
//! channel-aware control-socket API the rest of the CLI (`the config`, the dynamic commands) also uses,
//! so `doctor` targets the same per-channel socket (SPEC-0009 CFG2). doctor keeps only the lifecycle /
//! install bits: resolving the `thepiad` binary by path, the content-hash stale check, and spawning it.
//! Non-unix callers see "not running / unsupported" (the client returns an error off-unix).

use std::path::{Path, PathBuf};

/// The binary that hosts the daemon.
pub const BINARY: &str = "thepiad";

/// thepiad's control socket for this channel (SPEC-0009 CFG2), via the shared resolver.
pub fn socket_path() -> PathBuf {
    // The single, channel-aware resolver (SPEC-0009 CFG2), shared with the rest of the CLI via
    // thepiad-client: `--socket` > `THEPIA_DAEMON_SOCKET` > the build channel's default track. So
    // `doctor daemon` operates on the same per-channel socket a dev / release CLI dials.
    thepiad_client::hub_socket_path()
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

/// A content-hash build id of the file at `path` (mirrors `thepiad::build::exe_id`, dep-free). Used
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
    /// The daemon's build channel (release/rc/uat/dev, SPEC-0009 CFG2), so `doctor` can show which
    /// channel's daemon it reached on this track.
    pub channel: String,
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

// ---- control-socket client ----
// doctor speaks no socket protocol of its own: the single connection API is `thepiad-client`
// (channel-aware), which it also shares with `the config` and the dynamic commands. On a non-unix host
// `thepiad_client::request` returns an error, so each of these degrades to "not running".

/// Whether the daemon is reachable on this channel's socket.
pub fn is_running() -> bool {
    thepiad_client::request("status", serde_json::json!({})).is_ok()
}

/// The resident daemon's reported identity + liveness (the `status` edge), via the shared client.
pub fn status() -> Option<Status> {
    let v = thepiad_client::request("status", serde_json::json!({})).ok()?;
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
        channel: s("channel"),
        pid: n("pid"),
        uptime_secs: n("uptime_secs"),
    })
}

/// Ask the daemon to shut down gracefully (the `shutdown` edge; never a hard kill), via the client.
pub fn shutdown() -> bool {
    thepiad_client::request("shutdown", serde_json::json!({})).is_ok()
}

/// The outcome of a lifecycle verb: a one-line operational note for stderr.
pub enum Outcome {
    Noted(String),
    Failed(String),
}

/// Start the daemon if not already running; wait briefly for it to listen.
pub fn start() -> Outcome {
    if is_running() {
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
    if !is_running() {
        return Outcome::Noted("thepiad not running".into());
    }
    if !shutdown() {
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
    if is_running()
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
            // Bind the daemon to the channel socket this CLI dials (SPEC-0009 CFG2), so a dev CLI's
            // daemon lands on thepiad-dev.sock and never the production socket, regardless of how the
            // resolved binary would default on its own.
            .arg("--socket")
            .arg(socket_path())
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
        if is_running() == want {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    is_running() == want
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
            channel: "release".into(),
            pid: 1,
            uptime_secs: 1,
        };
        assert!(!s.is_stale());
    }
}
