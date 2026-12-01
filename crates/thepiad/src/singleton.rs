//! Single-instance guard for thepiad, robust to a moved control socket (the orphan hazard, the
//! product-id-migration rule). The socket `bind` already refuses a second listener, but a socket-path
//! move (a base-dir rename) orphans the old daemon the bind check can no longer see. A pidfile at a
//! stable path is the independent guard: a second start refuses if the recorded pid is still alive,
//! else takes over a stale file. The guard removes the pidfile on drop.
//!
//! Dep-free: liveness is a `kill -0 <pid>` subprocess (mirrors `cli`'s precedent of shelling `kill`
//! rather than pulling `libc` into the public crate).

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The outcome of [`acquire`].
pub enum Acquire {
    /// This process now holds the single-instance lock; keep the guard for the process lifetime.
    Acquired(SingletonGuard),
    /// Another live instance holds it (its pid).
    Held(u32),
}

/// Holds the pidfile for this process; removes it on drop (only if it still records our pid, so a
/// newer instance's file is never deleted).
pub struct SingletonGuard {
    path: PathBuf,
    pid: u32,
}

impl Drop for SingletonGuard {
    fn drop(&mut self) {
        if let Ok(s) = std::fs::read_to_string(&self.path)
            && s.trim().parse::<u32>().ok() == Some(self.pid)
        {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Acquire the single-instance lock recorded at `pidfile`. Returns [`Acquire::Held`] if a live daemon
/// already holds it, else writes our pid and returns the guard.
pub fn acquire(pidfile: &Path) -> io::Result<Acquire> {
    if let Ok(s) = std::fs::read_to_string(pidfile)
        && let Ok(pid) = s.trim().parse::<u32>()
        && pid_alive(pid)
    {
        return Ok(Acquire::Held(pid));
    }
    // Absent or stale (dead pid): take it over.
    if let Some(dir) = pidfile.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let pid = std::process::id();
    std::fs::write(pidfile, pid.to_string())?;
    Ok(Acquire::Acquired(SingletonGuard {
        path: pidfile.to_path_buf(),
        pid,
    }))
}

/// Whether `pid` is a live process we can signal, via `kill -0` (sends no signal, only checks).
pub fn pid_alive(pid: u32) -> bool {
    Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("thepiad-singleton-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d.join("thepiad.pid")
    }

    /// A pid that is definitely dead: spawn `true`, reap it, reuse its (now-free) pid.
    fn dead_pid() -> u32 {
        let mut c = Command::new("true").spawn().unwrap();
        let pid = c.id();
        let _ = c.wait();
        pid
    }

    #[test]
    fn acquire_takes_a_free_lock_then_sees_itself_held_then_releases_on_drop() {
        let pf = tmp("flow");
        // Free -> Acquired, pidfile written with our pid.
        let g = match acquire(&pf).unwrap() {
            Acquire::Acquired(g) => g,
            Acquire::Held(pid) => panic!("unexpectedly Held by {pid}"),
        };
        assert_eq!(
            std::fs::read_to_string(&pf).unwrap().trim(),
            std::process::id().to_string()
        );
        // A second acquire sees OUR (live) pid -> Held.
        match acquire(&pf).unwrap() {
            Acquire::Held(pid) => assert_eq!(pid, std::process::id()),
            Acquire::Acquired(_) => panic!("should be Held while we hold it"),
        }
        // Drop removes the pidfile (it still records our pid).
        drop(g);
        assert!(!pf.exists(), "pidfile removed on drop");
        let _ = std::fs::remove_dir_all(pf.parent().unwrap());
    }

    #[test]
    fn a_stale_dead_pidfile_is_taken_over() {
        let pf = tmp("stale");
        std::fs::write(&pf, dead_pid().to_string()).unwrap();
        // A dead recorded pid is stale -> we take it over.
        assert!(matches!(acquire(&pf).unwrap(), Acquire::Acquired(_)));
        let _ = std::fs::remove_dir_all(pf.parent().unwrap());
    }
}
