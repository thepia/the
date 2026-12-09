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

use std::collections::HashMap;

use ractor::{Actor, ActorProcessingErr, ActorRef, RpcReplyPort};
use tokio::sync::mpsc;

use serde_json::Value;

use crate::{Envelope, Verb};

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
    Stream(mpsc::Sender<StreamFrame>),
}

/// Resolve a parked caller **terminally** (release the correlation): send a unary reply port its result,
/// or a stream sink its one [`StreamFrame::End`].
async fn resolve(waiter: Waiter, result: InvokeResult) {
    match waiter {
        Waiter::Unary(port) => {
            let _ = port.send(result);
        }
        Waiter::Stream(tx) => {
            let _ = tx.send(StreamFrame::End(result)).await;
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
    /// A provider connection closed: drop its route and fail every pending invoke awaiting it (`SUP9`).
    Unregister { command: String },
    /// The CLI leg: route a request to its provider, answering `reply` when the provider responds
    /// (`VERB6`) or at once on a terminal error (`VERB7`). The port is **parked** in state and completed
    /// by a later [`RouterMsg::Reply`]; the handler does not block the mailbox waiting for the provider.
    Invoke {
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
    /// `corr` -> (command, the caller's parked waiter). Bounded by in-flight invokes/streams.
    pending: HashMap<u64, (String, Waiter)>,
    next_token: u64,
}

impl RouterState {
    /// Reap parked callers that have gone away (their reply port / frame sink closed, e.g. a `call_t!`
    /// timeout or a dropped stream receiver), so an abandoned invoke cannot leak a correlation entry
    /// (`VERB7`). Cheap; run on each routing message.
    fn reap_abandoned(&mut self) {
        self.pending.retain(|_, (_, waiter)| match waiter {
            Waiter::Unary(port) => !port.is_closed(),
            Waiter::Stream(tx) => !tx.is_closed(),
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

            RouterMsg::Unregister { command } => {
                state.by_command.remove(&command);
                // SUP9: fail every pending invoke/stream that was awaiting this now-gone provider.
                let orphaned: Vec<u64> = state
                    .pending
                    .iter()
                    .filter(|(_, (c, _))| *c == command)
                    .map(|(corr, _)| *corr)
                    .collect();
                for corr in orphaned {
                    if let Some((_, waiter)) = state.pending.remove(&corr) {
                        resolve(waiter, Err(InvokeError::ProviderGone)).await;
                    }
                }
            }

            RouterMsg::Invoke { env, reply } => {
                state.reap_abandoned();
                let command = env.cap.clone();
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
                state
                    .pending
                    .insert(corr, (command.clone(), Waiter::Unary(reply)));
                // Forward the same envelope stamped with the token. A full/closed outbound means the
                // provider's I/O task is gone: fail the parked caller now (SUP9/VERB7).
                if outbound.send(env.with_corr(corr)).await.is_err() {
                    if let Some((_, waiter)) = state.pending.remove(&corr) {
                        resolve(waiter, Err(InvokeError::ProviderGone)).await;
                    }
                    state.by_command.remove(&command);
                }
            }

            RouterMsg::InvokeStream { env, frames } => {
                state.reap_abandoned();
                let command = env.cap.clone();
                let Some(route) = state.by_command.get(&command) else {
                    // No provider: the one terminal End now, never a hang (VERB7/WIRE7).
                    let _ = frames
                        .send(StreamFrame::End(Err(InvokeError::NoProvider)))
                        .await;
                    return Ok(());
                };
                // Mint + park the correlation like a unary invoke, but as a Stream waiter: it stays open
                // across the provider's Stream frames and is released only on the terminal (WIRE7).
                state.next_token += 1;
                let corr = state.next_token;
                let outbound = route.outbound.clone();
                state
                    .pending
                    .insert(corr, (command.clone(), Waiter::Stream(frames)));
                // Forward the Stream request (verb preserved) stamped with the token.
                if outbound.send(env.with_corr(corr)).await.is_err() {
                    if let Some((_, waiter)) = state.pending.remove(&corr) {
                        resolve(waiter, Err(InvokeError::ProviderGone)).await;
                    }
                    state.by_command.remove(&command);
                }
            }

            RouterMsg::Cancel { corr } => {
                state.reap_abandoned();
                // Idempotent (WIRE7): an unknown or already-terminated corr is a no-op.
                let Some((command, waiter)) = state.pending.remove(&corr) else {
                    return Ok(());
                };
                // Tell the owning provider to stop emitting (best-effort); the caller is resolved
                // regardless, so a provider that already went away never leaves the caller hanging.
                if let Some(route) = state.by_command.get(&command) {
                    let outbound = route.outbound.clone();
                    let _ = outbound
                        .send(Envelope::cancel(corr, command.as_str()))
                        .await;
                }
                resolve(waiter, Err(InvokeError::Cancelled)).await;
            }

            RouterMsg::Reply { env } => {
                state.reap_abandoned();
                let Some(corr) = env.corr else {
                    return Ok(());
                };
                match env.verb {
                    // An intermediate stream item (WIRE7): deliver and KEEP the correlation open. Clone the
                    // sender out so no borrow of `state` is held across the await. A Stream frame for a
                    // unary or unknown corr is discarded (VERB7).
                    Verb::Stream => {
                        let tx = match state.pending.get(&corr) {
                            Some((_, Waiter::Stream(tx))) => Some(tx.clone()),
                            _ => None,
                        };
                        if let Some(tx) = tx {
                            let _ = tx.send(StreamFrame::Item(env)).await;
                        }
                    }
                    // The terminal (VERB6): complete and release the correlation. An unmatched terminal
                    // (the caller already timed out) is discarded (VERB7).
                    _ => {
                        if let Some((_, waiter)) = state.pending.remove(&corr) {
                            resolve(waiter, Ok(env)).await;
                        }
                    }
                }
            }

            RouterMsg::List { reply } => {
                let mut v: Vec<(String, String, Option<Value>)> = state
                    .by_command
                    .iter()
                    .map(|(cmd, route)| (cmd.clone(), route.about.clone(), route.grammar.clone()))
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
