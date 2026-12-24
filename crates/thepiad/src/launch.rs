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

use std::collections::VecDeque;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{Mutex, watch};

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

    /// Every started daemon (for a `children`/status op).
    pub fn launched(&self) -> &[Launched] {
        &self.launched
    }

    /// Record (or update) the live pid of a **supervised** daemon by name (SUP10): the supervisor owns
    /// the process handle and reaps it itself, so the registry entry carries no `Child` (unlike
    /// [`start`](Self::start), which is the on-demand `launch` op's path). Upserts by name so a relaunch
    /// reflects the new pid for the `children`/`daemons` ops.
    pub fn register(&mut self, name: &str, pid: u32, rel: Relationship) {
        if let Some(l) = self.launched.iter_mut().find(|l| l.name == name) {
            l.pid = pid;
            l.relationship = rel;
            l.child = None;
        } else {
            self.launched.push(Launched {
                name: name.to_string(),
                pid,
                relationship: rel,
                child: None,
            });
        }
    }

    /// Drop a supervised daemon's registry entry by name (its supervisor has stopped tracking it).
    pub fn remove(&mut self, name: &str) {
        self.launched.retain(|l| l.name != name);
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

/// Bounded restart policy for the SUP10 liveness watch (SUP2 meltdown-cap + backoff). A crash triggers a
/// relaunch after an exponential backoff (`initial`, doubling, capped at `max`); more than `meltdown_max`
/// restarts within `meltdown_window` trips the cap and the supervisor **gives up** rather than looping
/// (so a wedged board / a daemon that exits instantly, e.g. a singleton conflict, does not thrash). The
/// backoff **resets** once a daemon has stayed up at least `reset_after` (it was healthy, not crash-looping).
#[derive(Debug, Clone, Copy)]
pub struct RestartPolicy {
    pub initial: Duration,
    pub max: Duration,
    pub meltdown_window: Duration,
    pub meltdown_max: u32,
    pub reset_after: Duration,
}

impl Default for RestartPolicy {
    fn default() -> Self {
        Self {
            initial: Duration::from_millis(200),
            max: Duration::from_secs(30),
            meltdown_window: Duration::from_secs(60),
            meltdown_max: 5,
            reset_after: Duration::from_secs(10),
        }
    }
}

/// How often an adopted daemon is checked for having exited.
const ADOPTED_CHECK: Duration = Duration::from_secs(1);

/// The command line of a live process, arguments joined by spaces, read from `/proc`.
#[cfg(not(target_os = "macos"))]
fn command_line(pid: u32) -> Option<String> {
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let args = String::from_utf8_lossy(&raw).replace('\0', " ");
    Some(args.trim_end().to_string())
}

/// The command line of a live process, arguments joined by spaces, asked of the kernel. Running `ps`
/// instead fails inside a sandbox, which refuses to start a setuid program.
#[cfg(target_os = "macos")]
fn command_line(pid: u32) -> Option<String> {
    let mut size: libc::c_int = 0;
    let mut len = std::mem::size_of_val(&size);
    let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
    // SAFETY: `size` is a live `c_int` and `len` is its size in bytes.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            (&raw mut size).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return None;
    }
    let mut buf = vec![0u8; usize::try_from(size).ok()?];
    let mut len = buf.len();
    let mut mib = [
        libc::CTL_KERN,
        libc::KERN_PROCARGS2,
        libc::c_int::try_from(pid).ok()?,
    ];
    // SAFETY: `buf` is writable for the `len` bytes passed, and the kernel writes no more than that.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return None;
    }
    parse_procargs(buf.get(..len)?)
}

/// `KERN_PROCARGS2` gives the argument count, the executable path padded with NULs, then each argument
/// ending in a NUL, then the environment.
#[cfg(target_os = "macos")]
fn parse_procargs(raw: &[u8]) -> Option<String> {
    let (count, rest) = raw.split_first_chunk::<4>()?;
    let count = usize::try_from(i32::from_ne_bytes(*count)).ok()?;
    let rest = &rest[rest.iter().position(|&b| b == 0)?..];
    let rest = &rest[rest.iter().position(|&b| b != 0)?..];
    let args: Vec<_> = rest
        .split(|&b| b == 0)
        .take(count)
        .map(String::from_utf8_lossy)
        .collect();
    Some(args.join(" "))
}

/// The pid in `record`, if that process is alive and was started from `program` (a reused pid is not).
fn running_instance(record: &Path, program: &Path) -> Option<u32> {
    let pid: u32 = std::fs::read_to_string(record).ok()?.trim().parse().ok()?;
    let args = command_line(pid)?;
    let rest = args.strip_prefix(program.to_str()?)?;
    (rest.is_empty() || rest.starts_with(' ')).then_some(pid)
}

/// Supervise one configured daemon for thepiad's lifetime (SPEC-0009 SUP10): spawn it, and on an
/// **unexpected exit** relaunch it with the bounded `policy` backoff, until thepiad shuts down. Detection
/// is **event-driven** (`tokio::process::Child::wait`, a `SIGCHLD`/pidfd-backed exit future, not a poll).
/// Each exit is reaped by that `wait`, so no zombie survives (the gap the first increment had). On
/// thepiad's shutdown (the `shutdown` watch flips true): an **owned** Child/Fork is SIGTERM-reaped; a
/// **Sibling** is left running (it outlives a hub restart). The daemon is registered in `registry` by
/// name on each (re)launch so the `children`/`daemons` ops see the current pid.
///
/// A **Sibling** outlives thepiad, so its pid is kept in `record`; a restarted thepiad adopts that
/// process while it is still running the same program, instead of starting a second copy.
///
/// This covers the `died` signal (and reaping). The `alive-but-wedged` periodic liveness ping (SUP10 (c))
/// needs a per-daemon health probe and is a tracked follow-up; the `connected-but-gone` signal is the
/// router's provider-drop path (SUP9), not here.
#[allow(clippy::too_many_arguments)]
pub async fn supervise(
    name: String,
    program: PathBuf,
    args: Vec<String>,
    rel: Relationship,
    registry: Arc<Mutex<LaunchManager>>,
    mut shutdown: watch::Receiver<bool>,
    policy: RestartPolicy,
    record: Option<PathBuf>,
) {
    let record = record.filter(|_| rel == Relationship::Sibling);
    if let Some(record) = &record
        && let Some(pid) = running_instance(record, &program)
    {
        registry.lock().await.register(&name, pid, rel);
        eprintln!("thepiad: adopted running {name} (pid {pid})");
        // Not our child, so there is no exit event to await.
        while pid_alive(pid) {
            tokio::select! {
                _ = tokio::time::sleep(ADOPTED_CHECK) => {}
                _ = shutdown.changed() => {
                    registry.lock().await.remove(&name);
                    return;
                }
            }
        }
        registry.lock().await.remove(&name);
        eprintln!("thepiad: {name} exited; relaunching");
    }
    let mut backoff = policy.initial;
    let mut recent: VecDeque<Instant> = VecDeque::new();
    loop {
        if *shutdown.borrow() {
            break;
        }
        let spawned_at = Instant::now();
        let mut child = {
            let mut cmd = tokio::process::Command::new(&program);
            cmd.args(&args);
            #[cfg(unix)]
            cmd.process_group(0); // own process group (thepiad's SIGINT/SIGTERM does not fan to it)
            match cmd.spawn() {
                Ok(c) => c,
                Err(e) => {
                    // Cannot even spawn (missing binary, bad path): report and stop; relaunching a
                    // path that will never spawn would just burn the meltdown budget.
                    eprintln!("thepiad: could not launch {name}: {e}");
                    registry.lock().await.remove(&name);
                    break;
                }
            }
        };
        let pid = child.id().unwrap_or(0);
        registry.lock().await.register(&name, pid, rel);
        eprintln!("thepiad: launched {name} (pid {pid})");
        if let Some(record) = &record
            && let Err(e) = std::fs::write(record, pid.to_string())
        {
            eprintln!("thepiad: cannot record {name}'s pid, a restart would start it again: {e}");
        }

        tokio::select! {
            _ = child.wait() => {
                // The process exited (reaped by `wait`). Drop the stale registry entry.
                registry.lock().await.remove(&name);
                if *shutdown.borrow() {
                    break;
                }
                // Healthy-uptime reset: a daemon that ran a good while then exited is not crash-looping.
                if spawned_at.elapsed() >= policy.reset_after {
                    backoff = policy.initial;
                    recent.clear();
                }
                // Meltdown cap (SUP2): too many restarts within the window -> give up, do not thrash.
                let now = Instant::now();
                recent.push_back(now);
                while recent.front().is_some_and(|t| now.duration_since(*t) > policy.meltdown_window) {
                    recent.pop_front();
                }
                if recent.len() as u32 > policy.meltdown_max {
                    eprintln!(
                        "thepiad: {name} exited {} times within {:?}; giving up (SUP2 meltdown cap)",
                        recent.len(),
                        policy.meltdown_window
                    );
                    break;
                }
                eprintln!("thepiad: {name} exited; relaunching in {backoff:?}");
                // Back off, but wake early if thepiad starts shutting down during the wait.
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    _ = shutdown.changed() => {}
                }
                backoff = (backoff * 2).min(policy.max);
            }
            _ = shutdown.changed() => {
                // thepiad is shutting down. Owned (Child/Fork): SIGTERM + reap. Sibling: leave running.
                if rel.owned() {
                    terminate(pid);
                    let _ = child.wait().await;
                }
                registry.lock().await.remove(&name);
                break;
            }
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

    // ---- SUP10 liveness watch (supervise): restart-on-crash, meltdown cap, shutdown semantics ----

    fn registry() -> Arc<Mutex<LaunchManager>> {
        Arc::new(Mutex::new(LaunchManager::new()))
    }

    /// Poll the registry until `name` has a registered pid (up to ~2s), returning it.
    async fn await_pid(reg: &Arc<Mutex<LaunchManager>>, name: &str) -> u32 {
        for _ in 0..200 {
            if let Some(l) = reg.lock().await.launched().iter().find(|l| l.name == name) {
                return l.pid;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("`{name}` never registered");
    }

    /// A daemon that exits instantly is relaunched, reaped each time, and the **meltdown cap** trips so
    /// the supervisor gives up rather than looping forever; it leaves no registry entry behind.
    #[tokio::test]
    async fn crash_looping_daemon_trips_the_meltdown_cap_and_gives_up() {
        let reg = registry();
        let (_sd_tx, sd_rx) = watch::channel(false);
        let policy = RestartPolicy {
            initial: Duration::from_millis(1),
            max: Duration::from_millis(2),
            meltdown_window: Duration::from_secs(60),
            meltdown_max: 2,
            reset_after: Duration::from_secs(3600), // never reset in this test
        };
        // `true` exits 0 immediately -> each relaunch re-exits -> the cap (2) trips on the 3rd exit.
        let task = tokio::spawn(supervise(
            "crasher".into(),
            "true".into(),
            vec![],
            Relationship::Sibling,
            reg.clone(),
            sd_rx,
            policy,
            None,
        ));
        // It must GIVE UP on its own (not loop): the task completes without us signalling shutdown.
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("supervisor should give up after the meltdown cap, not loop")
            .expect("supervisor task panicked");
        assert!(
            reg.lock().await.launched().is_empty(),
            "a given-up daemon leaves no registry entry (reaped, not a zombie)"
        );
    }

    /// On thepiad shutdown a **Sibling** is left running (not stopped), and its registry entry is cleared.
    #[tokio::test]
    async fn sibling_is_left_running_on_shutdown() {
        let reg = registry();
        let (sd_tx, sd_rx) = watch::channel(false);
        let task = tokio::spawn(supervise(
            "sib".into(),
            "sleep".into(),
            vec!["30".into()],
            Relationship::Sibling,
            reg.clone(),
            sd_rx,
            RestartPolicy::default(),
            None,
        ));
        let pid = await_pid(&reg, "sib").await;
        sd_tx.send(true).unwrap(); // thepiad shutting down
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("supervisor should return on shutdown")
            .unwrap();
        assert!(pid_alive(pid), "a Sibling outlives thepiad's shutdown");
        assert!(
            reg.lock().await.launched().is_empty(),
            "entry cleared on shutdown"
        );
        let _ = Command::new("kill").arg("-9").arg(pid.to_string()).status();
    }

    /// On thepiad shutdown an owned **Child** is SIGTERM-reaped (gone, no zombie).
    #[tokio::test]
    async fn owned_child_is_reaped_on_shutdown() {
        let reg = registry();
        let (sd_tx, sd_rx) = watch::channel(false);
        let task = tokio::spawn(supervise(
            "chld".into(),
            "sleep".into(),
            vec!["30".into()],
            Relationship::Child,
            reg.clone(),
            sd_rx,
            RestartPolicy::default(),
            None,
        ));
        let pid = await_pid(&reg, "chld").await;
        sd_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("supervisor should return on shutdown")
            .unwrap();
        // Give the SIGTERM a moment to land, then assert the child is gone.
        assert!(
            wait_gone(pid),
            "an owned Child is SIGTERM-reaped on shutdown"
        );
        assert!(
            reg.lock().await.launched().is_empty(),
            "entry cleared on shutdown"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn process_arguments_are_parsed_without_the_path_or_environment() {
        let mut raw = 2i32.to_ne_bytes().to_vec();
        raw.extend_from_slice(b"/bin/sleep\0\0\0sleep\x0030\0HOME=/x\0");
        assert_eq!(parse_procargs(&raw).as_deref(), Some("sleep 30"));
        assert_eq!(parse_procargs(&raw[..3]), None);
    }

    #[tokio::test]
    async fn a_restart_adopts_a_running_sibling_instead_of_starting_another() {
        let record = std::env::temp_dir().join(format!("thepiad-adopt-{}.pid", std::process::id()));
        let mut earlier = Command::new("sleep").arg("30").spawn().unwrap();
        std::fs::write(&record, earlier.id().to_string()).unwrap();
        // Linux can return from `spawn` before the new process's arguments are readable.
        for _ in 0..300 {
            if running_instance(&record, Path::new("sleep")).is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let reg = registry();
        let (sd_tx, sd_rx) = watch::channel(false);
        let task = tokio::spawn(supervise(
            "adopted".into(),
            "sleep".into(),
            vec!["30".into()],
            Relationship::Sibling,
            reg.clone(),
            sd_rx,
            RestartPolicy::default(),
            Some(record.clone()),
        ));
        let first = await_pid(&reg, "adopted").await;
        assert_eq!(
            first,
            earlier.id(),
            "the running instance is adopted; its arguments read as {:?}",
            command_line(earlier.id())
        );

        // Once it exits, the daemon is launched again and the record follows.
        earlier.kill().unwrap();
        earlier.wait().unwrap();
        let mut next = first;
        for _ in 0..300 {
            if let Some(l) = reg.lock().await.launched().first()
                && l.pid != first
            {
                next = l.pid;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_ne!(next, first, "relaunched after the adopted process exited");
        assert_eq!(std::fs::read_to_string(&record).unwrap(), next.to_string());

        sd_tx.send(true).unwrap();
        task.await.unwrap();
        let _ = Command::new("kill").arg(next.to_string()).status();
        let _ = std::fs::remove_file(&record);
    }

    #[test]
    fn a_reused_pid_is_not_mistaken_for_the_daemon() {
        let record =
            std::env::temp_dir().join(format!("thepiad-reused-{}.pid", std::process::id()));
        std::fs::write(&record, std::process::id().to_string()).unwrap();
        assert_eq!(
            running_instance(&record, Path::new("/no/such/daemon")),
            None
        );
        let _ = std::fs::remove_file(&record);
    }
}
