//! The provider side of the command path (SPEC-0009 `IMPL3`, `CAP3`/`VERB6`) — the reusable contract a
//! daemon implements to contribute a `the <command>`, so a provider is its business logic plus one
//! call, not a hand-rolled socket loop.
//!
//! Two pieces:
//!
//! - [`Capability`] — the business logic: Command→Response, one request payload in, one response
//!   payload out. No presentation, no envelope, no socket (`IMPL3`: the capability actor emits results,
//!   it does not render them, and never links the CLI's output crate). The chat demo's `reply_to` is
//!   the canonical one-liner.
//! - [`serve_provider`] — connect to the hub, register the command, then run the **thin per-connection
//!   I/O task**: read each request envelope the hub forwards, route it onto a [`CapabilityActor`], and
//!   write the reply back under the **same** `corr` (`VERB6`). The actor never touches the socket; the
//!   I/O task never holds business state. Graceful on SIGINT/SIGTERM (daemon-lifecycle rule); dropping
//!   the connection deregisters the command at the hub (`SUP9`).
//!
//! This is the template a real provider copies: implement [`Capability`], call [`serve_provider`].

use std::io;
use std::path::Path;

use ractor::{Actor, ActorProcessingErr, ActorRef, RpcReplyPort};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

use crate::{Envelope, ReconnectPolicy};

/// Largest frame accepted on the provider connection (1 MiB), matching the hub's `MAX_FRAME`.
const MAX_FRAME: usize = 1 << 20;

/// A capability a provider contributes: answer one request `payload` with one response `payload`
/// (`CAP3`; the payload is the actor-message, opaque to the hub's routing). Pure business logic,
/// serialized onto the [`CapabilityActor`]'s single-threaded mailbox, so `&self` plus any interior
/// state is the one access point. Synchronous today (the demo is CPU-trivial); an async variant is an
/// edges-time decision once a capability needs to do I/O.
pub trait Capability: Send + Sync + 'static {
    /// Answer one request. Returning a [`Value`] keeps the contract codec-agnostic here (`WIRE3` JSON
    /// control plane); a typed/schema'd result (`RES2`) is the boundary's concern, not this trait's.
    fn handle(&self, payload: Value) -> Value;
}

/// Messages the capability actor accepts: one request/reply invoke (`VERB1`).
pub enum CapMsg {
    /// Answer `payload` through the reply port.
    Invoke(Value, RpcReplyPort<Value>),
}

/// The generic capability actor (`IMPL3`): wraps a [`Capability`] in a ractor actor so a provider's
/// logic runs on a supervised, single-threaded mailbox instead of inline in the I/O loop.
pub struct CapabilityActor<C>(pub C);

impl<C: Capability> Actor for CapabilityActor<C> {
    type Msg = CapMsg;
    type State = ();
    type Arguments = ();

    async fn pre_start(
        &self,
        _myself: ActorRef<Self::Msg>,
        _args: (),
    ) -> Result<Self::State, ActorProcessingErr> {
        Ok(())
    }

    async fn handle(
        &self,
        _myself: ActorRef<Self::Msg>,
        msg: Self::Msg,
        _state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        match msg {
            CapMsg::Invoke(payload, reply) => {
                if !reply.is_closed() {
                    let _ = reply.send(self.0.handle(payload));
                }
            }
        }
        Ok(())
    }
}

async fn write_frame(s: &mut (impl AsyncWriteExt + Unpin), v: &Value) -> io::Result<()> {
    let body = serde_json::to_vec(v)?;
    s.write_all(&(body.len() as u32).to_be_bytes()).await?;
    s.write_all(&body).await?;
    s.flush().await
}

async fn read_frame(s: &mut (impl AsyncReadExt + Unpin)) -> io::Result<Option<Value>> {
    let mut len = [0u8; 4];
    match s.read_exact(&mut len).await {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let n = u32::from_be_bytes(len) as usize;
    if n > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame exceeds max size",
        ));
    }
    let mut buf = vec![0u8; n];
    s.read_exact(&mut buf).await?;
    Ok(Some(serde_json::from_slice(&buf)?))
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

/// Blocking entry point for a provider `main`: build a Tokio runtime, discover the hub socket
/// ([`crate::hub_socket_path`]), and serve with the default reconnect policy, exiting non-zero on a
/// fatal error. This is the whole of a hello-world provider's `main`: a [`Capability`] plus this one
/// call, with zero infra of its own. A provider that needs control (a custom socket/policy, its own
/// runtime) calls [`serve_provider`] directly instead.
pub fn run_provider<C: Capability>(command: &str, about: &str, capability: C) {
    let rt = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("{command}: cannot start the runtime: {e}");
            std::process::exit(1);
        }
    };
    let socket = crate::hub_socket_path();
    let served = rt.block_on(serve_provider(
        &socket,
        command,
        about,
        None,
        capability,
        ReconnectPolicy::default(),
    ));
    if let Err(e) = served {
        eprintln!("{command}: {e}");
        std::process::exit(1);
    }
}

/// How one connection to the hub ended, so the reconnect loop knows whether to stop or re-attach.
enum ServeEnd {
    /// The process was signalled (SIGINT/SIGTERM): stop for good.
    Signalled,
    /// The connection dropped, was refused, or the hub rejected registration: re-attach (`SUP7`).
    Disconnected,
}

/// Connect to the hub at `socket`, register `command` (one-line `about` manifest), then serve the hub's
/// forwarded requests onto `capability`. **Reconnects** with exponential backoff (`SUP7`): it attaches
/// whether the hub is up first or appears later (any-order), and re-attaches if the hub restarts,
/// re-registering each time (idempotent, `SUP8`). The capability actor is spawned **once** and reused
/// across reconnections, so any in-actor state survives a hub blip. Returns only when the process is
/// signalled (graceful shutdown, daemon-lifecycle rule). The provider's whole lifecycle in one call
/// (`IMPL3` provider side).
///
/// Protocol on each held connection (4-byte big-endian length prefix + JSON body; routed messages are
/// `WIRE1` envelopes):
///
/// ```text
/// 1. send  {"op":"register","command":"<cmd>","about":"<about>"}   -> read the {"ok":...} ack
/// 2. loop: read  Envelope { corr, cap, payload }   (a request the hub forwarded)
///          send  Envelope { corr, payload }        (the capability's reply, SAME corr, VERB6)
/// ```
pub async fn serve_provider<C: Capability>(
    socket: &Path,
    command: &str,
    about: &str,
    grammar: Option<Value>,
    capability: C,
    policy: ReconnectPolicy,
) -> io::Result<()> {
    // Spawn the capability actor ONCE; the reconnect loop below only re-establishes the connection, so
    // the actor (and any state it holds) outlives a dropped/restarted hub.
    let (actor, _handle) = Actor::spawn(None, CapabilityActor(capability), ())
        .await
        .map_err(|e| io::Error::other(format!("spawn capability actor: {e}")))?;

    let mut attempt: u32 = 0;
    loop {
        // A failed connect (the hub is not listening yet, or has gone away) just falls through to the
        // backoff below and retries (SUP7); a successful one serves until it drops or we are signalled.
        if let Ok(stream) = UnixStream::connect(socket).await {
            attempt = 0; // a successful connect resets the backoff
            if let ServeEnd::Signalled = serve_once(stream, command, about, &grammar, &actor).await
            {
                break;
            }
            // ServeEnd::Disconnected falls through to the backoff + re-attach.
        }

        let delay = policy.delay(attempt);
        attempt = attempt.saturating_add(1);
        // A signal during the backoff must still stop us promptly (never wedge, VERB7).
        tokio::select! {
            _ = wait_for_shutdown() => break,
            _ = tokio::time::sleep(delay) => {}
        }
    }

    actor.stop(None);
    Ok(())
}

/// One connection's lifetime: register, then serve forwarded requests onto `actor` until the process is
/// signalled or the connection drops. Any I/O error (or a rejected/absent registration ack) ends the
/// connection as [`ServeEnd::Disconnected`] so the caller re-attaches with backoff, rather than failing
/// the whole provider.
async fn serve_once(
    mut stream: UnixStream,
    command: &str,
    about: &str,
    grammar: &Option<Value>,
    actor: &ActorRef<CapMsg>,
) -> ServeEnd {
    // 1. Register the command (carrying the optional nested grammar, CAP11), then confirm the hub
    //    accepted it.
    let mut reg = serde_json::json!({ "op": "register", "command": command, "about": about });
    if let Some(g) = grammar {
        reg["grammar"] = g.clone();
    }
    if write_frame(&mut stream, &reg).await.is_err() {
        return ServeEnd::Disconnected;
    }
    match read_frame(&mut stream).await {
        Ok(Some(ack)) if ack.get("ok").is_some() => {}
        _ => return ServeEnd::Disconnected, // rejected or dropped: back off and try again
    }

    // 2. The thin I/O task: forward each request onto the actor, write its reply back by corr. The
    //    actor never sees the socket; this loop never sees the business logic.
    loop {
        tokio::select! {
            _ = wait_for_shutdown() => return ServeEnd::Signalled,
            frame = read_frame(&mut stream) => match frame {
                Ok(Some(req)) => {
                    let Ok(env) = serde_json::from_value::<Envelope>(req) else {
                        continue; // not an envelope we can route; ignore (VERB7: never wedge)
                    };
                    // Only a request is served by a one-shot Capability. A forwarded Cancel (WIRE7) must
                    // never be handed to the capability as a request, and provider-side stream emit
                    // (a Stream request producing N frames) is P6 — ignore both for now, never reply.
                    if env.verb != crate::Verb::Request {
                        continue;
                    }
                    let answer = match ractor::call!(actor, CapMsg::Invoke, env.payload.clone()) {
                        Ok(v) => v,
                        Err(e) => serde_json::json!({ "err": format!("capability error: {e}") }),
                    };
                    if let Some(corr) = env.corr {
                        let reply = Envelope::reply(corr, &env.cap, answer);
                        if write_frame(&mut stream, &serde_json::to_value(&reply).unwrap_or(Value::Null))
                            .await
                            .is_err()
                        {
                            return ServeEnd::Disconnected;
                        }
                    }
                }
                _ => return ServeEnd::Disconnected, // clean EOF or read error: the hub is gone
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;
    use tokio::net::UnixListener;

    struct Echoer;
    impl Capability for Echoer {
        fn handle(&self, payload: Value) -> Value {
            json!({ "echo": payload })
        }
    }

    #[tokio::test]
    async fn capability_actor_answers_through_its_reply_port() {
        let (actor, handle) = Actor::spawn(None, CapabilityActor(Echoer), ())
            .await
            .expect("spawn");
        let out = ractor::call!(actor, CapMsg::Invoke, json!({ "text": "hi" })).expect("invoke");
        assert_eq!(out, json!({ "echo": { "text": "hi" } }));
        actor.stop(None);
        handle.await.expect("join");
    }

    /// SUP7: a provider started BEFORE the hub keeps retrying and attaches once the hub appears
    /// (any-order), re-registering on connect.
    #[tokio::test]
    async fn provider_attaches_once_the_hub_appears_late() {
        let path = std::env::temp_dir().join(format!("tractor-sup7-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);

        // Start the provider first, with NO hub listening yet. Fast backoff so the test is quick.
        let p = path.clone();
        let provider = tokio::spawn(async move {
            let policy = ReconnectPolicy {
                initial: Duration::from_millis(20),
                max: Duration::from_millis(100),
                factor: 2,
            };
            let _ = serve_provider(&p, "chat", "demo", None, Echoer, policy).await;
        });

        // The hub appears only now. The provider must still find it and register.
        tokio::time::sleep(Duration::from_millis(80)).await;
        let listener = UnixListener::bind(&path).expect("bind hub");
        let (mut conn, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .expect("provider connected within 2s (SUP7)")
            .expect("accept");

        // Read the register frame it sent (4-byte length prefix + JSON body).
        let mut len = [0u8; 4];
        tokio::time::timeout(Duration::from_secs(2), conn.read_exact(&mut len))
            .await
            .expect("register frame arrives")
            .expect("read len");
        let n = u32::from_be_bytes(len) as usize;
        let mut body = vec![0u8; n];
        conn.read_exact(&mut body).await.expect("read body");
        let reg: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(reg["op"], "register");
        assert_eq!(reg["command"], "chat");

        provider.abort();
        let _ = std::fs::remove_file(&path);
    }
}
