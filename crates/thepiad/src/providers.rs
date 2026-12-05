//! The provider registry — connected daemons that contribute a CLI command (WORK-0070 / SPEC-0009
//! `CAP3`/`CAP4`, PAT-14 manifest-advertised capability; the spike that proves it is the `the-chat`
//! template behind the `spike` feature).
//!
//! A **provider** is a daemon that connected to the control socket and sent `{"op":"register",
//! "command":"<name>","about":"..."}`. thepiad keeps that connection open as a **bidirectional route**:
//! it writes `invoke` frames to the provider and reads the provider's replies back, matching each to
//! the request by a **correlation token** (SPEC-0009 `VERB6`, Erlang `{'$gen_call',{Pid,Tag},_}` /
//! JSON-RPC `id`). The CLI never talks to the provider directly; thepiad is the hub that routes
//! (PAT-13 routed messaging), so one `the <command>` reaches an owning daemon without knowing topology.
//!
//! This registry is generic and inert with no providers registered: it is the hub mechanism, not the
//! demo. The demo that exercises it (a `chat` provider + a `the chat` command) is the dev-only
//! `the-chat` crate.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::Value;
use tokio::sync::{Mutex, mpsc, oneshot};

/// A live route to one connected provider: a channel to push `invoke` frames onto its held connection,
/// and the table of in-flight correlation tokens awaiting a reply.
#[derive(Clone)]
pub struct ProviderHandle {
    /// The provider's one-line description (from its registration manifest), for the `commands` edge.
    pub about: String,
    /// Push an outbound frame (an `invoke`) onto the provider's held connection.
    pub outbound: mpsc::Sender<Value>,
    /// Correlation token -> the waiter for that reply. Shared with the connection's read loop, which
    /// completes a waiter when the matching `{"token":N,...}` reply arrives (SPEC-0009 `VERB6`).
    pub pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>>,
}

/// The set of registered providers, keyed by the command each contributes. One command has one
/// provider (last registration wins); registering is drop-in, with no change to dispatch.
#[derive(Default)]
pub struct Providers {
    by_command: HashMap<String, ProviderHandle>,
}

impl Providers {
    /// Register (or replace) the provider for `command`.
    pub fn register(&mut self, command: String, handle: ProviderHandle) {
        self.by_command.insert(command, handle);
    }

    /// Drop the provider for `command` (its connection closed).
    pub fn unregister(&mut self, command: &str) {
        self.by_command.remove(command);
    }

    /// The route for `command`, if a provider is connected.
    pub fn get(&self, command: &str) -> Option<ProviderHandle> {
        self.by_command.get(command).cloned()
    }

    /// `(command, about)` for every connected provider, sorted by command, for the `commands` edge
    /// (the surface reflects attached, healthy providers — SPEC-0009 `CAP5`).
    pub fn list(&self) -> Vec<(String, String)> {
        let mut v: Vec<(String, String)> = self
            .by_command
            .iter()
            .map(|(k, h)| (k.clone(), h.about.clone()))
            .collect();
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn handle(about: &str) -> ProviderHandle {
        let (tx, _rx) = mpsc::channel(1);
        ProviderHandle {
            about: about.to_string(),
            outbound: tx,
            pending: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    #[test]
    fn register_get_unregister_and_list_are_sorted() {
        let mut p = Providers::default();
        assert!(p.get("chat").is_none());
        p.register("chat".into(), handle("ping-pong demo"));
        p.register("adder".into(), handle("adds numbers"));
        assert_eq!(p.get("chat").unwrap().about, "ping-pong demo");
        // list is sorted by command name
        assert_eq!(
            p.list(),
            vec![
                ("adder".to_string(), "adds numbers".to_string()),
                ("chat".to_string(), "ping-pong demo".to_string()),
            ]
        );
        p.unregister("chat");
        assert!(p.get("chat").is_none());
        assert_eq!(p.list().len(), 1);
    }

    #[test]
    fn last_registration_wins() {
        let mut p = Providers::default();
        p.register("chat".into(), handle("first"));
        p.register("chat".into(), handle("second"));
        assert_eq!(p.get("chat").unwrap().about, "second");
    }
}
