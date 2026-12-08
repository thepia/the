//! `the use [+SUBJECT | -SUBJECT]` as a routable [`Target`]. A bare `use` lists the subjects and
//! their state; `+SUBJECT` installs and enables a feature, `-SUBJECT` disables it. The result (the
//! resulting state, as a table) goes to stdout; the operational notes (what was installed, PATH and
//! editor next steps) go to stderr, per the channel-discipline rule.

use std::io::{self, Write};

use clap::{Args, Command, FromArgMatches};
use the_output::command::{CommandDescriptor, Ctx, Form, Invocation, Results, Target, Tier};
use the_output::diag::{Diagnostic, Exit};
use the_output::output::Format;
use the_output::style::Term;
use the_output::table::{Cell, Column, Human, Report, Table, Tone};

use crate::cli::{Action, UseArgs};
use crate::{Subject, SubjectRegistry, UseEnv};

/// The `use` command group as a routable [`Target`].
pub struct Use;

const DESCRIPTORS: &[CommandDescriptor] = &[CommandDescriptor {
    path: "use",
    group: "use",
    tier: Tier::Core,
    summary: "install and enable thepia features (use subjects)",
}];

impl Target for Use {
    fn id(&self) -> &'static str {
        "use"
    }

    fn descriptors(&self) -> &'static [CommandDescriptor] {
        DESCRIPTORS
    }

    fn augment(&self, root: Command) -> Command {
        root.subcommand(
            UseArgs::augment_args(Command::new("use"))
                .about("Install and enable Thepia features (use subjects), e.g. `+vscode`."),
        )
    }

    fn execute(&self, inv: &Invocation, ctx: &Ctx) -> Result<Box<dyn Results>, Diagnostic> {
        let args = UseArgs::from_arg_matches(&inv.matches).map_err(|e| {
            Diagnostic::error("use-args", "could not parse `use` arguments")
                .cause(e.to_string())
                .exit(Exit::Usage)
        })?;
        // `--inspect <path>` is a distinct read-only mode: sniff a candidate daemon's embedded manifest
        // without running it (CAP8 identify layer), before any trust/host decision. It needs no hub, so
        // it runs before setup.
        if let Some(path) = args.inspect {
            return inspect(&path);
        }
        // `the use` is an auto-setup trigger (SPEC-0009 CAP10 onboarding): ensure the base dir + the hub
        // (CFG6 autostart) before the run tier / catalog, so `the use ./chatd` brings thepiad up instead
        // of dead-ending on "not running", and the bare list can show provider state. Idempotent and
        // gated (THEPIA_NO_AUTOSTART / autostart=false leaves the hub down); the host build layers its
        // richer onboarding on the same step.
        let _ = thepiad_client::ensure_setup();
        // A path-shaped positional (`the use ./chatd`) is the "run" tier: sniff it, then ask the running
        // thepiad to spawn it as a supervised child (the-side run, vs the cli managed install; IMPL4).
        // A bare name stays a use-subject.
        if let Some(sub) = args.subject.as_deref()
            && looks_like_path(sub)
        {
            return run_daemon(std::path::Path::new(sub));
        }
        let action = Action::parse(args.subject.as_deref()).map_err(|bad| {
            Diagnostic::error(
                "use-subject",
                format!("not a usable subject token: `{bad}`"),
            )
            .cause("a subject is a name, optionally prefixed `+` (enable) or `-` (disable)")
            .help("e.g. `the use +vscode`; run `the use` to list subjects")
            .exit(Exit::Usage)
        })?;

        let colored = matches!(ctx.form(), Form::Ansi);
        let h = Human {
            term: Term {
                color: colored,
                tty: ctx.stdout().tty,
            },
            header: !ctx.no_header(),
        };
        let err_term = Term {
            color: ctx.stderr().color,
            tty: ctx.stderr().tty,
        };

        let reg = SubjectRegistry::with_builtins();
        let env = UseEnv::detect();
        // `the use` renders exactly ONE catalog table across kinds. The bare list view also folds in the
        // provider daemons thepiad has configured (live detection via the `daemons` op; empty when the
        // hub is down). thepiad the *hub* itself is not a catalog row — its health lives in `doctor`.
        let providers = if matches!(action, Action::List) {
            provider_rows()
        } else {
            Vec::new()
        };
        let built = run_action(&reg, &env, action, &providers, h)?;
        Ok(Box::new(UseResults {
            report: built.report,
            notes: built.notes,
            exit: built.exit,
            h,
            err_term,
        }))
    }
}

/// `the use --inspect <path>`: sniff the binary's embedded manifest (SPEC-0009 CAP8) WITHOUT running
/// it, and render what it declares. A missing manifest is a RESULT ("not a thepia daemon"), not an
/// error; an unreadable or unparseable file is a diagnostic.
fn inspect(path: &std::path::Path) -> Result<Box<dyn Results>, Diagnostic> {
    match tractor::sniff::read_manifest(path) {
        Ok(manifest) => Ok(Box::new(InspectResults {
            path: path.display().to_string(),
            manifest,
        })),
        Err(e) => Err(Diagnostic::error(
            "use-inspect",
            format!("cannot inspect {}", path.display()),
        )
        .cause(e.to_string())
        .help(
            "give a filesystem path (e.g. `./chatd` or an absolute path), relative to the \
                     current directory; `--inspect` reads a file, it does not search `$PATH`",
        )
        .exit(Exit::NotFound)),
    }
}

/// The result of `--inspect`: the path and the manifest it carries (`None` = not a thepia daemon).
/// stdout only (the result); the "not a thepia daemon" case is a normal result, exit 0.
struct InspectResults {
    path: String,
    manifest: Option<tractor::Manifest>,
}

impl Results for InspectResults {
    fn render(&self, out: &mut dyn Write, form: Form) -> io::Result<()> {
        match (form, &self.manifest) {
            (Form::Json, Some(m)) => writeln!(
                out,
                "{}",
                serde_json::json!({
                    "path": self.path, "thepia_daemon": true,
                    "proto": m.proto, "commands": m.commands,
                })
            ),
            (Form::Json, None) => writeln!(
                out,
                "{}",
                serde_json::json!({ "path": self.path, "thepia_daemon": false })
            ),
            (_, Some(m)) => writeln!(
                out,
                "{}: thepia daemon (actor protocol v{}); declares: {}",
                self.path,
                m.proto,
                m.commands.join(", ")
            ),
            (_, None) => writeln!(
                out,
                "{}: not a thepia daemon (no embedded manifest)",
                self.path
            ),
        }
    }
}

/// Does this `use` positional look like a filesystem path (so it means "run this daemon") rather than
/// a subject name? A path contains a separator or a leading `.`/`~`; a bare name (`vscode`)
/// does not. Keeps `the use ./chatd` (run) distinct from `the use +vscode` (enable).
fn looks_like_path(s: &str) -> bool {
    s.contains('/') || s.starts_with('.') || s.starts_with('~')
}

/// `the use <path>`: the **run** tier (the-side). Sniff the binary's manifest (CAP8), then ask the
/// running thepiad to spawn it as a supervised child (SUP3/SUP4) so it connects + registers. Ephemeral
/// (lives with the hub); the persistent managed-service **install** is the `cli` tier (IMPL4). Refuses
/// a binary that carries no thepia manifest (nothing to run).
fn run_daemon(path: &std::path::Path) -> Result<Box<dyn Results>, Diagnostic> {
    let manifest = match tractor::sniff::read_manifest(path) {
        Ok(Some(m)) => m,
        Ok(None) => {
            return Err(Diagnostic::error(
                "use-run-not-daemon",
                format!("{} is not a thepia daemon", path.display()),
            )
            .cause("the binary carries no embedded thepia manifest (CAP8)")
            .help("inspect it first: `the use --inspect <path>`; only a thepia daemon can be run")
            .exit(Exit::Usage));
        }
        Err(e) => {
            return Err(Diagnostic::error(
                "use-run-read",
                format!("cannot read {}", path.display()),
            )
            .cause(e.to_string())
            .help("give a filesystem path to a daemon binary")
            .exit(Exit::NotFound));
        }
    };
    // thepiad runs with its own CWD, so hand it an absolute path.
    let abs = std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .display()
        .to_string();
    let name = manifest.commands.first().cloned().unwrap_or_else(|| {
        path.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    });

    let reply = thepiad_client::request("launch", serde_json::json!({ "path": abs, "name": name }))
        .map_err(|e| {
            if matches!(
                e.kind(),
                io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
            ) {
                Diagnostic::error("use-run-no-daemon", "thepiad is not running")
                    .cause(format!("cannot reach the control socket: {e}"))
                    .help("start it: `the doctor daemon start`, then retry")
                    .exit(Exit::NotFound)
            } else {
                Diagnostic::error("use-run-io", "could not ask thepiad to run the daemon")
                    .cause(e.to_string())
            }
        })?;

    if let Some(err) = reply.get("err").and_then(|e| e.as_str()) {
        let cause = match reply.get("detail").and_then(|d| d.as_str()) {
            Some(detail) => format!("{err}: {detail}"),
            None => err.to_string(),
        };
        return Err(
            Diagnostic::error("use-run", format!("thepiad could not run `{name}`")).cause(cause),
        );
    }
    let pid = reply.get("pid").and_then(|p| p.as_u64()).unwrap_or(0);
    Ok(Box::new(RunResults {
        name,
        path: abs,
        pid,
    }))
}

/// The result of `the use <path>` (run): the provider now running as a thepiad child.
struct RunResults {
    name: String,
    path: String,
    pid: u64,
}

impl Results for RunResults {
    fn render(&self, out: &mut dyn Write, form: Form) -> io::Result<()> {
        match form {
            Form::Json => writeln!(
                out,
                "{}",
                serde_json::json!({ "ran": self.name, "path": self.path, "pid": self.pid })
            ),
            _ => writeln!(
                out,
                "running `{}` from {} (pid {}); `the {}` is now available",
                self.name, self.path, self.pid, self.name
            ),
        }
    }
}

/// A built-but-unrendered `use` result.
pub(crate) struct Built {
    report: Report,
    notes: Vec<Diagnostic>,
    exit: u8,
}

/// Run a parsed [`Action`] against the subject registry and environment, producing the report (the
/// resulting state as a table) and the stderr notes. Split out so the action -> result mapping is
/// unit-testable against a temp environment, without the real `~/.thepia` or process detection.
pub(crate) fn run_action(
    reg: &SubjectRegistry,
    env: &UseEnv,
    action: Action,
    providers: &[(String, String)],
    _h: Human,
) -> Result<Built, Diagnostic> {
    match action {
        Action::List => Ok(Built {
            report: Report::new().table("subjects", catalog_table(reg, env, None, providers)),
            notes: Vec::new(),
            exit: 0,
        }),
        Action::Enable(id) => {
            let subject = lookup(reg, &id)?;
            let outcome = subject.activate(env)?;
            Ok(Built {
                report: Report::new()
                    .table("subjects", catalog_table(reg, env, Some(subject.id()), &[])),
                notes: outcome.notes,
                exit: 0,
            })
        }
        Action::Disable(id) => {
            let subject = lookup(reg, &id)?;
            let outcome = subject.deactivate(env)?;
            Ok(Built {
                report: Report::new()
                    .table("subjects", catalog_table(reg, env, Some(subject.id()), &[])),
                notes: outcome.notes,
                exit: 0,
            })
        }
    }
}

/// Resolve a subject id, or a `NotFound` diagnostic that lists the valid ones.
fn lookup<'a>(reg: &'a SubjectRegistry, id: &str) -> Result<&'a dyn Subject, Diagnostic> {
    reg.get(id).ok_or_else(|| {
        Diagnostic::error("unknown-subject", format!("no use subject named `{id}`"))
            .cause("not a registered use subject")
            .help(format!("valid subjects: {}", reg.ids().join(", ")))
            .exit(Exit::NotFound)
    })
}

/// The one `the use` catalog table: every enable/disable-able thing and its state, across kinds
/// (`extension` / `plugin` from the compile-time subject registry, `provider` daemons from thepiad's
/// runtime register). Columns: SUBJECT · KIND · ENABLED · STATE · SUMMARY, where STATE is the
/// kind-appropriate liveness (an extension: installed/not-installed; a provider: running/stopped).
/// `only` limits the static subjects to one (the action view, after `+`/`-`); `providers` are the
/// daemon rows (empty for the action view and when the hub is down).
fn catalog_table(
    reg: &SubjectRegistry,
    env: &UseEnv,
    only: Option<&str>,
    providers: &[(String, String)],
) -> Table {
    let enabled = env.enabled_subjects();
    let mut t = Table::new(vec![
        Column::new("subject", "SUBJECT"),
        Column::new("kind", "KIND"),
        Column::new("enabled", "ENABLED"),
        Column::new("state", "STATE"),
        Column::new("summary", "SUMMARY").max_width(56),
    ]);
    for s in reg.iter() {
        if let Some(id) = only
            && s.id() != id
        {
            continue;
        }
        let state = if s.probe(env).installed {
            Cell::toned(Tone::Ok, "installed")
        } else {
            Cell::toned(Tone::Dim, "not installed")
        };
        let on = enabled.iter().any(|e| e == s.id());
        t.push(vec![
            Cell::from(s.id()),
            Cell::from(s.kind()),
            yes_no(on),
            state,
            Cell::from(s.summary()),
        ]);
    }
    // Provider daemons configured via `the use <path>` (thepiad's runtime register): always enabled
    // (they are configured), state is the reconciled running/stopped from thepiad.
    for (name, state) in providers {
        let running = state == "running";
        t.push(vec![
            Cell::from(name.clone()),
            Cell::from("provider"),
            yes_no(true),
            if running {
                Cell::toned(Tone::Ok, "running")
            } else {
                Cell::toned(Tone::Dim, state.clone())
            },
            Cell::from(""),
        ]);
    }
    t
}

/// The provider daemons thepiad has configured (via `the use <path>`), as `(name, state)`, from the
/// `daemons` op. Live detection; an unreachable hub yields an empty list (providers simply absent,
/// never an error that blocks the catalog). Kept out of [`run_action`] so that stays deterministic.
fn provider_rows() -> Vec<(String, String)> {
    match thepiad_client::request("daemons", serde_json::json!({})) {
        Ok(reply) => parse_daemons(&reply),
        Err(_) => Vec::new(),
    }
}

/// Pure: parse the `daemons` op reply `{"daemons":[{"name","state",...}]}` into `(name, state)` pairs.
fn parse_daemons(reply: &serde_json::Value) -> Vec<(String, String)> {
    reply
        .get("daemons")
        .and_then(|d| d.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|d| {
                    let name = d.get("name").and_then(|n| n.as_str())?;
                    let state = d.get("state").and_then(|s| s.as_str()).unwrap_or("stopped");
                    Some((name.to_string(), state.to_string()))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn yes_no(b: bool) -> Cell {
    if b {
        Cell::toned(Tone::Ok, "yes")
    } else {
        Cell::toned(Tone::Dim, "no")
    }
}

/// The `use` command result: the state table (stdout) and the action notes (stderr).
pub struct UseResults {
    report: Report,
    notes: Vec<Diagnostic>,
    exit: u8,
    h: Human,
    err_term: Term,
}

impl Results for UseResults {
    fn render(&self, out: &mut dyn Write, form: Form) -> io::Result<()> {
        out.write_all(self.report.render(form.format(), self.h).as_bytes())
    }

    fn render_diagnostics(&self, err: &mut dyn Write, format: Format) -> io::Result<()> {
        for d in &self.notes {
            err.write_all(d.render(format, self.err_term).as_bytes())?;
        }
        Ok(())
    }

    fn diagnostics(&self) -> &[Diagnostic] {
        &self.notes
    }

    fn exit_code(&self) -> u8 {
        self.exit
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn plain_human() -> Human {
        Human {
            term: Term {
                color: false,
                tty: false,
            },
            header: true,
        }
    }

    fn render_plain(r: &dyn Results) -> String {
        let mut buf = Vec::new();
        r.render(&mut buf, Form::Plain).unwrap();
        String::from_utf8(buf).unwrap()
    }

    #[test]
    fn inspect_reports_not_a_thepia_daemon_for_a_plain_binary() {
        // The test binary itself carries no thepia manifest section.
        let exe = std::env::current_exe().unwrap();
        let out = inspect(&exe).expect("inspect ok");
        assert!(
            render_plain(out.as_ref()).contains("not a thepia daemon"),
            "a binary with no manifest reads as not-a-thepia-daemon"
        );
    }

    #[test]
    fn path_shaped_positionals_are_run_not_subjects() {
        assert!(looks_like_path("./chatd"));
        assert!(looks_like_path("target/debug/chatd"));
        assert!(looks_like_path("/abs/chatd"));
        assert!(looks_like_path("~/chatd"));
        assert!(!looks_like_path("vscode"));
        assert!(!looks_like_path("chatd"));
    }

    #[test]
    fn inspect_of_a_missing_path_is_a_diagnostic() {
        let err = inspect(std::path::Path::new("/no/such/binary"))
            .err()
            .expect("missing path is an error");
        let plain = Term {
            color: false,
            tty: false,
        };
        assert!(err.render(Format::Human, plain).contains("use-inspect"));
    }

    fn temp_home(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("the-use-cmd-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn descriptors_match_the_clap_tree() {
        let root = Use.augment(Command::new("the"));
        let use_cmd = root
            .get_subcommands()
            .find(|c| c.get_name() == "use")
            .expect("use subcommand folded onto the root");

        let mut real = vec!["use".to_string()];
        for sub in use_cmd.get_subcommands().filter(|c| !c.is_hide_set()) {
            if sub.get_name() == "help" {
                continue;
            }
            real.push(format!("use {}", sub.get_name()));
        }
        real.sort();

        let mut declared: Vec<String> = DESCRIPTORS.iter().map(|d| d.path.to_string()).collect();
        declared.sort();

        assert_eq!(declared, real, "use descriptors must match the clap tree");
    }

    #[test]
    fn descriptor_summaries_follow_the_style_guide() {
        for d in DESCRIPTORS {
            assert!(d.summary.len() <= 60, "`{}` summary too long", d.path);
            assert!(!d.summary.ends_with('.'), "`{}` trailing period", d.path);
            assert_eq!(
                d.summary,
                d.summary.to_lowercase(),
                "`{}` lowercase",
                d.path
            );
            assert_eq!(d.group, "use");
        }
    }

    #[test]
    fn list_renders_the_registered_subjects() {
        let home = temp_home("list");
        let env = UseEnv::at(&home);
        let reg = SubjectRegistry::with_builtins();
        // A couple of provider rows stand in for thepiad's register (no live hub in a unit test).
        let providers = vec![
            ("chat".to_string(), "running".to_string()),
            ("weather".to_string(), "stopped".to_string()),
        ];
        let built = run_action(&reg, &env, Action::List, &providers, plain_human()).unwrap();
        let mut buf = Vec::new();
        UseResults {
            report: built.report,
            notes: built.notes,
            exit: built.exit,
            h: plain_human(),
            err_term: Term {
                color: false,
                tty: false,
            },
        }
        .render(&mut buf, Form::Plain)
        .unwrap();
        let text = String::from_utf8(buf).unwrap();
        // One table carrying every kind: the extension subject and the provider daemons.
        assert!(text.contains("SUBJECT"), "has the catalog header: {text}");
        assert!(text.contains("KIND"), "has the KIND column: {text}");
        assert!(text.contains("STATE"), "has the STATE column: {text}");
        assert!(
            text.contains("vscode"),
            "lists the extension subject: {text}"
        );
        assert!(
            text.contains("extension"),
            "vscode is kind extension: {text}"
        );
        assert!(text.contains("chat"), "lists the provider: {text}");
        assert!(text.contains("running"), "chat state running: {text}");
        assert!(
            text.contains("weather"),
            "lists the stopped provider: {text}"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn parse_daemons_reads_name_and_state_pairs() {
        let reply = serde_json::json!({
            "daemons": [
                { "name": "chat", "kind": "provider", "state": "running", "pid": 5 },
                { "name": "weather", "state": "stopped" },
                { "kind": "provider" },          // no name -> skipped
            ]
        });
        assert_eq!(
            parse_daemons(&reply),
            vec![
                ("chat".to_string(), "running".to_string()),
                ("weather".to_string(), "stopped".to_string()),
            ]
        );
        assert!(parse_daemons(&serde_json::json!({})).is_empty());
    }

    #[test]
    fn enable_then_list_reflects_enabled_state() {
        let home = temp_home("enable");
        // Sibling fake thepiad so activate can install without a real build.
        let dist = home.join("dist");
        std::fs::create_dir_all(&dist).unwrap();
        std::fs::write(dist.join("thepiad"), b"#!/bin/sh\n").unwrap();
        let env = UseEnv::at(&home).with_exe(dist.join("thepia"));
        let reg = SubjectRegistry::with_builtins();

        let built = run_action(
            &reg,
            &env,
            Action::Enable("vscode".to_string()),
            &[],
            plain_human(),
        )
        .unwrap();
        assert_eq!(built.exit, 0);
        assert!(!built.notes.is_empty(), "activate produced notes");
        assert_eq!(env.enabled_subjects(), vec!["vscode".to_string()]);

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn unknown_subject_is_a_not_found_diagnostic() {
        let home = temp_home("unknown");
        let env = UseEnv::at(&home);
        let reg = SubjectRegistry::with_builtins();
        let err = run_action(
            &reg,
            &env,
            Action::Enable("nope".to_string()),
            &[],
            plain_human(),
        )
        .err()
        .expect("unknown subject is an error");
        assert_eq!(err.code, "unknown-subject");
        assert_eq!(err.exit, Exit::NotFound);
        assert!(err.help.unwrap().contains("vscode"));
        let _ = std::fs::remove_dir_all(&home);
    }
}
