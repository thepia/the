//! `thepiad` — the Thepia communications-hub daemon entry point (WORK-0047).
//!
//! Increment 2: a resident daemon serving the control socket. It spawns the actor core, binds the
//! single-instance control socket, serves the `ping` / `tail` edges, and shuts down gracefully on
//! SIGINT/SIGTERM (draining the server, releasing the socket). Behind the `conformance` cargo feature
//! (a debug/dev flag), `--emit-conformance <path>` writes the WORK-0047 claim report instead.

use std::path::PathBuf;
use std::sync::Arc;

use ractor::Actor;
use thepiad::launch::LaunchManager;
use thepiad::socket::{self, Core, DaemonInfo, EdgeRegistry};
use thepiad::{Echo, Ticker};
use tokio::sync::watch;

fn socket_path() -> PathBuf {
    let args: Vec<String> = std::env::args().collect();
    if let Some(i) = args.iter().position(|a| a == "--socket")
        && let Some(p) = args.get(i + 1)
    {
        return PathBuf::from(p);
    }
    // An env override (honored by `the doctor` too) so a test or dev run can isolate the socket.
    if let Some(p) = std::env::var_os("THEPIA_DAEMON_SOCKET") {
        return PathBuf::from(p);
    }
    std::env::temp_dir().join("thepiad.sock")
}

/// The single-instance pidfile, beside the control socket (`thepiad.sock` -> `thepiad.pid`). Robust to
/// a moved socket path: the pidfile is the independent guard against an orphaned daemon.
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

async fn run_daemon() {
    let path = socket_path();

    // Install the process-global stall watchdog before the actors come up, so each actor handler is
    // timed and a blocking/CPU-bound handler is detected and attributable (observable via the `stalls`
    // edge). A handler at/over 100ms blocks a tokio worker long enough to starve peers.
    thepiad::watchdog::install(std::time::Duration::from_millis(100));

    let (echo, _eh) = Actor::spawn(None, Echo, ()).await.expect("spawn echo");
    let (ticker, _th) = Actor::spawn(None, Ticker, ()).await.expect("spawn ticker");
    // The router actor (SPEC-0009 IMPL3): the hub's routing core for daemon-provided commands.
    let (router, _rh) = Actor::spawn(None, tractor::Router, ())
        .await
        .expect("spawn router");

    // The daemon's lifecycle context: a shutdown signal the `shutdown` edge can fire, and the launcher
    // registry (thepiad's supervisor role) shared between the `children` edge and the shutdown path.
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
        config: Arc::new(tokio::sync::Mutex::new(thepiad::ConfigStore::at(
            thepiad::ConfigStore::default_path(),
        ))),
    };

    let listener = match socket::bind(&path).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("thepiad: cannot bind {}: {e}", path.display());
            return;
        }
    };
    eprintln!("thepiad: listening on {}", path.display());

    let registry = Arc::new(EdgeRegistry::with_builtins());
    let server = tokio::spawn(socket::serve(listener, core, registry, sd_rx));

    // Stop on a signal (SIGINT/SIGTERM) OR an edge-requested `shutdown` (which sets the same signal).
    let mut edge_shutdown = sd_tx.subscribe();
    tokio::select! {
        _ = wait_for_shutdown() => { let _ = sd_tx.send(true); }
        _ = edge_shutdown.changed() => {}
    }

    eprintln!("thepiad: shutting down");
    // Supervisor role: gracefully stop the daemons thepiad OWNS (children/forks) first; siblings stay.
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

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();

    // Version/help are plain, non-daemon modes: the version string is the stdout result; help goes
    // to stdout too (it is the requested output), each exiting 0 without touching the daemon.
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("thepiad {VERSION}");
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
                let report = rt.block_on(thepiad::conformance::run());
                let json = serde_json::to_string_pretty(&report).expect("serialize report");
                std::fs::write(&path, json).expect("write report");
                eprintln!("thepiad: wrote conformance report to {path}");
                return;
            }
            if arg == "--perf" {
                let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
                rt.block_on(thepiad::perf::run());
                return;
            }
        }
    }

    // The agent-config language server (stdio). A real feature, not behind the dev feature.
    if args.iter().any(|a| a == "--lsp") {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        if let Err(e) = rt.block_on(thepiad::lsp::run_stdio()) {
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

    // Single-instance guard (held for the process lifetime; the pidfile is removed on drop). Robust to
    // a moved socket path, unlike the socket-bind check. Only the resident daemon acquires it: the
    // `--lsp` worker and the version/help/conformance paths above return before here.
    let _singleton = match thepiad::singleton::acquire(&pid_path()) {
        Ok(thepiad::singleton::Acquire::Acquired(g)) => Some(g),
        Ok(thepiad::singleton::Acquire::Held(pid)) => {
            eprintln!("thepiad: already running (pid {pid}); use `the doctor daemon restart`");
            return;
        }
        Err(e) => {
            eprintln!("thepiad: singleton lock unavailable ({e}); proceeding without it");
            None
        }
    };

    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    rt.block_on(run_daemon());
}

/// The first argument that daemon mode does not understand (everything except `--socket <path>`),
/// or `None` if the arguments are all valid for `run_daemon`.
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
