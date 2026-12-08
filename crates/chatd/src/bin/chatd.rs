//! `chatd` — the hello-world **provider daemon** demo (WORK-0070 / SPEC-0009 `IMPL3`). The whole thing
//! is a [`tractor::Capability`] (the business logic) plus one [`tractor::run_provider`] call: socket
//! discovery, framing, correlation, the capability actor, reconnect (`SUP7`), and graceful SIGINT/
//! SIGTERM shutdown all live in `tractor`, so this daemon carries **zero infra of its own**. Copy this
//! shape to build a real provider: implement `Capability`, call `run_provider`.

use serde_json::Value;
use tractor::Capability;

// Embed the manifest a host can sniff without running us (SPEC-0009 CAP3 identify layer): we declare
// the `chat` command for the current actor protocol. Zero-cost, static, read by `tractor::sniff`.
tractor::embed_manifest!(["chat"]);

/// The chat capability: answer one opaque-passthrough request with the demo reply. `the chat [ARGS]`
/// forwards the positional args as `{"args": [...]}`, and piped/`-` input as `{"stdin": "..."}`
/// (SPEC-0009 CAP4 opaque tier). The message is stdin when present, else the args joined by a space.
/// Business logic only, no socket, no presentation (`IMPL3`).
struct Chat;

impl Capability for Chat {
    fn handle(&self, payload: Value) -> Value {
        let from_stdin = payload
            .get("stdin")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());
        let text = match from_stdin {
            Some(s) => s.to_string(),
            None => payload
                .get("args")
                .and_then(|a| a.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str())
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or_default(),
        };
        Value::String(chatd::chat::reply_to(&text))
    }
}

fn main() {
    tractor::run_provider(
        "chat",
        "echo / ping-pong demo chat (reference provider)",
        Chat,
    );
}
