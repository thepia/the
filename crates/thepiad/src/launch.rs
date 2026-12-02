//! thepiad's supervisor/launcher role: start other daemons and relate to each the way the owner
//! framed it, as a **sibling**, a **child**, or a **fork**.
//!
//! - **Sibling** — merely STARTED by thepiad, then independent. thepiad does not stop it when thepiad
//!   shuts down; a service manager (launchd/systemd) or the daemon's own self-daemonization owns its
//!   lifecycle. (Kick off agentd, then release it.)
//! - **Child** — STARTED and OWNED by thepiad. Tracked, and **gracefully stopped when thepiad shuts
//!   down**. A child runs foreground (it does not self-daemonize), so the pid thepiad holds is the real
//!   daemon: a SIGTERM reaches it and thepiad can reap it.
//! - **Fork** — a parent-controlled instance of thepiad itself (a worker, ADR-0008). Owned like a
//!   child.
//!
//! Graceful stop is a **SIGTERM** to the pid (universal across the thepia daemons, which install a
//! SIGTERM handler; never `-9`, the daemon-lifecycle rule), sent via a `kill` subprocess (dep-free,
//! mirroring `cli`). On its own shutdown thepiad stops only the daemons it **owns** (children + forks)
//! and **reaps** them so no zombie is left; siblings are deliberately left running.

use std::io;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use crate::singleton::pid_alive;

/// How thepiad relates to a daemon it started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Relationship {
    /// Started, then independent; thepiad does not stop it on shutdown.
    Sibling,
    /// Started and owned; stopped gracefully (and reaped) when thepiad shuts down.
    Child,
    /// A parent-controlled thepiad worker; owned like a child.
    Fork,
}

impl Relationship {
    /// Whether thepiad owns this daemon's lifecycle (and so stops it on its own shutdown).
    pub fn owned(self) -> bool {
        matches!(self, Relationship::Child | Relationship::Fork)
    }
}

/// A daemon thepiad started: its name, pid, relationship, and (retained for owned daemons) the process
/// handle used to reap it after a graceful stop.
#[derive(Debug)]
pub struct Launched {
    pub name: String,
    pub pid: u32,
    pub relationship: Relationship,
    /// Retained so an owned daemon can be reaped after SIGTERM (else `kill -0` keeps seeing the zombie).
    child: Option<Child>,
}

impl Launched {
    /// Whether the started process is still alive.
    pub fn alive(&self) -> bool {
        pid_alive(self.pid)
    }
}

/// thepiad's registry of the daemons it has started. The place the supervisor role lives: start a
/// daemon, track it by relationship, stop + reap the owned ones on shutdown.
#[derive(Default)]
pub struct LaunchManager {
    launched: Vec<Launched>,
}

impl LaunchManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Start `program` with `args` as a new process in its own process group (detached from thepiad's,
    /// so a signal to thepiad's group does not fan to it), relating to it as `rel`. Returns the started
    /// pid. An **owned** daemon (child/fork) must run foreground (not self-daemonize) so this pid stays
    /// the real daemon for a later graceful stop + reap.
    pub fn start(
        &mut self,
        name: &str,
        program: impl AsRef<Path>,
        args: &[String],
        rel: Relationship,
    ) -> io::Result<u32> {
        let mut cmd = Command::new(program.as_ref());
        cmd.args(args);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0); // own process group: thepiad's SIGINT/SIGTERM does not fan to it
        }
        let child = cmd.spawn()?;
        let pid = child.id();
        self.launched.push(Launched {
            name: name.to_string(),
            pid,
            relationship: rel,
            child: Some(child),
        });
        Ok(pid)
    }

    /// Every started daemon (for a `children`/status edge).
    pub fn launched(&self) -> &[Launched] {
        &self.launched
    }

    /// Gracefully stop every daemon thepiad **owns** (child/fork) and reap it; leave siblings running.
    /// Called on thepiad's own graceful shutdown, before the actors/socket are torn down, so children
    /// drain first. SIGTERM, never a hard kill. Siblings stay tracked and running (they reparent to
    /// init when thepiad exits).
    pub fn stop_owned(&mut self) {
        let mut keep = Vec::new();
        for mut l in self.launched.drain(..) {
            if l.relationship.owned() {
                terminate(l.pid);
                if let Some(mut child) = l.child.take() {
                    reap(&mut child);
                }
            } else {
                keep.push(l);
            }
        }
        self.launched = keep;
    }
}

/// Send a graceful SIGTERM to `pid` via `kill -TERM` (best-effort; dep-free). The thepia daemons
/// install a SIGTERM handler and drain, so this is a clean stop, never `-9`.
fn terminate(pid: u32) {
    let _ = Command::new("kill")
        .arg("-TERM")
        .arg(pid.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Reap a terminated child (bounded wait, ~1s), so its pid is freed rather than left a zombie that
/// `kill -0` still reports alive. A child that ignores SIGTERM past the bound is left for the OS.
fn reap(child: &mut Child) {
    for _ in 0..50 {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn sleeper(secs: u32) -> Vec<String> {
        vec![secs.to_string()]
    }

    /// Wait up to ~1s for `pid` to die, so the SIGTERM + reap has time to land.
    fn wait_gone(pid: u32) -> bool {
        for _ in 0..50 {
            if !pid_alive(pid) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        !pid_alive(pid)
    }

    #[test]
    fn owned_child_is_stopped_on_shutdown_sibling_is_left_running() {
        let mut m = LaunchManager::new();
        let child = m
            .start("c", "sleep", &sleeper(30), Relationship::Child)
            .unwrap();
        let sibling = m
            .start("s", "sleep", &sleeper(30), Relationship::Sibling)
            .unwrap();
        assert!(pid_alive(child) && pid_alive(sibling));
        assert_eq!(m.launched().len(), 2);

        m.stop_owned();
        assert!(
            wait_gone(child),
            "owned child is SIGTERMed and reaped on shutdown"
        );
        assert!(pid_alive(sibling), "sibling is left running");
        assert_eq!(m.launched().len(), 1, "only the sibling stays tracked");
        assert_eq!(m.launched()[0].relationship, Relationship::Sibling);

        // Clean up the sibling we deliberately left running (SIGKILL; reaped at process exit).
        let _ = Command::new("kill")
            .arg("-9")
            .arg(sibling.to_string())
            .status();
    }

    #[test]
    fn relationship_ownership() {
        assert!(Relationship::Child.owned());
        assert!(Relationship::Fork.owned());
        assert!(!Relationship::Sibling.owned());
    }
}
