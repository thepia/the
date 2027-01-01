//! The **router actor** (SPEC-0009 `IMPL3`) — the hub's routing core as an actor, not a mutex threaded
//! through a coroutine. It owns the provider registry and the in-flight correlation table, and it
//! routes by the `WIRE1` envelope's `corr` token (`VERB6`): a `Request` goes out to the owning
//! provider's connection; the matching `Reply` comes back on a separate message and completes the
//! parked caller. The router is **opaque to the payload** — it moves envelopes, it does not interpret
//! the capability's actor-message (`CAP3`).
//!
//! Why an actor (not `Arc<Mutex<Providers>>`): the registry and the correlation table are one piece of
//! mutable state with one owner, so a single-threaded mailbox is the natural guard — no lock discipline,
//! and the ordering property that makes correlation race-free (below). A thin per-connection I/O task
//! does the byte↔message work and feeds the router `Register`/`Reply`/`Unregister` messages, so the
//! router never blocks on a socket (`IMPL3`).
//!
//! **Terminate-never-hang (`VERB7`):** every `Invoke` resolves. A missing provider fails immediately
//! (`NoProvider`); a provider whose connection drops fails its pending invokes (`ProviderGone`, `SUP9`);
//! a caller that gave up (its reply port closed) is reaped. A late reply with no waiter is discarded.
//!
//! **Stream + cancel (`WIRE7`):** an [`RouterMsg::InvokeStream`] routes a `Stream` request exactly like a
//! unary invoke (one minted `corr`, parked by `VERB6`), but the correlation stays **open across replies**:
//! each `verb: Stream` frame the provider sends on that `corr` is delivered as a [`StreamFrame::Item`], and
//! the single `verb: Reply` terminal (or an error) as the one [`StreamFrame::End`] that releases it. An
//! [`RouterMsg::Cancel`] names an in-flight `corr`, is forwarded to the owning provider, resolves the caller
//! terminally, and is idempotent for an unknown corr.
//!
//! **Prompt (`WIRE8`):** a provider has no TTY, so a mid-invocation prompt flows **provider→caller** on the
//! live `corr`. An [`RouterMsg::InvokePrompting`] parks the caller with a **prompt sink** alongside its
//! reply port; a provider-originated `verb: Request`, `cap: PROMPT_CAP` frame on that `corr` is
//! reverse-delivered onto the sink (the correlation stays open, it is not a terminal). The caller answers
//! with an [`RouterMsg::Answer`] (a `cap: PROMPT_CAP` `Reply`) the hub forwards back to the owning provider,
//! also without releasing the correlation. Reverse delivery to a parked caller is the one capability WIRE8
//! adds over WIRE7.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use ractor::{Actor, ActorProcessingErr, ActorRef, RpcReplyPort};
use tokio::sync::{mpsc, oneshot};

use serde_json::Value;

use crate::{Envelope, PROMPT_CAP, Verb};

/// Stream frames the router holds for a caller that is not reading yet, beyond the caller's own channel.
const STREAM_BACKLOG: usize = 256;

/// Why an [`RouterMsg::Invoke`] could not be answered. The success case is the provider's reply
/// [`Envelope`]; these are the terminal errors a caller renders as a call-to-action (`VERB7`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvokeError {
    /// No provider is registered for the command (the hub is up, nothing is attached).
    NoProvider,
    /// The provider's connection dropped before it replied (`SUP9`).
    ProviderGone,
    /// The caller cancelled the in-flight request/stream (VERB3/`WIRE7`).
    Cancelled,
    /// The stream caller fell too far behind and the router dropped the stream (it never blocks on one).
    Overflow,
}

/// The outcome of routing one command to its provider: the reply envelope, or a terminal error.
pub type InvokeResult = Result<Envelope, InvokeError>;

/// One delivery to a streaming caller (`WIRE7`): an intermediate stream item, or the single terminal that
/// ends the stream. Exactly one [`StreamFrame::End`] is delivered per stream (a clean terminal reply, or a
/// terminal error — provider gone, cancelled, no provider).
#[derive(Debug, Clone)]
pub enum StreamFrame {
    /// An intermediate stream item: the provider's `verb: Stream` envelope on the request's `corr`.
    Item(Envelope),
    /// The stream ended: `Ok(terminal reply envelope)` on a clean finish, or a terminal `Err`.
    End(InvokeResult),
}

/// A parked caller awaiting its provider (held in the correlation table by `corr`). A unary reply port
/// (request/reply, completed once), or a stream frame sink held open across items (`WIRE7`).
enum Waiter {
    Unary(RpcReplyPort<InvokeResult>),
    Stream(StreamSink),
}

/// The router's end of a stream: a bounded item backlog and the one terminal. A forwarder task moves both
/// to the caller's channel, so a slow caller never blocks the router mailbox.
struct StreamSink {
    items: mpsc::Sender<StreamFrame>,
    end: oneshot::Sender<InvokeResult>,
}

impl StreamSink {
    fn forward_to(caller: mpsc::Sender<StreamFrame>) -> Self {
        let (items, mut backlog) = mpsc::channel(STREAM_BACKLOG);
        let (end, ended) = oneshot::channel();
        tokio::spawn(async move {
            while let Some(frame) = backlog.recv().await {
                if caller.send(frame).await.is_err() {
                    return; // the caller dropped the stream
                }
            }
            if let Ok(result) = ended.await {
                let _ = caller.send(StreamFrame::End(result)).await;
            }
        });
        Self { items, end }
    }
}

/// One parked caller in the correlation table: the command it is awaiting, its terminal [`Waiter`], and
/// an optional `WIRE8` **prompt sink** (present only for a prompting invoke) onto which the hub
/// reverse-delivers provider-originated prompts on this corr.
struct Parked {
    command: String,
    waiter: Waiter,
    /// The caller's prompt sink (`WIRE8`); `None` for a non-prompting [`RouterMsg::Invoke`]/`InvokeStream`.
    prompts: Option<mpsc::Sender<Envelope>>,
}

/// Resolve a parked caller **terminally** (release the correlation): send a unary reply port its result,
/// or a stream sink its one [`StreamFrame::End`].
fn resolve(waiter: Waiter, result: InvokeResult) {
    match waiter {
        Waiter::Unary(port) => {
            let _ = port.send(result);
        }
        Waiter::Stream(sink) => {
            // Dropping `items` lets the forwarder drain the backlog and then deliver this terminal.
            let _ = sink.end.send(result);
        }
    }
}

/// A live route to one connected provider: push request envelopes onto its held connection. The
/// connection *is* the provider's inbox (capability = reference, PAT-08).
struct Route {
    /// The provider's one-line description (its registration manifest), for [`RouterMsg::List`].
    about: String,
    /// The provider's optional **nested command grammar** (SPEC-0009 `CAP11`), as registered: the
    /// serialized `CommandSpec` the CLI reconstructs into a typed subcommand tree. `None` = opaque tier.
    grammar: Option<Value>,
    /// Push an outbound request envelope onto the provider's held connection (its I/O task owns the rx).
    outbound: mpsc::Sender<Envelope>,
}

/// A capability implemented **in-process** (SPEC-0009 CAP13): `thepiad` itself, or a crate linked into it
/// (e.g. `the-use`'s built-in subjects), answers an invoke directly with no wire leg. The router invokes
/// it exactly like a wire provider (unary `VERB6`) and its reply is an [`InvokeResult`] the same as a
/// remote one, so a local and a remote capability are indistinguishable to a caller.
pub trait LocalCapability: Send + Sync + 'static {
    /// Answer one invoke. `self: Arc<Self>` so the returned future owns its handler and is `'static`
    /// (the router spawns it, so a slow handler never blocks the mailbox). The result rides an
    /// [`InvokeResult`] (a reply [`Envelope`], or an [`InvokeError`]).
    fn invoke(self: Arc<Self>, env: Envelope)
    -> Pin<Box<dyn Future<Output = InvokeResult> + Send>>;
}

/// A registered in-process capability: its catalog metadata (CAP10) plus the handler the router invokes.
struct LocalRoute {
    about: String,
    grammar: Option<Value>,
    handler: Arc<dyn LocalCapability>,
}

/// Messages the router actor accepts. `Register`/`Reply`/`Unregister` come from a provider connection's
/// I/O task; `Invoke`/`List` come from the hub's CLI-facing edges.
pub enum RouterMsg {
    /// A provider connection registered a command (`CAP3`/`ADDR4`). `outbound` pushes request envelopes
    /// onto its connection; `ack` confirms (idempotent, last registration wins — `SUP8`).
    Register {
        command: String,
        about: String,
        /// The provider's optional nested grammar (`CAP11`); `None` = opaque-tier registration.
        grammar: Option<Value>,
        outbound: mpsc::Sender<Envelope>,
        ack: RpcReplyPort<()>,
    },
    /// Register an **in-process** capability (`CAP13`): `thepiad` itself (or a linked crate) answers
    /// invokes directly via `handler`, with no wire leg. Last registration wins (idempotent, `SUP8`),
    /// the same as [`Register`](RouterMsg::Register).
    RegisterLocal {
        command: String,
        about: String,
        grammar: Option<Value>,
        handler: Arc<dyn LocalCapability>,
        ack: RpcReplyPort<()>,
    },
    /// A provider connection closed: drop its route and fail every pending invoke awaiting it (`SUP9`).
    Unregister { command: String },
    /// The CLI leg: route a request to its provider, answering `reply` when the provider responds
    /// (`VERB6`) or at once on a terminal error (`VERB7`). The port is **parked** in state and completed
    /// by a later [`RouterMsg::Reply`]; the handler does not block the mailbox waiting for the provider.
    Invoke {
        env: Envelope,
        reply: RpcReplyPort<InvokeResult>,
    },
    /// Route `env` to the provider registered under `command` **regardless of the envelope's `cap`**, so
    /// the hub can send a provider a cross-cutting request (e.g. a `cap: DOCTOR_CAP` health request, `CAP12`)
    /// it is not registered under. Parks a unary waiter exactly like [`RouterMsg::Invoke`]; `NoProvider`
    /// if nothing is registered under `command`.
    InvokeOn {
        command: String,
        env: Envelope,
        reply: RpcReplyPort<InvokeResult>,
    },
    /// The CLI leg for a **stream** (VERB2/`WIRE7`): route a `Stream` request to its provider, delivering
    /// the provider's `verb: Stream` frames onto `frames` as [`StreamFrame::Item`]s and the terminal as the
    /// one [`StreamFrame::End`]. The correlation is parked like [`RouterMsg::Invoke`] but **held open across
    /// items**. A terminal error (no provider, provider gone, cancel) arrives as a single `End(Err(..))`.
    InvokeStream {
        env: Envelope,
        frames: mpsc::Sender<StreamFrame>,
    },
    /// The CLI leg for a **prompting** unary invoke (`WIRE8`): like [`RouterMsg::Invoke`], but the caller
    /// also supplies a `prompts` sink. A provider-originated prompt (`verb: Request`, `cap: PROMPT_CAP`) on
    /// the live corr is reverse-delivered onto `prompts` without releasing the correlation; the caller
    /// renders it and answers via [`RouterMsg::Answer`]. The invocation still completes on `reply` as a
    /// normal unary terminal (`VERB6`). A plain [`RouterMsg::Invoke`] discards any prompt (no sink).
    InvokePrompting {
        env: Envelope,
        reply: RpcReplyPort<InvokeResult>,
        prompts: mpsc::Sender<Envelope>,
    },
    /// A prompting caller's **answer** to a `WIRE8` prompt: forward `env` (a `cap: PROMPT_CAP` `Reply` on
    /// the live `corr`) to that corr's owning provider **without releasing** the correlation.
    /// **Idempotent**: an unknown or already-terminated `corr` is a no-op.
    Answer { corr: u64, env: Envelope },
    /// Cancel an in-flight request or stream by its `corr` (VERB3/`WIRE7`): forward a `Cancel` envelope to
    /// the owning provider and resolve the parked caller terminally at once. **Idempotent** — an unknown or
    /// already-terminated `corr` is a no-op.
    Cancel { corr: u64 },
    /// A provider's I/O task delivered a reply envelope; match it to its parked invoke by `corr` (`VERB6`).
    /// A `verb: Stream` frame is an intermediate item (the correlation stays open); any other verb is the
    /// terminal that releases it (`WIRE7`). An unmatched frame (the caller already gave up) is discarded
    /// (`VERB7`).
    Reply { env: Envelope },
    /// The attached commands as `(command, about, grammar)`, sorted by command (`CAP5`/`CAP11`).
    List {
        reply: RpcReplyPort<Vec<(String, String, Option<Value>)>>,
    },
}

/// The router's owned state: the provider registry, the correlation table of parked callers, and the
/// correlation-token counter. Unique-among-in-flight is all `VERB6` needs, so a monotonic counter.
#[derive(Default)]
pub struct RouterState {
    by_command: HashMap<String, Route>,
    /// In-process capabilities (CAP13), keyed like `by_command`. Invoked directly (no parking/wire), so
    /// they never appear in `pending` and the stream/prompt/cancel machinery never touches them.
    by_command_local: HashMap<String, LocalRoute>,
    /// `corr` -> the parked caller ([`Parked`]: command, terminal waiter, optional `WIRE8` prompt sink).
    /// Bounded by in-flight invokes/streams.
    pending: HashMap<u64, Parked>,
    next_token: u64,
}

impl RouterState {
    /// Reap parked callers that have gone away (their reply port / frame sink closed, e.g. a `call_t!`
    /// timeout or a dropped stream receiver), so an abandoned invoke cannot leak a correlation entry
    /// (`VERB7`). Cheap; run on each routing message.
    fn reap_abandoned(&mut self) {
        self.pending.retain(|_, parked| match &parked.waiter {
            Waiter::Unary(port) => !port.is_closed(),
            Waiter::Stream(sink) => !sink.items.is_closed(),
        });
    }
}

/// The router actor. One per hub; its [`ActorRef`] is cloned to every edge that routes.
pub struct Router;

impl Actor for Router {
    type Msg = RouterMsg;
    type State = RouterState;
    type Arguments = ();

    async fn pre_start(
        &self,
        _myself: ActorRef<Self::Msg>,
        _args: (),
    ) -> Result<Self::State, ActorProcessingErr> {
        Ok(RouterState::default())
    }

    async fn handle(
        &self,
        _myself: ActorRef<Self::Msg>,
        msg: Self::Msg,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        match msg {
            RouterMsg::Register {
                command,
                about,
                grammar,
                outbound,
                ack,
            } => {
                // Last registration wins (SUP8: re-register is idempotent drop-in).
                state.by_command.insert(
                    command,
                    Route {
                        about,
                        grammar,
                        outbound,
                    },
                );
                let _ = ack.send(());
            }

            RouterMsg::RegisterLocal {
                command,
                about,
                grammar,
                handler,
                ack,
            } => {
                // Last registration wins (SUP8), same as the wire path.
                state.by_command_local.insert(
                    command,
                    LocalRoute {
                        about,
                        grammar,
                        handler,
                    },
                );
                let _ = ack.send(());
            }

            RouterMsg::Unregister { command } => {
                state.by_command.remove(&command);
                state.by_command_local.remove(&command);
                // SUP9: fail every pending invoke/stream that was awaiting this now-gone provider.
                let orphaned: Vec<u64> = state
                    .pending
                    .iter()
                    .filter(|(_, parked)| parked.command == command)
                    .map(|(corr, _)| *corr)
                    .collect();
                for corr in orphaned {
                    if let Some(parked) = state.pending.remove(&corr) {
                        resolve(parked.waiter, Err(InvokeError::ProviderGone));
                    }
                }
            }

            RouterMsg::Invoke { env, reply } => {
                state.reap_abandoned();
                let command = env.cap.clone();
                // In-process capability (CAP13): answer directly, no parking/wire. Spawn so a handler that
                // does real work never blocks the router mailbox; the reply rides the same InvokeResult.
                if let Some(local) = state.by_command_local.get(&command) {
                    let handler = local.handler.clone();
                    tokio::spawn(async move {
                        let _ = reply.send(handler.invoke(env).await);
                    });
                    return Ok(());
                }
                let Some(route) = state.by_command.get(&command) else {
                    // No provider: a terminal error now, never a hang (VERB7).
                    let _ = reply.send(Err(InvokeError::NoProvider));
                    return Ok(());
                };
                // Mint the provider-leg correlation token (VERB6). The mailbox is single-threaded, so
                // this token is parked (below) before any matching Reply can be handled — no race.
                state.next_token += 1;
                let corr = state.next_token;
                let outbound = route.outbound.clone();
                state.pending.insert(
                    corr,
                    Parked {
                        command: command.clone(),
                        waiter: Waiter::Unary(reply),
                        prompts: None,
                    },
                );
                // Forward the same envelope stamped with the token. A full/closed outbound means the
                // provider's I/O task is gone: fail the parked caller now (SUP9/VERB7).
                if outbound.send(env.with_corr(corr)).await.is_err() {
                    if let Some(parked) = state.pending.remove(&corr) {
                        resolve(parked.waiter, Err(InvokeError::ProviderGone));
                    }
                    state.by_command.remove(&command);
                }
            }

            RouterMsg::InvokeOn {
                command,
                env,
                reply,
            } => {
                state.reap_abandoned();
                // In-process capability (CAP13): answer directly (the envelope's `cap` is preserved).
                if let Some(local) = state.by_command_local.get(&command) {
                    let handler = local.handler.clone();
                    tokio::spawn(async move {
                        let _ = reply.send(handler.invoke(env).await);
                    });
                    return Ok(());
                }
                let Some(route) = state.by_command.get(&command) else {
                    // No provider under that command: a terminal error now, never a hang (VERB7).
                    let _ = reply.send(Err(InvokeError::NoProvider));
                    return Ok(());
                };
                state.next_token += 1;
                let corr = state.next_token;
                let outbound = route.outbound.clone();
                state.pending.insert(
                    corr,
                    Parked {
                        command: command.clone(),
                        waiter: Waiter::Unary(reply),
                        prompts: None,
                    },
                );
                // Forward the envelope (its `cap` preserved, e.g. DOCTOR_CAP) stamped with the token.
                if outbound.send(env.with_corr(corr)).await.is_err() {
                    if let Some(parked) = state.pending.remove(&corr) {
                        resolve(parked.waiter, Err(InvokeError::ProviderGone));
                    }
                    state.by_command.remove(&command);
                }
            }

            RouterMsg::InvokePrompting {
                env,
                reply,
                prompts,
            } => {
                state.reap_abandoned();
                let command = env.cap.clone();
                let Some(route) = state.by_command.get(&command) else {
                    let _ = reply.send(Err(InvokeError::NoProvider));
                    return Ok(());
                };
                state.next_token += 1;
                let corr = state.next_token;
                let outbound = route.outbound.clone();
                // Parked with a prompt sink (WIRE8): a provider prompt on this corr is reverse-delivered
                // onto `prompts`, the unary result still arrives on `reply`.
                state.pending.insert(
                    corr,
                    Parked {
                        command: command.clone(),
                        waiter: Waiter::Unary(reply),
                        prompts: Some(prompts),
                    },
                );
                if outbound.send(env.with_corr(corr)).await.is_err() {
                    if let Some(parked) = state.pending.remove(&corr) {
                        resolve(parked.waiter, Err(InvokeError::ProviderGone));
                    }
                    state.by_command.remove(&command);
                }
            }

            RouterMsg::Answer { corr, env } => {
                state.reap_abandoned();
                // Forward the caller's answer to the owning provider WITHOUT releasing the correlation
                // (WIRE8). Unknown/terminated corr: no-op (idempotent).
                let Some(parked) = state.pending.get(&corr) else {
                    return Ok(());
                };
                if let Some(route) = state.by_command.get(&parked.command) {
                    let outbound = route.outbound.clone();
                    let _ = outbound.send(env.with_corr(corr)).await;
                }
            }

            RouterMsg::InvokeStream { env, frames } => {
                state.reap_abandoned();
                let sink = StreamSink::forward_to(frames);
                let command = env.cap.clone();
                let Some(route) = state.by_command.get(&command) else {
                    // No provider: the one terminal End now, never a hang (VERB7/WIRE7).
                    resolve(Waiter::Stream(sink), Err(InvokeError::NoProvider));
                    return Ok(());
                };
                // Mint + park the correlation like a unary invoke, but as a Stream waiter: it stays open
                // across the provider's Stream frames and is released only on the terminal (WIRE7).
                state.next_token += 1;
                let corr = state.next_token;
                let outbound = route.outbound.clone();
                state.pending.insert(
                    corr,
                    Parked {
                        command: command.clone(),
                        waiter: Waiter::Stream(sink),
                        prompts: None,
                    },
                );
                // Forward the Stream request (verb preserved) stamped with the token.
                if outbound.send(env.with_corr(corr)).await.is_err() {
                    if let Some(parked) = state.pending.remove(&corr) {
                        resolve(parked.waiter, Err(InvokeError::ProviderGone));
                    }
                    state.by_command.remove(&command);
                }
            }

            RouterMsg::Cancel { corr } => {
                state.reap_abandoned();
                // Idempotent (WIRE7): an unknown or already-terminated corr is a no-op.
                let Some(parked) = state.pending.remove(&corr) else {
                    return Ok(());
                };
                // Tell the owning provider to stop emitting (best-effort); the caller is resolved
                // regardless, so a provider that already went away never leaves the caller hanging.
                if let Some(route) = state.by_command.get(&parked.command) {
                    let outbound = route.outbound.clone();
                    let _ = outbound
                        .send(Envelope::cancel(corr, parked.command.as_str()))
                        .await;
                }
                resolve(parked.waiter, Err(InvokeError::Cancelled));
            }

            RouterMsg::Reply { env } => {
                state.reap_abandoned();
                let Some(corr) = env.corr else {
                    return Ok(());
                };
                // A provider-originated PROMPT on a live corr (WIRE8): reverse-deliver to the parked
                // caller's prompt sink and KEEP the correlation open (not a terminal). Clone the sender out
                // so no borrow of `state` is held across the await. A prompt for an unknown corr, or a
                // caller with no prompt sink, is discarded (VERB7).
                if env.verb == Verb::Request && env.cap == PROMPT_CAP {
                    let Some(parked) = state.pending.get(&corr) else {
                        return Ok(());
                    };
                    let delivered = parked
                        .prompts
                        .as_ref()
                        .is_some_and(|sink| sink.try_send(env).is_ok());
                    // Nobody can answer: cancel the prompt so the provider is not left waiting for one.
                    // The correlation stays open for the provider's terminal reply.
                    if !delivered && let Some(route) = state.by_command.get(&parked.command) {
                        let _ = route
                            .outbound
                            .try_send(Envelope::cancel(corr, parked.command.as_str()));
                    }
                    return Ok(());
                }
                match env.verb {
                    // An intermediate stream item (WIRE7): deliver and KEEP the correlation open. Clone the
                    // sender out so no borrow of `state` is held across the await. A Stream frame for a
                    // unary or unknown corr is discarded (VERB7).
                    Verb::Stream => {
                        let sent = match state.pending.get(&corr) {
                            Some(Parked {
                                waiter: Waiter::Stream(sink),
                                ..
                            }) => sink.items.try_send(StreamFrame::Item(env)),
                            _ => return Ok(()),
                        };
                        // A full backlog (or a dropped caller) ends this one stream, never the router.
                        if let Err(e) = sent
                            && let Some(parked) = state.pending.remove(&corr)
                        {
                            if let Some(route) = state.by_command.get(&parked.command) {
                                let _ = route
                                    .outbound
                                    .try_send(Envelope::cancel(corr, parked.command.as_str()));
                            }
                            if matches!(e, mpsc::error::TrySendError::Full(_)) {
                                resolve(parked.waiter, Err(InvokeError::Overflow));
                            }
                        }
                    }
                    // The terminal (VERB6): complete and release the correlation. An unmatched terminal
                    // (the caller already timed out) is discarded (VERB7).
                    _ => {
                        if let Some(parked) = state.pending.remove(&corr) {
                            resolve(parked.waiter, Ok(env));
                        }
                    }
                }
            }

            RouterMsg::List { reply } => {
                // One catalog across wire providers and in-process capabilities (CAP10/CAP13).
                let mut v: Vec<(String, String, Option<Value>)> = state
                    .by_command
                    .iter()
                    .map(|(cmd, route)| (cmd.clone(), route.about.clone(), route.grammar.clone()))
                    .chain(state.by_command_local.iter().map(|(cmd, local)| {
                        (cmd.clone(), local.about.clone(), local.grammar.clone())
                    }))
                    .collect();
                v.sort_by(|a, b| a.0.cmp(&b.0));
                let _ = reply.send(v);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A fake provider connection: its rx is the I/O task's end of `outbound`. Returns the ActorRef to
    /// the spawned router plus a receiver standing in for the provider's held connection.
    async fn spawn_router() -> ActorRef<RouterMsg> {
        let (router, _h) = Actor::spawn(None, Router, ()).await.expect("spawn router");
        router
    }

    async fn register(
        router: &ActorRef<RouterMsg>,
        command: &str,
        about: &str,
    ) -> mpsc::Receiver<Envelope> {
        register_with(router, command, about, None).await
    }

    async fn register_with(
        router: &ActorRef<RouterMsg>,
        command: &str,
        about: &str,
        grammar: Option<Value>,
    ) -> mpsc::Receiver<Envelope> {
        let (tx, rx) = mpsc::channel(16);
        ractor::call!(router, |ack| RouterMsg::Register {
            command: command.to_string(),
            about: about.to_string(),
            grammar,
            outbound: tx,
            ack,
        })
        .expect("register ack");
        rx
    }

    /// An in-process capability (CAP13) registers, is invoked through the router exactly like a wire
    /// provider (the caller gets its reply), and appears in the one `List` catalog (CAP10) — with no wire
    /// leg and without touching the parking/stream machinery.
    #[tokio::test]
    async fn a_local_capability_is_registered_invoked_and_listed() {
        use std::{future::Future, pin::Pin, sync::Arc};

        struct Echo;
        impl LocalCapability for Echo {
            fn invoke(
                self: Arc<Self>,
                env: Envelope,
            ) -> Pin<Box<dyn Future<Output = InvokeResult> + Send>> {
                Box::pin(async move {
                    let corr = env.corr.unwrap_or(0);
                    let cap = env.cap;
                    let payload = env.payload;
                    Ok(Envelope::reply(corr, &cap, json!({ "echoed": payload })))
                })
            }
        }

        let router = spawn_router().await;
        ractor::call!(router, |ack| RouterMsg::RegisterLocal {
            command: "catalog".to_string(),
            about: "in-process catalog".to_string(),
            grammar: None,
            handler: Arc::new(Echo),
            ack,
        })
        .expect("register-local ack");

        // Invoked through the router like any capability; the reply returns on the port.
        let got = ractor::call!(router, |reply| RouterMsg::Invoke {
            env: Envelope::request("catalog", json!({ "q": 1 })),
            reply,
        })
        .expect("call")
        .expect("terminal reply");
        assert_eq!(got.payload, json!({ "echoed": { "q": 1 } }));

        // One catalog: the local capability is listed alongside any wire providers.
        let list = ractor::call!(router, |reply| RouterMsg::List { reply }).expect("list");
        assert!(
            list.iter()
                .any(|(cmd, about, _)| cmd == "catalog" && about == "in-process catalog"),
            "local capability appears in List: {list:?}"
        );
    }

    /// A prompt on an invoke that cannot answer one is cancelled back to the provider, and the same
    /// correlation still completes.
    #[tokio::test]
    async fn a_prompt_with_no_sink_is_cancelled_to_the_provider() {
        let router = spawn_router().await;
        let mut provider = register(&router, "flash", "flash").await;
        let router2 = router.clone();
        let call = tokio::spawn(async move {
            ractor::call!(router2, |reply| RouterMsg::Invoke {
                env: Envelope::request("flash", json!({})),
                reply,
            })
            .expect("call")
        });
        let corr = provider.recv().await.expect("request").corr.expect("corr");
        router
            .send_message(RouterMsg::Reply {
                env: Envelope::prompt(corr, json!({ "ask": "sure?" })),
            })
            .expect("send prompt");
        let told = provider.recv().await.expect("cancel");
        assert_eq!((told.verb, told.corr), (Verb::Cancel, Some(corr)));
        router
            .send_message(RouterMsg::Reply {
                env: Envelope::reply(corr, "flash", json!("declined")),
            })
            .expect("send reply");
        let got = call.await.expect("join").expect("terminal reply");
        assert_eq!(got.payload, json!("declined"));
    }

    /// A stream caller that stops reading loses its own stream; the router keeps routing.
    #[tokio::test]
    async fn a_stalled_stream_caller_does_not_stall_the_router() {
        let router = spawn_router().await;
        let mut provider = register(&router, "tail", "tail").await;
        let (tx, mut frames) = mpsc::channel(1);
        router
            .send_message(RouterMsg::InvokeStream {
                env: Envelope::request("tail", json!({})),
                frames: tx,
            })
            .expect("send");
        let corr = provider.recv().await.expect("request").corr.expect("corr");
        for n in 0..STREAM_BACKLOG + 10 {
            router
                .send_message(RouterMsg::Reply {
                    env: Envelope::stream_frame(corr, "tail", json!(n)),
                })
                .expect("send frame");
        }
        let told = tokio::time::timeout(std::time::Duration::from_secs(5), provider.recv())
            .await
            .expect("router still routing")
            .expect("cancel");
        assert_eq!(told.verb, Verb::Cancel);
        let end = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(StreamFrame::End(end)) = frames.recv().await {
                    break end;
                }
            }
        })
        .await
        .expect("terminal delivered");
        assert_eq!(end, Err(InvokeError::Overflow));
    }

    #[tokio::test]
    async fn invoke_with_no_provider_is_a_terminal_error() {
        let router = spawn_router().await;
        let res = ractor::call!(router, |reply| RouterMsg::Invoke {
            env: Envelope::request("chat", json!({ "text": "hi" })),
            reply,
        })
        .expect("call");
        assert_eq!(res, Err(InvokeError::NoProvider));
    }

    #[tokio::test]
    async fn invoke_routes_to_provider_and_reply_matches_by_corr() {
        let router = spawn_router().await;
        let mut conn = register(&router, "chat", "demo").await;

        // Issue an invoke; the router parks it and forwards a corr-stamped request onto the connection.
        let router2 = router.clone();
        let caller = tokio::spawn(async move {
            ractor::call!(router2, |reply| RouterMsg::Invoke {
                env: Envelope::request("chat", json!({ "text": "ping" })),
                reply,
            })
            .expect("call")
        });

        let fwd = conn.recv().await.expect("forwarded request");
        let corr = fwd.corr.expect("request carries a hub-assigned corr");
        assert_eq!(fwd.cap, "chat");
        assert_eq!(fwd.payload["text"], "ping");

        // The provider's I/O task delivers the reply; the router completes the parked caller.
        router
            .send_message(RouterMsg::Reply {
                env: Envelope::reply(corr, "chat", json!("pong")),
            })
            .expect("deliver reply");

        let got = caller.await.expect("join").expect("ok reply");
        assert_eq!(got.payload, json!("pong"));
    }

    #[tokio::test]
    async fn provider_unregister_fails_pending_invoke_without_hang() {
        let router = spawn_router().await;
        let mut conn = register(&router, "chat", "demo").await;

        let router2 = router.clone();
        let caller = tokio::spawn(async move {
            ractor::call!(router2, |reply| RouterMsg::Invoke {
                env: Envelope::request("chat", json!(null)),
                reply,
            })
            .expect("call")
        });
        // Wait until the request has been forwarded (so the invoke is genuinely parked), then the
        // provider's connection drops.
        let _fwd = conn.recv().await.expect("forwarded request");
        router
            .send_message(RouterMsg::Unregister {
                command: "chat".to_string(),
            })
            .expect("unregister");

        let res = caller.await.expect("join");
        assert_eq!(res, Err(InvokeError::ProviderGone), "SUP9: pending fails");
    }

    #[tokio::test]
    async fn list_is_sorted_and_reflects_unregister() {
        let router = spawn_router().await;
        let _a = register(&router, "chat", "ping-pong").await;
        let _b = register(&router, "adder", "adds").await;
        let list = ractor::call!(router, |reply| RouterMsg::List { reply }).expect("list");
        assert_eq!(
            list,
            vec![
                ("adder".to_string(), "adds".to_string(), None),
                ("chat".to_string(), "ping-pong".to_string(), None),
            ]
        );
        router
            .send_message(RouterMsg::Unregister {
                command: "chat".to_string(),
            })
            .expect("unregister");
        let list = ractor::call!(router, |reply| RouterMsg::List { reply }).expect("list");
        assert_eq!(list, vec![("adder".to_string(), "adds".to_string(), None)]);
    }

    /// A provider that registers a nested grammar (CAP11) has it carried verbatim in the router's List,
    /// so the `commands` edge can hand it to the CLI for reconstruction.
    #[tokio::test]
    async fn list_carries_a_registered_grammar() {
        let router = spawn_router().await;
        let grammar = json!({ "name": "hwd", "subcommands": [{ "name": "console" }] });
        let _conn = register_with(&router, "hwd", "board control", Some(grammar.clone())).await;
        let list = ractor::call!(router, |reply| RouterMsg::List { reply }).expect("list");
        assert_eq!(
            list,
            vec![(
                "hwd".to_string(),
                "board control".to_string(),
                Some(grammar)
            )]
        );
    }

    // ---- WIRE7: stream + cancel on the envelope transport (WORK-0084 P3) ----

    /// A Stream request routes through the hub: the provider emits N `Stream` frames sharing one corr, a
    /// terminal `Reply` ends it, and the correlation stays open across the frames (WIRE7).
    #[tokio::test]
    async fn stream_request_delivers_items_then_terminal() {
        let router = spawn_router().await;
        let mut conn = register(&router, "tail", "log tail").await;
        let (ftx, mut frx) = mpsc::channel(16);
        router
            .send_message(RouterMsg::InvokeStream {
                env: Envelope::subscribe("tail", json!({ "path": "x.log" })),
                frames: ftx,
            })
            .expect("invoke stream");

        // The hub forwards the Stream request (verb preserved) with a minted corr.
        let fwd = conn.recv().await.expect("forwarded stream request");
        assert_eq!(fwd.verb, Verb::Stream);
        let corr = fwd.corr.expect("hub-assigned corr");

        // The provider emits two items then a terminal reply, all on the same corr.
        router
            .send_message(RouterMsg::Reply {
                env: Envelope::stream_frame(corr, "tail", json!("line-1")),
            })
            .expect("item 1");
        router
            .send_message(RouterMsg::Reply {
                env: Envelope::stream_frame(corr, "tail", json!("line-2")),
            })
            .expect("item 2");
        router
            .send_message(RouterMsg::Reply {
                env: Envelope::reply(corr, "tail", json!({ "done": true })),
            })
            .expect("terminal");

        match frx.recv().await.expect("item 1 arrives") {
            StreamFrame::Item(e) => assert_eq!(e.payload, json!("line-1")),
            f => panic!("expected Item, got {f:?}"),
        }
        match frx.recv().await.expect("item 2 arrives") {
            StreamFrame::Item(e) => assert_eq!(e.payload, json!("line-2")),
            f => panic!("expected Item, got {f:?}"),
        }
        match frx.recv().await.expect("terminal arrives") {
            StreamFrame::End(Ok(e)) => assert_eq!(e.payload, json!({ "done": true })),
            f => panic!("expected End(Ok), got {f:?}"),
        }
    }

    /// A Cancel aborts an in-flight stream at the hub: it is forwarded to the owning provider (so it can
    /// stop emitting) AND the caller is resolved terminally with `Cancelled`, with no further frames (WIRE7).
    #[tokio::test]
    async fn cancel_aborts_stream_and_forwards_to_provider() {
        let router = spawn_router().await;
        let mut conn = register(&router, "tail", "log tail").await;
        let (ftx, mut frx) = mpsc::channel(16);
        router
            .send_message(RouterMsg::InvokeStream {
                env: Envelope::subscribe("tail", json!(null)),
                frames: ftx,
            })
            .expect("invoke stream");
        let fwd = conn.recv().await.expect("forwarded request");
        let corr = fwd.corr.expect("corr");

        router
            .send_message(RouterMsg::Cancel { corr })
            .expect("cancel");

        // The provider receives a Cancel on the same corr.
        let c = conn.recv().await.expect("cancel forwarded to provider");
        assert_eq!(c.verb, Verb::Cancel);
        assert_eq!(c.corr, Some(corr));

        // The caller's stream ends terminally with Cancelled.
        match frx.recv().await.expect("terminal arrives") {
            StreamFrame::End(Err(InvokeError::Cancelled)) => {}
            f => panic!("expected End(Cancelled), got {f:?}"),
        }
    }

    /// A Cancel for an unknown / already-terminated corr is a no-op; the router stays healthy (WIRE7).
    #[tokio::test]
    async fn cancel_of_unknown_corr_is_a_noop() {
        let router = spawn_router().await;
        let _conn = register(&router, "tail", "demo").await;
        router
            .send_message(RouterMsg::Cancel { corr: 999 })
            .expect("cancel unknown");
        let list = ractor::call!(router, |reply| RouterMsg::List { reply }).expect("list");
        assert_eq!(list.len(), 1, "router still routing after a no-op cancel");
    }

    /// A provider disconnecting mid-stream fails the open stream terminally (ProviderGone), never a hang
    /// (SUP9/VERB7 for the stream path).
    #[tokio::test]
    async fn stream_fails_when_provider_unregisters() {
        let router = spawn_router().await;
        let mut conn = register(&router, "tail", "demo").await;
        let (ftx, mut frx) = mpsc::channel(16);
        router
            .send_message(RouterMsg::InvokeStream {
                env: Envelope::subscribe("tail", json!(null)),
                frames: ftx,
            })
            .expect("invoke stream");
        let _fwd = conn.recv().await.expect("forwarded request");
        router
            .send_message(RouterMsg::Unregister {
                command: "tail".to_string(),
            })
            .expect("unregister");
        match frx.recv().await.expect("terminal arrives") {
            StreamFrame::End(Err(InvokeError::ProviderGone)) => {}
            f => panic!("expected End(ProviderGone), got {f:?}"),
        }
    }

    /// A stream request for an unregistered command is a single terminal error, never a hang (VERB7/WIRE7).
    #[tokio::test]
    async fn stream_with_no_provider_is_a_terminal_error() {
        let router = spawn_router().await;
        let (ftx, mut frx) = mpsc::channel(16);
        router
            .send_message(RouterMsg::InvokeStream {
                env: Envelope::subscribe("nope", json!(null)),
                frames: ftx,
            })
            .expect("invoke stream");
        match frx.recv().await.expect("terminal arrives") {
            StreamFrame::End(Err(InvokeError::NoProvider)) => {}
            f => panic!("expected End(NoProvider), got {f:?}"),
        }
    }

    // ---- WIRE8: interactive prompt on the live correlation (WORK-0090 P7) ----

    /// A prompt round-trip: a provider emits a `prompt` Request on the live corr; the hub reverse-delivers
    /// it to the parked caller's prompt sink (correlation stays open); the caller's answer is forwarded back
    /// to the provider (also not terminal); the provider's terminal reply then completes the invocation.
    #[tokio::test]
    async fn prompt_round_trip_reverse_delivers_and_forwards_answer() {
        let router = spawn_router().await;
        let mut conn = register(&router, "flash", "board flash").await;

        let (ptx, mut prx) = mpsc::channel(8);
        let router2 = router.clone();
        let caller = tokio::spawn(async move {
            ractor::call!(router2, |reply| RouterMsg::InvokePrompting {
                env: Envelope::request("flash", json!({ "board": "msp" })),
                reply,
                prompts: ptx,
            })
            .expect("call")
        });

        // The hub forwards the request with a minted corr (invoke is now parked with a prompt sink).
        let fwd = conn.recv().await.expect("forwarded request");
        let corr = fwd.corr.expect("hub-assigned corr");

        // The provider emits a confirm prompt on the live corr.
        router
            .send_message(RouterMsg::Reply {
                env: Envelope::prompt(
                    corr,
                    json!({ "id": 1, "kind": "confirm", "message": "flash msp?" }),
                ),
            })
            .expect("deliver prompt");

        // Reverse delivery: it lands on the caller's prompt sink, correlation still open.
        let prompt = prx.recv().await.expect("prompt arrives");
        assert_eq!(prompt.cap, PROMPT_CAP);
        assert_eq!(prompt.verb, Verb::Request);
        assert_eq!(prompt.payload["kind"], "confirm");
        assert_eq!(prompt.corr, Some(corr));

        // The caller answers; the hub forwards it to the provider on the same corr (not a terminal).
        router
            .send_message(RouterMsg::Answer {
                corr,
                env: Envelope::prompt_answer(corr, json!({ "id": 1, "value": true })),
            })
            .expect("answer");
        let ans = conn.recv().await.expect("answer forwarded to provider");
        assert_eq!(ans.verb, Verb::Reply);
        assert_eq!(ans.cap, PROMPT_CAP);
        assert_eq!(ans.corr, Some(corr));
        assert_eq!(ans.payload["value"], true);

        // The provider sends the terminal reply; the invocation completes.
        router
            .send_message(RouterMsg::Reply {
                env: Envelope::reply(corr, "flash", json!({ "flashed": true })),
            })
            .expect("terminal");
        let got = caller.await.expect("join").expect("ok reply");
        assert_eq!(got.payload, json!({ "flashed": true }));
    }

    /// A prompt for a **non-prompting** invoke (no prompt sink) is discarded; the invocation completes
    /// normally on its terminal (VERB7). This is the router-level analog of the off-TTY path: a caller that
    /// cannot prompt never hangs on one.
    #[tokio::test]
    async fn prompt_to_a_non_prompting_invoke_is_discarded() {
        let router = spawn_router().await;
        let mut conn = register(&router, "flash", "demo").await;
        let router2 = router.clone();
        let caller = tokio::spawn(async move {
            ractor::call!(router2, |reply| RouterMsg::Invoke {
                env: Envelope::request("flash", json!(null)),
                reply,
            })
            .expect("call")
        });
        let fwd = conn.recv().await.expect("forwarded");
        let corr = fwd.corr.expect("corr");
        router
            .send_message(RouterMsg::Reply {
                env: Envelope::prompt(corr, json!({ "id": 1, "kind": "confirm", "message": "?" })),
            })
            .expect("prompt discarded");
        router
            .send_message(RouterMsg::Reply {
                env: Envelope::reply(corr, "flash", json!("done")),
            })
            .expect("terminal");
        let got = caller.await.expect("join").expect("ok");
        assert_eq!(got.payload, json!("done"));
    }

    /// A prompt or an answer for an unknown / already-terminated corr is a no-op (idempotent, VERB7); the
    /// router stays healthy.
    #[tokio::test]
    async fn prompt_and_answer_for_unknown_corr_are_noops() {
        let router = spawn_router().await;
        let _conn = register(&router, "flash", "demo").await;
        router
            .send_message(RouterMsg::Reply {
                env: Envelope::prompt(999, json!({ "id": 1, "kind": "line", "message": "?" })),
            })
            .expect("prompt unknown");
        router
            .send_message(RouterMsg::Answer {
                corr: 999,
                env: Envelope::prompt_answer(999, json!({ "id": 1, "value": "x" })),
            })
            .expect("answer unknown");
        let list = ractor::call!(router, |reply| RouterMsg::List { reply }).expect("list");
        assert_eq!(list.len(), 1, "router healthy after a no-op prompt/answer");
    }

    /// `InvokeOn` routes to a provider by its registered **command**, preserving the envelope's `cap` (so
    /// the hub can send a `cap: DOCTOR_CAP` health request, CAP12, to a provider not registered under it).
    #[tokio::test]
    async fn invoke_on_routes_by_command_preserving_the_envelope_cap() {
        let router = spawn_router().await;
        let mut conn = register(&router, "hwd", "board control").await;
        let router2 = router.clone();
        let caller = tokio::spawn(async move {
            ractor::call!(router2, |reply| RouterMsg::InvokeOn {
                command: "hwd".to_string(),
                env: Envelope::request(crate::DOCTOR_CAP, json!(null)),
                reply,
            })
            .expect("call")
        });
        let fwd = conn.recv().await.expect("forwarded request");
        let corr = fwd.corr.expect("hub-assigned corr");
        assert_eq!(
            fwd.cap,
            crate::DOCTOR_CAP,
            "the envelope cap is preserved, not the command"
        );
        router
            .send_message(RouterMsg::Reply {
                env: Envelope::reply(corr, "hwd", json!({ "v": 1, "checks": [] })),
            })
            .expect("deliver reply");
        let got = caller.await.expect("join").expect("ok reply");
        assert_eq!(got.payload["v"], 1);
    }

    #[tokio::test]
    async fn late_reply_without_a_waiter_is_discarded() {
        let router = spawn_router().await;
        let _conn = register(&router, "chat", "demo").await;
        // A reply for a corr nobody is waiting on must be a silent no-op (VERB7), not a panic.
        router
            .send_message(RouterMsg::Reply {
                env: Envelope::reply(999, "chat", json!("orphan")),
            })
            .expect("deliver orphan reply");
        // The router is still healthy and routing.
        let list = ractor::call!(router, |reply| RouterMsg::List { reply }).expect("list");
        assert_eq!(list.len(), 1);
    }
}
