//! Message throughput through the hub: client, `thepiad`, a registered provider and back, with one
//! connection per request as a CLI command makes it.
//!
//! `just perf` prints the rates from an optimised build. The floor is far below them: it catches a
//! collapse (a sleep or a lock in the path), not a slow machine.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ractor::Actor;
use serde_json::{Value, json};
use thepiad::socket::{self, Conn, Core, OpRegistry};
use thepiad::{Echo, Ticker};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tractor::provider::{Capability, serve_provider};
use tractor::{Envelope, ReconnectPolicy};

const MESSAGES: usize = 2_000;
const CLIENTS: usize = 8;
const FLOOR_PER_SECOND: f64 = 200.0;

struct Echoes;

impl Capability for Echoes {
    fn handle(&self, payload: Value) -> Value {
        payload
    }
}

/// One routed request on its own connection, as a CLI command makes it.
async fn round_trip(hub: &Path) -> Value {
    let envelope = Envelope::request("perf", json!({ "op": "lease_list" }));
    let mut frame = serde_json::to_value(&envelope).expect("envelope");
    frame["op"] = Value::String("invoke".into());
    let mut conn = Conn::connect(hub).await.expect("connect");
    conn.send(&frame).await.expect("send");
    conn.recv().await.expect("receive").expect("a reply")
}

async fn rate(label: &str, hub: &Arc<PathBuf>, clients: usize, total: usize) -> f64 {
    let started = Instant::now();
    let tasks: Vec<_> = (0..clients)
        .map(|_| {
            let hub = hub.clone();
            tokio::spawn(async move {
                for _ in 0..total / clients {
                    let reply = round_trip(&hub).await;
                    assert!(reply.get("err").is_none(), "{reply}");
                }
            })
        })
        .collect();
    for task in tasks {
        task.await.expect("client");
    }
    let per_second = (total / clients * clients) as f64 / started.elapsed().as_secs_f64();
    println!("thepiad routed, {label}: {per_second:.0} msg/s");
    per_second
}

/// A hub in this process with the echoing provider registered on it.
struct Hub {
    socket: Arc<PathBuf>,
    stop: watch::Sender<bool>,
    server: JoinHandle<()>,
    provider: JoinHandle<std::io::Result<()>>,
}

impl Hub {
    async fn start(tag: &str) -> Self {
        let hub = Arc::new(PathBuf::from(format!(
            "/tmp/hub-perf-{}-{tag}.sock",
            std::process::id()
        )));
        let (echo, _) = Actor::spawn(None, Echo, ()).await.expect("echo");
        let (ticker, _) = Actor::spawn(None, Ticker, ()).await.expect("ticker");
        let (stop, stopped) = watch::channel(false);
        let mut core = Core::new(echo.clone(), ticker.clone()).await;
        core.shutdown = stop.clone();
        core.socket = hub.to_path_buf();
        let listener = socket::bind(&hub).await.expect("bind");
        let server = tokio::spawn(socket::serve(
            listener,
            core,
            Arc::new(OpRegistry::with_builtins()),
            stopped,
        ));

        let at = hub.clone();
        let provider = tokio::spawn(async move {
            serve_provider(
                &at,
                "perf",
                "throughput",
                None,
                Echoes,
                ReconnectPolicy::default(),
            )
            .await
        });
        let mut registered = false;
        for _ in 0..500 {
            if round_trip(&hub).await.get("err").is_none() {
                registered = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(registered, "the provider did not register");
        Self {
            socket: hub,
            stop,
            server,
            provider,
        }
    }

    async fn close(self) {
        self.provider.abort();
        let _ = self.stop.send(true);
        let _ = self.server.await;
        let _ = std::fs::remove_file(self.socket.as_path());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_routed_through_the_hub() {
    let hub = Hub::start("one").await;
    let one = rate("1 client", &hub.socket, 1, MESSAGES).await;
    hub.close().await;
    assert!(one > FLOOR_PER_SECOND, "1 client: {one:.0} msg/s");
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_requests_routed_through_the_hub() {
    let hub = Hub::start("many").await;
    let many = rate("8 clients", &hub.socket, CLIENTS, MESSAGES).await;
    hub.close().await;
    assert!(many > FLOOR_PER_SECOND, "8 clients: {many:.0} msg/s");
}
