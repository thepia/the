//! The thepiad control socket (WORK-0047) — a Unix-domain socket speaking length-prefixed JSON frames.
//!
//! **Edges are registered adapters, not a hand-wired `match`** (the organisation the spike proves, C2;
//! the daemon analogue of the command `Target`/`Registry`, ADR-0006/WORK-0038). Each edge is an
//! [`Edge`] with an `op` key; [`serve`] dispatches a request by **registry lookup**, so adding an edge
//! is `registry.register(Box::new(MyEdge))` with **zero change to the dispatch or the core**. The
//! builtin edges are `ping` (request/reply → [`crate::actors::echo`]) and `tail` (`subscribe` + `emit`,
//! streaming → [`crate::actors::ticker`]). The public thin crate uses JSON frames here; the private
//! `cli` build routes `thepia-proto`.
//!
//! Framing: a 4-byte big-endian length prefix then that many JSON bytes. The length is checked against
//! [`MAX_FRAME`] **before** a buffer is allocated, so one oversized frame cannot OOM the daemon
//! (break-finder S6; the daemon has no per-actor memory isolation).

use std::future::Future;
use std::io;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Instant;

use ractor::ActorRef;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Mutex, mpsc, watch};

use the_wire::Envelope;

use crate::actors::echo::EchoMsg;
use crate::actors::ticker::TickerMsg;
use crate::launch::LaunchManager;
use crate::providers::Providers;

/// Largest control-socket frame accepted (1 MiB). Rejected before allocation.
pub const MAX_FRAME: usize = 1 << 20;

/// The daemon's own identity, reported by the `status` edge (and compared build-id vs on-disk for
/// `ensure-fresh`, ADR-0008).
#[derive(Clone)]
pub struct DaemonInfo {
    pub name: String,
    pub version: String,
    pub build_id: String,
}

impl DaemonInfo {
    /// Detect this running daemon's identity: `thepiad`, its crate version, and its binary build-id.
    pub fn detect() -> Self {
        Self {
            name: "thepiad".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            build_id: crate::build::current_exe_id(),
        }
    }
}

/// The actor refs the socket edges route onto, plus the daemon's lifecycle context: its identity (for
/// `status`), a shutdown signal (so the `shutdown` edge can request a graceful stop), and the launcher
/// registry (thepiad's supervisor role, for the `children` edge and shutdown ordering).
#[derive(Clone)]
pub struct Core {
    pub echo: ActorRef<EchoMsg>,
    pub ticker: ActorRef<TickerMsg>,
    pub info: Arc<DaemonInfo>,
    pub started: Instant,
    pub shutdown: watch::Sender<bool>,
    pub launches: Arc<Mutex<LaunchManager>>,
    /// Daemons that connected and registered a CLI command (SPEC-0009 `CAP3`; the `register` / `invoke`
    /// / `commands` edges). Generic hub state; inert with no provider connected.
    pub providers: Arc<Mutex<Providers>>,
}

impl Core {
    /// The actor refs with a **default** lifecycle context (a self-contained shutdown channel, detected
    /// identity, empty launcher). For tests / perf / conformance that route edges but do not drive the
    /// real lifecycle; the daemon overrides `shutdown` / `launches` with the ones it owns.
    pub fn new(echo: ActorRef<EchoMsg>, ticker: ActorRef<TickerMsg>) -> Self {
        let (shutdown, _rx) = watch::channel(false);
        Self {
            echo,
            ticker,
            info: Arc::new(DaemonInfo::detect()),
            started: Instant::now(),
            shutdown,
            launches: Arc::new(Mutex::new(LaunchManager::new())),
            providers: Arc::new(Mutex::new(Providers::default())),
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

// ---- the edge-adapter contract (C2) ----

/// Everything an edge needs to handle one request: the parsed request, the actor core, the connection
/// to reply on, and the shutdown signal (for long-lived streaming edges).
pub struct EdgeCtx<'a> {
    pub req: &'a Value,
    pub core: &'a Core,
    pub stream: &'a mut UnixStream,
    pub shutdown: &'a mut watch::Receiver<bool>,
}

impl EdgeCtx<'_> {
    /// A string argument from the request body (`""` if absent).
    pub fn arg(&self, key: &str) -> &str {
        self.req.get(key).and_then(|v| v.as_str()).unwrap_or("")
    }

    /// Write one framed JSON response.
    pub async fn reply(&mut self, v: &Value) -> io::Result<()> {
        write_json(self.stream, v).await
    }
}

/// The boxed future an [`Edge::handle`] returns (so `dyn Edge` is object-safe).
pub type EdgeFuture<'a> = Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>>;

/// A control-socket edge: a routable adapter keyed by its `op`.
pub trait Edge: Send + Sync {
    /// The request `op` this edge handles (its routing key).
    fn op(&self) -> &'static str;
    /// Handle one request on the given connection.
    fn handle<'a>(&'a self, ctx: EdgeCtx<'a>) -> EdgeFuture<'a>;
}

/// The live registry of edges. Routing is a lookup, not a `match`, so a new edge is one `register`.
pub struct EdgeRegistry {
    edges: Vec<Box<dyn Edge>>,
}

impl EdgeRegistry {
    /// The builtin edges: `ping`, `emit`, `subscribe`, plus the lifecycle/metrics edges `status`,
    /// `shutdown`, `children`, `stalls`.
    pub fn with_builtins() -> Self {
        let mut r = Self { edges: Vec::new() };
        r.register(Box::new(PingEdge));
        r.register(Box::new(EmitEdge));
        r.register(Box::new(SubscribeEdge));
        r.register(Box::new(StatusEdge));
        r.register(Box::new(ShutdownEdge));
        r.register(Box::new(ChildrenEdge));
        r.register(Box::new(StallsEdge));
        // The provider-plugin edges (SPEC-0009 CAP3/VERB6, WORK-0070): the hub surface a connecting
        // daemon registers a command on and the CLI routes through. A real, always-present capability,
        // inert until a provider connects. The `the-chat` crate is the reference provider for it.
        r.register(Box::new(RegisterEdge));
        r.register(Box::new(InvokeEdge));
        r.register(Box::new(CommandsEdge));
        r
    }

    /// Register an edge (drop-in; no dispatch change).
    pub fn register(&mut self, edge: Box<dyn Edge>) -> &mut Self {
        self.edges.push(edge);
        self
    }

    /// Route an `op` to its edge.
    pub fn get(&self, op: &str) -> Option<&dyn Edge> {
        self.edges.iter().map(|b| b.as_ref()).find(|e| e.op() == op)
    }

    /// The registered op set (for a drift test).
    pub fn ops(&self) -> Vec<&'static str> {
        self.edges.iter().map(|e| e.op()).collect()
    }
}

impl Default for EdgeRegistry {
    fn default() -> Self {
        Self::with_builtins()
    }
}

struct PingEdge;
impl Edge for PingEdge {
    fn op(&self) -> &'static str {
        "ping"
    }
    fn handle<'a>(&'a self, mut ctx: EdgeCtx<'a>) -> EdgeFuture<'a> {
        Box::pin(async move {
            let msg = ctx.arg("msg").to_string();
            let reply = ractor::call!(ctx.core.echo, EchoMsg::Ping, msg).map_err(to_io)?;
            ctx.reply(&json!({ "ok": reply })).await
        })
    }
}

struct EmitEdge;
impl Edge for EmitEdge {
    fn op(&self) -> &'static str {
        "emit"
    }
    fn handle<'a>(&'a self, mut ctx: EdgeCtx<'a>) -> EdgeFuture<'a> {
        Box::pin(async move {
            let msg = ctx.arg("msg").to_string();
            ractor::call!(ctx.core.ticker, TickerMsg::Emit, msg).map_err(to_io)?;
            ctx.reply(&json!({ "ok": "emitted" })).await
        })
    }
}

/// `status`: the daemon's identity + liveness (name, version, build-id, pid, uptime). The build-id
/// lets a caller compare the resident daemon against the on-disk binary for `ensure-fresh` (ADR-0008).
struct StatusEdge;
impl Edge for StatusEdge {
    fn op(&self) -> &'static str {
        "status"
    }
    fn handle<'a>(&'a self, mut ctx: EdgeCtx<'a>) -> EdgeFuture<'a> {
        Box::pin(async move {
            let info = ctx.core.info.clone();
            let uptime = ctx.core.started.elapsed().as_secs();
            ctx.reply(&json!({
                "name": info.name,
                "version": info.version,
                "build_id": info.build_id,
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
struct ShutdownEdge;
impl Edge for ShutdownEdge {
    fn op(&self) -> &'static str {
        "shutdown"
    }
    fn handle<'a>(&'a self, mut ctx: EdgeCtx<'a>) -> EdgeFuture<'a> {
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
struct ChildrenEdge;
impl Edge for ChildrenEdge {
    fn op(&self) -> &'static str {
        "children"
    }
    fn handle<'a>(&'a self, mut ctx: EdgeCtx<'a>) -> EdgeFuture<'a> {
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

/// `stalls`: the stall-watchdog metrics (whether a monitor is installed, how many actor handlers have
/// stalled past the threshold, the longest handler observed, and the threshold). thepiad's handler-
/// starvation instrument made observable (the metrics/supervisor surface, `watchdog` module).
struct StallsEdge;
impl Edge for StallsEdge {
    fn op(&self) -> &'static str {
        "stalls"
    }
    fn handle<'a>(&'a self, mut ctx: EdgeCtx<'a>) -> EdgeFuture<'a> {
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

struct SubscribeEdge;
impl Edge for SubscribeEdge {
    fn op(&self) -> &'static str {
        "subscribe"
    }
    fn handle<'a>(&'a self, ctx: EdgeCtx<'a>) -> EdgeFuture<'a> {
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

// ---- provider-plugin edges (SPEC-0009 CAP3/VERB6, WORK-0070) ----
//
// `register` (a connecting daemon advertises a command and holds its connection open as a route),
// `invoke` (the CLI routes a command through the hub to the owning provider and awaits its correlated
// reply), and `commands` (the surface of attached providers). The demo that drives them is `the-chat`.

/// A process-wide, monotonically increasing correlation token. Unique among in-flight requests, which
/// is all SPEC-0009 `VERB6` requires (not a secret); the matching reply carries the same token.
static NEXT_TOKEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// `register`: a connecting daemon advertises a command it provides, then its connection becomes a
/// bidirectional route. thepiad writes request [`Envelope`]s to it and reads reply envelopes back,
/// matching each to the waiting caller by the envelope's `corr` token (SPEC-0009 `VERB6`). The
/// connection IS the provider's inbox (capability = reference, PAT-08); closing it deregisters the
/// command (SUP9: pending correlations are dropped with the route).
struct RegisterEdge;
impl Edge for RegisterEdge {
    fn op(&self) -> &'static str {
        "register"
    }
    fn handle<'a>(&'a self, ctx: EdgeCtx<'a>) -> EdgeFuture<'a> {
        Box::pin(async move {
            let command = ctx.arg("command").to_string();
            let about = ctx.arg("about").to_string();
            // Destructure into disjoint locals so the split stream and the shutdown await don't
            // conflict on a borrow of `ctx` (same shape as SubscribeEdge).
            let core = ctx.core;
            let stream = ctx.stream;
            let shutdown = ctx.shutdown;
            if command.is_empty() {
                return write_json(stream, &json!({ "err": "register requires a command" })).await;
            }

            let (out_tx, mut out_rx) = mpsc::channel::<Value>(64);
            let pending: Arc<
                Mutex<std::collections::HashMap<u64, tokio::sync::oneshot::Sender<Value>>>,
            > = Arc::new(Mutex::new(std::collections::HashMap::new()));
            core.providers.lock().await.register(
                command.clone(),
                crate::providers::ProviderHandle {
                    about,
                    outbound: out_tx,
                    pending: pending.clone(),
                },
            );
            write_json(stream, &json!({ "ok": "registered", "command": command })).await?;

            // The held connection is now bidirectional: push `invoke` frames out, read replies in,
            // until the provider disconnects or the daemon shuts down.
            let (mut rd, mut wr) = stream.split();
            loop {
                tokio::select! {
                    _ = shutdown.changed() => break,
                    out = out_rx.recv() => match out {
                        Some(frame) => {
                            if write_json(&mut wr, &frame).await.is_err() {
                                break;
                            }
                        }
                        None => break,
                    },
                    inbound = read_frame(&mut rd, MAX_FRAME) => match inbound {
                        Ok(Some(body)) => {
                            // A reply envelope carries the correlation token in `corr` (VERB6).
                            let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                            if let Some(corr) = v.get("corr").and_then(|t| t.as_u64())
                                && let Some(waiter) = pending.lock().await.remove(&corr)
                            {
                                let _ = waiter.send(v);
                            }
                        }
                        _ => break, // clean EOF or a read error: the provider is gone
                    },
                }
            }
            // The route is gone: deregister so `invoke` reports it honestly rather than hanging.
            core.providers.lock().await.unregister(&command);
            Ok(())
        })
    }
}

/// `invoke`: route a command to its provider and relay the correlated reply. The CLI sends a WIRE1
/// [`Envelope`] (flattened under `op:"invoke"` for edge routing); thepiad mints the correlation token
/// (SPEC-0009 `VERB6`), forwards the same envelope to the provider's held connection, and awaits the
/// matching reply envelope, which it relays to the caller **verbatim**. Terminate-never-hang (`VERB7`):
/// a timeout or a gone provider yields an error, never a wedged caller. The hub does **not** interpret
/// the payload — it is the provider's actor-message, opaque to routing (CAP3).
struct InvokeEdge;
impl Edge for InvokeEdge {
    fn op(&self) -> &'static str {
        "invoke"
    }
    fn handle<'a>(&'a self, mut ctx: EdgeCtx<'a>) -> EdgeFuture<'a> {
        Box::pin(async move {
            use std::sync::atomic::Ordering;
            // The frame is a WIRE1 request envelope (plus `op`, which deserialization ignores).
            let Ok(env) = serde_json::from_value::<Envelope>(ctx.req.clone()) else {
                return ctx.reply(&json!({ "err": "bad-envelope" })).await;
            };
            let command = env.cap.clone();

            let Some(handle) = ctx.core.providers.lock().await.get(&command) else {
                return ctx
                    .reply(&json!({ "err": "no-provider", "command": command }))
                    .await;
            };

            let token = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
            let (tx, rx) = tokio::sync::oneshot::channel::<Value>();
            handle.pending.lock().await.insert(token, tx);

            // Forward the same envelope with the hub-assigned correlation token (VERB6).
            let Ok(fwd) = serde_json::to_value(env.with_corr(token)) else {
                handle.pending.lock().await.remove(&token);
                return ctx.reply(&json!({ "err": "bad-envelope" })).await;
            };
            if handle.outbound.send(fwd).await.is_err() {
                handle.pending.lock().await.remove(&token);
                return ctx
                    .reply(&json!({ "err": "provider-gone", "command": command }))
                    .await;
            }

            match tokio::time::timeout(std::time::Duration::from_secs(10), rx).await {
                // Relay the provider's reply envelope to the caller verbatim.
                Ok(Ok(reply_env)) => ctx.reply(&reply_env).await,
                _ => {
                    // Timed out or the provider's read loop dropped the waiter: discard and report.
                    handle.pending.lock().await.remove(&token);
                    ctx.reply(&json!({ "err": "timeout", "command": command }))
                        .await
                }
            }
        })
    }
}

/// `commands`: the commands currently contributed by connected providers (name + about). The CLI uses
/// it to list daemon-provided commands and to explain, honestly, why `the <command>` is unavailable
/// when no provider is attached (SPEC-0009 `CAP5`, onboarding-as-call-to-action).
struct CommandsEdge;
impl Edge for CommandsEdge {
    fn op(&self) -> &'static str {
        "commands"
    }
    fn handle<'a>(&'a self, mut ctx: EdgeCtx<'a>) -> EdgeFuture<'a> {
        Box::pin(async move {
            let list: Vec<Value> = ctx
                .core
                .providers
                .lock()
                .await
                .list()
                .into_iter()
                .map(|(command, about)| json!({ "command": command, "about": about }))
                .collect();
            ctx.reply(&json!({ "commands": list })).await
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

/// Accept connections and route each through the edge registry, until `shutdown` fires.
pub async fn serve(
    listener: UnixListener,
    core: Core,
    registry: Arc<EdgeRegistry>,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _)) => {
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
    registry: Arc<EdgeRegistry>,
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
        Some(edge) => {
            let ctx = EdgeCtx {
                req: &req,
                core: &core,
                stream: &mut stream,
                shutdown: &mut shutdown,
            };
            edge.handle(ctx).await?;
        }
        None => write_json(&mut stream, &json!({ "err": "unknown op" })).await?,
    }
    Ok(())
}

/// A client connection to the control socket (used by the CLI edges, conformance, and tests).
pub struct Conn {
    stream: UnixStream,
}

impl Conn {
    pub async fn connect(path: &Path) -> io::Result<Self> {
        Ok(Self {
            stream: UnixStream::connect(path).await?,
        })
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
