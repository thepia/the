//! The CLI-side control-socket client: one blocking request/reply to thepiad's `invoke` edge. Lean
//! and dep-free of `thepiad` / tokio (a blocking std `UnixStream`, 4-byte big-endian length prefix +
//! JSON body), exactly like `the-doctor`. This is the forwarder half of the daemon-provided command.

use std::io;
use std::path::PathBuf;

/// What thepiad's `invoke` edge returned, mapped to the shapes the CLI renders.
pub enum Answer {
    /// `{"ok": <answer>}` — the provider replied; the answer rendered as a string.
    Reply(String),
    /// `{"err":"no-provider"}` — the hub is up but no daemon registered this command.
    NoProvider,
    /// `{"err":"timeout"}` — routed, but the provider did not reply in time (VERB7).
    Timeout,
    /// `{"err":"provider-gone"}` — the provider's connection dropped mid-request.
    ProviderGone,
    /// Any other `{"err": <msg>}`.
    Other(String),
}

/// thepiad's default control socket. MUST match `thepiad`'s own default and `the-doctor`'s
/// (`$THEPIA_DAEMON_SOCKET`, else `temp_dir/thepiad.sock`), so a dev run can isolate it with the env.
pub fn socket_path() -> PathBuf {
    if let Some(p) = std::env::var_os("THEPIA_DAEMON_SOCKET") {
        return PathBuf::from(p);
    }
    std::env::temp_dir().join("thepiad.sock")
}

/// Route `command` with `text` through thepiad and return the mapped [`Answer`]. A connection failure
/// (no daemon) is an `Err`; a protocol-level `{"err":...}` is an `Ok(Answer::...)` so the caller can
/// render a specific call-to-action.
pub fn invoke(command: &str, text: &str) -> io::Result<Answer> {
    #[cfg(unix)]
    {
        sock::invoke(command, text)
    }
    #[cfg(not(unix))]
    {
        let _ = (command, text);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the thepiad control socket is unix-only",
        ))
    }
}

#[cfg(unix)]
mod sock {
    use super::{Answer, socket_path};
    use std::io::{self, Read, Write};
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    const MAX_FRAME: usize = 1 << 20;

    pub fn invoke(command: &str, text: &str) -> io::Result<Answer> {
        let mut s = UnixStream::connect(socket_path())?;
        s.set_read_timeout(Some(Duration::from_secs(15)))?;
        s.set_write_timeout(Some(Duration::from_secs(15)))?;

        let req = serde_json::json!({ "op": "invoke", "command": command, "text": text });
        let body = serde_json::to_vec(&req)?;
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
        let v: serde_json::Value = serde_json::from_slice(&buf)?;

        if let Some(ok) = v.get("ok") {
            // `{"ok": <answer>}`: a string renders directly, anything else via its JSON form.
            let answer = ok
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| ok.to_string());
            return Ok(Answer::Reply(answer));
        }
        let err = v.get("err").and_then(|e| e.as_str()).unwrap_or("unknown");
        Ok(match err {
            "no-provider" => Answer::NoProvider,
            "timeout" => Answer::Timeout,
            "provider-gone" => Answer::ProviderGone,
            other => Answer::Other(other.to_string()),
        })
    }
}
