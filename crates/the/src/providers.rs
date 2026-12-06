//! Daemon-provided commands, surfaced on `the` **dynamically from the live hub** (SPEC-0009 `CAP4`,
//! opaque-passthrough tier). At startup `the` asks thepiad which commands are currently registered
//! (the `commands` edge, `(name, about)` pairs) and folds each onto the clap root as a subcommand.
//! There is **no** command compiled into the binary: a provider's command exists on `the` iff a
//! provider is attached to the hub right now (honest absence when the hub is down or nothing is
//! attached; CAP7 rich typed grammar is a tracked evolution, not built here).
//!
//! Opaque passthrough: the grammar of a dynamic command is `the <cmd> [ARGS]...`; the positional args
//! are forwarded verbatim as the invoke payload `{"args": [...]}` (the CLI-side convention layered on
//! the opaque `invoke` verb, whose payload the hub never inspects, `CAP3`). The provider decides what
//! to do with them.

use std::io::{self, IsTerminal, Read, Write};

use clap::{Arg, ArgAction, Command as ClapCommand};
use serde_json::{Value, json};
use the_output::command::{CommandDescriptor, Ctx, Form, Invocation, Results, Target};
use the_output::diag::{Diagnostic, Exit};

/// The commands currently contributed by providers attached to the live hub, as `(name, about)`.
/// Any failure (no hub, a malformed reply) yields an empty list: daemon-provided commands are simply
/// absent, never an error that blocks the built-in CLI.
pub fn live_commands() -> Vec<(String, String)> {
    match tractor::client::request("commands", json!({})) {
        Ok(reply) => parse_commands(&reply),
        Err(_) => Vec::new(),
    }
}

/// Parse the `commands` edge reply `{"commands": [{"command","about"}, ...]}` into `(name, about)`
/// pairs. Pure (no I/O) so it is unit-tested directly; a malformed entry is skipped, not fatal.
fn parse_commands(reply: &Value) -> Vec<(String, String)> {
    let Some(list) = reply.get("commands").and_then(|c| c.as_array()) else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|e| {
            let name = e.get("command").and_then(|v| v.as_str())?;
            let about = e.get("about").and_then(|v| v.as_str()).unwrap_or("");
            Some((name.to_string(), about.to_string()))
        })
        .collect()
}

/// Build a [`Target`] for one daemon-provided command. `the` parses one argv and exits, so the owned
/// `name`/`about` are promoted to `'static` with a single bounded leak per attached command (reclaimed
/// on process exit): the standard way to turn process-lifetime runtime config into the `'static` the
/// [`Target`] trait wants, not a persistent allocation in a long-running process.
pub fn dynamic_target(name: String, about: String) -> Box<dyn Target> {
    Box::new(DynamicCommand {
        name: Box::leak(name.into_boxed_str()),
        about: Box::leak(about.into_boxed_str()),
    })
}

/// A daemon-provided command: a thin forwarder that routes `the <name> [ARGS]...` through the hub to
/// the owning provider's actor via `tractor::client::invoke` and renders the reply. It contributes no
/// static descriptor (it is not part of the compile-time command catalog, so [`Self::descriptors`] is
/// empty); it exists only for this process, built from the live registration.
struct DynamicCommand {
    name: &'static str,
    about: &'static str,
}

impl Target for DynamicCommand {
    fn id(&self) -> &'static str {
        self.name
    }

    fn descriptors(&self) -> &'static [CommandDescriptor] {
        &[]
    }

    fn augment(&self, root: ClapCommand) -> ClapCommand {
        root.subcommand(
            ClapCommand::new(self.name).about(self.about).arg(
                Arg::new("args")
                    .help("Arguments forwarded to the provider.")
                    .action(ArgAction::Append)
                    .num_args(0..)
                    .trailing_var_arg(true),
            ),
        )
    }

    fn execute(&self, inv: &Invocation, _ctx: &Ctx) -> Result<Box<dyn Results>, Diagnostic> {
        let argv: Vec<String> = inv
            .matches
            .get_many::<String>("args")
            .map(|vals| vals.cloned().collect())
            .unwrap_or_default();

        // Opaque-tier input convention: `-` or a non-tty stdin (with no positional args) feeds stdin;
        // otherwise argv wins and stdin is never read (so `the <cmd> ping` never blocks on a pipe).
        let (args, stdin) = resolve_input(argv, io::stdin().is_terminal(), || {
            let mut s = String::new();
            io::stdin().read_to_string(&mut s)?;
            Ok(s)
        })
        .map_err(|e| {
            Diagnostic::error("stdin-read", "could not read standard input").cause(e.to_string())
        })?;

        match tractor::client::invoke(self.name, json!({ "args": args, "stdin": stdin })) {
            Ok(tractor::client::Reply::Ok(payload)) => {
                let reply = payload
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| payload.to_string());
                Ok(Box::new(DynResults { reply }))
            }
            Ok(tractor::client::Reply::NoProvider) => Err(Diagnostic::error(
                "provider-detached",
                format!("no provider serves `{}` right now", self.name),
            )
            .cause("the hub is up, but the provider for this command is not attached")
            .help(format!(
                "start or re-attach the provider, then run `the {}` again",
                self.name
            ))
            .exit(Exit::NotFound)),
            Ok(tractor::client::Reply::Timeout) => Err(Diagnostic::error(
                "provider-timeout",
                format!("the `{}` provider did not reply in time", self.name),
            )
            .cause("the hub routed the request but the provider's reply timed out")),
            Ok(tractor::client::Reply::ProviderGone) => Err(Diagnostic::error(
                "provider-gone",
                format!("the `{}` provider disconnected mid-request", self.name),
            )),
            Ok(tractor::client::Reply::Err(msg)) => Err(Diagnostic::error(
                "provider-error",
                format!("the hub reported: {msg}"),
            )),
            Err(e)
                if e.kind() == io::ErrorKind::ConnectionRefused
                    || e.kind() == io::ErrorKind::NotFound =>
            {
                Err(Diagnostic::error("no-daemon", "thepiad is not running")
                    .cause(format!("cannot reach the control socket: {e}"))
                    .help("start it: `the doctor daemon start`")
                    .exit(Exit::NotFound))
            }
            Err(e) => Err(
                Diagnostic::error("provider-io", "could not talk to thepiad").cause(e.to_string()),
            ),
        }
    }
}

/// Decide a dynamic command's input from argv + stdin, the opaque-tier convention (SPEC-0009 `CAP4`):
///
/// - an explicit `-` single positional reads stdin (the `cat`/`kubectl` idiom), and the `-` is dropped;
/// - otherwise, **positional args win** and stdin is never touched (so a command with args never blocks
///   on an open pipe);
/// - with **no** positional args and a **non-tty** stdin (piped / redirected), read stdin.
///
/// Returns `(args_to_send, stdin_to_send)`. Pure given the two injected stdin facts (`stdin_is_tty` and
/// the `read_stdin` thunk), so the branching is unit-tested without a real pipe; `read_stdin` is only
/// invoked on the branches that consume stdin.
fn resolve_input(
    args: Vec<String>,
    stdin_is_tty: bool,
    read_stdin: impl FnOnce() -> io::Result<String>,
) -> io::Result<(Vec<String>, Option<String>)> {
    if args.len() == 1 && args[0] == "-" {
        return Ok((Vec::new(), Some(read_stdin()?)));
    }
    if !args.is_empty() {
        return Ok((args, None));
    }
    if !stdin_is_tty {
        return Ok((Vec::new(), Some(read_stdin()?)));
    }
    Ok((Vec::new(), None))
}

/// A provider reply, rendered on demand: stdout carries only the result (the one-line human form, or
/// `{"reply": "..."}` for `--format json`).
struct DynResults {
    reply: String,
}

impl Results for DynResults {
    fn render(&self, out: &mut dyn Write, form: Form) -> io::Result<()> {
        match form {
            Form::Json => writeln!(out, "{}", json!({ "reply": self.reply })),
            Form::Plain | Form::Ansi => writeln!(out, "{}", self.reply),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use the_output::command::Registry;
    use the_output::command::conformance::assert_forms;

    #[test]
    fn parse_commands_reads_pairs_and_skips_malformed() {
        let reply = json!({
            "commands": [
                { "command": "chat", "about": "chat with a demo provider" },
                { "command": "weather" },                 // missing about -> ""
                { "about": "no command name" },           // skipped
                "not an object"                           // skipped
            ]
        });
        let got = parse_commands(&reply);
        assert_eq!(
            got,
            vec![
                ("chat".to_string(), "chat with a demo provider".to_string()),
                ("weather".to_string(), String::new()),
            ]
        );
    }

    #[test]
    fn parse_commands_is_empty_when_absent_or_wrong_shape() {
        assert!(parse_commands(&json!({})).is_empty());
        assert!(parse_commands(&json!({ "commands": "nope" })).is_empty());
        assert!(parse_commands(&json!({ "err": "no-provider" })).is_empty());
    }

    #[test]
    fn explicit_dash_reads_stdin_and_drops_the_dash() {
        let got = resolve_input(vec!["-".into()], true, || Ok("piped\n".into())).unwrap();
        assert_eq!(got, (vec![], Some("piped\n".to_string())));
    }

    #[test]
    fn positional_args_win_and_stdin_is_never_read() {
        // The reader panics: args present must mean stdin is not touched (no blocking on a pipe).
        let got = resolve_input(vec!["a".into(), "b".into()], false, || {
            panic!("stdin must not be read when args are present")
        })
        .unwrap();
        assert_eq!(got, (vec!["a".to_string(), "b".to_string()], None));
    }

    #[test]
    fn no_args_and_piped_stdin_is_read() {
        let got = resolve_input(vec![], false, || Ok("from a pipe".into())).unwrap();
        assert_eq!(got, (vec![], Some("from a pipe".to_string())));
    }

    #[test]
    fn no_args_and_a_tty_reads_nothing() {
        let got = resolve_input(vec![], true, || panic!("a tty must not be drained")).unwrap();
        assert_eq!(got, (vec![], None));
    }

    #[test]
    fn dynamic_grammar_folds_onto_a_root() {
        let t = dynamic_target("chat".into(), "demo".into());
        t.augment(
            ClapCommand::new("the")
                .subcommand_required(true)
                .arg_required_else_help(true),
        )
        .debug_assert();
    }

    #[test]
    fn a_dynamic_command_without_a_daemon_is_an_honest_call_to_action() {
        // With no thepiad reachable (the unit-test host), invoking a dynamic command must exit
        // non-zero with a clean what/why/fix diagnostic on stderr and a clean stdout, never a panic
        // or a hang (SPEC-0009 VERB7).
        let reg = Registry::new().register(dynamic_target("chat".into(), "demo".into()));
        let captured = assert_forms(&reg, &["the", "chat", "hi"]);
        assert_ne!(captured.code, 0, "no daemon must be a non-zero exit");
        assert!(
            captured.err.contains("thepiad") || captured.err.contains("provider"),
            "stderr must name the real problem; got: {}",
            captured.err
        );
        assert!(
            captured.out.trim().is_empty(),
            "stdout must carry no result on failure"
        );
    }
}
