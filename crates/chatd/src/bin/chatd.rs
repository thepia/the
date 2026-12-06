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

/// The chat capability: answer one `{"text": ...}` request with the demo reply. Business logic only,
/// no socket, no presentation (`IMPL3`).
struct Chat;

impl Capability for Chat {
    fn handle(&self, payload: Value) -> Value {
        let text = payload.get("text").and_then(|t| t.as_str()).unwrap_or("");
        Value::String(chatd::chat::reply_to(text))
    }
}

fn main() {
    tractor::run_provider(
        "chat",
        "echo / ping-pong demo chat (reference provider)",
        Chat,
    );
}
