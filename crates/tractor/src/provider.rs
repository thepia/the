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

    /// Opt in to the **doctor/health inventory** (SPEC-0009 `CAP12`, the reserved [`DOCTOR_CAP`](crate::DOCTOR_CAP)):
    /// return a serialized `CheckReport` describing this provider's health, or `None` (the default) to
    /// contribute nothing. The serve loop answers a `cap: DOCTOR_CAP` request with this; thepiad aggregates
    /// it across all providers. Payload-opaque here (a `CheckReport`-shaped [`Value`]); the typed schema
    /// lives in the `command::check` boundary crate, keeping `tractor` codec-agnostic.
    fn doctor(&self) -> Option<Value> {
        None
    }
}

/// Messages the capability actor accepts.
pub enum CapMsg {
    /// Answer `payload` through the reply port (`VERB1`).
    Invoke(Value, RpcReplyPort<Value>),
    /// Answer the provider's doctor/health report (`CAP12`), or `None` if it contributes no checks.
    Doctor(RpcReplyPort<Option<Value>>),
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
            CapMsg::Doctor(reply) => {
                if !reply.is_closed() {
                    let _ = reply.send(self.0.doctor());
                }
            }
        }
        Ok(())
    }
}

/// Why a mid-handle prompt could not be answered (SPEC-0009 `WIRE8`, provider side). Terminal, never a
/// hang (`VERB7`): the caller going away or cancelling ends the prompt instead of blocking forever.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptError {
    /// The caller / hub connection went away before an answer arrived (EOF or I/O error).
    Unavailable,
    /// The caller cancelled the invocation during the prompt (a `WIRE7` `Cancel` on this corr).
    Cancelled,
}

/// The handle a [`PromptingCapability`] uses to ask the caller mid-invocation (SPEC-0009 `WIRE8`). It
/// borrows the provider's hub connection for the life of one `handle`, writes a provider→caller `prompt`
/// request on the live `corr`, and reads the caller's answer back, **payload-opaque** (a `Value` in, a
/// `Value` out; the typed `PromptSpec`/`PromptAnswer` are the boundary's concern, not tractor's). At most
/// one prompt is outstanding at a time (the sequential `serve_prompting_once` loop guarantees it, `WIRE8`).
pub struct Prompter<'a, S> {
    stream: &'a mut S,
    corr: u64,
}

impl<'a, S: AsyncReadExt + AsyncWriteExt + Unpin> Prompter<'a, S> {
    /// Send `payload` as a `prompt` request on the live corr and await the caller's answer payload. The
    /// answer is the payload of a `cap: PROMPT_CAP` `Reply` on the same corr; a `WIRE7` `Cancel` on this
    /// corr aborts with [`PromptError::Cancelled`]; a dropped connection is [`PromptError::Unavailable`].
    pub async fn prompt(&mut self, payload: Value) -> Result<Value, PromptError> {
        let req = Envelope::prompt(self.corr, payload);
        let frame = serde_json::to_value(&req).unwrap_or(Value::Null);
        if write_frame(self.stream, &frame).await.is_err() {
            return Err(PromptError::Unavailable);
        }
        // Read the next frame; it is the answer (sequential serve loop: nothing else is in flight on this
        // connection except a possible Cancel for this corr).
        match read_frame(self.stream).await {
            Ok(Some(v)) => match serde_json::from_value::<Envelope>(v) {
                Ok(ans)
                    if ans.verb == crate::Verb::Reply
                        && ans.cap == crate::PROMPT_CAP
                        && ans.corr == Some(self.corr) =>
                {
                    Ok(ans.payload)
                }
                Ok(c) if c.verb == crate::Verb::Cancel && c.corr == Some(self.corr) => {
                    Err(PromptError::Cancelled)
                }
                // Any other frame on a live prompt is a protocol confusion we cannot answer against:
                // treat as the caller being unavailable rather than blocking (VERB7).
                _ => Err(PromptError::Unavailable),
            },
            _ => Err(PromptError::Unavailable), // EOF / read error: the caller is gone
        }
    }
}

/// A capability that may ask the caller mid-handle (SPEC-0009 `WIRE8`): the prompting cousin of
/// [`Capability`]. `handle` gets a [`Prompter`] it can `prompt(payload).await` on; a capability that
/// never prompts just ignores it and returns its result. Async (unlike one-shot [`Capability`]) because
/// a prompt is a real round-trip to the caller. Served by [`serve_prompting_provider`].
pub trait PromptingCapability: Send + Sync + 'static {
    /// Answer one request, optionally prompting the caller first. Returns the response payload.
    fn handle(
        &self,
        payload: Value,
        prompter: &mut Prompter<'_, UnixStream>,
    ) -> impl std::future::Future<Output = Value> + Send;

    /// The health report this capability contributes to `doctor` (`CAP12`); `None` contributes nothing.
    fn doctor(&self) -> Option<Value> {
        None
    }
}

/// Answer a stream request with a terminal reply: these capabilities do not stream (VERB7).
async fn refuse_stream(stream: &mut UnixStream, env: &Envelope) -> io::Result<()> {
    let Some(corr) = env.corr else {
        return Ok(());
    };
    let reply = Envelope::reply(
        corr,
        &env.cap,
        serde_json::json!({ "err": "streaming not supported" }),
    );
    write_frame(stream, &serde_json::to_value(&reply).unwrap_or(Value::Null)).await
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
            crate::buffers::widen(&stream);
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
                    // A Capability is one-shot: a stream request is refused with a terminal reply, so the
                    // caller is never left waiting. A forwarded Cancel (WIRE7) is never handed to it.
                    if env.verb == crate::Verb::Stream {
                        if refuse_stream(&mut stream, &env).await.is_err() {
                            return ServeEnd::Disconnected;
                        }
                        continue;
                    }
                    if env.verb != crate::Verb::Request {
                        continue;
                    }
                    // A doctor/health request (CAP12) is answered from the capability's `doctor()` report,
                    // not its normal `handle`; a provider that contributes nothing replies `null`.
                    let answer = if env.cap == crate::DOCTOR_CAP {
                        match ractor::call!(actor, CapMsg::Doctor) {
                            Ok(Some(v)) => v,
                            Ok(None) => Value::Null,
                            Err(e) => serde_json::json!({ "err": format!("doctor error: {e}") }),
                        }
                    } else {
                        match ractor::call!(actor, CapMsg::Invoke, env.payload.clone()) {
                            Ok(v) => v,
                            Err(e) => serde_json::json!({ "err": format!("capability error: {e}") }),
                        }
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

/// Like [`serve_provider`] but for a [`PromptingCapability`] that may prompt the caller mid-handle
/// (`WIRE8`). The capability runs **inline** in the per-connection I/O task (not on a separate actor),
/// because a prompt must read/write the live hub connection during the handle; the sequential serve loop
/// keeps at most one request (hence one prompt) in flight, matching the `WIRE8` one-outstanding rule.
/// Reconnects with backoff like [`serve_provider`] (`SUP7`); graceful on signal (daemon-lifecycle rule).
pub async fn serve_prompting_provider<C: PromptingCapability>(
    socket: &Path,
    command: &str,
    about: &str,
    grammar: Option<Value>,
    capability: C,
    policy: ReconnectPolicy,
) -> io::Result<()> {
    let mut attempt: u32 = 0;
    loop {
        if let Ok(stream) = UnixStream::connect(socket).await {
            crate::buffers::widen(&stream);
            attempt = 0;
            if let ServeEnd::Signalled =
                serve_prompting_once(stream, command, about, &grammar, &capability).await
            {
                break;
            }
        }
        let delay = policy.delay(attempt);
        attempt = attempt.saturating_add(1);
        tokio::select! {
            _ = wait_for_shutdown() => break,
            _ = tokio::time::sleep(delay) => {}
        }
    }
    Ok(())
}

/// One prompting connection's lifetime: register, then serve forwarded requests by running the
/// [`PromptingCapability`] **inline** so its `handle` can prompt on the live connection (`WIRE8`). The
/// capability is lent a [`Prompter`] bound to the request's corr for the duration of its handle; the loop
/// is sequential, so the stream is free to write the terminal reply once the handle (and any prompt)
/// returns. Ends as [`ServeEnd::Disconnected`] on any I/O error so the caller re-attaches (`SUP7`).
async fn serve_prompting_once<C: PromptingCapability>(
    mut stream: UnixStream,
    command: &str,
    about: &str,
    grammar: &Option<Value>,
    capability: &C,
) -> ServeEnd {
    // 1. Register (carrying the optional nested grammar, CAP11), then confirm the ack.
    let mut reg = serde_json::json!({ "op": "register", "command": command, "about": about });
    if let Some(g) = grammar {
        reg["grammar"] = g.clone();
    }
    if write_frame(&mut stream, &reg).await.is_err() {
        return ServeEnd::Disconnected;
    }
    match read_frame(&mut stream).await {
        Ok(Some(ack)) if ack.get("ok").is_some() => {}
        _ => return ServeEnd::Disconnected,
    }

    // 2. Serve each request inline so a handle can prompt on the live connection (WIRE8). A forwarded
    //    Cancel outside a handle, or stream emit, is not served here (same scope as serve_once).
    loop {
        tokio::select! {
            _ = wait_for_shutdown() => return ServeEnd::Signalled,
            frame = read_frame(&mut stream) => match frame {
                Ok(Some(req)) => {
                    let Ok(env) = serde_json::from_value::<Envelope>(req) else {
                        continue; // not an envelope we can route; ignore (VERB7: never wedge)
                    };
                    if env.verb == crate::Verb::Stream {
                        if refuse_stream(&mut stream, &env).await.is_err() {
                            return ServeEnd::Disconnected;
                        }
                        continue;
                    }
                    if env.verb != crate::Verb::Request {
                        continue;
                    }
                    let Some(corr) = env.corr else {
                        continue; // a request with no corr cannot be replied to or prompted on
                    };
                    // Run the capability inline, lending it the connection to prompt on (WIRE8). The
                    // Prompter's borrow of `stream` ends with the handle, so the stream is free below.
                    // A doctor request (CAP12) is a health report, never a run of the operation.
                    let answer = if env.cap == crate::DOCTOR_CAP {
                        capability.doctor().unwrap_or(Value::Null)
                    } else {
                        let mut prompter = Prompter {
                            stream: &mut stream,
                            corr,
                        };
                        capability.handle(env.payload.clone(), &mut prompter).await
                    };
                    let reply = Envelope::reply(corr, &env.cap, answer);
                    if write_frame(&mut stream, &serde_json::to_value(&reply).unwrap_or(Value::Null))
                        .await
                        .is_err()
                    {
                        return ServeEnd::Disconnected;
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

    /// An Echoer that also opts into the doctor inventory (CAP12) with one `ok` check.
    struct HealthyEchoer;
    impl Capability for HealthyEchoer {
        fn handle(&self, payload: Value) -> Value {
            json!({ "echo": payload })
        }
        fn doctor(&self) -> Option<Value> {
            Some(json!({
                "v": 1,
                "source": "echoer",
                "checks": [{ "id": "echo", "title": "echoer", "state": "ok", "source": "echoer" }]
            }))
        }
    }

    /// CAP12: a `cap: DOCTOR_CAP` request is answered from the capability's `doctor()` report, not its
    /// normal `handle`.
    #[tokio::test]
    async fn serve_answers_a_doctor_request_from_the_capability_report() {
        let path = std::env::temp_dir().join(format!("tractor-doctor-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).expect("bind hub");
        let p = path.clone();
        let provider = tokio::spawn(async move {
            let policy = ReconnectPolicy {
                initial: Duration::from_millis(20),
                max: Duration::from_millis(100),
                factor: 2,
            };
            let _ = serve_provider(&p, "echo", "demo", None, HealthyEchoer, policy).await;
        });

        let (mut conn, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .expect("provider connected")
            .expect("accept");
        // Register + ack.
        let reg = read_frame(&mut conn).await.expect("io").expect("register");
        assert_eq!(reg["command"], "echo");
        write_frame(&mut conn, &json!({ "ok": true }))
            .await
            .expect("ack");

        // A doctor request on the reserved cap → answered from doctor().
        let req =
            serde_json::to_value(Envelope::request(crate::DOCTOR_CAP, json!(null)).with_corr(5))
                .unwrap();
        write_frame(&mut conn, &req)
            .await
            .expect("send doctor request");
        let reply: Envelope =
            serde_json::from_value(read_frame(&mut conn).await.expect("io").expect("reply"))
                .unwrap();
        assert_eq!(reply.corr, Some(5));
        assert_eq!(reply.payload["source"], "echoer");
        assert_eq!(reply.payload["checks"][0]["state"], "ok");

        provider.abort();
        let _ = std::fs::remove_file(&path);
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

    // ---- WIRE8: provider-side prompting capability (WORK-0090 P7 step 5) ----

    /// A prompting capability: ask the caller to confirm, then echo. On a prompt error it reports the
    /// error kind so a test can assert the never-hang terminal (Cancelled / Unavailable).
    struct ConfirmThenReport;
    impl PromptingCapability for ConfirmThenReport {
        async fn handle(&self, payload: Value, prompter: &mut Prompter<'_, UnixStream>) -> Value {
            match prompter
                .prompt(json!({ "id": 1, "kind": "confirm", "message": "proceed?" }))
                .await
            {
                Ok(a) => json!({
                    "confirmed": a.get("value").cloned().unwrap_or(Value::Null),
                    "echo": payload,
                }),
                Err(e) => json!({ "prompt_err": format!("{e:?}") }),
            }
        }
    }

    /// Spawn a `ConfirmThenReport` prompting provider against a fake hub, register + ack, and return the
    /// accepted connection + the provider task + the socket path (cleaned up by the caller).
    async fn spawn_prompting_provider(
        tag: &str,
    ) -> (UnixStream, tokio::task::JoinHandle<()>, std::path::PathBuf) {
        let path =
            std::env::temp_dir().join(format!("tractor-wire8-{tag}-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).expect("bind hub");
        let p = path.clone();
        let provider = tokio::spawn(async move {
            let policy = ReconnectPolicy {
                initial: Duration::from_millis(20),
                max: Duration::from_millis(100),
                factor: 2,
            };
            let _ = serve_prompting_provider(&p, "flash", "demo", None, ConfirmThenReport, policy)
                .await;
        });
        let (mut conn, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .expect("provider connected within 2s")
            .expect("accept");
        let reg = read_frame(&mut conn)
            .await
            .expect("io")
            .expect("register frame");
        assert_eq!(reg["op"], "register");
        assert_eq!(reg["command"], "flash");
        write_frame(&mut conn, &json!({ "ok": true }))
            .await
            .expect("ack");
        (conn, provider, path)
    }

    /// A doctor request must not run the operation, and a stream request must end.
    #[tokio::test]
    async fn prompting_provider_answers_doctor_and_refuses_a_stream_without_running() {
        let (mut conn, provider, path) = spawn_prompting_provider("doctor").await;
        let doctor = Envelope::request(crate::DOCTOR_CAP, json!(null)).with_corr(3);
        let mut stream = Envelope::request("flash", json!(null)).with_corr(4);
        stream.verb = crate::Verb::Stream;
        for (req, expected) in [
            (doctor, Value::Null),
            (stream, json!({ "err": "streaming not supported" })),
        ] {
            write_frame(&mut conn, &serde_json::to_value(&req).unwrap())
                .await
                .expect("send");
            let frame = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut conn))
                .await
                .expect("answered")
                .expect("io")
                .expect("frame");
            let reply: Envelope = serde_json::from_value(frame).unwrap();
            // The first frame back is the terminal reply: no prompt, so `handle` did not run.
            assert_eq!((reply.verb, reply.corr), (crate::Verb::Reply, req.corr));
            assert_eq!(reply.payload, expected);
        }
        provider.abort();
        let _ = std::fs::remove_file(&path);
    }

    /// WIRE8 end to end on the provider side: a request triggers a prompt on the live corr; the hub
    /// (test) answers; the capability resumes and the terminal reply carries both the answer and the echo.
    #[tokio::test]
    async fn prompting_capability_round_trips_a_prompt() {
        let (mut conn, provider, path) = spawn_prompting_provider("rt").await;

        // Hub forwards a request stamped with corr 7.
        let req = Envelope::request("flash", json!({ "board": "msp" })).with_corr(7);
        write_frame(&mut conn, &serde_json::to_value(&req).unwrap())
            .await
            .expect("send request");

        // The provider emits a prompt on corr 7 (payload opaque: our PromptSpec-shaped Value).
        let prompt: Envelope = serde_json::from_value(
            read_frame(&mut conn)
                .await
                .expect("io")
                .expect("prompt frame"),
        )
        .unwrap();
        assert_eq!(prompt.verb, crate::Verb::Request);
        assert_eq!(prompt.cap, crate::PROMPT_CAP);
        assert_eq!(prompt.corr, Some(7));
        assert_eq!(prompt.payload["kind"], "confirm");

        // Answer it; the provider resumes and sends the terminal reply.
        let ans = Envelope::prompt_answer(7, json!({ "id": 1, "value": true }));
        write_frame(&mut conn, &serde_json::to_value(&ans).unwrap())
            .await
            .expect("answer");
        let reply: Envelope = serde_json::from_value(
            read_frame(&mut conn)
                .await
                .expect("io")
                .expect("terminal reply"),
        )
        .unwrap();
        assert_eq!(reply.verb, crate::Verb::Reply);
        assert_eq!(reply.corr, Some(7));
        assert_eq!(reply.payload["confirmed"], true);
        assert_eq!(reply.payload["echo"]["board"], "msp");

        provider.abort();
        let _ = std::fs::remove_file(&path);
    }

    /// WIRE8 never-hang: if the caller sends a `Cancel` on the live corr instead of answering the prompt,
    /// the prompt aborts terminally (Cancelled) and the invocation still completes (reports the error),
    /// never blocking the provider.
    #[tokio::test]
    async fn prompt_aborts_when_caller_cancels() {
        let (mut conn, provider, path) = spawn_prompting_provider("cancel").await;

        let req = Envelope::request("flash", json!(null)).with_corr(9);
        write_frame(&mut conn, &serde_json::to_value(&req).unwrap())
            .await
            .expect("send request");
        // Drain the prompt, then cancel instead of answering.
        let _prompt = read_frame(&mut conn)
            .await
            .expect("io")
            .expect("prompt frame");
        let cancel = Envelope::cancel(9, "flash");
        write_frame(&mut conn, &serde_json::to_value(&cancel).unwrap())
            .await
            .expect("cancel");

        let reply: Envelope = serde_json::from_value(
            read_frame(&mut conn)
                .await
                .expect("io")
                .expect("terminal reply"),
        )
        .unwrap();
        assert_eq!(reply.corr, Some(9));
        assert!(
            reply.payload["prompt_err"]
                .as_str()
                .unwrap_or_default()
                .contains("Cancelled"),
            "prompt aborts with Cancelled, never hangs: {:?}",
            reply.payload
        );

        provider.abort();
        let _ = std::fs::remove_file(&path);
    }
}
