//! Reconstructing **daemon-provided commands** into routable [`Target`]s (SPEC-0009 `CAP4`/`CAP11`).
//!
//! A host (the `the` or `cli` binary) learns from its hub which commands providers have registered, then
//! folds each onto the CLI: this module turns one registration ([`ProviderCommand`]) into a [`Target`]
//! that parses, `--help`s, and routes, in two tiers:
//!
//! - **Opaque passthrough** (`CAP4`, [`DynamicCommand`]): no grammar registered. `the <cmd> [ARGS]...`
//!   forwards the positional args (or stdin) verbatim as `{"args": [...], "stdin": ...}`.
//! - **Nested typed grammar** (`CAP11`, [`GrammarCommand`]): the provider registered a
//!   [`CommandSpec`](crate::grammar::CommandSpec); the full typed subcommand tree is reconstructed and the
//!   selected leaf routed as `{"path": [...], "args": {...}}`.
//!
//! The reconstruction is **host-agnostic**: *how* a command reaches its daemon is injected as a
//! [`ProviderRoute`] (the host implements it over its daemon client), so `the` and `cli` share this
//! mechanism unpatched (WORK-0071) and the command crate stays transport-free. Parsing the hub's reply
//! ([`parse_commands`]) and the stdin convention ([`resolve_input`]) are pure and live here too.

use std::io::{self, IsTerminal, Read, Write};
use std::sync::Arc;

use clap::{Arg, ArgAction, ArgMatches, Command as ClapCommand};
use serde_json::{Map, Value, json};

use crate::diag::{Diagnostic, Exit};
use crate::grammar::{ArgKind, CommandSpec};
use crate::{CommandDescriptor, Ctx, Form, Invocation, Results, Target};

/// The outcome of dialing a daemon-provided command through the host's hub (the injected routing seam's
/// result). The command crate maps this to a rendered [`Results`] or a what/why/fix [`Diagnostic`] with no
/// knowledge of the transport; the host produces it from its daemon client.
pub enum RouteOutcome {
    /// The provider answered with this result payload.
    Ok(Value),
    /// The hub is up but no provider serves the command right now (`CAP4`).
    NoProvider,
    /// The hub routed the request but the provider did not reply in time.
    Timeout,
    /// The provider disconnected mid-request (`SUP9`).
    Gone,
    /// The hub reported an error for the command (its message).
    Err(String),
    /// The hub itself is unreachable (no daemon); carries the cause for the diagnostic.
    NoDaemon(String),
    /// The hub was reached but the exchange failed (timeout, oversized or malformed reply).
    Io(String),
}

/// The host-provided **dial** to a daemon-provided command (the injected routing seam, SPEC-0009
/// `CAP4`/`VERB6`). `the` / `cli` implement it over their daemon client (`thepiad_client`); the command
/// crate reconstructs and renders the command without knowing the transport, so both binaries reuse this
/// mechanism unpatched (WORK-0071).
pub trait ProviderRoute: Send + Sync {
    /// Route `payload` to the provider named `name` and return the terminal outcome.
    fn invoke(&self, name: &str, payload: Value) -> RouteOutcome;
}

/// A command a provider has registered on the live hub: its `name`, human `about`, and an optional nested
/// grammar (`CAP11`). With a grammar the CLI reconstructs the full typed tree ([`GrammarCommand`]);
/// without one it is surfaced in the opaque-passthrough tier ([`DynamicCommand`]).
pub struct ProviderCommand {
    pub name: String,
    pub about: String,
    pub grammar: Option<CommandSpec>,
}

impl ProviderCommand {
    /// The [`Target`] for this command, with `route` injected for the dial: a [`GrammarCommand`] when a
    /// nested grammar was registered, else the opaque [`DynamicCommand`].
    pub fn into_target(self, route: Arc<dyn ProviderRoute>) -> Box<dyn Target> {
        match self.grammar {
            Some(spec) => grammar_target(self.name, spec, route),
            None => dynamic_target(self.name, self.about, route),
        }
    }
}

/// Parse the `commands` edge reply `{"commands": [{"command","about","grammar"?}, ...]}` into provider
/// commands. Pure (no I/O): a malformed entry is skipped, and a `grammar` that does not deserialize to a
/// [`CommandSpec`] falls back to the opaque tier (never fatal).
pub fn parse_commands(reply: &Value) -> Vec<ProviderCommand> {
    let Some(list) = reply.get("commands").and_then(|c| c.as_array()) else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|e| {
            let name = e.get("command").and_then(|v| v.as_str())?;
            let about = e.get("about").and_then(|v| v.as_str()).unwrap_or("");
            let grammar = e
                .get("grammar")
                .and_then(|g| serde_json::from_value::<CommandSpec>(g.clone()).ok())
                // The registered name is the command's identity (collision checks, routing); a grammar
                // cannot rename it.
                .map(|mut spec| {
                    spec.name = name.to_string();
                    spec
                });
            Some(ProviderCommand {
                name: name.to_string(),
                about: about.to_string(),
                grammar,
            })
        })
        .collect()
}

/// Build a [`Target`] for an opaque daemon-provided command. `the`/`cli` parse one argv and exit, so the
/// owned `name`/`about` are promoted to `'static` with a single bounded leak per attached command
/// (reclaimed on process exit): the standard way to turn process-lifetime runtime config into the
/// `'static` the [`Target`] trait wants.
pub fn dynamic_target(
    name: String,
    about: String,
    route: Arc<dyn ProviderRoute>,
) -> Box<dyn Target> {
    Box::new(DynamicCommand {
        name: Box::leak(name.into_boxed_str()),
        about: Box::leak(about.into_boxed_str()),
        route,
    })
}

/// A daemon-provided command: a thin forwarder that routes `the <name> [ARGS]...` through the injected
/// [`ProviderRoute`] and renders the reply. Contributes no static descriptor (not in the compile-time
/// catalog, `CAP4`/`CAP9`); it exists only for this process, built from the live registration.
struct DynamicCommand {
    name: &'static str,
    about: &'static str,
    route: Arc<dyn ProviderRoute>,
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

        render_outcome(
            self.name,
            self.route
                .invoke(self.name, json!({ "args": args, "stdin": stdin })),
        )
    }
}

/// Build a [`Target`] for a daemon-provided command that registered a **nested grammar** (`CAP11`).
pub fn grammar_target(
    name: String,
    spec: CommandSpec,
    route: Arc<dyn ProviderRoute>,
) -> Box<dyn Target> {
    Box::new(GrammarCommand {
        name: Box::leak(name.into_boxed_str()),
        spec,
        route,
    })
}

/// A daemon-provided command surfaced with its full typed, nested grammar (`CAP11`). `augment` folds the
/// reconstructed clap tree onto the root; `execute` resolves the selected leaf (its path + typed args,
/// globals included) and routes it as `{"path": [...], "args": {...}}`.
struct GrammarCommand {
    name: &'static str,
    spec: CommandSpec,
    route: Arc<dyn ProviderRoute>,
}

impl GrammarCommand {
    /// Walk the parsed matches alongside the grammar to the selected leaf, returning the leaf path and the
    /// typed args. Each arg is read from the matches of the command that declares it; a `global` one is
    /// read from the leaf, where clap propagates it.
    fn resolve_leaf(&self, matches: &ArgMatches) -> (Vec<String>, Map<String, Value>) {
        let mut path = Vec::new();
        let mut levels = vec![(&self.spec, matches)];
        let mut node = &self.spec;
        let mut cur = matches;
        while let Some((name, sub)) = cur.subcommand() {
            path.push(name.to_string());
            cur = sub;
            match node.subcommands.iter().find(|s| s.name == name) {
                Some(child) => {
                    node = child;
                    levels.push((child, sub));
                }
                None => break,
            }
        }
        let mut args = Map::new();
        for (node, declared_in) in levels {
            for a in &node.args {
                let from = if a.global { cur } else { declared_in };
                match a.kind {
                    ArgKind::Str => {
                        if let Some(v) = from.get_one::<String>(&a.name) {
                            args.insert(a.name.clone(), json!(v));
                        }
                    }
                    ArgKind::Flag => {
                        if from.get_flag(&a.name) {
                            args.insert(a.name.clone(), json!(true));
                        }
                    }
                }
            }
        }
        (path, args)
    }
}

impl Target for GrammarCommand {
    fn id(&self) -> &'static str {
        self.name
    }

    fn descriptors(&self) -> &'static [CommandDescriptor] {
        &[]
    }

    fn augment(&self, root: ClapCommand) -> ClapCommand {
        root.subcommand(self.spec.to_clap())
    }

    fn execute(&self, inv: &Invocation, _ctx: &Ctx) -> Result<Box<dyn Results>, Diagnostic> {
        let (path, args) = self.resolve_leaf(&inv.matches);
        render_outcome(
            self.name,
            self.route
                .invoke(self.name, json!({ "path": path, "args": args })),
        )
    }
}

/// Map a [`RouteOutcome`] to a rendered [`Results`] or a what/why/fix [`Diagnostic`] (`VERB7`: every
/// terminal is a clean call-to-action, never a hang). Shared by the opaque and grammar tiers so both fail
/// identically, and by every host (the transport is already abstracted away by [`ProviderRoute`]).
pub fn render_outcome(name: &str, outcome: RouteOutcome) -> Result<Box<dyn Results>, Diagnostic> {
    match outcome {
        RouteOutcome::Ok(payload) => {
            let reply = payload
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| payload.to_string());
            Ok(Box::new(DynResults { reply }))
        }
        RouteOutcome::NoProvider => Err(Diagnostic::error(
            "provider-detached",
            format!("no provider serves `{name}` right now"),
        )
        .cause("the hub is up, but the provider for this command is not attached")
        .help(format!(
            "start or re-attach the provider, then run `the {name}` again"
        ))
        .exit(Exit::NotFound)),
        RouteOutcome::Timeout => Err(Diagnostic::error(
            "provider-timeout",
            format!("the `{name}` provider did not reply in time"),
        )
        .cause("the hub routed the request but the provider's reply timed out")),
        RouteOutcome::Gone => Err(Diagnostic::error(
            "provider-gone",
            format!("the `{name}` provider disconnected mid-request"),
        )),
        RouteOutcome::Err(msg) => Err(Diagnostic::error(
            "provider-error",
            format!("the hub reported: {msg}"),
        )),
        RouteOutcome::Io(cause) => {
            Err(Diagnostic::error("provider-io", "could not talk to thepiad").cause(cause))
        }
        RouteOutcome::NoDaemon(cause) => {
            Err(Diagnostic::error("no-daemon", "thepiad is not running")
                .cause(cause)
                .help("start it: `the doctor daemon start`")
                .exit(Exit::NotFound))
        }
    }
}

/// Decide a dynamic command's input from argv + stdin, the opaque-tier convention (SPEC-0009 `CAP4`):
///
/// - an explicit `-` single positional reads stdin (the `cat`/`kubectl` idiom), and the `-` is dropped;
/// - otherwise, **positional args win** and stdin is never touched (so a command with args never blocks);
/// - with **no** positional args and a **non-tty** stdin (piped / redirected), read stdin.
///
/// Pure given the two injected stdin facts, so the branching is unit-tested without a real pipe.
pub fn resolve_input(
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
    use crate::Registry;
    use crate::conformance::assert_forms;
    use crate::grammar::ArgSpec;

    /// A [`ProviderRoute`] that always reports the hub is down, so the no-daemon call-to-action is tested
    /// hermetically (no real socket), for both tiers.
    struct DownRoute;
    impl ProviderRoute for DownRoute {
        fn invoke(&self, _name: &str, _payload: Value) -> RouteOutcome {
            RouteOutcome::NoDaemon("cannot reach the control socket (test)".into())
        }
    }

    fn down() -> Arc<dyn ProviderRoute> {
        Arc::new(DownRoute)
    }

    #[test]
    fn a_grammar_cannot_rename_the_registered_command() {
        let got = parse_commands(&json!({ "commands": [
            { "command": "board", "grammar": { "name": "doctor" } }
        ]}));
        assert_eq!(got[0].grammar.as_ref().expect("grammar").name, "board");
    }

    /// A non-global arg on a parent command is read where it was declared, not from the leaf.
    #[test]
    fn a_parents_own_args_are_read_at_the_parent() {
        let spec: CommandSpec = serde_json::from_value(json!({
            "name": "hwd",
            "args": [
                { "name": "verbose", "kind": "flag", "long": "verbose" },
                { "name": "profile", "kind": "str", "long": "profile" },
                { "name": "board", "kind": "str", "long": "board", "global": true }
            ],
            "subcommands": [ { "name": "flash" } ]
        }))
        .expect("spec");
        let matches = spec.to_clap().get_matches_from([
            "hwd",
            "--verbose",
            "--profile",
            "p1",
            "flash",
            "--board",
            "b1",
        ]);
        let cmd = GrammarCommand {
            name: "hwd",
            spec,
            route: down(),
        };
        let (path, args) = cmd.resolve_leaf(&matches);
        assert_eq!(path, ["flash"]);
        assert_eq!(
            Value::Object(args),
            json!({ "verbose": true, "profile": "p1", "board": "b1" })
        );
    }

    #[test]
    fn parse_commands_reads_entries_and_skips_malformed() {
        let reply = json!({
            "commands": [
                { "command": "chat", "about": "chat with a demo provider" },
                { "command": "weather" },
                { "about": "no command name" },
                "not an object"
            ]
        });
        let got = parse_commands(&reply);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].name, "chat");
        assert_eq!(got[0].about, "chat with a demo provider");
        assert!(got[0].grammar.is_none());
        assert_eq!(got[1].name, "weather");
        assert_eq!(got[1].about, "");
    }

    #[test]
    fn parse_commands_reads_a_nested_grammar_when_present() {
        let reply = json!({
            "commands": [{
                "command": "hwd", "about": "board control",
                "grammar": {
                    "name": "hwd",
                    "args": [{ "name": "board", "kind": "str", "long": "board", "global": true }],
                    "subcommands": [{ "name": "console" }]
                }
            }]
        });
        let got = parse_commands(&reply);
        assert_eq!(got.len(), 1);
        let spec = got[0].grammar.as_ref().expect("grammar parses");
        assert_eq!(spec.name, "hwd");
        assert_eq!(spec.leaves(), vec!["hwd console".to_string()]);
    }

    #[test]
    fn a_malformed_grammar_falls_back_to_the_opaque_tier() {
        let reply = json!({
            "commands": [{ "command": "hwd", "about": "x", "grammar": { "not": "a spec" } }]
        });
        let got = parse_commands(&reply);
        assert_eq!(got.len(), 1);
        assert!(got[0].grammar.is_none());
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

    fn demo_spec() -> CommandSpec {
        CommandSpec {
            name: "hwd".into(),
            about: "board control".into(),
            args: vec![ArgSpec {
                name: "board".into(),
                kind: ArgKind::Str,
                required: false,
                long: Some("board".into()),
                global: true,
                help: String::new(),
            }],
            subcommands: vec![CommandSpec {
                name: "msp".into(),
                about: String::new(),
                args: vec![],
                subcommands: vec![CommandSpec {
                    name: "flash".into(),
                    about: String::new(),
                    args: vec![ArgSpec {
                        name: "image".into(),
                        kind: ArgKind::Str,
                        required: true,
                        long: None,
                        global: false,
                        help: String::new(),
                    }],
                    subcommands: vec![],
                }],
            }],
        }
    }

    #[test]
    fn grammar_command_folds_nested_tree_and_resolves_the_leaf() {
        let gc = GrammarCommand {
            name: "hwd",
            spec: demo_spec(),
            route: down(),
        };
        let root = gc.augment(
            ClapCommand::new("the")
                .subcommand_required(true)
                .arg_required_else_help(true),
        );
        let m = root
            .try_get_matches_from(["the", "hwd", "--board", "b1", "msp", "flash", "boot.elf"])
            .expect("the reconstructed nested grammar parses the leaf");
        let (_, hwd_m) = m.subcommand().expect("hwd");
        let (path, args) = gc.resolve_leaf(hwd_m);
        assert_eq!(path, vec!["msp".to_string(), "flash".to_string()]);
        assert_eq!(args.get("image").and_then(Value::as_str), Some("boot.elf"));
        assert_eq!(
            args.get("board").and_then(Value::as_str),
            Some("b1"),
            "the group-global flag reaches the leaf payload (CAP11)"
        );
    }

    #[test]
    fn grammar_leaf_omits_an_unset_optional_global() {
        let gc = GrammarCommand {
            name: "hwd",
            spec: demo_spec(),
            route: down(),
        };
        let root = gc.augment(
            ClapCommand::new("the")
                .subcommand_required(true)
                .arg_required_else_help(true),
        );
        let m = root
            .try_get_matches_from(["the", "hwd", "msp", "flash", "boot.elf"])
            .expect("parses without the optional global");
        let (path, args) = gc.resolve_leaf(m.subcommand().expect("hwd").1);
        assert_eq!(path, vec!["msp".to_string(), "flash".to_string()]);
        assert!(args.get("board").is_none());
        assert_eq!(args.get("image").and_then(Value::as_str), Some("boot.elf"));
    }

    #[test]
    fn both_tiers_render_an_honest_call_to_action_when_the_hub_is_down() {
        // Opaque tier.
        let reg = Registry::new().register(dynamic_target("chat".into(), "demo".into(), down()));
        let captured = assert_forms(&reg, &["the", "chat", "hi"]);
        assert_ne!(captured.code, 0, "no daemon must be a non-zero exit");
        assert!(
            captured.err.contains("thepiad"),
            "stderr names the problem: {}",
            captured.err
        );
        assert!(
            captured.out.trim().is_empty(),
            "stdout carries no result on failure"
        );

        // Grammar tier, identical failure path.
        let reg = Registry::new().register(grammar_target("hwd".into(), demo_spec(), down()));
        let captured = assert_forms(&reg, &["the", "hwd", "msp", "flash", "boot.elf"]);
        assert_ne!(captured.code, 0);
        assert!(
            captured.err.contains("thepiad"),
            "stderr names the problem: {}",
            captured.err
        );
        assert!(captured.out.trim().is_empty());
    }
}
