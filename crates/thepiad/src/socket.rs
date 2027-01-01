//! The thepiad control socket (WORK-0047) — a Unix-domain socket speaking length-prefixed JSON frames.
//!
//! **Ops are registered adapters, not a hand-wired `match`** (the organisation the spike proves, C2;
//! the daemon analogue of the command `Target`/`Registry`, ADR-0006/WORK-0038). Each op is an
//! [`Op`] with an `op` key; [`serve`] dispatches a request by **registry lookup**, so adding an op
//! is `registry.register(Box::new(MyOp))` with **zero change to the dispatch or the core**. The
//! builtin ops are `ping` (request/reply → [`crate::actors::echo`]) and `tail` (`subscribe` + `emit`,
//! streaming → [`crate::actors::ticker`]). The public thin crate uses JSON frames here; the private
//! `cli` build routes `thepia-proto`.
//!
//! Framing: a 4-byte big-endian length prefix then that many JSON bytes. The length is checked against
//! [`MAX_FRAME`] **before** a buffer is allocated, so one oversized frame cannot OOM the daemon
//! (break-finder S6; the daemon has no per-actor memory isolation).

use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Instant;

use ractor::ActorRef;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Mutex, mpsc, watch};

use tractor::{
    DOCTOR_CAP, Envelope, InvokeError, InvokeResult, LocalCapability, Router, RouterMsg,
};

use the_config::ConfigStore;

use crate::actors::echo::EchoMsg;
use crate::actors::ticker::TickerMsg;
use crate::launch::LaunchManager;

/// Largest control-socket frame accepted (1 MiB). Rejected before allocation.
pub const MAX_FRAME: usize = 1 << 20;

/// The daemon's own identity, reported by the `status` op (and compared build-id vs on-disk for
/// `ensure-fresh`, ADR-0008).
#[derive(Clone)]
pub struct DaemonInfo {
    pub name: String,
    pub version: String,
    pub build_id: String,
    /// The build channel (`release`/`rc`/`uat`/`dev`, SPEC-0009 `CFG2`), so a client can confirm the
    /// daemon it reached is the channel it expected for its track.
    pub channel: String,
}

impl DaemonInfo {
    /// Detect this running daemon's identity: `thepiad`, its crate version, its build channel, and its
    /// binary build-id.
    pub fn detect() -> Self {
        Self {
            name: "thepiad".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            build_id: crate::build::current_exe_id(),
            channel: tractor::Channel::current().label().to_string(),
        }
    }
}

/// The actor refs the socket ops route onto, plus the daemon's lifecycle context: its identity (for
/// `status`), a shutdown signal (so the `shutdown` op can request a graceful stop), and the launcher
/// registry (thepiad's supervisor role, for the `children` op and shutdown ordering).
#[derive(Clone)]
pub struct Core {
    pub echo: ActorRef<EchoMsg>,
    pub ticker: ActorRef<TickerMsg>,
    pub info: Arc<DaemonInfo>,
    pub started: Instant,
    pub shutdown: watch::Sender<bool>,
    pub launches: Arc<Mutex<LaunchManager>>,
    /// The **router actor** (SPEC-0009 `IMPL3`): owns the provider registry + correlation table and
    /// routes daemon-provided commands by `corr` (the `register` / `invoke` / `commands` ops feed it).
    /// A real, always-present capability; inert with no provider connected. The ops hold its ref and
    /// never touch its state directly (no `Arc<Mutex>` threaded through a coroutine).
    pub router: ActorRef<RouterMsg>,
    /// This daemon's own control-socket path, so the `launch` op can tell a spawned provider which
    /// socket to dial back (`--socket`). The hub-side run of a provider (SPEC-0009 SUP3/SUP4).
    pub socket: PathBuf,
    /// The configuration store the `config` op serializes writes to (SPEC-0009 `CFG4`): thepiad is
    /// the config authority, so `config set` is atomic (one `Mutex`, single-writer). Behind an `Arc`
    /// so every connection's op shares the one store.
    pub config: Arc<Mutex<ConfigStore>>,
    /// How this daemon's ONE subject registry is extended beyond the built-ins (SPEC-0007 SUBJ1): the
    /// `subjects` catalog op builds `extend(with_builtins())`, so a host bin's contributed subjects
    /// (the cli's identity / icloud / mesh) appear in the catalog the same as the built-ins. A `fn` ptr
    /// (Send); the non-`Send` registry it returns is rebuilt per op and dropped before any await.
    pub subjects_extend: fn(the_use::SubjectRegistry) -> the_use::SubjectRegistry,
}

impl Core {
    /// The actor refs with a **default** lifecycle context (a self-contained shutdown channel, detected
    /// identity, empty launcher, a freshly spawned router). For tests / perf / conformance that route
    /// ops but do not drive the real lifecycle; the daemon overrides `shutdown` / `launches` with the
    /// ones it owns and shares one long-lived `router`.
    pub async fn new(echo: ActorRef<EchoMsg>, ticker: ActorRef<TickerMsg>) -> Self {
        let (shutdown, _rx) = watch::channel(false);
        let (router, _h) = ractor::Actor::spawn(None, Router, ())
            .await
            .expect("spawn router actor");
        Self {
            echo,
            ticker,
            info: Arc::new(DaemonInfo::detect()),
            started: Instant::now(),
            shutdown,
            launches: Arc::new(Mutex::new(LaunchManager::new())),
            router,
            socket: std::env::temp_dir().join("thepiad.sock"),
            config: Arc::new(Mutex::new(crate::config_store())),
            subjects_extend: crate::run::no_extra_subjects,
        }
    }
}

fn to_io<E: std::fmt::Display>(e: E) -> io::Error {
    io::Error::other(e.to_string())
}

async fn read_frame<R: AsyncReadExt + Unpin>(r: &mut R, max: usize) -> io::Result<Option<Vec<u8>>> {
    let mut len_buf = [0u8; 4];
    match r.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > max {
        // S6: reject an oversized frame BEFORE allocating a buffer for it.
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame exceeds max size",
        ));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).await?;
    Ok(Some(body))
}

async fn write_json<W: AsyncWriteExt + Unpin>(w: &mut W, v: &Value) -> io::Result<()> {
    let body = serde_json::to_vec(v)?;
    w.write_all(&(body.len() as u32).to_be_bytes()).await?;
    w.write_all(&body).await?;
    w.flush().await
}

// ---- the op-adapter contract (C2) ----

/// Everything an op needs to handle one request: the parsed request, the actor core, the connection
/// to reply on, and the shutdown signal (for long-lived streaming ops).
pub struct OpCtx<'a> {
    pub req: &'a Value,
    pub core: &'a Core,
    pub stream: &'a mut UnixStream,
    pub shutdown: &'a mut watch::Receiver<bool>,
}

impl OpCtx<'_> {
    /// A string argument from the request body (`""` if absent).
    pub fn arg(&self, key: &str) -> &str {
        self.req.get(key).and_then(|v| v.as_str()).unwrap_or("")
    }

    /// Write one framed JSON response.
    pub async fn reply(&mut self, v: &Value) -> io::Result<()> {
        write_json(self.stream, v).await
    }
}

/// The boxed future an [`Op::handle`] returns (so `dyn Op` is object-safe).
pub type OpFuture<'a> = Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>>;

/// A control-socket op: a routable adapter keyed by its `op`.
pub trait Op: Send + Sync {
    /// The request `op` this op handles (its routing key).
    fn name(&self) -> &'static str;
    /// Handle one request on the given connection.
    fn handle<'a>(&'a self, ctx: OpCtx<'a>) -> OpFuture<'a>;
}

/// The live registry of ops. Routing is a lookup, not a `match`, so a new op is one `register`.
pub struct OpRegistry {
    handlers: Vec<Box<dyn Op>>,
}

impl OpRegistry {
    /// The builtin ops: `ping`, `emit`, `subscribe`, plus the lifecycle/metrics ops `status`,
    /// `shutdown`, `children`, `stalls`.
    pub fn with_builtins() -> Self {
        let mut r = Self {
            handlers: Vec::new(),
        };
        r.register(Box::new(PingOp));
        r.register(Box::new(EmitOp));
        r.register(Box::new(SubscribeOp));
        r.register(Box::new(StatusOp));
        r.register(Box::new(ShutdownOp));
        r.register(Box::new(ChildrenOp));
        r.register(Box::new(DaemonsOp));
        r.register(Box::new(SubjectsOp));
        r.register(Box::new(StallsOp));
        // The provider-plugin ops (SPEC-0009 CAP3/VERB6, WORK-0070): the hub surface a connecting
        // daemon registers a command on and the CLI routes through. A real, always-present capability,
        // inert until a provider connects. The `chatd` crate is the reference provider for it.
        r.register(Box::new(RegisterOp));
        r.register(Box::new(InvokeOp));
        r.register(Box::new(CommandsOp));
        r.register(Box::new(DoctorOp));
        r.register(Box::new(LaunchOp));
        r
    }

    /// Register an op (drop-in; no dispatch change).
    pub fn register(&mut self, handler: Box<dyn Op>) -> &mut Self {
        self.handlers.push(handler);
        self
    }

    /// Route an `op` to its op.
    pub fn get(&self, op: &str) -> Option<&dyn Op> {
        self.handlers
            .iter()
            .map(|b| b.as_ref())
            .find(|e| e.name() == op)
    }

    /// The registered op set (for a drift test).
    pub fn ops(&self) -> Vec<&'static str> {
        self.handlers.iter().map(|e| e.name()).collect()
    }
}

impl Default for OpRegistry {
    fn default() -> Self {
        Self::with_builtins()
    }
}

struct PingOp;
impl Op for PingOp {
    fn name(&self) -> &'static str {
        "ping"
    }
    fn handle<'a>(&'a self, mut ctx: OpCtx<'a>) -> OpFuture<'a> {
        Box::pin(async move {
            let msg = ctx.arg("msg").to_string();
            let reply = ractor::call!(ctx.core.echo, EchoMsg::Ping, msg).map_err(to_io)?;
            ctx.reply(&json!({ "ok": reply })).await
        })
    }
}

struct EmitOp;
impl Op for EmitOp {
    fn name(&self) -> &'static str {
        "emit"
    }
    fn handle<'a>(&'a self, mut ctx: OpCtx<'a>) -> OpFuture<'a> {
        Box::pin(async move {
            let msg = ctx.arg("msg").to_string();
            ractor::call!(ctx.core.ticker, TickerMsg::Emit, msg).map_err(to_io)?;
            ctx.reply(&json!({ "ok": "emitted" })).await
        })
    }
}

/// `status`: the daemon's identity + liveness (name, version, build-id, pid, uptime). The build-id
/// lets a caller compare the resident daemon against the on-disk binary for `ensure-fresh` (ADR-0008).
struct StatusOp;
impl Op for StatusOp {
    fn name(&self) -> &'static str {
        "status"
    }
    fn handle<'a>(&'a self, mut ctx: OpCtx<'a>) -> OpFuture<'a> {
        Box::pin(async move {
            let info = ctx.core.info.clone();
            let uptime = ctx.core.started.elapsed().as_secs();
            ctx.reply(&json!({
                "name": info.name,
                "version": info.version,
                "build_id": info.build_id,
                "channel": info.channel,
                "pid": std::process::id(),
                "uptime_secs": uptime,
            }))
            .await
        })
    }
}

/// `shutdown`: request a graceful stop. Fires the daemon's shutdown signal (which stops owned child
/// daemons, drains the server, and releases the socket + singleton), then acknowledges. The daemon
/// analogue of `cli`'s control-socket `Shutdown` (the never-hard-kill path, daemon-lifecycle rule).
struct ShutdownOp;
impl Op for ShutdownOp {
    fn name(&self) -> &'static str {
        "shutdown"
    }
    fn handle<'a>(&'a self, mut ctx: OpCtx<'a>) -> OpFuture<'a> {
        Box::pin(async move {
            // Acknowledge first (the server loop will stop accepting once the signal propagates).
            ctx.reply(&json!({ "ok": "shutting down" })).await?;
            let _ = ctx.core.shutdown.send(true);
            Ok(())
        })
    }
}

/// `children`: the daemons thepiad has started, with their relationship (sibling / child / fork),
/// pid, and liveness. thepiad's supervisor role, made observable.
struct ChildrenOp;
impl Op for ChildrenOp {
    fn name(&self) -> &'static str {
        "children"
    }
    fn handle<'a>(&'a self, mut ctx: OpCtx<'a>) -> OpFuture<'a> {
        Box::pin(async move {
            let mgr = ctx.core.launches.lock().await;
            let children: Vec<Value> = mgr
                .launched()
                .iter()
                .map(|l| {
                    json!({
                        "name": l.name,
                        "pid": l.pid,
                        "relationship": format!("{:?}", l.relationship).to_lowercase(),
                        "alive": l.alive(),
                    })
                })
                .collect();
            drop(mgr);
            ctx.reply(&json!({ "children": children })).await
        })
    }
}

/// `daemons`: the **configured provider daemons** thepiad was told to run via `the use <path>` (the
/// launch tier, tracked as `Child`), each reconciled against liveness → `running` | `stopped`. This is
/// the catalog view `the use` lists (SPEC-0009 CAP10): distinct from `children` (the raw supervisor view
/// incl. forks/siblings, for diagnostics) and from `commands` (what is *routable* right now). Runtime
/// register for now (the launcher's in-memory list); durable config is a later increment.
struct DaemonsOp;
impl Op for DaemonsOp {
    fn name(&self) -> &'static str {
        "daemons"
    }
    fn handle<'a>(&'a self, mut ctx: OpCtx<'a>) -> OpFuture<'a> {
        Box::pin(async move {
            // The human `about` for each provider comes from its live CAP3 registration (the router),
            // keyed by the command name (== the launch name). Present while attached; blank once stopped
            // (the runtime register does not retain it — durable config will).
            let abouts: std::collections::HashMap<String, String> =
                ractor::call!(ctx.core.router, |reply| RouterMsg::List { reply })
                    .map(|rows| {
                        rows.into_iter()
                            .map(|(cmd, about, _grammar)| (cmd, about))
                            .collect()
                    })
                    .unwrap_or_default();
            let mgr = ctx.core.launches.lock().await;
            let daemons: Vec<Value> = mgr
                .launched()
                .iter()
                .filter(|l| l.relationship == crate::launch::Relationship::Child)
                .map(|l| {
                    // State is the hub's real **connectivity** to the provider, not pid-liveness: a
                    // provider is `running` only when its command is **registered** (its held connection
                    // is live, so `the <cmd>` resolves — SUP7/SUP9). A pid that is alive but not
                    // registered is `connecting` (first attach, or its connection dropped and it is
                    // re-attaching) — never a false `running`. A dead pid is `stopped`. This is why
                    // `the use` must read the router, not `kill -0`: the route IS the open connection.
                    let registered = abouts.contains_key(&l.name);
                    let state = if registered {
                        "running"
                    } else if l.alive() {
                        "connecting"
                    } else {
                        "stopped"
                    };
                    json!({
                        "name": l.name,
                        "kind": "provider",
                        "state": state,
                        "pid": l.pid,
                        "about": abouts.get(&l.name).cloned().unwrap_or_default(),
                    })
                })
                .collect();
            drop(mgr);
            ctx.reply(&json!({ "daemons": daemons })).await
        })
    }
}

/// `subjects`: the `use` subject catalog (SPEC-0007 SUBJ6). thepiad is the first implementing daemon: it
/// owns the built-in subject registry and serves one row per subject (id, kind, summary, the config-intent
/// `enabled`, and the probed `installed`). It probes every subject itself — it runs in the user's
/// LaunchAgent session and locates `code`, so `vscode` is probed here too. This is the read half of moving
/// the registry hub-side; the lifecycle ops (activate/deactivate) follow.
struct SubjectsOp;
impl Op for SubjectsOp {
    fn name(&self) -> &'static str {
        "subjects"
    }
    fn handle<'a>(&'a self, mut ctx: OpCtx<'a>) -> OpFuture<'a> {
        Box::pin(async move {
            // The registry + env live daemon-side now. `UseEnv::detect` reads the same `~/.thepia`
            // the daemon runs as the user for, so the config intent it reports is the one source of truth.
            // Built in a scope so the non-`Send` registry (`dyn Subject`) is dropped before the await.
            let subjects = {
                let env = the_use::UseEnv::detect();
                let reg = (ctx.core.subjects_extend)(the_use::SubjectRegistry::with_builtins());
                the_use::cmd::subject_rows(&reg, &env)
            };
            ctx.reply(&json!({ "subjects": subjects })).await
        })
    }
}

/// A `use` subject exposed as an in-process capability (SPEC-0009 CAP5/CAP13): thepiad registers one per
/// subject in its ONE registry on the router ([`register_subjects`]), so `use`/`doctor` reach it through
/// the actor protocol like any capability, and a daemon-contributed subject later joins the same registry.
/// Holds only the subject id + the registry's `extend` fn (both Send); it rebuilds the registry per invoke
/// (a `dyn Subject` is not Send, so it is never held across an await). It answers the read verb `probe` and
/// the write verbs `activate` / `deactivate`, running the subject **in thepiad** (SUBJ6) and encoding the
/// outcome or the error diagnostic into the reply (SPEC-0009 RES6).
pub struct SubjectCapability {
    id: String,
    /// How the one registry is extended beyond the built-ins (injected, CAP13 / SUBJ1): thepiad seeds
    /// `with_builtins()` and applies this, so a host bin's subjects (the cli's identity/roaming) are in the
    /// same registry. A `fn` ptr (Send); the non-`Send` registry it builds is dropped before any await.
    extend: fn(the_use::SubjectRegistry) -> the_use::SubjectRegistry,
}

impl SubjectCapability {
    pub fn new(
        id: String,
        extend: fn(the_use::SubjectRegistry) -> the_use::SubjectRegistry,
    ) -> Self {
        Self { id, extend }
    }
}

impl LocalCapability for SubjectCapability {
    fn invoke(
        self: Arc<Self>,
        env: Envelope,
    ) -> Pin<Box<dyn Future<Output = InvokeResult> + Send>> {
        let id = self.id.clone();
        let extend = self.extend;
        Box::pin(async move {
            let op = env
                .payload
                .get("op")
                .and_then(|v| v.as_str())
                .unwrap_or("probe")
                .to_string();
            // The activate context (SUBJ4): the user asked (`attention`), and the optional `--force` /
            // `--update` flags the client forwards.
            let cx = the_use::UseContext {
                attention: env
                    .payload
                    .get("attention")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true),
                force: env
                    .payload
                    .get("force")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                update: env
                    .payload
                    .get("update")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
            };
            // Build the one registry + env in a scope so the non-Send `dyn Subject` is dropped before the
            // await. thepiad runs every subject itself — it is in the user's LaunchAgent session and
            // the-use locates `code` beyond the minimal launchd PATH, so even `vscode` activates here. No
            // session-bound special case.
            let payload = {
                let use_env = the_use::UseEnv::detect();
                let reg = extend(the_use::SubjectRegistry::with_builtins());
                match the_use::cmd::Lifecycle::parse(&op) {
                    // The read verb: probe installed-state.
                    None if op == "probe" => match reg.get(&id) {
                        Some(s) => {
                            let p = s.probe(&use_env);
                            json!({ "installed": p.installed, "detail": p.detail })
                        }
                        None => json!({ "err": format!("no subject `{id}`") }),
                    },
                    None => json!({
                        "err": format!("unknown subject op `{op}` (expected probe/activate/deactivate)")
                    }),
                    // The write verbs: run the subject's lifecycle in thepiad and encode the result (RES6).
                    Some(lc) => match the_use::cmd::run_lifecycle(&reg, &use_env, &id, lc, &cx) {
                        Ok(outcome) => the_use::cmd::outcome_to_json(&outcome),
                        Err(diag) => json!({ "err": the_use::cmd::diag_to_json(&diag) }),
                    },
                }
            };
            Ok(Envelope::reply(env.corr.unwrap_or(0), &id, payload))
        })
    }
}

/// Register thepiad's ONE subject registry as in-process capabilities on the router (SPEC-0009 CAP13 /
/// SPEC-0007 SUBJ1), so thepiad is their implementing daemon (SUBJ6). Seeds `with_builtins()` and applies
/// the host bin's `extend` (`the`'s own bin adds nothing; the cli adds its private subjects), then
/// enumerates `(id, summary)` — a `dyn Subject` is not Send — and registers each as a [`SubjectCapability`]
/// carrying the same `extend` so every invoke sees the same one registry. A daemon that contributes its own
/// subject registers the same way over the wire (CAP3).
pub async fn register_subjects(
    router: &ActorRef<RouterMsg>,
    extend: fn(the_use::SubjectRegistry) -> the_use::SubjectRegistry,
) {
    let rows: Vec<(String, String)> = {
        let reg = extend(the_use::SubjectRegistry::with_builtins());
        reg.iter()
            .map(|s| (s.id().to_string(), s.summary().to_string()))
            .collect()
    };
    for (id, about) in rows {
        let handler = Arc::new(SubjectCapability::new(id.clone(), extend));
        let _ = ractor::call!(router, |ack| RouterMsg::RegisterLocal {
            command: id,
            about,
            grammar: None,
            handler,
            ack,
        });
    }
}

/// `stalls`: the stall-watchdog metrics (whether a monitor is installed, how many actor handlers have
/// stalled past the threshold, the longest handler observed, and the threshold). thepiad's handler-
/// starvation instrument made observable (the metrics/supervisor surface, `watchdog` module).
struct StallsOp;
impl Op for StallsOp {
    fn name(&self) -> &'static str {
        "stalls"
    }
    fn handle<'a>(&'a self, mut ctx: OpCtx<'a>) -> OpFuture<'a> {
        Box::pin(async move {
            let reply = match crate::watchdog::global() {
                Some(m) => json!({
                    "enabled": true,
                    "stalls": m.stalls(),
                    "max_micros": m.max_micros(),
                    "threshold_micros": m.threshold_micros(),
                }),
                None => json!({ "enabled": false }),
            };
            ctx.reply(&reply).await
        })
    }
}

struct SubscribeOp;
impl Op for SubscribeOp {
    fn name(&self) -> &'static str {
        "subscribe"
    }
    fn handle<'a>(&'a self, ctx: OpCtx<'a>) -> OpFuture<'a> {
        Box::pin(async move {
            // Destructure into disjoint locals so the stream write and the shutdown await don't
            // conflict on a borrow of `ctx`.
            let core = ctx.core;
            let stream = ctx.stream;
            let shutdown = ctx.shutdown;
            let (tx, mut rx) = mpsc::channel::<String>(256);
            core.ticker
                .cast(TickerMsg::SubscribeChannel(tx))
                .map_err(to_io)?;
            loop {
                tokio::select! {
                    _ = shutdown.changed() => break,
                    note = rx.recv() => match note {
                        Some(n) => write_json(stream, &json!({ "note": n })).await?,
                        None => break,
                    },
                }
            }
            Ok(())
        })
    }
}

// ---- provider-plugin ops (SPEC-0009 CAP3/VERB6/IMPL3, WORK-0070) ----
//
// `register` (a connecting daemon advertises a command and holds its connection open as a route),
// `invoke` (the CLI routes a command through the hub to the owning provider and awaits its correlated
// reply), and `commands` (the surface of attached providers). All three feed the **router actor**
// (`tractor::Router`): the ops are thin byte↔message I/O, the router owns the registry + correlation.
// The demo that drives them is `chatd`.

/// How long the `invoke` op waits for a provider's reply before reporting a timeout (VERB7). The
/// router drops its parked caller when this port closes, so the correlation entry is reclaimed.
const INVOKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Per-provider timeout for the doctor fan-out (`CAP12`): a slow or non-answering provider is bounded so
/// it contributes nothing and never blocks the aggregated report (`VERB7`). Shorter than `INVOKE_TIMEOUT`
/// because a health check must be quick.
const DOCTOR_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// `register`: a connecting daemon advertises a command it provides, then its connection becomes a
/// **route** the router owns. This op is the connection's thin I/O task (IMPL3): it pushes request
/// [`Envelope`]s the router hands it onto the wire, reads reply envelopes back and forwards them to the
/// router as [`RouterMsg::Reply`] (matched to the caller by `corr`, VERB6). The connection IS the
/// provider's inbox (capability = reference, PAT-08); closing it unregisters the command, and the
/// router fails that command's pending invokes (SUP9).
struct RegisterOp;
impl Op for RegisterOp {
    fn name(&self) -> &'static str {
        "register"
    }
    fn handle<'a>(&'a self, ctx: OpCtx<'a>) -> OpFuture<'a> {
        Box::pin(async move {
            let command = ctx.arg("command").to_string();
            let about = ctx.arg("about").to_string();
            // The optional nested grammar (CAP11): carried verbatim to the router so the `commands`
            // edge can hand it to the CLI for reconstruction. Absent = opaque-tier provider.
            let grammar = ctx.req.get("grammar").cloned();
            // Destructure into disjoint locals so the split stream and the shutdown await don't
            // conflict on a borrow of `ctx` (same shape as SubscribeOp).
            let core = ctx.core;
            let stream = ctx.stream;
            let shutdown = ctx.shutdown;
            if command.is_empty() {
                return write_json(stream, &json!({ "err": "register requires a command" })).await;
            }

            // The router pushes outbound request envelopes onto this channel; the I/O loop below drains
            // it to the wire. Registration is a call so the ack is the router's, not a local guess.
            let (out_tx, mut out_rx) = mpsc::channel::<Envelope>(64);
            if ractor::call!(core.router, |ack| RouterMsg::Register {
                command: command.clone(),
                about,
                grammar,
                outbound: out_tx,
                ack,
            })
            .is_err()
            {
                return write_json(stream, &json!({ "err": "router unavailable" })).await;
            }
            write_json(stream, &json!({ "ok": "registered", "command": command })).await?;

            // The held connection is now bidirectional: push request envelopes out, read reply
            // envelopes in and hand them to the router, until the provider disconnects or we shut down.
            // Each direction runs as its own future for the life of the connection. Choosing between
            // them per message would drop a half-read frame whenever a request arrived, and would stop
            // reading while a write waits for the provider to read.
            let (mut rd, mut wr) = stream.split();
            let requests = async {
                // `None` means the router dropped the route.
                while let Some(env) = out_rx.recv().await {
                    let Ok(frame) = serde_json::to_value(&env) else {
                        continue;
                    };
                    if write_json(&mut wr, &frame).await.is_err() {
                        break;
                    }
                }
            };
            let replies = async {
                // Ends on a clean EOF or a read error: the provider is gone.
                while let Ok(Some(body)) = read_frame(&mut rd, MAX_FRAME).await {
                    // A reply envelope carries the correlation token in `corr` (VERB6); hand it to the
                    // router to complete the parked caller.
                    if let Ok(env) = serde_json::from_slice::<Envelope>(&body) {
                        let _ = core.router.send_message(RouterMsg::Reply { env });
                    }
                }
            };
            tokio::select! {
                _ = shutdown.changed() => {}
                _ = requests => {}
                _ = replies => {}
            }
            // The route is gone: unregister so `invoke` reports it honestly (and SUP9 fails pendings).
            let _ = core.router.send_message(RouterMsg::Unregister { command });
            Ok(())
        })
    }
}

/// `invoke`: route a command to its provider and relay the correlated reply. The CLI sends a WIRE1
/// [`Envelope`] (flattened under `op:"invoke"` for op routing); this op hands it to the router,
/// which mints the correlation token (VERB6), forwards it to the provider, and answers when the
/// matching reply arrives. The reply envelope is relayed to the caller **verbatim**. Terminate-never-
/// hang (VERB7): a gone provider or a timeout yields an error frame, never a wedged caller. The hub
/// does **not** interpret the payload — it is the provider's actor-message, opaque to routing (CAP3).
struct InvokeOp;
impl Op for InvokeOp {
    fn name(&self) -> &'static str {
        "invoke"
    }
    fn handle<'a>(&'a self, mut ctx: OpCtx<'a>) -> OpFuture<'a> {
        Box::pin(async move {
            // The frame is a WIRE1 request envelope (plus `op`, which deserialization ignores).
            let Ok(env) = serde_json::from_value::<Envelope>(ctx.req.clone()) else {
                return ctx.reply(&json!({ "err": "bad-envelope" })).await;
            };
            let command = env.cap.clone();

            // thepiad's own built-in commands (e.g. `config`) are served here, not routed to a provider.
            if let Some(frame) = serve_builtin(ctx.core, &env).await {
                return ctx.reply(&frame).await;
            }

            // Ask the router to route it; its own reply port closing on timeout reclaims the parked
            // correlation entry (VERB7).
            let routed = ractor::call_t!(
                ctx.core.router,
                |reply| RouterMsg::Invoke { env, reply },
                INVOKE_TIMEOUT.as_millis() as u64
            );
            let frame = match routed {
                Ok(Ok(reply_env)) => serde_json::to_value(&reply_env)
                    .unwrap_or_else(|_| json!({ "err": "bad-envelope" })),
                Ok(Err(InvokeError::NoProvider)) => {
                    json!({ "err": "no-provider", "command": command })
                }
                Ok(Err(InvokeError::ProviderGone)) => {
                    json!({ "err": "provider-gone", "command": command })
                }
                // The unary invoke op never issues a cancel, so a Cancelled result is not reachable here
                // today; surface it honestly rather than panicking if the stream path ever routes through.
                Ok(Err(InvokeError::Cancelled)) => {
                    json!({ "err": "cancelled", "command": command })
                }
                // Overflow is a stream-only terminal, not reachable on this unary op either.
                Ok(Err(InvokeError::Overflow)) => {
                    json!({ "err": "overflow", "command": command })
                }
                // call_t! timed out (or the router is gone): the provider never answered in time.
                Err(_) => json!({ "err": "timeout", "command": command }),
            };
            ctx.reply(&frame).await
        })
    }
}

/// `commands`: the commands currently contributed by connected providers (name + about), read from the
/// router. The CLI uses it to list daemon-provided commands and to explain, honestly, why
/// `the <command>` is unavailable when no provider is attached (SPEC-0009 `CAP5`, call-to-action).
struct CommandsOp;
impl Op for CommandsOp {
    fn name(&self) -> &'static str {
        "commands"
    }
    fn handle<'a>(&'a self, mut ctx: OpCtx<'a>) -> OpFuture<'a> {
        Box::pin(async move {
            // thepiad's own built-in commands (served by the daemon itself, not an external provider),
            // advertised so `the` surfaces them dynamically and they vanish when the daemon is down.
            let mut list: Vec<Value> = BUILTIN_COMMANDS
                .iter()
                .map(|(command, about)| json!({ "command": command, "about": about }))
                .collect();
            if let Ok(rows) = ractor::call!(ctx.core.router, |reply| RouterMsg::List { reply }) {
                list.extend(rows.into_iter().map(|(command, about, grammar)| {
                    let mut entry = json!({ "command": command, "about": about });
                    // Carry the provider's nested grammar when it registered one (CAP11); omit it
                    // otherwise so an opaque-tier command stays `{command, about}` (CAP4).
                    if let Some(g) = grammar {
                        entry["grammar"] = g;
                    }
                    entry
                }));
            }
            ctx.reply(&json!({ "commands": list })).await
        })
    }
}

/// `doctor`: aggregate the health inventory across every connected provider (SPEC-0009 `CAP12`). Fan a
/// `cap: DOCTOR_CAP` request out to each registered provider via [`RouterMsg::InvokeOn`], each bounded by a
/// per-provider timeout so a slow or non-answering daemon never blocks the report (`VERB7`), and return the
/// collected `CheckReport`s. A provider that contributes nothing (`null`), errors, times out, or has gone
/// is simply omitted; `the doctor` composes these with its in-process base checks (SPEC-0007 `DOC8`).
struct DoctorOp;
impl Op for DoctorOp {
    fn name(&self) -> &'static str {
        "doctor"
    }
    fn handle<'a>(&'a self, mut ctx: OpCtx<'a>) -> OpFuture<'a> {
        Box::pin(async move {
            // The registered providers to ask (their command ids; grammar/about unused here).
            let commands: Vec<String> =
                match ractor::call!(ctx.core.router, |reply| RouterMsg::List { reply }) {
                    Ok(rows) => rows.into_iter().map(|(c, _, _)| c).collect(),
                    Err(_) => Vec::new(),
                };

            let mut reports: Vec<Value> = Vec::new();
            for command in commands {
                let env = Envelope::request(DOCTOR_CAP, Value::Null);
                let routed = ractor::call_t!(
                    ctx.core.router,
                    |reply| RouterMsg::InvokeOn {
                        command: command.clone(),
                        env,
                        reply
                    },
                    DOCTOR_TIMEOUT.as_millis() as u64
                );
                // A provider that opted in replies with a CheckReport; one that did not replies `null`.
                // Timeout / NoProvider / ProviderGone / an `err` frame all mean "contributes nothing".
                if let Ok(Ok(reply_env)) = routed
                    && !reply_env.payload.is_null()
                    && reply_env.payload.get("err").is_none()
                {
                    reports.push(reply_env.payload);
                }
            }
            ctx.reply(&json!({ "reports": reports })).await
        })
    }
}

/// Commands thepiad serves itself (SPEC-0009 CFG2: `the`'s only native commands are proxy/use/doctor;
/// the rest, incl. `config`, are daemon-provided and surfaced dynamically).
const BUILTIN_COMMANDS: &[(&str, &str)] = &[(
    "config",
    "view and change thepia configuration (served by thepiad)",
)];

/// Serve a built-in command's `invoke` internally (not routed to an external provider). Returns the
/// reply frame (a WIRE1 reply envelope, or an `{"err":...}` frame). `None` if `command` is not a
/// built-in, so the caller routes it to the provider registry as usual.
async fn serve_builtin(core: &Core, env: &Envelope) -> Option<Value> {
    match env.cap.as_str() {
        "config" => Some(config_builtin(core, env).await),
        _ => None,
    }
}

/// The `config` built-in (SPEC-0009 CFG4): thepiad is the config authority. Parses the opaque-passthrough
/// args (`{"args": [action, key, value?]}`) and serves get/set/list/unset through the owned `ConfigStore`
/// (one `Mutex`, single-writer → atomic). Replies with a string payload, or an `{"err":...}` frame.
async fn config_builtin(core: &Core, env: &Envelope) -> Value {
    let args: Vec<String> = env
        .payload
        .get("args")
        .and_then(|a| a.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let action = args.first().map(String::as_str).unwrap_or("");
    let key = args.get(1).map(String::as_str).unwrap_or("");

    let out: Result<String, String> = {
        let store = core.config.lock().await;
        match action {
            "get" => match store.get(key) {
                Ok(Some(v)) => Ok(v),
                Ok(None) => Err(format!("`{key}` is not set")),
                Err(e) => Err(e.to_string()),
            },
            "set" => {
                let value = args.get(2).map(String::as_str).unwrap_or("");
                match store.set(key, value) {
                    Ok(()) => Ok(format!("set {key} = {value}")),
                    Err(e) => Err(e.to_string()),
                }
            }
            "list" => match store.list() {
                Ok(entries) => Ok(entries
                    .iter()
                    .map(|(k, v)| format!("{k} = {v}"))
                    .collect::<Vec<_>>()
                    .join("\n")),
                Err(e) => Err(e.to_string()),
            },
            "unset" => match store.unset(key) {
                Ok(true) => Ok(format!("removed {key}")),
                Ok(false) => Ok(format!("`{key}` was not set")),
                Err(e) => Err(e.to_string()),
            },
            "" => Err("config: missing action (get/set/list/unset)".into()),
            other => Err(format!("config: unknown action `{other}`")),
        }
    };
    match out {
        Ok(payload) => serde_json::to_value(Envelope::reply(
            env.corr.unwrap_or(0),
            "config",
            Value::String(payload),
        ))
        .unwrap_or_else(|_| json!({ "err": "bad-envelope" })),
        Err(e) => json!({ "err": e }),
    }
}

/// `launch`: run an added provider daemon at `path` as a **thepiad-supervised child** (SPEC-0009
/// SUP3/SUP4; the `the`-side "run" tier of `thepia use <path>`, vs the `cli` managed-service install,
/// IMPL4). thepiad spawns it in its own process group with `--socket` pointing back here, tracks it in
/// the launcher (so `children` sees it and shutdown reaps it), and the provider connects + registers
/// its command on its own (CAP3/SUP7). The host side (`the use`) sniffs the binary (CAP8) before
/// asking for this; thepiad does not install anything persistent.
struct LaunchOp;
impl Op for LaunchOp {
    fn name(&self) -> &'static str {
        "launch"
    }
    fn handle<'a>(&'a self, mut ctx: OpCtx<'a>) -> OpFuture<'a> {
        Box::pin(async move {
            let path = ctx.arg("path").to_string();
            if path.is_empty() {
                return ctx.reply(&json!({ "err": "launch requires a path" })).await;
            }
            // The command the provider contributes (from the caller's sniff), used as the child's
            // tracking name; falls back to the path's file name.
            let name = {
                let n = ctx.arg("name");
                if n.is_empty() {
                    Path::new(&path)
                        .file_name()
                        .map(|f| f.to_string_lossy().into_owned())
                        .unwrap_or_else(|| path.clone())
                } else {
                    n.to_string()
                }
            };
            // Tell the child which socket to dial back (this daemon's own), so it connects + registers.
            let args = vec![
                "--socket".to_string(),
                ctx.core.socket.display().to_string(),
            ];
            let started = ctx.core.launches.lock().await.start(
                &name,
                &path,
                &args,
                crate::launch::Relationship::Child,
            );
            match started {
                Ok(pid) => {
                    ctx.reply(&json!({ "ok": "launched", "name": name, "pid": pid }))
                        .await
                }
                Err(e) => {
                    ctx.reply(&json!({ "err": "launch-failed", "detail": e.to_string() }))
                        .await
                }
            }
        })
    }
}

/// Bind the control socket, enforcing single-instance: refuse if another daemon is already listening,
/// else clear a stale socket file and bind.
pub async fn bind(path: &Path) -> io::Result<UnixListener> {
    if UnixStream::connect(path).await.is_ok() {
        return Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            "another thepiad is already listening on this socket",
        ));
    }
    let _ = std::fs::remove_file(path);
    UnixListener::bind(path)
}

/// Accept connections and route each through the op registry, until `shutdown` fires.
pub async fn serve(
    listener: UnixListener,
    core: Core,
    registry: Arc<OpRegistry>,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _)) => {
                        tractor::buffers::widen(&stream);
                        let core = core.clone();
                        let reg = registry.clone();
                        let sd = shutdown.clone();
                        tokio::spawn(async move {
                            let _ = handle_conn(stream, core, reg, sd).await;
                        });
                    }
                    Err(_) => break,
                }
            }
        }
    }
}

async fn handle_conn(
    mut stream: UnixStream,
    core: Core,
    registry: Arc<OpRegistry>,
    mut shutdown: watch::Receiver<bool>,
) -> io::Result<()> {
    let Some(body) = read_frame(&mut stream, MAX_FRAME).await? else {
        return Ok(());
    };
    let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let op = req
        .get("op")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    match registry.get(&op) {
        Some(op) => {
            let ctx = OpCtx {
                req: &req,
                core: &core,
                stream: &mut stream,
                shutdown: &mut shutdown,
            };
            op.handle(ctx).await?;
        }
        None => write_json(&mut stream, &json!({ "err": "unknown op" })).await?,
    }
    Ok(())
}

/// A client connection to the control socket (used by the CLI ops, conformance, and tests).
pub struct Conn {
    stream: UnixStream,
}

impl Conn {
    pub async fn connect(path: &Path) -> io::Result<Self> {
        let stream = UnixStream::connect(path).await?;
        tractor::buffers::widen(&stream);
        Ok(Self { stream })
    }

    pub async fn send(&mut self, v: &Value) -> io::Result<()> {
        write_json(&mut self.stream, v).await
    }

    pub async fn recv(&mut self) -> io::Result<Option<Value>> {
        match read_frame(&mut self.stream, MAX_FRAME).await? {
            Some(b) => Ok(Some(serde_json::from_slice(&b)?)),
            None => Ok(None),
        }
    }

    /// Send only a length prefix (claiming `len` bytes) and no body — for the oversized-frame
    /// break-finder (S6).
    pub async fn send_len_prefix(&mut self, len: u32) -> io::Result<()> {
        self.stream.write_all(&len.to_be_bytes()).await?;
        self.stream.flush().await
    }
}

#[cfg(test)]
mod subject_capability_tests {
    use super::*;

    // A built-in subject registered as an in-process capability (CAP13) is invocable through the router:
    // a `probe` invoke returns the subject's installed-state on the reply, the same as any capability.
    // `claude` is daemon-safe (filesystem probe), so this is deterministic without the user session.
    #[tokio::test]
    async fn a_subject_is_probed_through_the_router() {
        let (router, _h) = ractor::Actor::spawn(None, tractor::Router, ())
            .await
            .expect("spawn router");
        // `the`'s own seam: built-ins only (`no_extra_subjects` is the identity extend).
        register_subjects(&router, crate::run::no_extra_subjects).await;

        let reply = ractor::call!(router, |reply| RouterMsg::Invoke {
            env: Envelope::request("claude", json!({ "op": "probe" })),
            reply,
        })
        .expect("call")
        .expect("terminal reply");
        assert!(
            reply
                .payload
                .get("installed")
                .is_some_and(|v| v.is_boolean()),
            "a subject is probed in the daemon: {}",
            reply.payload
        );

        // vscode is probed hub-side too (the daemon locates `code`); no session-bound special case, so
        // its installed-state is a concrete bool, never null.
        let vscode = ractor::call!(router, |reply| RouterMsg::Invoke {
            env: Envelope::request("vscode", json!({ "op": "probe" })),
            reply,
        })
        .expect("call")
        .expect("terminal reply");
        assert!(
            vscode
                .payload
                .get("installed")
                .is_some_and(|v| v.is_boolean()),
            "vscode is probed hub-side: {}",
            vscode.payload
        );

        // An unknown subject is not registered, so the router reports no provider (terminate-never-hang).
        let missing = ractor::call!(router, |reply| RouterMsg::Invoke {
            env: Envelope::request("nope", json!({ "op": "probe" })),
            reply,
        })
        .expect("call");
        assert!(
            missing.is_err(),
            "unknown subject has no capability: {missing:?}"
        );
    }

    /// A subject a host bin contributes through the `extend` seam (what the cli does with its private
    /// identity/roaming subjects). Daemon-safe: it touches nothing outside the registry.
    struct Contributed;
    impl the_use::Subject for Contributed {
        fn id(&self) -> &'static str {
            "contributed"
        }
        fn kind(&self) -> &'static str {
            "test"
        }
        fn summary(&self) -> &'static str {
            "a host-contributed subject"
        }
        fn probe(&self, _env: &the_use::UseEnv) -> the_use::SubjectProbe {
            the_use::SubjectProbe {
                installed: true,
                detail: Some("present".into()),
            }
        }
        fn activate(
            &self,
            _env: &the_use::UseEnv,
            _cx: &the_use::UseContext,
        ) -> Result<the_use::SubjectOutcome, command::diag::Diagnostic> {
            Ok(the_use::SubjectOutcome::new().detail("ran", true))
        }
        fn deactivate(
            &self,
            _env: &the_use::UseEnv,
        ) -> Result<the_use::SubjectOutcome, command::diag::Diagnostic> {
            Ok(the_use::SubjectOutcome::new())
        }
    }

    fn extend_with_contributed(reg: the_use::SubjectRegistry) -> the_use::SubjectRegistry {
        reg.register(Box::new(Contributed))
    }

    // The registry is extended, not forked (SUBJ1): a host bin's `extend` adds its subjects ON TOP of the
    // built-ins, and the contributed subject is reachable through the router the same as a built-in — AND
    // runs its write verb (`activate`) in thepiad (SUBJ6/RES6), returning the outcome on the reply. This is
    // the seam the cli registers its private identity/roaming subjects through.
    #[tokio::test]
    async fn a_contributed_subject_is_reachable_and_activates_in_the_daemon() {
        let (router, _h) = ractor::Actor::spawn(None, tractor::Router, ())
            .await
            .expect("spawn router");
        register_subjects(&router, extend_with_contributed).await;

        // The built-ins are still there (extend seeded with_builtins): claude resolves.
        let claude = ractor::call!(router, |reply| RouterMsg::Invoke {
            env: Envelope::request("claude", json!({ "op": "probe" })),
            reply,
        })
        .expect("call");
        assert!(claude.is_ok(), "built-ins survive the extend: {claude:?}");

        // The contributed subject probes through the router.
        let probe = ractor::call!(router, |reply| RouterMsg::Invoke {
            env: Envelope::request("contributed", json!({ "op": "probe" })),
            reply,
        })
        .expect("call")
        .expect("terminal reply");
        assert_eq!(
            probe.payload.get("installed").and_then(|v| v.as_bool()),
            Some(true),
            "contributed subject probed in the daemon: {}",
            probe.payload
        );

        // And its `activate` write verb runs IN thepiad, returning the encoded outcome (RES6): the detail
        // the subject produced (`ran = true`) arrives on the reply.
        let activated = ractor::call!(router, |reply| RouterMsg::Invoke {
            env: Envelope::request(
                "contributed",
                json!({ "op": "activate", "attention": true })
            ),
            reply,
        })
        .expect("call")
        .expect("terminal reply");
        let outcome = the_use::cmd::outcome_from_json(&activated.payload);
        assert!(
            outcome
                .details
                .iter()
                .any(|(k, v)| k == "ran" && v.as_bool() == Some(true)),
            "activate ran in the daemon and its detail crossed the wire: {}",
            activated.payload
        );
    }
}
