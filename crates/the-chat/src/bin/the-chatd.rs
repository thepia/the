//! `the-chatd` — the demo **provider daemon** for the daemon-provided-command spike (WORK-0070 /
//! SPEC-0009 `CAP3`/`VERB6`/`IMPL3`). It is the template a real provider copies, and it is now
//! almost nothing: implement [`tractor::Capability`] (the business logic) and call
//! [`tractor::serve_provider`] (connect, register `chat`, serve the hub's forwarded requests onto the
//! capability actor, reply by correlation token). The socket framing, the correlation, the capability
//! actor, and graceful SIGINT/SIGTERM shutdown all live in `tractor`, not here.
//!
//! The capability wraps the pure [`the_chat::chat::reply_to`] logic; the payload the hub forwards is
//! `{"text": ...}` and the reply is the answer string.

use std::path::PathBuf;

use serde_json::Value;
use tractor::Capability;

/// The chat capability: answer one `{"text": ...}` request with the demo reply (`IMPL3` capability —
/// business logic only, no socket, no presentation).
struct Chat;

impl Capability for Chat {
    fn handle(&self, payload: Value) -> Value {
        let text = payload.get("text").and_then(|t| t.as_str()).unwrap_or("");
        Value::String(the_chat::chat::reply_to(text))
    }
}

fn socket_path() -> PathBuf {
    let args: Vec<String> = std::env::args().collect();
    if let Some(i) = args.iter().position(|a| a == "--socket")
        && let Some(p) = args.get(i + 1)
    {
        return PathBuf::from(p);
    }
    if let Some(p) = std::env::var_os("THEPIA_DAEMON_SOCKET") {
        return PathBuf::from(p);
    }
    std::env::temp_dir().join("thepiad.sock")
}

fn main() {
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let path = socket_path();
    let about = "echo / ping-pong demo chat (spike provider)";
    let policy = tractor::ReconnectPolicy::default();
    match rt.block_on(tractor::serve_provider(&path, "chat", about, Chat, policy)) {
        Ok(()) => eprintln!("the-chatd: shut down"),
        Err(e) => {
            eprintln!("the-chatd: {e}");
            std::process::exit(1);
        }
    }
}
