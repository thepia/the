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

use std::collections::HashMap;

use ractor::{Actor, ActorProcessingErr, ActorRef, RpcReplyPort};
use tokio::sync::mpsc;

use crate::Envelope;

/// Why an [`RouterMsg::Invoke`] could not be answered. The success case is the provider's reply
/// [`Envelope`]; these are the terminal errors a caller renders as a call-to-action (`VERB7`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvokeError {
    /// No provider is registered for the command (the hub is up, nothing is attached).
    NoProvider,
    /// The provider's connection dropped before it replied (`SUP9`).
    ProviderGone,
}

/// The outcome of routing one command to its provider: the reply envelope, or a terminal error.
pub type InvokeResult = Result<Envelope, InvokeError>;

/// A live route to one connected provider: push request envelopes onto its held connection. The
/// connection *is* the provider's inbox (capability = reference, PAT-08).
struct Route {
    /// The provider's one-line description (its registration manifest), for [`RouterMsg::List`].
    about: String,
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
    /// A provider's I/O task delivered a reply envelope; match it to its parked invoke by `corr`
    /// (`VERB6`). An unmatched reply (the caller already timed out) is discarded (`VERB7`).
    Reply { env: Envelope },
    /// The attached commands as `(command, about)`, sorted by command (`CAP5`).
    List {
        reply: RpcReplyPort<Vec<(String, String)>>,
    },
}

/// The router's owned state: the provider registry, the correlation table of parked callers, and the
/// correlation-token counter. Unique-among-in-flight is all `VERB6` needs, so a monotonic counter.
#[derive(Default)]
pub struct RouterState {
    by_command: HashMap<String, Route>,
    /// `corr` -> (command, the caller's parked reply port). Bounded by in-flight invokes.
    pending: HashMap<u64, (String, RpcReplyPort<InvokeResult>)>,
    next_token: u64,
}

impl RouterState {
    /// Reap parked callers that have gone away (their reply port closed, e.g. a `call_t!` timeout), so
    /// a timed-out invoke cannot leak a correlation entry (`VERB7`). Cheap; run on each routing message.
    fn reap_abandoned(&mut self) {
        self.pending.retain(|_, (_, port)| !port.is_closed());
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
                outbound,
                ack,
            } => {
                // Last registration wins (SUP8: re-register is idempotent drop-in).
                state.by_command.insert(command, Route { about, outbound });
                let _ = ack.send(());
            }

            RouterMsg::Unregister { command } => {
                state.by_command.remove(&command);
                // SUP9: fail every pending invoke that was awaiting this now-gone provider.
                let orphaned: Vec<u64> = state
                    .pending
                    .iter()
                    .filter(|(_, (c, _))| *c == command)
                    .map(|(corr, _)| *corr)
                    .collect();
                for corr in orphaned {
                    if let Some((_, port)) = state.pending.remove(&corr) {
                        let _ = port.send(Err(InvokeError::ProviderGone));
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
                state.pending.insert(corr, (command.clone(), reply));
                // Forward the same envelope stamped with the token. A full/closed outbound means the
                // provider's I/O task is gone: fail the parked caller now (SUP9/VERB7).
                if outbound.send(env.with_corr(corr)).await.is_err() {
                    if let Some((_, port)) = state.pending.remove(&corr) {
                        let _ = port.send(Err(InvokeError::ProviderGone));
                    }
                    state.by_command.remove(&command);
                }
            }

            RouterMsg::Reply { env } => {
                state.reap_abandoned();
                // Match to the parked caller by corr (VERB6); an unmatched reply is discarded (VERB7).
                if let Some(corr) = env.corr
                    && let Some((_, port)) = state.pending.remove(&corr)
                {
                    let _ = port.send(Ok(env));
                }
            }

            RouterMsg::List { reply } => {
                let mut v: Vec<(String, String)> = state
                    .by_command
                    .iter()
                    .map(|(cmd, route)| (cmd.clone(), route.about.clone()))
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
        let (tx, rx) = mpsc::channel(16);
        ractor::call!(router, |ack| RouterMsg::Register {
            command: command.to_string(),
            about: about.to_string(),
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
                ("adder".to_string(), "adds".to_string()),
                ("chat".to_string(), "ping-pong".to_string()),
            ]
        );
        router
            .send_message(RouterMsg::Unregister {
                command: "chat".to_string(),
            })
            .expect("unregister");
        let list = ractor::call!(router, |reply| RouterMsg::List { reply }).expect("list");
        assert_eq!(list, vec![("adder".to_string(), "adds".to_string())]);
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
