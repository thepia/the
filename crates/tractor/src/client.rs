//! The CLI-side blocking client for routing a command through the hub (SPEC-0009 `VERB6`/`VERB7`).
//! Lean and runtime-free: a std `UnixStream` speaking the same 4-byte length-prefix + JSON framing the
//! hub does, so the lean CLI and any provider's CLI forwarder route through **one** mechanism instead
//! of each hand-rolling a socket client. The async hub/provider side is [`crate::router`] /
//! [`crate::provider`] (runtime feature); this is the client half the non-async CLI uses.

use std::io;

use serde_json::Value;

/// Largest reply frame accepted (1 MiB), matching the hub's `MAX_FRAME`.
const MAX_FRAME: usize = 1 << 20;

/// What routing a command returned, mapped to the shapes a CLI renders. Every outcome is terminal
/// (`VERB7`): a reply, or a specific reason the caller can turn into a call-to-action.
pub enum Reply {
    /// The provider replied; the result payload (opaque to the hub, `CAP3`).
    Ok(Value),
    /// The hub is up but no daemon registered this command.
    NoProvider,
    /// Routed, but the provider did not reply in time.
    Timeout,
    /// The provider's connection dropped mid-request (`SUP9`).
    ProviderGone,
    /// Any other hub error frame `{"err": <msg>}`.
    Err(String),
}

/// Route `command` with `payload` through the hub at [`crate::hub_socket_path`] and return the mapped
/// [`Reply`]. A connection failure (no hub) is an `Err(io::Error)`; a protocol-level `{"err":...}` is an
/// `Ok(Reply::...)` so the caller can render a specific call-to-action rather than a raw error.
#[cfg(unix)]
pub fn invoke(command: &str, payload: Value) -> io::Result<Reply> {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    use crate::{Envelope, hub_socket_path};

    let mut s = UnixStream::connect(hub_socket_path())?;
    s.set_read_timeout(Some(Duration::from_secs(15)))?;
    s.set_write_timeout(Some(Duration::from_secs(15)))?;

    // Route as a WIRE1 request envelope, flattened under `op:"invoke"` so the control socket dispatches
    // it to the `invoke` edge.
    let env = Envelope::request(command, payload);
    let mut frame = serde_json::to_value(&env)?;
    frame["op"] = Value::String("invoke".into());
    let body = serde_json::to_vec(&frame)?;
    s.write_all(&(body.len() as u32).to_be_bytes())?;
    s.write_all(&body)?;
    s.flush()?;

    let mut len = [0u8; 4];
    s.read_exact(&mut len)?;
    let n = u32::from_be_bytes(len) as usize;
    if n > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "reply too large",
        ));
    }
    let mut buf = vec![0u8; n];
    s.read_exact(&mut buf)?;
    let v: Value = serde_json::from_slice(&buf)?;

    if let Some(err) = v.get("err").and_then(|e| e.as_str()) {
        return Ok(match err {
            "no-provider" => Reply::NoProvider,
            "timeout" => Reply::Timeout,
            "provider-gone" => Reply::ProviderGone,
            other => Reply::Err(other.to_string()),
        });
    }
    let reply: Envelope = serde_json::from_value(v)?;
    Ok(Reply::Ok(reply.payload))
}

#[cfg(not(unix))]
pub fn invoke(_command: &str, _payload: Value) -> io::Result<Reply> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "the hub control socket is unix-only",
    ))
}
