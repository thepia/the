//! The `thepiad` daemon entry point as a **library function** ([`run`]), so both `the`'s bin and a host
//! overlay (the `cli` binary) build the **same** daemon rather than forking its `main` (WORK-0046 thin
//! crate; WORK-0094 "cli ships thepiad"). The bin is `fn main() { thepiad::run() }`; a host that adds an
//! overlay (identity / signing / mesh, IMPL4) will grow a `run_with(..)` seam beside this.
//!
//! Increment 2 behavior: a resident daemon serving the control socket. It spawns the actor core, binds
//! the single-instance control socket, serves the ops, and shuts down gracefully on SIGINT/SIGTERM
//! (draining the server, releasing the socket). `--lsp` runs the agent-config language server over
//! stdio; `--version`/`--help` are plain non-daemon modes; behind the `conformance` cargo feature,
//! `--emit-conformance`/`--perf` are dev probes.

use std::path::PathBuf;
use std::sync::Arc;

use ractor::Actor;
use tokio::sync::watch;

use crate::launch::{LaunchManager, Relationship};
use crate::socket::{self, Core, DaemonInfo, OpRegistry};
use crate::{Echo, Ticker};

/// A daemon the host overlay wants thepiad to launch **on startup** and supervise (the IMPL4 overlay
/// seam, WORK-0094). Distinct from the on-demand `launch` op (which wires a *provider* child with a
/// dial-back socket): a startup child is launched with its own normal args and, as a [`Relationship::Child`],
/// is SIGTERM-reaped when thepiad shuts down (never `-9`, the daemon-lifecycle rule). The cli overlay
/// uses exactly one of these to make thepiad own `agentd`'s lifecycle, with `agentd` otherwise unchanged.
#[derive(Debug, Clone)]
pub struct ChildSpec {
    /// Tracking name shown by the `children` op.
    pub name: String,
    /// The daemon binary to run.
    pub program: PathBuf,
    /// Its normal arguments (NOT a thepiad dial-back `--socket`; a startup child is not a provider).
    pub args: Vec<String>,
    /// How thepiad relates to it (the cli overlay uses `Child`, per the Option A supervised-children model).
    pub relationship: Relationship,
}

/// How a host overlay parameterizes the daemon beyond the stock `the` binary (WORK-0094). Today it is
/// just the startup children and the shipping binary's version; identity / signing / mesh overlay fields
/// grow here as IMPL4 lands. `Default` auto-launches no children and reports this lib crate's version,
/// so `the`'s own `run()` behaves exactly as before. A host overlay that is a SEPARATE crate (the cli's
/// `thepiad` bin) sets `version` to ITS own `env!("CARGO_PKG_VERSION")`, so the binary it ships reports
/// its own version rather than this library's: version/identity are properties of the shipping binary.
#[derive(Debug, Clone)]
pub struct StartupConfig {
    /// Daemons to launch and supervise as soon as the control socket is bound.
    pub children: Vec<ChildSpec>,
    /// The version `thepiad --version` prints. Owned by the shipping bin crate (its `CARGO_PKG_VERSION`),
    /// defaulting to this library crate's version for `the`'s own bin.
    pub version: &'static str,
    /// How a host bin **extends** thepiad's one subject registry (SPEC-0009 CAP13 / SPEC-0007 SUBJ1/SUBJ6).
    /// thepiad always seeds the registry with `the_use::SubjectRegistry::with_builtins()` (the public
    /// built-ins `the` ships) and then applies this function, so there is exactly ONE registry and the
    /// built-ins are seeded in one place. `the`'s own bin uses [`no_extra_subjects`] (the identity: register
    /// nothing more); a host bin (the cli's `thepiad`) passes a function that `.register(..)`s its OWN
    /// private subjects (identity / icloud / mesh) onto the built-ins, so those subjects are implemented
    /// *in thepiad*, not the client, and a private consumer never re-seeds or forks the registry.
    pub extend_subjects: fn(the_use::SubjectRegistry) -> the_use::SubjectRegistry,
}

/// The identity registry extension: register nothing beyond the built-ins. `the`'s own bin uses this, so
/// its thepiad holds exactly the public built-in subjects. A host bin replaces it to contribute more.
pub fn no_extra_subjects(reg: the_use::SubjectRegistry) -> the_use::SubjectRegistry {
    reg
}

impl Default for StartupConfig {
    fn default() -> Self {
        Self {
            children: Vec::new(),
            version: VERSION,
            extend_subjects: no_extra_subjects,
        }
    }
}

fn socket_path() -> PathBuf {
    // Delegate to the shared resolver: `--socket` > `THEPIA_DAEMON_SOCKET` > the build channel's default
    // track (SPEC-0009 CFG2), so a `-dev` daemon binds `thepiad-dev.sock` and never the production
    // socket, and the daemon and client agree on the path for a given channel.
    tractor::hub_socket_path()
}

/// Where a supervised daemon's pid is kept, beside the control socket (so it is per track):
/// `thepiad.sock` + `agentd` -> `thepiad.agentd.pid`.
fn child_record(socket: &std::path::Path, name: &str) -> PathBuf {
    socket.with_extension(format!("{name}.pid"))
}

/// The single-instance pidfile, beside the control socket (`thepiad.sock` -> `thepiad.pid`). Robust to a
/// moved socket path: the pidfile is the independent guard against an orphaned daemon.
fn pid_path() -> PathBuf {
    socket_path().with_extension("pid")
}

async fn wait_for_shutdown() {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = match signal(SignalKind::terminate()) {
        Ok(s) => s,
        Err(_) => {
            let _ = tokio::signal::ctrl_c().await;
            return;
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}

async fn run_daemon(config: StartupConfig) {
    let path = socket_path();

    // Install the process-global stall watchdog before the actors come up, so each actor handler is
    // timed and a blocking/CPU-bound handler is detected and attributable (observable via the `stalls`
    // op). A handler at/over 100ms blocks a tokio worker long enough to starve peers.
    crate::watchdog::install(std::time::Duration::from_millis(100));

    let (echo, _eh) = Actor::spawn(None, Echo, ()).await.expect("spawn echo");
    let (ticker, _th) = Actor::spawn(None, Ticker, ()).await.expect("spawn ticker");
    // The router actor (SPEC-0009 IMPL3): the hub's routing core for daemon-provided commands.
    let (router, _rh) = Actor::spawn(None, tractor::Router, ())
        .await
        .expect("spawn router");
    // Build thepiad's ONE subject registry (built-ins + the host bin's extension, SPEC-0007 SUBJ1) and
    // register each subject as an in-process capability on the router (SPEC-0009 CAP13): thepiad is their
    // implementing daemon (SPEC-0007 SUBJ6), so `use`/`doctor` reach them through the actor protocol like
    // any capability.
    socket::register_subjects(&router, config.extend_subjects).await;

    // The daemon's lifecycle context: a shutdown signal the `shutdown` op can fire, and the launcher
    // registry (thepiad's supervisor role) shared between the `children` op and the shutdown path.
    let (sd_tx, sd_rx) = watch::channel(false);
    let launches = Arc::new(tokio::sync::Mutex::new(LaunchManager::new()));
    let core = Core {
        echo: echo.clone(),
        ticker: ticker.clone(),
        info: Arc::new(DaemonInfo::detect()),
        started: std::time::Instant::now(),
        shutdown: sd_tx.clone(),
        launches: launches.clone(),
        router: router.clone(),
        socket: path.clone(),
        config: Arc::new(tokio::sync::Mutex::new(crate::config_store())),
        subjects_extend: config.extend_subjects,
    };

    let listener = match socket::bind(&path).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("thepiad: cannot bind {}: {e}", path.display());
            return;
        }
    };
    eprintln!("thepiad: listening on {}", path.display());

    let registry = Arc::new(OpRegistry::with_builtins());
    let server = tokio::spawn(socket::serve(listener, core, registry, sd_rx));

    // The control socket is bound, so supervise each configured startup daemon now (SUP10): one task
    // per daemon relaunches it on crash with a bounded backoff, reaps each exit, and watches the shared
    // shutdown signal. A child can dial thepiad immediately if it needs to.
    let mut supervisors = Vec::with_capacity(config.children.len());
    for c in &config.children {
        supervisors.push(tokio::spawn(crate::launch::supervise(
            c.name.clone(),
            c.program.clone(),
            c.args.clone(),
            c.relationship,
            launches.clone(),
            sd_tx.subscribe(),
            crate::launch::RestartPolicy::default(),
            Some(child_record(&path, &c.name)),
        )));
    }

    // Stop on a signal (SIGINT/SIGTERM) OR an op-requested `shutdown` (which sets the same signal).
    let mut op_shutdown = sd_tx.subscribe();
    tokio::select! {
        _ = wait_for_shutdown() => { let _ = sd_tx.send(true); }
        _ = op_shutdown.changed() => {}
    }

    eprintln!("thepiad: shutting down");
    // The supervisors see the shutdown signal and stop/reap their daemons (a Sibling is left running, an
    // owned Child/Fork is SIGTERM-reaped, SUP10); wait for them to finish before tearing down the core.
    for h in supervisors {
        let _ = h.await;
    }
    // Any on-demand `launch`-op children (not supervised startup daemons) are stopped + reaped here.
    launches.lock().await.stop_owned();
    let _ = server.await;
    echo.stop(None);
    ticker.stop(None);
    router.stop(None);
    let _ = std::fs::remove_file(&path);
}

const VERSION: &str = env!("CARGO_PKG_VERSION");

const USAGE: &str = "thepiad — the Thepia communications-hub daemon

USAGE:
    thepiad [--socket <path>]   run the daemon, serving the control socket
    thepiad --lsp               run the agent-config language server over stdio (VS Code)
    thepiad --version, -V       print the version
    thepiad --help, -h          print this help
";

/// The stock daemon entry point: `the`'s own bin calls this. Reads the `daemons` config key (SUP10)
/// with **no** host default, so stock `the` (which ships no sibling daemons) starts whatever the user
/// configured, or nothing.
pub fn run() {
    // `the`'s own bin: report this crate's version (the thepiad lib crate version).
    run_with_defaults(&[], VERSION);
}

/// Daemon entry point for a host overlay that has a **default** daemon set (the cli: `["agentd","hwd"]`).
/// Reads the `daemons` config key; if it is unset/empty, falls back to `default`. Each entry is resolved
/// to its binary ([`resolve_daemon_path`]) and started as a monitored [`Relationship::Sibling`] (SUP10).
///
/// `version` is the string `thepiad --version` prints. A host overlay in a SEPARATE crate (the cli's
/// `thepiad` bin) passes its OWN `env!("CARGO_PKG_VERSION")` so the binary it ships reports its own
/// version, not this library's. `the`'s own bin passes this crate's [`VERSION`].
pub fn run_with_defaults(default: &[&str], version: &'static str) {
    run_with_defaults_extend(default, version, no_extra_subjects);
}

/// Like [`run_with_defaults`] but the host bin **extends** thepiad's one subject registry (SPEC-0009
/// CAP13 / SPEC-0007 SUBJ1): thepiad seeds `with_builtins()` and applies `extend_subjects`, so the cli's
/// `thepiad` passes `|reg| reg.register(..its private subjects..)` and those subjects are implemented **in
/// thepiad** and reached over the actor protocol like any capability. The host never re-seeds the
/// built-ins, so there is exactly one registry. `the`'s own bin uses [`run_with_defaults`] ([`no_extra_subjects`]).
pub fn run_with_defaults_extend(
    default: &[&str],
    version: &'static str,
    extend_subjects: fn(the_use::SubjectRegistry) -> the_use::SubjectRegistry,
) {
    let mut config = daemons_startup(default);
    config.version = version;
    config.extend_subjects = extend_subjects;
    run_with(config);
}

/// Build the [`StartupConfig`] from the `daemons` config key (SUP10 / CFG7): the configured array of
/// names-or-paths, or `default` when unset/empty, each resolved by [`resolve_daemon_path`] into a
/// `Sibling` [`ChildSpec`]. Existence is **not** checked here: a missing binary is reported (and skipped)
/// at launch (by [`crate::launch::supervise`]), so a configured-but-absent daemon is an honest launch error,
/// not a silent omission.
pub fn daemons_startup(default: &[&str]) -> StartupConfig {
    let configured = crate::config_store()
        .get_array("daemons")
        .unwrap_or_default();
    let entries: Vec<String> = if configured.is_empty() {
        default.iter().map(|s| s.to_string()).collect()
    } else {
        configured
    };
    if entries.is_empty() {
        return StartupConfig::default();
    }
    let Some(exe_dir) = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(std::path::Path::to_path_buf))
    else {
        eprintln!("thepiad: cannot resolve own binary dir; starting no daemons");
        return StartupConfig::default();
    };
    let children = entries
        .iter()
        .map(|e| ChildSpec {
            name: daemon_name(e),
            program: resolve_daemon_path(e, &exe_dir),
            args: Vec::new(),
            relationship: Relationship::Sibling,
        })
        .collect();
    // `version` is filled in by the caller (`run_with_defaults`) from the shipping bin's crate version;
    // `..Default::default()` carries this lib crate's version as the fallback.
    StartupConfig {
        children,
        ..Default::default()
    }
}

/// Resolve one `daemons` entry to its binary path (SPEC-0009 CFG7, the four-form locator): an **absolute**
/// path as-is; a **`~/`** path expanded against `$HOME`; a path containing `/` **relative** to the thepiad
/// binary's directory; and a bare **name** to the product's sibling daemon `thepia-<name>` beside the
/// thepiad binary.
fn resolve_daemon_path(entry: &str, exe_dir: &std::path::Path) -> PathBuf {
    if let Some((rest, home)) = entry
        .strip_prefix("~/")
        .and_then(|rest| std::env::var_os("HOME").map(|home| (rest, home)))
    {
        return PathBuf::from(home).join(rest);
    }
    let p = std::path::Path::new(entry);
    if p.is_absolute() {
        return p.to_path_buf();
    }
    if entry.contains('/') {
        return exe_dir.join(p);
    }
    exe_dir.join(format!("thepia-{entry}"))
}

/// The tracking name for a `daemons` entry: its leaf file name minus the `thepia-` product prefix (so
/// `agentd`, `thepia-agentd`, and `~/bin/thepia-agentd` all track as `agentd`).
fn daemon_name(entry: &str) -> String {
    let leaf = std::path::Path::new(entry)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(entry);
    leaf.strip_prefix("thepia-").unwrap_or(leaf).to_string()
}

/// The daemon entry point parameterized by a host overlay's [`StartupConfig`] (WORK-0094). `the`'s bin
/// and the `cli` bin both reach the daemon through here, so the daemon is one source of truth; the cli
/// passes a config that makes thepiad launch and supervise `agentd`, while `the` passes the default.
/// Parses `std::env::args`, handles the plain modes (version/help/lsp, dev probes), acquires the
/// single-instance guard, and runs the resident daemon with the configured startup children.
pub fn run_with(config: StartupConfig) {
    let args: Vec<String> = std::env::args().skip(1).collect();

    // Version/help are plain, non-daemon modes: the version string is the stdout result; help goes to
    // stdout too (it is the requested output), each exiting 0 without touching the daemon.
    if args.iter().any(|a| a == "--version" || a == "-V") {
        // The shipping bin's version (its own CARGO_PKG_VERSION), not necessarily this lib's.
        println!("thepiad {}", config.version);
        return;
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print!("{USAGE}");
        return;
    }

    #[cfg(feature = "conformance")]
    {
        let mut it = args.iter();
        while let Some(arg) = it.next() {
            if arg == "--emit-conformance" {
                let path = it
                    .next()
                    .cloned()
                    .unwrap_or_else(|| "daemon-conformance-report.json".to_string());
                let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
                let report = rt.block_on(crate::conformance::run());
                let json = serde_json::to_string_pretty(&report).expect("serialize report");
                std::fs::write(&path, json).expect("write report");
                eprintln!("thepiad: wrote conformance report to {path}");
                return;
            }
            if arg == "--perf" {
                let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
                rt.block_on(crate::perf::run());
                return;
            }
        }
    }

    // The agent-config language server (stdio). A real feature, not behind the dev feature.
    if args.iter().any(|a| a == "--lsp") {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        if let Err(e) = rt.block_on(crate::lsp::run_stdio()) {
            eprintln!("thepiad lsp: {e}");
        }
        return;
    }

    // The only flag the daemon mode itself accepts is `--socket <path>`. Reject anything else with a
    // usage error instead of silently starting the daemon on a typo (e.g. `thepiad --verison`).
    if let Some(bad) = unknown_daemon_arg(&args) {
        eprintln!("thepiad: unrecognized argument `{bad}`\n\n{USAGE}");
        std::process::exit(2);
    }

    // Single-instance guard (held for the process lifetime; the pidfile is removed on drop). Robust to a
    // moved socket path, unlike the socket-bind check. Only the resident daemon acquires it: the `--lsp`
    // worker and the version/help/conformance paths above return before here.
    let _singleton = match crate::singleton::acquire(&pid_path()) {
        Ok(crate::singleton::Acquire::Acquired(g)) => Some(g),
        Ok(crate::singleton::Acquire::Held(pid)) => {
            eprintln!("thepiad: already running (pid {pid}); use `the doctor daemon restart`");
            return;
        }
        Err(e) => {
            eprintln!("thepiad: singleton lock unavailable ({e}); proceeding without it");
            None
        }
    };

    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    rt.block_on(run_daemon(config));
}

/// The first argument that daemon mode does not understand (everything except `--socket <path>`), or
/// `None` if the arguments are all valid for `run_daemon`.
fn unknown_daemon_arg(args: &[String]) -> Option<String> {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--socket" {
            it.next(); // consume the path value
        } else {
            return Some(a.clone());
        }
    }
    None
}

#[cfg(all(test, unix))]
mod startup_children_tests {
    use super::*;

    /// CFG7 four-form locator: a bare name -> sibling `thepia-<name>`; a `/`-path -> relative to the
    /// binary dir; an absolute path as-is; a `~/` path expanded against `$HOME`.
    #[test]
    fn resolve_daemon_path_covers_the_four_forms() {
        let dir = std::path::Path::new("/opt/thepia/bin");
        assert_eq!(
            resolve_daemon_path("agentd", dir),
            std::path::PathBuf::from("/opt/thepia/bin/thepia-agentd")
        );
        assert_eq!(
            resolve_daemon_path("sub/hwd", dir),
            std::path::PathBuf::from("/opt/thepia/bin/sub/hwd")
        );
        assert_eq!(
            resolve_daemon_path("/usr/local/bin/x", dir),
            std::path::PathBuf::from("/usr/local/bin/x")
        );
        if let Some(home) = std::env::var_os("HOME") {
            assert_eq!(
                resolve_daemon_path("~/t/d", dir),
                std::path::PathBuf::from(home).join("t/d")
            );
        }
    }

    /// The tracking name is the leaf minus the `thepia-` product prefix, across all entry forms.
    #[test]
    fn daemon_name_strips_the_product_prefix() {
        assert_eq!(daemon_name("agentd"), "agentd");
        assert_eq!(daemon_name("thepia-agentd"), "agentd");
        assert_eq!(daemon_name("/x/thepia-hwd"), "hwd");
        assert_eq!(daemon_name("./bin/foo"), "foo");
    }

    /// `daemons_startup` reads the `daemons` config key and builds a Sibling per entry; unset/empty
    /// falls back to the host default. Hermetic via `THEPIA_CONFIG_FILE`.
    #[test]
    fn daemons_startup_reads_config_else_default() {
        let dir = std::env::temp_dir().join(format!("thepiad-daemons-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("config.toml");
        // SAFETY: single-threaded test; env is restored before return.
        unsafe { std::env::set_var("THEPIA_CONFIG_FILE", &cfg) };

        // Unset -> the host default is used.
        let sc = daemons_startup(&["agentd", "hwd"]);
        let names: Vec<_> = sc.children.iter().map(|c| c.name.clone()).collect();
        assert_eq!(names, ["agentd", "hwd"]);
        assert!(
            sc.children
                .iter()
                .all(|c| c.relationship == Relationship::Sibling)
        );

        // A configured array overrides the default.
        std::fs::write(&cfg, "daemons = [\"agentd\"]\n").unwrap();
        let sc = daemons_startup(&["agentd", "hwd"]);
        assert_eq!(
            sc.children
                .iter()
                .map(|c| c.name.clone())
                .collect::<Vec<_>>(),
            ["agentd"]
        );

        unsafe { std::env::remove_var("THEPIA_CONFIG_FILE") };
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `StartupConfig::version` defaults to this lib crate's version (what `the`'s own bin reports) and
    /// is overridable by a host overlay in a separate crate (what the cli's thepiad bin passes), so the
    /// shipped binary reports its OWN version. This is the mechanism that lets cli's thepiad report the
    /// cli version instead of this library's.
    #[test]
    fn startup_config_version_defaults_to_crate_and_is_overridable() {
        assert_eq!(
            StartupConfig::default().version,
            VERSION,
            "default version is this lib crate's own version"
        );
        let overlay = StartupConfig {
            version: "9.9.9",
            ..Default::default()
        };
        assert_eq!(
            overlay.version, "9.9.9",
            "a host overlay's version wins over the lib default"
        );
    }
}
