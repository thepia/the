//! `chatd` — a spike + reusable TEMPLATE for a **daemon-provided CLI command** (WORK-0070 / SPEC-0009
//! `CAP3`/`VERB6`, PAT-14 manifest-advertised capability).
//!
//! It proves the full loop in reality, across three processes:
//!
//! ```text
//!   the chat "ping"            thepiad (hub)                 chatd (provider)
//!   ---------------►  invoke ──────────────►  invoke+token ──────────────►  capability actor
//!       answer  ◄──── reply ◄──────────────── reply+token  ◄────────────   "pong"
//! ```
//!
//! The `Chat` [`Target`] (compiled into `the` only behind its `spike` feature) is a thin forwarder: it
//! routes through `tractor::client::invoke`, which sends the request to thepiad's control socket. It
//! never talks to the provider directly; thepiad routes to the owning daemon and relays the correlated
//! reply (PAT-13 routed messaging). The capability itself lives in the `chatd` daemon.
//!
//! This is a template, not a product command. The crate carries **zero infra**: socket discovery, the
//! blocking invoke client, framing, correlation, the capability actor, reconnect, and shutdown all live
//! in `tractor`. The demo is this `Target` (grammar + presentation) plus the `chatd` bin's `Capability`.

pub mod chat;

use std::io::{self, Write};

use clap::{Arg, ArgAction, Command as ClapCommand};
use the_output::command::{CommandDescriptor, Ctx, Form, Invocation, Results, Target, Tier};
use the_output::diag::{Diagnostic, Exit};

/// The `chat` command group: `the chat [MESSAGE...]`.
pub struct Chat;

const DESCRIPTORS: &[CommandDescriptor] = &[CommandDescriptor {
    path: "chat",
    group: "chat",
    tier: Tier::Aux,
    summary: "chat with a demo provider daemon (spike)",
}];

impl Target for Chat {
    fn id(&self) -> &'static str {
        "chat"
    }

    fn descriptors(&self) -> &'static [CommandDescriptor] {
        DESCRIPTORS
    }

    fn augment(&self, root: ClapCommand) -> ClapCommand {
        root.subcommand(
            ClapCommand::new("chat")
                .about(
                    "Chat with a demo provider daemon (spike: proves a daemon-provided command).",
                )
                .arg(
                    Arg::new("message")
                        .help("What to say (joined into one message).")
                        .action(ArgAction::Append)
                        .num_args(0..)
                        .trailing_var_arg(true),
                ),
        )
    }

    fn execute(&self, inv: &Invocation, _ctx: &Ctx) -> Result<Box<dyn Results>, Diagnostic> {
        let message = inv
            .matches
            .get_many::<String>("message")
            .map(|vals| vals.map(String::as_str).collect::<Vec<_>>().join(" "))
            .unwrap_or_default();

        let answer = tractor::client::invoke("chat", serde_json::json!({ "text": message }));
        match answer {
            Ok(tractor::client::Reply::Ok(payload)) => {
                // The chat reply payload is a string; render it directly, else its JSON form.
                let answer = payload
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| payload.to_string());
                Ok(Box::new(ChatResults { answer }))
            }
            Ok(tractor::client::Reply::NoProvider) => Err(Diagnostic::error(
                "chat-no-provider",
                "no `chat` provider is connected to thepiad",
            )
            .cause("the hub is running, but no daemon has registered the `chat` command")
            .help("start the demo provider: `chatd` (dev build: `just spike`)")
            .exit(Exit::NotFound)),
            Ok(tractor::client::Reply::Timeout) => Err(Diagnostic::error(
                "chat-timeout",
                "the `chat` provider did not reply in time",
            )
            .cause("thepiad routed the message but the provider's reply timed out")
            .help("check `chatd` is healthy, or restart it")),
            Ok(tractor::client::Reply::ProviderGone) => Err(Diagnostic::error(
                "chat-provider-gone",
                "the `chat` provider disconnected mid-request",
            )
            .help("restart `chatd`")),
            Ok(tractor::client::Reply::Err(msg)) => Err(Diagnostic::error(
                "chat-error",
                format!("the hub reported: {msg}"),
            )),
            Err(e)
                if e.kind() == io::ErrorKind::ConnectionRefused
                    || e.kind() == io::ErrorKind::NotFound =>
            {
                Err(
                    Diagnostic::error("chat-no-daemon", "thepiad is not running")
                        .cause(format!("cannot reach the control socket: {e}"))
                        .help("start it: `the doctor daemon start`")
                        .exit(Exit::NotFound),
                )
            }
            Err(e) => {
                Err(Diagnostic::error("chat-io", "could not talk to thepiad").cause(e.to_string()))
            }
        }
    }
}

/// A chat answer, rendered on demand. stdout carries only the reply (the result); the human form is
/// one line, the machine form is `{"reply": "..."}`.
pub struct ChatResults {
    answer: String,
}

impl Results for ChatResults {
    fn render(&self, out: &mut dyn Write, form: Form) -> io::Result<()> {
        match form {
            Form::Json => writeln!(out, "{}", serde_json::json!({ "reply": self.answer })),
            Form::Plain | Form::Ansi => writeln!(out, "{}", self.answer),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use the_output::command::Registry;
    use the_output::command::conformance::assert_forms;

    #[test]
    fn descriptors_match_the_clap_tree() {
        let root = Chat.augment(ClapCommand::new("the"));
        let chat = root
            .get_subcommands()
            .find(|c| c.get_name() == "chat")
            .expect("chat folded onto the root");
        // `chat` has no visible subcommands; the descriptor set is just `chat`.
        assert!(chat.get_subcommands().all(|c| c.get_name() == "help"));
        assert_eq!(DESCRIPTORS.len(), 1);
        assert_eq!(DESCRIPTORS[0].path, "chat");
    }

    #[test]
    fn chat_grammar_folds_onto_a_root() {
        Chat.augment(
            ClapCommand::new("the")
                .subcommand_required(true)
                .arg_required_else_help(true),
        )
        .debug_assert();
    }

    #[test]
    fn chat_without_a_daemon_renders_a_call_to_action_across_forms() {
        // With no thepiad running (the unit-test host), every form must exit non-zero with a clean
        // what/why/fix diagnostic, never a panic or a hang (SPEC-0009 VERB7, terminate-never-hang).
        let reg = Registry::new().register(Box::new(Chat));
        let captured = assert_forms(&reg, &["the", "chat", "hi"]);
        assert_ne!(captured.code, 0, "no daemon must be a non-zero exit");
        assert!(
            captured.err.contains("thepiad") || captured.err.contains("provider"),
            "stderr must name the real problem; got: {}",
            captured.err
        );
        // The result stream stays clean (the diagnostic is on stderr).
        assert!(
            captured.out.trim().is_empty(),
            "stdout must carry no result on failure"
        );
    }
}
