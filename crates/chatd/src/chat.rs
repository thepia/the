//! The dumb-chat logic: a pure function from an incoming message to a reply. Deliberately trivial
//! (echo + a couple of ping-pong canned replies) — the point of the spike is the actor/routing loop,
//! not the conversation. Pure and runtime-free, so it is unit-tested in the normal gate without the
//! `daemon` feature.

/// The reply to `text`. `ping` -> `pong`; a greeting is answered; anything else is echoed.
pub fn reply_to(text: &str) -> String {
    let t = text.trim();
    let lower = t.to_lowercase();
    match lower.as_str() {
        "" => "say something?".to_string(),
        "ping" => "pong".to_string(),
        "hello" | "hi" | "hey" => "hello there!".to_string(),
        "bye" | "quit" | "exit" => "bye!".to_string(),
        _ => format!("you said: {t}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ping_pongs() {
        assert_eq!(reply_to("ping"), "pong");
        assert_eq!(reply_to("  PING "), "pong"); // trimmed + case-insensitive
    }

    #[test]
    fn greets_and_echoes() {
        assert_eq!(reply_to("hi"), "hello there!");
        assert_eq!(reply_to(""), "say something?");
        assert_eq!(reply_to("  "), "say something?");
        assert_eq!(reply_to("what's up"), "you said: what's up");
    }
}
