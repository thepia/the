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

/// Resolve the `thepiad` binary (sibling of the running `the`, else `~/.thepia/bin/thepiad`, else
/// `$PATH`). Delegates to `thepiad-client` so autostart (CFG6) and explicit `doctor daemon start` share
/// one resolution rule.
pub fn resolve_thepiad() -> Option<PathBuf> {
    thepiad_client::resolve_daemon_binary()
}

/// Read a binary's version by running `<path> --version` and taking the trailing dotted-number token
/// (`thepia 0.6.0` -> `0.6.0`). `None` if it cannot be run, exits non-zero, or prints nothing
/// version-like. Used by the DOC7 stale-install check. (Note: for a re-exec'ing binary this reports the
/// re-exec target's version, which is exactly what we want — the code that actually runs.)
pub fn binary_version(path: &Path) -> Option<String> {
    let out = std::process::Command::new(path)
        .arg("--version")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    text.split_whitespace()
        .rev()
        .find(|tok| {
            let core = tok.split('-').next().unwrap_or(tok);
            core.contains('.')
                && core
                    .split('.')
                    .all(|p| p.chars().all(|c| c.is_ascii_digit()) && !p.is_empty())
        })
        .map(|s| s.to_string())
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
            "cannot find `thepiad` to start (install with `the use +vscode`)".into(),
        );
    };
    // The same launcher autostart uses (CFG6): the user-home launch template if set, else a detached
    // spawn bound to this channel's socket. So an explicit start also honors a host install's template.
    match thepiad_client::launch_daemon(&bin) {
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
