//! Integration tests for the thepiad control socket (WORK-0047 increment 2): the `ping` request/reply
//! edge and the `tail` stream edge route onto the actor core, and an oversized frame is rejected
//! without taking the daemon down.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use ractor::{Actor, ActorRef};
use serde_json::json;
use thepiad::actors::echo::EchoMsg;
use thepiad::actors::ticker::TickerMsg;
use thepiad::socket::{self, Conn, Core, Edge, EdgeCtx, EdgeFuture, EdgeRegistry};
use thepiad::{Echo, Ticker};
use tokio::sync::watch;

fn temp_sock(tag: &str) -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("thepiad-it-{}-{tag}-{n}.sock", std::process::id()))
}

struct Server {
    path: PathBuf,
    sd_tx: watch::Sender<bool>,
    handle: tokio::task::JoinHandle<()>,
    echo: ActorRef<EchoMsg>,
    ticker: ActorRef<TickerMsg>,
}

impl Server {
    async fn start(tag: &str) -> Self {
        Self::start_with(tag, EdgeRegistry::with_builtins()).await
    }

    async fn start_with(tag: &str, registry: EdgeRegistry) -> Self {
        let path = temp_sock(tag);
        let (echo, _) = Actor::spawn(None, Echo, ()).await.expect("echo");
        let (ticker, _) = Actor::spawn(None, Ticker, ()).await.expect("ticker");
        let (sd_tx, sd_rx) = watch::channel(false);
        // Wire the core's shutdown signal to the same channel serve() watches, so the `shutdown` edge
        // actually stops this server (as it does in the real daemon).
        let mut core = Core::new(echo.clone(), ticker.clone()).await;
        core.shutdown = sd_tx.clone();
        core.socket = path.clone();
        let listener = socket::bind(&path).await.expect("bind");
        let handle = tokio::spawn(socket::serve(listener, core, Arc::new(registry), sd_rx));
        Server {
            path,
            sd_tx,
            handle,
            echo,
            ticker,
        }
    }

    /// Like [`start_with`], but point the daemon's config store at an explicit file (so a config test
    /// writes to a temp path, not the real `~/.thepia/config.toml`).
    async fn start_with_config(tag: &str, cfg: PathBuf) -> Self {
        let path = temp_sock(tag);
        let (echo, _) = Actor::spawn(None, Echo, ()).await.expect("echo");
        let (ticker, _) = Actor::spawn(None, Ticker, ()).await.expect("ticker");
        let (sd_tx, sd_rx) = watch::channel(false);
        let mut core = Core::new(echo.clone(), ticker.clone()).await;
        core.shutdown = sd_tx.clone();
        core.socket = path.clone();
        core.config = Arc::new(tokio::sync::Mutex::new(thepiad::ConfigStore::at(cfg)));
        let listener = socket::bind(&path).await.expect("bind");
        let handle = tokio::spawn(socket::serve(
            listener,
            core,
            Arc::new(EdgeRegistry::with_builtins()),
            sd_rx,
        ));
        Server {
            path,
            sd_tx,
            handle,
            echo,
            ticker,
        }
    }

    async fn stop(self) {
        let _ = self.sd_tx.send(true);
        let _ = self.handle.await;
        self.echo.stop(None);
        self.ticker.stop(None);
        let _ = std::fs::remove_file(&self.path);
    }
}

#[tokio::test]
async fn ping_round_trips() {
    let srv = Server::start("ping").await;
    let mut c = Conn::connect(&srv.path).await.expect("connect");
    c.send(&json!({"op":"ping","msg":"hi"}))
        .await
        .expect("send");
    let resp = c.recv().await.expect("recv").expect("some response");
    assert_eq!(resp.get("ok").and_then(|v| v.as_str()), Some("hi"));
    srv.stop().await;
}

#[tokio::test]
async fn tail_streams_an_emitted_note() {
    let srv = Server::start("tail").await;

    let mut sub = Conn::connect(&srv.path).await.expect("connect sub");
    sub.send(&json!({"op":"subscribe"}))
        .await
        .expect("subscribe");
    // Let the subscribe register (handle_conn casts SubscribeChannel to the ticker).
    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut emitter = Conn::connect(&srv.path).await.expect("connect emit");
    emitter
        .send(&json!({"op":"emit","msg":"tick"}))
        .await
        .expect("emit");
    let _ = emitter.recv().await;

    let note = tokio::time::timeout(Duration::from_secs(2), sub.recv())
        .await
        .expect("note within 2s")
        .expect("recv ok")
        .expect("some note");
    assert_eq!(note.get("note").and_then(|v| v.as_str()), Some("tick"));

    srv.stop().await;
}

#[tokio::test]
async fn status_edge_reports_identity_and_children_is_empty() {
    let srv = Server::start("status").await;
    let mut c = Conn::connect(&srv.path).await.expect("connect");
    c.send(&json!({"op":"status"})).await.expect("send");
    let resp = c.recv().await.expect("recv").expect("response");
    assert_eq!(resp.get("name").and_then(|v| v.as_str()), Some("thepiad"));
    assert!(resp.get("build_id").is_some(), "status carries a build id");
    assert!(
        resp.get("pid").and_then(|v| v.as_u64()).is_some(),
        "status carries the pid"
    );

    let mut c2 = Conn::connect(&srv.path).await.expect("connect");
    c2.send(&json!({"op":"children"})).await.expect("send");
    let resp2 = c2.recv().await.expect("recv").expect("response");
    assert_eq!(
        resp2
            .get("children")
            .and_then(|v| v.as_array())
            .map(Vec::len),
        Some(0),
        "no children launched by default"
    );
    srv.stop().await;
}

#[tokio::test]
async fn shutdown_edge_acknowledges_and_stops_the_server() {
    let srv = Server::start("shutdown").await;
    let mut c = Conn::connect(&srv.path).await.expect("connect");
    c.send(&json!({"op":"shutdown"})).await.expect("send");
    let resp = c.recv().await.expect("recv").expect("response");
    assert_eq!(
        resp.get("ok").and_then(|v| v.as_str()),
        Some("shutting down")
    );
    // The edge fired the daemon's shutdown signal: the server task must now finish on its own.
    tokio::time::timeout(std::time::Duration::from_secs(5), srv.handle)
        .await
        .expect("server stops after the shutdown edge")
        .expect("server task joins");
    let _ = std::fs::remove_file(&srv.path);
    srv.echo.stop(None);
    srv.ticker.stop(None);
}

#[test]
fn builtin_edge_ops_are_the_expected_set() {
    assert_eq!(
        EdgeRegistry::with_builtins().ops(),
        vec![
            "ping",
            "emit",
            "subscribe",
            "status",
            "shutdown",
            "children",
            "stalls",
            // Provider-plugin hub edges (SPEC-0009 CAP3/VERB6, WORK-0070): a real, always-on capability.
            "register",
            "invoke",
            "commands",
            // The-side "run" tier: thepiad spawns an added provider as a supervised child (SUP3/SUP4).
            "launch",
            // Config (SPEC-0009 CFG4): thepiad is the config authority; atomic get/set/list/unset.
            "config",
        ]
    );
}

#[tokio::test]
async fn config_edge_round_trips_set_get_list_unset() {
    // One request per connection (handle_conn is one-shot), so a small reconnect helper.
    async fn req(path: &std::path::Path, msg: serde_json::Value) -> serde_json::Value {
        let mut c = Conn::connect(path).await.expect("connect");
        c.send(&msg).await.expect("send");
        c.recv().await.expect("recv").expect("some response")
    }

    let dir = std::env::temp_dir().join(format!("thepiad-cfg-edge-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let cfg = dir.join("config.toml");
    let srv = Server::start_with_config("config", cfg.clone()).await;

    // set -> ok
    let r = req(
        &srv.path,
        json!({"op":"config","action":"set","key":"track","value":"work"}),
    )
    .await;
    assert_eq!(r.get("ok").and_then(|v| v.as_str()), Some("set"));

    // get -> the value, and it is persisted to the file (atomic write)
    let r = req(
        &srv.path,
        json!({"op":"config","action":"get","key":"track"}),
    )
    .await;
    assert_eq!(r.get("value").and_then(|v| v.as_str()), Some("work"));
    assert!(
        std::fs::read_to_string(&cfg)
            .unwrap()
            .contains("track = \"work\""),
        "set persisted to the file"
    );

    // list -> both keys (dotted nests)
    let _ = req(
        &srv.path,
        json!({"op":"config","action":"set","key":"mesh.host","value":"true"}),
    )
    .await;
    let r = req(&srv.path, json!({"op":"config","action":"list"})).await;
    let entries = r
        .get("entries")
        .and_then(|v| v.as_array())
        .expect("entries");
    assert_eq!(entries.len(), 2, "track + mesh.host");

    // unset -> existed, then absent
    let r = req(
        &srv.path,
        json!({"op":"config","action":"unset","key":"track"}),
    )
    .await;
    assert_eq!(r.get("existed").and_then(|v| v.as_bool()), Some(true));
    let r = req(
        &srv.path,
        json!({"op":"config","action":"get","key":"track"}),
    )
    .await;
    assert!(
        r.get("value").map(|v| v.is_null()).unwrap_or(false),
        "unset key reads back null"
    );

    srv.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn stalls_edge_reports_watchdog_metrics() {
    // Install the process-global stall monitor (as `run_daemon` does); the edge must then report it
    // enabled and carry the metric fields.
    thepiad::watchdog::install(std::time::Duration::from_millis(100));
    let srv = Server::start("stalls").await;
    let mut c = Conn::connect(&srv.path).await.expect("connect");
    c.send(&json!({"op":"stalls"})).await.expect("send");
    let resp = c.recv().await.expect("recv").expect("response");
    assert_eq!(
        resp.get("enabled").and_then(|v| v.as_bool()),
        Some(true),
        "the stalls edge reports the installed monitor as enabled"
    );
    assert!(
        resp.get("threshold_micros")
            .and_then(|v| v.as_u64())
            .is_some(),
        "enabled metrics carry the stall threshold"
    );
    assert!(
        resp.get("stalls").and_then(|v| v.as_u64()).is_some(),
        "enabled metrics carry the stall count"
    );
    srv.stop().await;
}

// A fake edge defined outside the socket module, proving an edge is a drop-in adapter.
struct PongEdge;
impl Edge for PongEdge {
    fn op(&self) -> &'static str {
        "pong"
    }
    fn handle<'a>(&'a self, mut ctx: EdgeCtx<'a>) -> EdgeFuture<'a> {
        Box::pin(async move { ctx.reply(&json!({ "ok": "pong" })).await })
    }
}

#[tokio::test]
async fn a_registered_edge_routes_with_zero_dispatch_change() {
    // Registering an edge is the ONLY change needed — serve/handle_conn are untouched (C2).
    let mut reg = EdgeRegistry::with_builtins();
    reg.register(Box::new(PongEdge));
    let srv = Server::start_with("c2", reg).await;

    let mut c = Conn::connect(&srv.path).await.expect("connect");
    c.send(&json!({"op":"pong"})).await.expect("send");
    let resp = c.recv().await.expect("recv").expect("some response");
    assert_eq!(resp.get("ok").and_then(|v| v.as_str()), Some("pong"));

    srv.stop().await;
}

// ---- provider-plugin loop (SPEC-0009 CAP3/VERB6/IMPL3): register -> invoke -> reply through the
// real router actor, end to end over the socket. The `chatd` crate is the runnable demo; these
// prove the hub half in the default gate.

#[tokio::test]
async fn provider_register_invoke_reply_round_trips_through_the_router() {
    use tractor::Envelope;
    let srv = Server::start("provider").await;

    // 1. A provider registers `chat` and holds its connection as the route (its I/O is the register
    //    edge's thin loop; the router owns the registry + correlation).
    let mut provider = Conn::connect(&srv.path).await.expect("connect provider");
    provider
        .send(&json!({"op":"register","command":"chat","about":"demo"}))
        .await
        .expect("register");
    let ack = provider.recv().await.expect("recv").expect("ack");
    assert_eq!(ack.get("ok").and_then(|v| v.as_str()), Some("registered"));

    // 2. The provider serves one invoke: read the forwarded request envelope, reply with the SAME
    //    corr the hub stamped (VERB6).
    let provider_task = tokio::spawn(async move {
        let req = provider.recv().await.expect("recv req").expect("request");
        let env: Envelope = serde_json::from_value(req).expect("request envelope");
        let corr = env.corr.expect("hub-assigned corr");
        assert_eq!(env.cap, "chat");
        let text = env
            .payload
            .get("text")
            .and_then(|t| t.as_str())
            .unwrap_or("");
        let reply = Envelope::reply(corr, "chat", json!(format!("you said: {text}")));
        provider
            .send(&serde_json::to_value(&reply).expect("serialize reply"))
            .await
            .expect("send reply");
    });

    // 3. The CLI leg: invoke `chat` through the hub (WIRE1 request under `op:"invoke"`) and read the
    //    relayed reply envelope.
    let mut caller = Conn::connect(&srv.path).await.expect("connect caller");
    let mut frame =
        serde_json::to_value(Envelope::request("chat", json!({"text":"hi"}))).expect("serialize");
    frame["op"] = json!("invoke");
    caller.send(&frame).await.expect("invoke");
    let resp = tokio::time::timeout(Duration::from_secs(5), caller.recv())
        .await
        .expect("reply within 5s (VERB7: never hangs)")
        .expect("recv ok")
        .expect("reply");
    let reply: Envelope = serde_json::from_value(resp).expect("reply envelope");
    assert_eq!(reply.payload, json!("you said: hi"));

    provider_task.await.expect("provider task");
    srv.stop().await;
}

#[tokio::test]
async fn invoke_with_no_provider_reports_it_without_hang() {
    use tractor::Envelope;
    let srv = Server::start("no-provider").await;
    let mut caller = Conn::connect(&srv.path).await.expect("connect");
    let mut frame =
        serde_json::to_value(Envelope::request("ghost", json!(null))).expect("serialize");
    frame["op"] = json!("invoke");
    caller.send(&frame).await.expect("invoke");
    let resp = tokio::time::timeout(Duration::from_secs(5), caller.recv())
        .await
        .expect("a terminal answer within 5s (VERB7)")
        .expect("recv ok")
        .expect("response");
    assert_eq!(
        resp.get("err").and_then(|v| v.as_str()),
        Some("no-provider"),
        "an unattached command is an honest terminal error, never a hang"
    );
    srv.stop().await;
}

#[tokio::test]
async fn commands_edge_reflects_an_attached_provider() {
    let srv = Server::start("commands").await;

    // No provider yet: the surface is empty (CAP5 — honest about what is attached).
    let mut c = Conn::connect(&srv.path).await.expect("connect");
    c.send(&json!({"op":"commands"})).await.expect("send");
    let before = c.recv().await.expect("recv").expect("response");
    assert_eq!(
        before
            .get("commands")
            .and_then(|v| v.as_array())
            .map(Vec::len),
        Some(0)
    );

    // A provider registers and holds its connection; the surface now lists it.
    let mut provider = Conn::connect(&srv.path).await.expect("connect provider");
    provider
        .send(&json!({"op":"register","command":"chat","about":"ping-pong demo"}))
        .await
        .expect("register");
    let _ack = provider.recv().await.expect("recv").expect("ack");

    let mut c2 = Conn::connect(&srv.path).await.expect("connect");
    c2.send(&json!({"op":"commands"})).await.expect("send");
    let after = c2.recv().await.expect("recv").expect("response");
    let cmds = after
        .get("commands")
        .and_then(|v| v.as_array())
        .expect("commands array");
    assert_eq!(cmds.len(), 1);
    assert_eq!(
        cmds[0].get("command").and_then(|v| v.as_str()),
        Some("chat")
    );
    assert_eq!(
        cmds[0].get("about").and_then(|v| v.as_str()),
        Some("ping-pong demo")
    );

    drop(provider);
    srv.stop().await;
}

#[tokio::test]
async fn launch_spawns_a_supervised_child_and_reports_pid() {
    // The `the`-side "run" tier: the `launch` edge spawns a provider as a thepiad child (SUP3/SUP4).
    // Use /bin/echo as a harmless stand-in binary (it exits at once; we only assert spawn + tracking).
    let echo = std::path::Path::new("/bin/echo");
    if !echo.exists() {
        return;
    }
    let srv = Server::start("launch").await;
    let mut c = Conn::connect(&srv.path).await.expect("connect");
    c.send(&json!({"op":"launch","path":"/bin/echo","name":"demo"}))
        .await
        .expect("send");
    let resp = c.recv().await.expect("recv").expect("response");
    assert_eq!(resp.get("ok").and_then(|v| v.as_str()), Some("launched"));
    assert!(
        resp.get("pid").and_then(|v| v.as_u64()).is_some(),
        "launch reports the child pid"
    );

    // thepiad now tracks it as a child (the `children` edge sees it).
    let mut c2 = Conn::connect(&srv.path).await.expect("connect");
    c2.send(&json!({"op":"children"})).await.expect("send");
    let kids = c2.recv().await.expect("recv").expect("response");
    let arr = kids
        .get("children")
        .and_then(|v| v.as_array())
        .expect("children array");
    assert!(
        arr.iter()
            .any(|k| k.get("name").and_then(|n| n.as_str()) == Some("demo")),
        "the launched child is a tracked, supervised child"
    );
    srv.stop().await;
}

#[tokio::test]
async fn launch_without_a_path_is_an_error() {
    let srv = Server::start("launch-empty").await;
    let mut c = Conn::connect(&srv.path).await.expect("connect");
    c.send(&json!({"op":"launch"})).await.expect("send");
    let resp = c.recv().await.expect("recv").expect("response");
    assert!(
        resp.get("err").is_some(),
        "a launch with no path is rejected"
    );
    srv.stop().await;
}

#[tokio::test]
async fn oversized_frame_is_rejected_and_server_survives() {
    let srv = Server::start("s6").await;

    // Claim a frame far larger than MAX_FRAME; the server must reject before allocating.
    let mut attacker = Conn::connect(&srv.path).await.expect("connect attacker");
    attacker
        .send_len_prefix(u32::MAX)
        .await
        .expect("send len prefix");
    let _ = attacker.recv().await; // server closes the connection
    drop(attacker);

    // The server survived: a normal ping on a fresh connection still works.
    let mut c = Conn::connect(&srv.path).await.expect("connect");
    c.send(&json!({"op":"ping","msg":"alive"}))
        .await
        .expect("send");
    let resp = c.recv().await.expect("recv").expect("some response");
    assert_eq!(resp.get("ok").and_then(|v| v.as_str()), Some("alive"));

    srv.stop().await;
}
