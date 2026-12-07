//! `thepiad-client` — the client-side library for reaching the actor network (tractor daemons) via
//! thepiad. CLI-side crates (`the`, `the-use`) and external codebases depend on **this**, not on the
//! daemon crates; it is the one place a consumer connects to the hub, routes a command, and (soon)
//! reads/writes config. Lean and runtime-free: a std `UnixStream` speaking the same 4-byte
//! length-prefix + JSON framing the hub does, so every consumer routes through **one** mechanism
//! instead of hand-rolling a socket client. The async hub/provider side is [`tractor::router`] /
//! [`tractor::provider`] (tractor's `runtime` feature); this is the client half.

use std::io;

use serde_json::Value;

/// The build channel + socket resolution, re-exported so CLI-side consumers derive their version
/// suffix, default track, and control-socket path from the one source without depending on `tractor`
/// directly. `hub_socket_path` is channel-aware (SPEC-0009 CFG2), so every consumer targets the same
/// per-channel socket.
pub use tractor::{Channel, hub_socket_path, socket_for_track};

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

/// Route `command` with `payload` through the hub at [`tractor::hub_socket_path`] and return the mapped
/// [`Reply`]. A connection failure (no hub) is an `Err(io::Error)`; a protocol-level `{"err":...}` is an
/// `Ok(Reply::...)` so the caller can render a specific call-to-action rather than a raw error.
#[cfg(unix)]
pub fn invoke(command: &str, payload: Value) -> io::Result<Reply> {
    use tractor::Envelope;

    // Route as a WIRE1 request envelope, flattened under `op:"invoke"` so the control socket dispatches
    // it to the `invoke` edge.
    let env = Envelope::request(command, payload);
    let mut frame = serde_json::to_value(&env)?;
    frame["op"] = Value::String("invoke".into());
    let v = send_frame(&frame)?;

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

/// Send a one-shot control request `{"op": <op>, ...fields}` to the hub and return the reply frame
/// verbatim. Blocking, runtime-free; for control edges other than `invoke` (e.g. `launch`, `status`),
/// where the caller interprets the reply itself.
#[cfg(unix)]
pub fn request(op: &str, mut fields: Value) -> io::Result<Value> {
    if !fields.is_object() {
        fields = Value::Object(Default::default());
    }
    fields["op"] = Value::String(op.to_string());
    send_frame(&fields)
}

#[cfg(not(unix))]
pub fn request(_op: &str, _fields: Value) -> io::Result<Value> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "the hub control socket is unix-only",
    ))
}

/// One framed request/reply round-trip over the hub control socket (4-byte big-endian length prefix +
/// JSON body, the framing the hub speaks). Shared by [`invoke`] and [`request`].
#[cfg(unix)]
fn send_frame(frame: &Value) -> io::Result<Value> {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    use tractor::hub_socket_path;

    let mut s = UnixStream::connect(hub_socket_path())?;
    s.set_read_timeout(Some(Duration::from_secs(15)))?;
    s.set_write_timeout(Some(Duration::from_secs(15)))?;
    let body = serde_json::to_vec(frame)?;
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
    Ok(serde_json::from_slice(&buf)?)
}

/// The config client (SPEC-0009 `CFG4`): `the config get|set|list|unset` routes here. Config is owned
/// and served by the daemon (thepiad, the atomic single-writer), so **every** op requires the daemon —
/// there is no direct-file path on the client side. A down daemon is a clean error, never a silent
/// local read or write. This is the consumer side; the authority is `the-config` in the daemon.
pub mod config {
    use std::io;

    use serde_json::{Value, json};

    /// Get a dotted `key` from the daemon.
    pub fn get(key: &str) -> io::Result<Option<String>> {
        let reply = super::request("config", json!({ "action": "get", "key": key }))?;
        check_err(&reply)?;
        Ok(reply
            .get("value")
            .and_then(|v| v.as_str())
            .map(String::from))
    }

    /// List all `(key, value)` leaves from the daemon.
    pub fn list() -> io::Result<Vec<(String, String)>> {
        let reply = super::request("config", json!({ "action": "list" }))?;
        check_err(&reply)?;
        Ok(parse_entries(&reply))
    }

    /// Set a dotted `key` to `value` through the daemon (atomic single-writer, CFG4).
    pub fn set(key: &str, value: &str) -> io::Result<()> {
        let reply = super::request(
            "config",
            json!({ "action": "set", "key": key, "value": value }),
        )?;
        check_err(&reply)
    }

    /// Unset a dotted `key` through the daemon; returns whether it existed.
    pub fn unset(key: &str) -> io::Result<bool> {
        let reply = super::request("config", json!({ "action": "unset", "key": key }))?;
        check_err(&reply)?;
        Ok(reply
            .get("existed")
            .and_then(|v| v.as_bool())
            .unwrap_or(false))
    }

    fn check_err(reply: &Value) -> io::Result<()> {
        match reply.get("err").and_then(|e| e.as_str()) {
            Some(e) => Err(io::Error::other(e.to_string())),
            None => Ok(()),
        }
    }

    fn parse_entries(reply: &Value) -> Vec<(String, String)> {
        reply
            .get("entries")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|e| {
                        let k = e.get("key")?.as_str()?.to_string();
                        let v = e
                            .get("value")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        Some((k, v))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn parse_entries_reads_the_list_reply() {
            let reply = json!({ "entries": [
                { "key": "track", "value": "work" },
                { "key": "mesh.host", "value": "true" },
            ]});
            assert_eq!(
                parse_entries(&reply),
                vec![
                    ("track".to_string(), "work".to_string()),
                    ("mesh.host".to_string(), "true".to_string()),
                ]
            );
        }

        #[test]
        fn check_err_maps_an_err_frame_to_an_error() {
            assert!(check_err(&json!({ "err": "boom" })).is_err());
            assert!(check_err(&json!({ "value": "ok" })).is_ok());
        }
    }
}
