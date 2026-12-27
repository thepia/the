//! Message throughput through the hub: client, `thepiad`, a registered provider and back, with one
//! connection per request as a CLI command makes it.
//!
//! `just perf` prints messages and payload bytes per second from an optimised build, for each payload
//! size in [`LOADS`]. The floors are far below them: they catch a collapse (a sleep or a lock in the
//! path), not a slow machine.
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

const CLIENTS: usize = 8;

/// One payload size to measure.
struct Load {
    label: &'static str,
    /// Bytes of payload carried each way.
    bytes: usize,
    messages: usize,
    floor_per_second: f64,
}

const fn load(label: &'static str, bytes: usize, messages: usize, floor_per_second: f64) -> Load {
    Load {
        label,
        bytes,
        messages,
        floor_per_second,
    }
}

const LOADS: &[Load] = &[
    load("small", 0, 2_000, 200.0),
    load("64 KB", 64 * 1024, 400, 20.0),
    load("256 KB", 256 * 1024, 200, 5.0),
];

struct Echoes;

impl Capability for Echoes {
    fn handle(&self, payload: Value) -> Value {
        payload
    }
}

/// One routed request on its own connection, as a CLI command makes it.
async fn round_trip(hub: &Path, data: &str) -> Value {
    let envelope = Envelope::request("perf", json!({ "op": "lease_list", "data": data }));
    let mut frame = serde_json::to_value(&envelope).expect("envelope");
    frame["op"] = Value::String("invoke".into());
    let mut conn = Conn::connect(hub).await.expect("connect");
    conn.send(&frame).await.expect("send");
    conn.recv().await.expect("receive").expect("a reply")
}

async fn rate(load: &Load, hub: &Arc<PathBuf>, clients: usize) -> f64 {
    let data = Arc::new("x".repeat(load.bytes));
    let each = load.messages / clients;
    let started = Instant::now();
    let tasks: Vec<_> = (0..clients)
        .map(|_| {
            let (hub, data) = (hub.clone(), data.clone());
            tokio::spawn(async move {
                for _ in 0..each {
                    let reply = round_trip(&hub, &data).await;
                    assert!(reply.get("err").is_none(), "{reply}");
                }
            })
        })
        .collect();
    for task in tasks {
        task.await.expect("client");
    }
    let per_second = (each * clients) as f64 / started.elapsed().as_secs_f64();
    let megabytes = per_second * load.bytes as f64 / 1e6;
    let throughput = if load.bytes > 0 {
        format!(", {megabytes:.0} MB/s")
    } else {
        String::new()
    };
    println!(
        "thepiad routed, {}, {clients} client(s): {per_second:.0} msg/s{throughput}",
        load.label
    );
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
            if round_trip(&hub, "").await.get("err").is_none() {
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

async fn measure(tag: &str, clients: usize) {
    let hub = Hub::start(tag).await;
    for load in LOADS {
        let per_second = rate(load, &hub.socket, clients).await;
        assert!(
            per_second > load.floor_per_second,
            "{}, {clients} client(s): {per_second:.0} msg/s",
            load.label
        );
    }
    hub.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_routed_through_the_hub() {
    measure("one", 1).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_requests_routed_through_the_hub() {
    measure("many", CLIENTS).await;
}
