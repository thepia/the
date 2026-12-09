//! Daemon-provided commands, surfaced on `the` **dynamically from the live hub** (SPEC-0009 `CAP4`).
//! At startup `the` asks thepiad which commands are registered (the `commands` edge) and folds each
//! onto the clap root. There is **no** command compiled into the binary: a provider's command exists on
//! `the` iff a provider is attached right now (honest absence when the hub is down or nothing is
//! attached). Two tiers, chosen per command by whether its registration carried a grammar:
//!
//! - **Opaque passthrough** (`CAP4`, [`DynamicCommand`]): no grammar registered. The command is
//!   `the <cmd> [ARGS]...` and the positional args (or stdin) are forwarded verbatim as the invoke
//!   payload `{"args": [...], "stdin": ...}` (the hub never inspects the payload, `CAP3`); the provider
//!   decides what to do with them.
//! - **Nested typed grammar** (`CAP11`, [`GrammarCommand`]): the provider registered a [`CommandSpec`].
//!   The CLI reconstructs the full typed subcommand tree ([`CommandSpec::to_clap`]) so `the <group> <sub>
//!   <leaf>` parses / `--help`s / validates like a built-in, and routes the selected leaf as
//!   `{"path": [...], "args": {...}}` (the group-global flag included).

use std::io::{self, IsTerminal, Read, Write};

use clap::{Arg, ArgAction, ArgMatches, Command as ClapCommand};
use command::diag::{Diagnostic, Exit};
use command::grammar::{ArgKind, CommandSpec};
use command::{CommandDescriptor, Ctx, Form, Invocation, Results, Target};
use serde_json::{Map, Value, json};

/// A command a provider has registered on the live hub: its `name`, human `about`, and an optional
/// **nested grammar** (SPEC-0009 `CAP11`). With a grammar, the CLI reconstructs the full typed subcommand
/// tree and routes a **leaf** ([`GrammarCommand`]); without one, the command is surfaced in the
/// opaque-passthrough tier `the <name> [ARGS]` (`CAP4`, [`DynamicCommand`]). The `grammar` field activates
/// the rich path the moment thepiad carries it in the `commands` reply (the register-side wiring is the
/// next increment); until then every command takes the opaque path. Honest, data-gated, not a fake.
pub struct ProviderCommand {
    pub name: String,
    pub about: String,
    pub grammar: Option<CommandSpec>,
}

impl ProviderCommand {
    /// The [`Target`] for this command: a [`GrammarCommand`] when a nested grammar was registered, else
    /// the opaque [`DynamicCommand`].
    pub fn into_target(self) -> Box<dyn Target> {
        match self.grammar {
            Some(spec) => grammar_target(self.name, spec),
            None => dynamic_target(self.name, self.about),
        }
    }
}

/// The commands currently contributed by providers attached to the live hub. Any failure (no hub, a
/// malformed reply) yields an empty list: daemon-provided commands are simply absent, never an error
/// that blocks the built-in CLI.
pub fn live_commands() -> Vec<ProviderCommand> {
    match thepiad_client::request("commands", json!({})) {
        Ok(reply) => parse_commands(&reply),
        Err(_) => Vec::new(),
    }
}

/// Parse the `commands` edge reply `{"commands": [{"command","about","grammar"?}, ...]}`. Pure (no I/O)
/// so it is unit-tested directly; a malformed entry is skipped, and a `grammar` that does not
/// deserialize to a [`CommandSpec`] falls back to the opaque tier (never fatal).
fn parse_commands(reply: &Value) -> Vec<ProviderCommand> {
    let Some(list) = reply.get("commands").and_then(|c| c.as_array()) else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|e| {
            let name = e.get("command").and_then(|v| v.as_str())?;
            let about = e.get("about").and_then(|v| v.as_str()).unwrap_or("");
            let grammar = e
                .get("grammar")
                .and_then(|g| serde_json::from_value::<CommandSpec>(g.clone()).ok());
            Some(ProviderCommand {
                name: name.to_string(),
                about: about.to_string(),
                grammar,
            })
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
/// the owning provider's actor via `thepiad_client::invoke` and renders the reply. It contributes no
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

        route(self.name, json!({ "args": args, "stdin": stdin }))
    }
}

/// Route a built `payload` to the provider named `name` through the hub and render its reply, mapping
/// every terminal outcome (no provider, timeout, gone, error, no daemon) to a what/why/fix diagnostic
/// (`VERB7`: never a hang, always a clean call-to-action). Shared by the opaque ([`DynamicCommand`]) and
/// grammar ([`GrammarCommand`]) tiers so both fail identically.
fn route(name: &str, payload: Value) -> Result<Box<dyn Results>, Diagnostic> {
    match thepiad_client::invoke(name, payload) {
        Ok(thepiad_client::Reply::Ok(payload)) => {
            let reply = payload
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| payload.to_string());
            Ok(Box::new(DynResults { reply }))
        }
        Ok(thepiad_client::Reply::NoProvider) => Err(Diagnostic::error(
            "provider-detached",
            format!("no provider serves `{name}` right now"),
        )
        .cause("the hub is up, but the provider for this command is not attached")
        .help(format!(
            "start or re-attach the provider, then run `the {name}` again"
        ))
        .exit(Exit::NotFound)),
        Ok(thepiad_client::Reply::Timeout) => Err(Diagnostic::error(
            "provider-timeout",
            format!("the `{name}` provider did not reply in time"),
        )
        .cause("the hub routed the request but the provider's reply timed out")),
        Ok(thepiad_client::Reply::ProviderGone) => Err(Diagnostic::error(
            "provider-gone",
            format!("the `{name}` provider disconnected mid-request"),
        )),
        Ok(thepiad_client::Reply::Err(msg)) => Err(Diagnostic::error(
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
        Err(e) => {
            Err(Diagnostic::error("provider-io", "could not talk to thepiad").cause(e.to_string()))
        }
    }
}

/// Build a [`Target`] for a daemon-provided command that registered a **nested grammar** (`CAP11`). As
/// with [`dynamic_target`], the owned `name` is promoted to `'static` with one bounded leak (reclaimed on
/// process exit; `the` parses one argv and exits); the owned [`CommandSpec`] stays on the heap.
pub fn grammar_target(name: String, spec: CommandSpec) -> Box<dyn Target> {
    Box::new(GrammarCommand {
        name: Box::leak(name.into_boxed_str()),
        spec,
    })
}

/// A daemon-provided command surfaced with its full typed, nested grammar (`CAP11`). `augment` folds the
/// reconstructed clap tree ([`CommandSpec::to_clap`]) onto the root, so `the <group> <sub> <leaf>` parses,
/// `--help`s and validates exactly like a built-in; `execute` resolves the selected **leaf** (its path +
/// typed args, globals included) and routes it to the owning provider actor as
/// `{"path": [...], "args": {...}}` (the structured leaf invoke, vs the opaque tier's `{args, stdin}`).
struct GrammarCommand {
    name: &'static str,
    spec: CommandSpec,
}

impl GrammarCommand {
    /// Walk the parsed matches alongside the grammar to the selected leaf, returning the leaf path (the
    /// subcommand names below the group) and the typed args collected from the leaf matches. A declared
    /// arg is read by its [`ArgKind`]: a `Str` as a string value, a `Flag` only when present/true. Global
    /// args declared on ancestors propagate to the leaf matches (clap), so reading every path-declared arg
    /// from the leaf matches captures the group-global flag wherever it was given.
    fn resolve_leaf(&self, matches: &ArgMatches) -> (Vec<String>, Map<String, Value>) {
        let mut path = Vec::new();
        let mut declared: Vec<&command::grammar::ArgSpec> = self.spec.args.iter().collect();
        let mut node = &self.spec;
        let mut cur = matches;
        while let Some((name, sub)) = cur.subcommand() {
            path.push(name.to_string());
            match node.subcommands.iter().find(|s| s.name == name) {
                Some(child) => {
                    declared.extend(child.args.iter());
                    node = child;
                }
                // The grammar and the clap tree are built from the same spec, so this cannot diverge;
                // if it ever did, stop descending rather than mis-read (no panic).
                None => break,
            }
            cur = sub;
        }
        let mut args = Map::new();
        for a in declared {
            match a.kind {
                ArgKind::Str => {
                    if let Some(v) = cur.get_one::<String>(&a.name) {
                        args.insert(a.name.clone(), json!(v));
                    }
                }
                ArgKind::Flag => {
                    if cur.get_flag(&a.name) {
                        args.insert(a.name.clone(), json!(true));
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
        // Dynamic (runtime) command: not part of the compile-time catalog (CAP4/CAP9).
        &[]
    }

    fn augment(&self, root: ClapCommand) -> ClapCommand {
        root.subcommand(self.spec.to_clap())
    }

    fn execute(&self, inv: &Invocation, _ctx: &Ctx) -> Result<Box<dyn Results>, Diagnostic> {
        let (path, args) = self.resolve_leaf(&inv.matches);
        route(self.name, json!({ "path": path, "args": args }))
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
    use command::Registry;
    use command::conformance::assert_forms;

    #[test]
    fn parse_commands_reads_entries_and_skips_malformed() {
        let reply = json!({
            "commands": [
                { "command": "chat", "about": "chat with a demo provider" },
                { "command": "weather" },                 // missing about -> ""
                { "about": "no command name" },           // skipped
                "not an object"                           // skipped
            ]
        });
        let got = parse_commands(&reply);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].name, "chat");
        assert_eq!(got[0].about, "chat with a demo provider");
        assert!(got[0].grammar.is_none(), "no grammar field -> opaque tier");
        assert_eq!(got[1].name, "weather");
        assert_eq!(got[1].about, "");
    }

    #[test]
    fn parse_commands_reads_a_nested_grammar_when_present() {
        let reply = json!({
            "commands": [{
                "command": "hwd",
                "about": "board control",
                "grammar": {
                    "name": "hwd",
                    "args": [{ "name": "board", "kind": "str", "long": "board", "global": true }],
                    "subcommands": [{ "name": "console" }]
                }
            }]
        });
        let got = parse_commands(&reply);
        assert_eq!(got.len(), 1);
        let spec = got[0]
            .grammar
            .as_ref()
            .expect("grammar parses to a CommandSpec");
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
        assert!(
            got[0].grammar.is_none(),
            "a grammar that is not a CommandSpec must not be fatal; fall back to opaque"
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

    use command::grammar::ArgSpec;

    /// The hwd shape in miniature: a group-global `--board`, a nested `msp flash <image>`.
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
        };
        let root = gc.augment(
            ClapCommand::new("the")
                .subcommand_required(true)
                .arg_required_else_help(true),
        );
        // dispatch hands execute the group-level matches (the `hwd` subcommand's matches).
        let m = root
            .try_get_matches_from(["the", "hwd", "--board", "b1", "msp", "flash", "boot.elf"])
            .expect("the reconstructed nested grammar parses the leaf");
        let (_, hwd_m) = m.subcommand().expect("hwd");
        let (path, args) = gc.resolve_leaf(hwd_m);
        assert_eq!(
            path,
            vec!["msp".to_string(), "flash".to_string()],
            "leaf path"
        );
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
        assert!(
            args.get("board").is_none(),
            "an unset optional global is omitted from the payload, not sent empty"
        );
        assert_eq!(args.get("image").and_then(Value::as_str), Some("boot.elf"));
    }

    #[test]
    fn a_grammar_command_without_a_daemon_is_an_honest_call_to_action() {
        // Reconstructed grammar + execute + route end to end with no daemon: a clean what/why/fix on
        // stderr, clean stdout, non-zero, never a hang or panic (VERB7) — identical to the opaque tier.
        let reg = Registry::new().register(grammar_target("hwd".into(), demo_spec()));
        let captured = assert_forms(&reg, &["the", "hwd", "msp", "flash", "boot.elf"]);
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
