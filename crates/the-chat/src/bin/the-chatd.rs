//! `the-chatd` — the demo **provider daemon** for the daemon-provided-command spike (WORK-0070 /
//! SPEC-0009 `CAP3`/`VERB6`). It connects to thepiad's control socket, registers the `chat` command,
//! then serves `invoke` frames by routing each onto a [`ChatActor`] and replying with the request's
//! correlation token. This is the template a real provider copies.
//!
//! Protocol on the held connection (4-byte big-endian length prefix + JSON body, matching
//! `thepiad::socket`); routed messages are `tractor` WIRE1 envelopes:
//!
//! ```text
//! 1. send  {"op":"register","command":"chat","about":"..."}        (then read the {"ok":...} ack)
//! 2. loop: read  Envelope { corr, cap:"chat", payload:{"text":…} } (a request forwarded by the hub)
//!          send  Envelope { corr, payload:"…" }                    (the actor's reply, same corr)
//! ```
//!
//! Lifecycle: stop gracefully on SIGINT/SIGTERM (never a hard kill, daemon-lifecycle rule); dropping
//! the connection deregisters `chat` at the hub.

use std::path::PathBuf;

use ractor::Actor;
use the_chat::actor::{ChatActor, ChatMsg};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tractor::Envelope;

const MAX_FRAME: usize = 1 << 20;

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

async fn write_json(
    s: &mut (impl AsyncWriteExt + Unpin),
    v: &serde_json::Value,
) -> std::io::Result<()> {
    let body = serde_json::to_vec(v)?;
    s.write_all(&(body.len() as u32).to_be_bytes()).await?;
    s.write_all(&body).await?;
    s.flush().await
}

async fn read_frame(
    s: &mut (impl AsyncReadExt + Unpin),
) -> std::io::Result<Option<serde_json::Value>> {
    let mut len = [0u8; 4];
    match s.read_exact(&mut len).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let n = u32::from_be_bytes(len) as usize;
    if n > MAX_FRAME {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "frame exceeds max size",
        ));
    }
    let mut buf = vec![0u8; n];
    s.read_exact(&mut buf).await?;
    Ok(Some(serde_json::from_slice(&buf)?))
}

async fn wait_for_shutdown() {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = match signal(SignalKind::terminate()) {
        Ok(s) => s,
        Err(_) => {
            let _ = tokio::signal::ctrl_c().await;
            return;
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}

async fn run() -> std::io::Result<()> {
    let path = socket_path();
    let mut stream = UnixStream::connect(&path).await.map_err(|e| {
        std::io::Error::new(
            e.kind(),
            format!(
                "cannot reach thepiad at {} ({e}); start it with `the doctor daemon start`",
                path.display()
            ),
        )
    })?;

    // 1. Register the command we provide.
    write_json(
        &mut stream,
        &serde_json::json!({
            "op": "register",
            "command": "chat",
            "about": "echo / ping-pong demo chat (spike provider)",
        }),
    )
    .await?;
    match read_frame(&mut stream).await? {
        Some(ack) if ack.get("ok").is_some() => {
            eprintln!(
                "the-chatd: registered `chat` with thepiad at {}",
                path.display()
            );
        }
        other => {
            return Err(std::io::Error::other(format!(
                "thepiad did not accept registration: {other:?}"
            )));
        }
    }

    // 2. Spawn the capability actor.
    let (chat, _handle) = Actor::spawn(None, ChatActor, ())
        .await
        .map_err(|e| std::io::Error::other(format!("spawn chat actor: {e}")))?;

    // 3. Serve invokes until the hub drops us or we are signalled.
    loop {
        tokio::select! {
            _ = wait_for_shutdown() => {
                eprintln!("the-chatd: shutting down");
                break;
            }
            frame = read_frame(&mut stream) => match frame {
                Ok(Some(req)) => {
                    // The hub forwards a WIRE1 request envelope: `corr` is the correlation token, the
                    // `payload` is our actor-message (for chat, `{"text": ...}`).
                    let Ok(env) = serde_json::from_value::<Envelope>(req) else {
                        continue; // ignore a frame we cannot decode as an envelope
                    };
                    let text = env
                        .payload
                        .get("text")
                        .and_then(|t| t.as_str())
                        .unwrap_or("")
                        .to_string();
                    // Route onto the actor (request/reply), then reply with the SAME corr (VERB6).
                    let answer = ractor::call!(chat, ChatMsg::Say, text)
                        .unwrap_or_else(|e| format!("chat actor error: {e}"));
                    if let Some(corr) = env.corr {
                        let reply = Envelope::reply(corr, "chat", serde_json::Value::String(answer));
                        write_json(&mut stream, &serde_json::to_value(&reply)?).await?;
                    }
                }
                Ok(None) => {
                    eprintln!("the-chatd: thepiad closed the connection");
                    break;
                }
                Err(e) => {
                    eprintln!("the-chatd: read error: {e}");
                    break;
                }
            },
        }
    }

    chat.stop(None);
    Ok(())
}

fn main() {
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    if let Err(e) = rt.block_on(run()) {
        eprintln!("the-chatd: {e}");
        std::process::exit(1);
    }
}
