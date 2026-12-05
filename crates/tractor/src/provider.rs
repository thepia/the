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

use crate::Envelope;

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

/// Connect to the hub at `socket`, register `command` (one-line `about` manifest), then serve the hub's
/// forwarded requests onto `capability` until the connection drops or the process is signalled. The
/// provider's whole lifecycle in one call (`IMPL3` provider side).
///
/// Protocol on the held connection (4-byte big-endian length prefix + JSON body; routed messages are
/// `WIRE1` envelopes):
///
/// ```text
/// 1. send  {"op":"register","command":"<cmd>","about":"<about>"}   -> read the {"ok":...} ack
/// 2. loop: read  Envelope { corr, cap, payload }   (a request the hub forwarded)
///          send  Envelope { corr, payload }        (the capability's reply, SAME corr — VERB6)
/// ```
pub async fn serve_provider<C: Capability>(
    socket: &Path,
    command: &str,
    about: &str,
    capability: C,
) -> io::Result<()> {
    let mut stream = UnixStream::connect(socket).await.map_err(|e| {
        io::Error::new(
            e.kind(),
            format!(
                "cannot reach the hub at {} ({e}); start it with `the doctor daemon start`",
                socket.display()
            ),
        )
    })?;

    // 1. Register the command we provide, then confirm the hub accepted it.
    write_frame(
        &mut stream,
        &serde_json::json!({ "op": "register", "command": command, "about": about }),
    )
    .await?;
    match read_frame(&mut stream).await? {
        Some(ack) if ack.get("ok").is_some() => {}
        other => {
            return Err(io::Error::other(format!(
                "the hub did not accept registration: {other:?}"
            )));
        }
    }

    // 2. Spawn the capability actor (business logic on its own mailbox).
    let (actor, _handle) = Actor::spawn(None, CapabilityActor(capability), ())
        .await
        .map_err(|e| io::Error::other(format!("spawn capability actor: {e}")))?;

    // 3. The thin I/O task: forward each request onto the actor, write its reply back by corr. The
    //    actor never sees the socket; this loop never sees the business logic.
    loop {
        tokio::select! {
            _ = wait_for_shutdown() => break,
            frame = read_frame(&mut stream) => match frame {
                Ok(Some(req)) => {
                    let Ok(env) = serde_json::from_value::<Envelope>(req) else {
                        continue; // not an envelope we can route; ignore (VERB7: never wedge)
                    };
                    let answer = match ractor::call!(actor, CapMsg::Invoke, env.payload.clone()) {
                        Ok(v) => v,
                        Err(e) => serde_json::json!({ "err": format!("capability error: {e}") }),
                    };
                    if let Some(corr) = env.corr {
                        let reply = Envelope::reply(corr, &env.cap, answer);
                        write_frame(&mut stream, &serde_json::to_value(&reply)?).await?;
                    }
                }
                Ok(None) => break,   // the hub closed the connection
                Err(_) => break,     // read error: treat as gone
            },
        }
    }

    actor.stop(None);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
}
