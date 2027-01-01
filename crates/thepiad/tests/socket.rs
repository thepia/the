//! Integration tests for the thepiad control socket (WORK-0047 increment 2): the `ping` request/reply
//! op and the `tail` stream op route onto the actor core, and an oversized frame is rejected
//! without taking the daemon down.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use ractor::{Actor, ActorRef};
use serde_json::json;
use thepiad::actors::echo::EchoMsg;
use thepiad::actors::ticker::TickerMsg;
use thepiad::socket::{self, Conn, Core, Op, OpCtx, OpFuture, OpRegistry};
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
        Self::start_with(tag, OpRegistry::with_builtins()).await
    }

    async fn start_with(tag: &str, registry: OpRegistry) -> Self {
        let path = temp_sock(tag);
        let (echo, _) = Actor::spawn(None, Echo, ()).await.expect("echo");
        let (ticker, _) = Actor::spawn(None, Ticker, ()).await.expect("ticker");
        let (sd_tx, sd_rx) = watch::channel(false);
        // Wire the core's shutdown signal to the same channel serve() watches, so the `shutdown` op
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

    /// Like [`start_with`], but point the daemon's config store at an explicit [`ConfigStore`] (so a
    /// config test writes to a temp path, not the real `~/.thepia/config.toml`, and can supply a
    /// schema-validated store to exercise the daemon's CAP7 validation path).
    async fn start_with_store(tag: &str, store: thepiad::ConfigStore) -> Self {
        let path = temp_sock(tag);
        let (echo, _) = Actor::spawn(None, Echo, ()).await.expect("echo");
        let (ticker, _) = Actor::spawn(None, Ticker, ()).await.expect("ticker");
        let (sd_tx, sd_rx) = watch::channel(false);
        let mut core = Core::new(echo.clone(), ticker.clone()).await;
        core.shutdown = sd_tx.clone();
        core.socket = path.clone();
        core.config = Arc::new(tokio::sync::Mutex::new(store));
        let listener = socket::bind(&path).await.expect("bind");
        let handle = tokio::spawn(socket::serve(
            listener,
            core,
            Arc::new(OpRegistry::with_builtins()),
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
async fn status_op_reports_identity_and_children_is_empty() {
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
async fn shutdown_op_acknowledges_and_stops_the_server() {
    let srv = Server::start("shutdown").await;
    let mut c = Conn::connect(&srv.path).await.expect("connect");
    c.send(&json!({"op":"shutdown"})).await.expect("send");
    let resp = c.recv().await.expect("recv").expect("response");
    assert_eq!(
        resp.get("ok").and_then(|v| v.as_str()),
        Some("shutting down")
    );
    // The op fired the daemon's shutdown signal: the server task must now finish on its own.
    tokio::time::timeout(std::time::Duration::from_secs(5), srv.handle)
        .await
        .expect("server stops after the shutdown op")
        .expect("server task joins");
    let _ = std::fs::remove_file(&srv.path);
    srv.echo.stop(None);
    srv.ticker.stop(None);
}

#[test]
fn builtin_ops_are_the_expected_set() {
    assert_eq!(
        OpRegistry::with_builtins().ops(),
        vec![
            "ping",
            "emit",
            "subscribe",
            "status",
            "shutdown",
            "children",
            "daemons",
            // The `use` subject catalog (SPEC-0009 CAP10); interim scaffold, to retire once subjects are
            // read from the router's registered capabilities (CAP13).
            "subjects",
            "stalls",
            // Provider-plugin hub ops (SPEC-0009 CAP3/VERB6, WORK-0070): a real, always-on capability.
            "register",
            "invoke",
            "commands",
            // Aggregate the health inventory across connected providers (SPEC-0009 CAP12).
            "doctor",
            // The-side "run" tier: thepiad spawns an added provider as a supervised child (SUP3/SUP4).
            "launch",
        ]
    );
}

#[tokio::test]
async fn config_builtin_round_trips_via_invoke_and_is_advertised() {
    // `config` is a thepiad BUILT-IN command (SPEC-0009 CFG2/CFG4): not a bespoke control op, but a
    // command served through the same `invoke` path a provider command takes, with opaque-passthrough
    // args `{"args":[action, key, value?]}`. One request per connection (handle_conn is one-shot).
    async fn invoke(path: &std::path::Path, args: &[&str]) -> serde_json::Value {
        let env = tractor::Envelope::request(
            "config",
            json!({ "args": args.iter().map(|s| s.to_string()).collect::<Vec<_>>() }),
        );
        let mut frame = serde_json::to_value(&env).expect("envelope");
        frame["op"] = serde_json::Value::String("invoke".into());
        let mut c = Conn::connect(path).await.expect("connect");
        c.send(&frame).await.expect("send");
        c.recv().await.expect("recv").expect("some response")
    }

    let dir = std::env::temp_dir().join(format!("thepiad-cfg-builtin-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let cfg = dir.join("config.toml");
    let srv = Server::start_with_store("config", thepiad::ConfigStore::at(cfg.clone())).await;

    // thepiad advertises `config` as a command, so `the` surfaces it dynamically (and it vanishes when
    // the daemon is down).
    let mut cmds_conn = Conn::connect(&srv.path).await.expect("connect");
    cmds_conn
        .send(&json!({"op":"commands"}))
        .await
        .expect("commands");
    let cmds = cmds_conn.recv().await.expect("recv").expect("response");
    let advertised = cmds
        .get("commands")
        .and_then(|v| v.as_array())
        .expect("commands array")
        .iter()
        .filter_map(|c| c.get("command").and_then(|v| v.as_str()))
        .any(|c| c == "config");
    assert!(advertised, "thepiad advertises the config command: {cmds}");

    // set -> a confirmation payload, and it is persisted to the file (atomic write)
    let r = invoke(&srv.path, &["set", "track", "work"]).await;
    assert_eq!(
        r.get("payload").and_then(|v| v.as_str()),
        Some("set track = work")
    );
    assert!(
        std::fs::read_to_string(&cfg)
            .unwrap()
            .contains("track = \"work\""),
        "set persisted to the file"
    );

    // get -> the value
    let r = invoke(&srv.path, &["get", "track"]).await;
    assert_eq!(r.get("payload").and_then(|v| v.as_str()), Some("work"));

    // list -> both keys (dotted nests)
    let _ = invoke(&srv.path, &["set", "mesh.host", "true"]).await;
    let r = invoke(&srv.path, &["list"]).await;
    let list = r.get("payload").and_then(|v| v.as_str()).expect("payload");
    assert!(list.contains("track = work"), "list shows track: {list}");
    assert!(
        list.contains("mesh.host = true"),
        "list shows mesh.host: {list}"
    );

    // unset -> confirmation, then a later get is an error frame (missing key)
    let r = invoke(&srv.path, &["unset", "track"]).await;
    assert_eq!(
        r.get("payload").and_then(|v| v.as_str()),
        Some("removed track")
    );
    let r = invoke(&srv.path, &["get", "track"]).await;
    assert!(
        r.get("err").and_then(|v| v.as_str()).is_some(),
        "a removed key reads back as an error frame: {r}"
    );

    srv.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn config_set_is_validated_by_the_lenient_schema() {
    // Proves P1's first-consumer wiring end to end: a thepiad built from its lenient schema
    // (`thepiad::CONFIG_KEYS`: autostart=Bool, track=Str) validates a `config set` of a known key's
    // value through the real `invoke` path, while still allowing undeclared keys/tables (lenient).
    async fn invoke(path: &std::path::Path, args: &[&str]) -> serde_json::Value {
        let env = tractor::Envelope::request(
            "config",
            json!({ "args": args.iter().map(|s| s.to_string()).collect::<Vec<_>>() }),
        );
        let mut frame = serde_json::to_value(&env).expect("envelope");
        frame["op"] = serde_json::Value::String("invoke".into());
        let mut c = Conn::connect(path).await.expect("connect");
        c.send(&frame).await.expect("send");
        c.recv().await.expect("recv").expect("some response")
    }

    let dir = std::env::temp_dir().join(format!("thepiad-cfg-schema-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let cfg = dir.join("config.toml");
    let store = thepiad::ConfigStore::with_schema(
        cfg.clone(),
        thepiad::Schema::lenient(thepiad::CONFIG_KEYS),
    );
    let srv = Server::start_with_store("cfg-schema", store).await;

    // A declared key with a bad value is REJECTED (autostart must be a bool) -> err frame, no payload,
    // and nothing is written to the file.
    let r = invoke(&srv.path, &["set", "autostart", "notabool"]).await;
    assert!(
        r.get("payload").is_none(),
        "bad value has no success payload: {r}"
    );
    assert!(
        r.get("err")
            .and_then(|v| v.as_str())
            .is_some_and(|e| e.contains("bool")),
        "rejection names the bool kind: {r}"
    );
    assert!(
        !std::fs::read_to_string(&cfg)
            .map(|s| s.contains("autostart"))
            .unwrap_or(false),
        "a rejected set never wrote the key"
    );

    // The same key with a valid value is accepted and persisted.
    let r = invoke(&srv.path, &["set", "autostart", "true"]).await;
    assert_eq!(
        r.get("payload").and_then(|v| v.as_str()),
        Some("set autostart = true")
    );

    // An UNDECLARED key is still allowed (lenient): the shared config.toml must keep foreign keys/tables.
    let r = invoke(&srv.path, &["set", "mesh.host", "example.com"]).await;
    assert_eq!(
        r.get("payload").and_then(|v| v.as_str()),
        Some("set mesh.host = example.com")
    );

    srv.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn stalls_op_reports_watchdog_metrics() {
    // Install the process-global stall monitor (as `run_daemon` does); the op must then report it
    // enabled and carry the metric fields.
    thepiad::watchdog::install(std::time::Duration::from_millis(100));
    let srv = Server::start("stalls").await;
    let mut c = Conn::connect(&srv.path).await.expect("connect");
    c.send(&json!({"op":"stalls"})).await.expect("send");
    let resp = c.recv().await.expect("recv").expect("response");
    assert_eq!(
        resp.get("enabled").and_then(|v| v.as_bool()),
        Some(true),
        "the stalls op reports the installed monitor as enabled"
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

// A fake op defined outside the socket module, proving an op is a drop-in adapter.
struct PongOp;
impl Op for PongOp {
    fn name(&self) -> &'static str {
        "pong"
    }
    fn handle<'a>(&'a self, mut ctx: OpCtx<'a>) -> OpFuture<'a> {
        Box::pin(async move { ctx.reply(&json!({ "ok": "pong" })).await })
    }
}

#[tokio::test]
async fn a_registered_op_routes_with_zero_dispatch_change() {
    // Registering an op is the ONLY change needed — serve/handle_conn are untouched (C2).
    let mut reg = OpRegistry::with_builtins();
    reg.register(Box::new(PongOp));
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
    //    op's thin loop; the router owns the registry + correlation).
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

/// CAP11 hub carriage: a provider that registers a nested grammar has it returned **verbatim** by the
/// `commands` edge, so the CLI can reconstruct the typed subcommand tree (the producer side of P5b).
#[tokio::test]
async fn commands_carries_a_registered_provider_grammar() {
    let srv = Server::start("grammar").await;

    // A provider registers `hwd` WITH a nested grammar.
    let mut provider = Conn::connect(&srv.path).await.expect("connect provider");
    let grammar = json!({
        "name": "hwd",
        "about": "board control",
        "subcommands": [{ "name": "console", "about": "attach the console" }]
    });
    provider
        .send(&json!({
            "op": "register", "command": "hwd", "about": "board control",
            "grammar": grammar.clone()
        }))
        .await
        .expect("register");
    let ack = provider.recv().await.expect("recv").expect("ack");
    assert_eq!(ack.get("ok").and_then(|v| v.as_str()), Some("registered"));

    // The `commands` edge returns the grammar verbatim (an opaque-tier command would have none).
    let mut caller = Conn::connect(&srv.path).await.expect("connect caller");
    caller
        .send(&json!({ "op": "commands" }))
        .await
        .expect("commands");
    let resp = tokio::time::timeout(Duration::from_secs(5), caller.recv())
        .await
        .expect("reply within 5s")
        .expect("recv ok")
        .expect("commands reply");
    let list = resp
        .get("commands")
        .and_then(|c| c.as_array())
        .expect("commands array");
    let hwd = list
        .iter()
        .find(|e| e.get("command").and_then(|v| v.as_str()) == Some("hwd"))
        .expect("the registered provider command is listed");
    assert_eq!(
        hwd.get("grammar"),
        Some(&grammar),
        "the nested grammar is carried verbatim for CLI reconstruction (CAP11)"
    );

    drop(provider);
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
async fn doctor_op_aggregates_a_providers_check_report() {
    use tractor::{DOCTOR_CAP, Envelope};
    let srv = Server::start("doctor").await;

    // A provider registers `hwd`, then answers a fanned-out doctor request with a CheckReport (CAP12).
    let mut provider = Conn::connect(&srv.path).await.expect("connect provider");
    provider
        .send(&json!({ "op": "register", "command": "hwd", "about": "board control" }))
        .await
        .expect("register");
    let ack = provider.recv().await.expect("recv").expect("ack");
    assert_eq!(ack.get("ok").and_then(|v| v.as_str()), Some("registered"));

    // Responder: reply to each forwarded doctor request with the provider's report.
    let responder = tokio::spawn(async move {
        while let Ok(Some(fwd)) = provider.recv().await {
            let Ok(env) = serde_json::from_value::<Envelope>(fwd) else {
                continue;
            };
            if let Some(corr) = env.corr {
                let report = json!({
                    "v": 1, "source": "hwd",
                    "checks": [{ "id": "ports", "title": "usb ports", "state": "ok", "source": "hwd" }]
                });
                let reply =
                    serde_json::to_value(Envelope::reply(corr, DOCTOR_CAP, report)).unwrap();
                let _ = provider.send(&reply).await;
            }
        }
    });

    // The `doctor` edge fans out to the provider and aggregates its report.
    let mut caller = Conn::connect(&srv.path).await.expect("connect caller");
    caller
        .send(&json!({ "op": "doctor" }))
        .await
        .expect("doctor");
    let resp = tokio::time::timeout(Duration::from_secs(5), caller.recv())
        .await
        .expect("a doctor reply within 5s")
        .expect("recv ok")
        .expect("doctor reply");
    let reports = resp
        .get("reports")
        .and_then(|r| r.as_array())
        .expect("reports array");
    let hwd = reports
        .iter()
        .find(|r| r.get("source").and_then(|v| v.as_str()) == Some("hwd"))
        .expect("the provider's report is aggregated");
    assert_eq!(hwd["checks"][0]["state"], "ok");

    responder.abort();
    srv.stop().await;
}

#[tokio::test]
async fn commands_op_reflects_an_attached_provider() {
    let srv = Server::start("commands").await;

    // Names on the commands surface right now (sorted). thepiad's own built-ins (e.g. `config`) are
    // always present; external providers add to them.
    async fn command_names(path: &std::path::Path) -> Vec<String> {
        let mut c = Conn::connect(path).await.expect("connect");
        c.send(&json!({"op":"commands"})).await.expect("send");
        let resp = c.recv().await.expect("recv").expect("response");
        resp.get("commands")
            .and_then(|v| v.as_array())
            .expect("commands array")
            .iter()
            .filter_map(|c| c.get("command").and_then(|v| v.as_str()).map(String::from))
            .collect()
    }

    // No external provider yet: the surface carries only thepiad's built-ins, never the provider
    // command (CAP5 — honest about what is attached).
    let before = command_names(&srv.path).await;
    assert!(
        before.contains(&"config".to_string()),
        "built-in config is always advertised: {before:?}"
    );
    assert!(
        !before.contains(&"chat".to_string()),
        "no provider attached yet: {before:?}"
    );

    // A provider registers and holds its connection; the surface now lists it.
    let mut provider = Conn::connect(&srv.path).await.expect("connect provider");
    provider
        .send(&json!({"op":"register","command":"chat","about":"ping-pong demo"}))
        .await
        .expect("register");
    let _ack = provider.recv().await.expect("recv").expect("ack");

    let after = command_names(&srv.path).await;
    assert!(
        after.contains(&"chat".to_string()),
        "the attached provider's command now shows: {after:?}"
    );
    assert!(
        after.contains(&"config".to_string()),
        "the built-in is still advertised alongside the provider: {after:?}"
    );

    drop(provider);
    srv.stop().await;
}

#[tokio::test]
async fn launch_spawns_a_supervised_child_and_reports_pid() {
    // The `the`-side "run" tier: the `launch` op spawns a provider as a thepiad child (SUP3/SUP4).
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

    // thepiad now tracks it as a child (the `children` op sees it).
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
async fn daemons_op_lists_launched_providers_with_state() {
    // The catalog view `the use` reads: a provider launched via the `launch` tier shows up as a
    // configured provider daemon with a reconciled running/stopped state (SPEC-0009 CAP10).
    let echo = std::path::Path::new("/bin/echo");
    if !echo.exists() {
        return;
    }
    let srv = Server::start("daemons").await;

    // No launched daemons yet: an empty catalog.
    let mut c0 = Conn::connect(&srv.path).await.expect("connect");
    c0.send(&json!({"op":"daemons"})).await.expect("send");
    let empty = c0.recv().await.expect("recv").expect("response");
    assert_eq!(
        empty
            .get("daemons")
            .and_then(|v| v.as_array())
            .map(Vec::len),
        Some(0),
        "no configured daemons before any launch"
    );

    // Launch one as a supervised child.
    let mut c = Conn::connect(&srv.path).await.expect("connect");
    c.send(&json!({"op":"launch","path":"/bin/echo","name":"chat"}))
        .await
        .expect("send");
    let _ = c.recv().await.expect("recv").expect("response");

    // It now appears in the catalog as a provider, with a running|stopped state.
    let mut c2 = Conn::connect(&srv.path).await.expect("connect");
    c2.send(&json!({"op":"daemons"})).await.expect("send");
    let reply = c2.recv().await.expect("recv").expect("response");
    let daemons = reply
        .get("daemons")
        .and_then(|v| v.as_array())
        .expect("daemons array");
    let chat = daemons
        .iter()
        .find(|d| d.get("name").and_then(|n| n.as_str()) == Some("chat"))
        .expect("the launched provider is listed");
    assert_eq!(chat.get("kind").and_then(|k| k.as_str()), Some("provider"));
    let state = chat.get("state").and_then(|s| s.as_str()).unwrap_or("");
    // /bin/echo is not a provider: it never registers a command, so the reconciled state must NEVER be
    // `running` (the inconsistency this reconciliation fixes) — only `connecting` or `stopped`.
    assert!(
        state == "connecting" || state == "stopped",
        "a non-registering binary is never `running`, got {state:?}"
    );
    srv.stop().await;
}

/// Locate the built `chatd` (target/debug/chatd, a sibling of the test deps dir); build it if absent so
/// the regression test is robust when run alone (a full `cargo test --workspace` already builds it).
fn locate_chatd() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let target_dir = exe.parent()?.parent()?; // target/debug/deps/<test> -> target/debug
    let chatd = target_dir.join("chatd");
    if chatd.is_file() {
        return Some(chatd);
    }
    // chatd's binary is gated behind its dev-only `daemon` feature (required-features), so the build
    // MUST pass it; without the feature cargo errors "requires the features: daemon".
    let ok = std::process::Command::new(env!("CARGO"))
        .args([
            "build",
            "-p",
            "chatd",
            "--bin",
            "chatd",
            "--features",
            "daemon",
        ])
        .status()
        .ok()?
        .success();
    (ok && chatd.is_file()).then_some(chatd)
}

// Opt-in (not in the default gate / `nix flake check`): launches the dev-only `chatd` provider as a
// real supervised child and waits on async registration. chatd is built only with its `daemon` feature
// and is NOT a release binary, so a clean release/sandbox build has no valid chatd to launch. Heavy and
// timing-sensitive; run it deliberately via `just test-provider`.
#[tokio::test]
#[ignore = "heavy e2e; launches the dev-only chatd provider — run via `just test-provider`"]
async fn a_launched_provider_registers_and_the_catalog_reconciles_routability() {
    // Regression (the reported inconsistency): `the use ./chatd` launches chatd, which MUST connect and
    // register its command so `the chat` resolves (the `commands` op lists it); and the `daemons` catalog
    // state MUST be reconciled against the router — `running` only when the command is actually routable,
    // never merely because the pid is alive.
    let Some(chatd) = locate_chatd() else {
        return;
    };
    let srv = Server::start("provider-reg").await;

    // Launch chatd as a supervised child pointing back at this hub.
    let mut c = Conn::connect(&srv.path).await.expect("connect");
    c.send(&json!({"op":"launch","path": chatd.to_string_lossy(), "name":"chat"}))
        .await
        .expect("send");
    let resp = c.recv().await.expect("recv").expect("response");
    assert_eq!(
        resp.get("ok").and_then(|v| v.as_str()),
        Some("launched"),
        "launch ok: {resp}"
    );
    let pid = resp.get("pid").and_then(|v| v.as_u64());

    // chatd connects + registers asynchronously (SUP7); poll the commands op until `chat` is routable.
    let mut registered = false;
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut q = Conn::connect(&srv.path).await.expect("connect");
        q.send(&json!({"op":"commands"})).await.expect("send");
        let cmds = q.recv().await.expect("recv").expect("response");
        let has_chat = cmds
            .get("commands")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .any(|c| c.get("command").and_then(|x| x.as_str()) == Some("chat"))
            })
            .unwrap_or(false);
        if has_chat {
            registered = true;
            break;
        }
    }
    assert!(
        registered,
        "chatd must register `chat` so `the chat` resolves (commands op)"
    );

    // The catalog reconciles: chat is `running` because it is routable (not merely pid-alive).
    let mut d = Conn::connect(&srv.path).await.expect("connect");
    d.send(&json!({"op":"daemons"})).await.expect("send");
    let reply = d.recv().await.expect("recv").expect("response");
    let chat = reply
        .get("daemons")
        .and_then(|v| v.as_array())
        .and_then(|a| {
            a.iter()
                .find(|x| x.get("name").and_then(|n| n.as_str()) == Some("chat"))
        })
        .expect("chat in the daemons catalog");
    assert_eq!(
        chat.get("state").and_then(|s| s.as_str()),
        Some("running"),
        "reconciled running: routable, not just pid-alive"
    );

    srv.stop().await;
    // The harness Core does not reap launcher children on stop; terminate the chatd child we spawned.
    if let Some(pid) = pid {
        let _ = std::process::Command::new("kill")
            .arg("-TERM")
            .arg(pid.to_string())
            .status();
    }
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

/// Requests that overlap, each larger than a socket buffer, so the hub is part-way through reading one
/// reply when the next request arrives.
#[tokio::test(flavor = "multi_thread")]
async fn overlapping_large_requests_keep_the_provider() {
    struct Echoes;
    impl tractor::provider::Capability for Echoes {
        fn handle(&self, payload: serde_json::Value) -> serde_json::Value {
            payload
        }
    }
    async fn ask(path: &std::path::Path, text: &str) -> serde_json::Value {
        let envelope = tractor::Envelope::request("overlap", json!({ "text": text }));
        let mut frame = serde_json::to_value(&envelope).expect("envelope");
        frame["op"] = json!("invoke");
        let mut c = Conn::connect(path).await.expect("connect");
        c.send(&frame).await.expect("send");
        c.recv().await.expect("recv").expect("a reply")
    }

    let srv = Server::start("overlap").await;
    let at = srv.path.clone();
    let provider = tokio::spawn(async move {
        tractor::provider::serve_provider(
            &at,
            "overlap",
            "echo",
            None,
            Echoes,
            tractor::ReconnectPolicy::default(),
        )
        .await
    });
    let mut registered = false;
    for _ in 0..500 {
        if ask(&srv.path, "ready?").await.get("err").is_none() {
            registered = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(registered, "the provider registered");

    let clients: Vec<_> = (0..8)
        .map(|n| {
            let path = srv.path.clone();
            tokio::spawn(async move {
                let text = n.to_string().repeat(200_000);
                for _ in 0..20 {
                    let reply = ask(&path, &text).await;
                    assert_eq!(reply.get("err"), None, "client {n}");
                    assert_eq!(reply["payload"]["text"].as_str(), Some(text.as_str()));
                }
            })
        })
        .collect();
    let all = async {
        for client in clients {
            client.await.expect("client");
        }
    };
    tokio::time::timeout(Duration::from_secs(60), all)
        .await
        .expect("no request hangs");

    provider.abort();
    srv.stop().await;
}
