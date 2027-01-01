//! `the doctor` — diagnose thepia (SPEC-0007 DOC1-4).
//!
//! Bare `the doctor` prints a **health snapshot**: the CLI version, and the `thepiad` daemon's state,
//! version, build-id (+ a **stale** flag when the on-disk binary differs, the ensure-fresh signal), pid,
//! and uptime. The **silent** (hidden, dev/maintenance-only) `the doctor daemon {status|start|stop|restart}`
//! verbs manage the daemon over its control socket (graceful shutdown, never a hard kill). A routable
//! `command::Target`.

pub mod daemon;

use std::io::{self, Write};

use clap::Command as ClapCommand;
use command::check::{Check, CheckState, Fix};
use command::diag::Diagnostic;
use command::output::Format;
use command::style::Term;
use command::table::{Cell, Column, Human, Report, Table};
use command::{CommandDescriptor, Ctx, Form, Invocation, Results, Target, Tier};

/// `doctor` aggregates its base checks with **extra** checks contributed by the host (ADR-0011,
/// SPEC-0007 DOC9): e.g. the enabled `use` subjects' health. The provider is a plain `fn` (runtime-free,
/// re-run at execute time so it reflects current state); the binary wires it in `surface`/`lib.rs`, so
/// there is no `the-doctor` -> `the-use` dependency, only the shared `command::check::Check`.
pub struct Doctor {
    extra: fn() -> Vec<Check>,
}

/// No host-contributed checks (bare base-checks doctor).
fn no_extra_checks() -> Vec<Check> {
    Vec::new()
}

impl Default for Doctor {
    fn default() -> Self {
        Self {
            extra: no_extra_checks,
        }
    }
}

impl Doctor {
    /// A doctor whose report layers `extra()`'s checks onto the base checks (one DOC8 schema).
    pub fn new(extra: fn() -> Vec<Check>) -> Self {
        Self { extra }
    }

    /// The full check set: base checks plus the host-contributed `extra()`, judged by the one schema.
    fn all_checks(&self) -> Vec<Check> {
        let mut checks = base_checks();
        checks.extend((self.extra)());
        checks
    }
}

// Only `doctor` is declared: the `daemon` subcommand is hidden (SPEC-0007 DOC2), so it is excluded from
// both the clap-tree drift walk and the descriptor table.
const DESCRIPTORS: &[CommandDescriptor] = &[CommandDescriptor {
    path: "doctor",
    group: "doctor",
    tier: Tier::Aux,
    summary: "diagnose thepia: versions and daemon health",
}];

impl Target for Doctor {
    fn id(&self) -> &'static str {
        "doctor"
    }

    fn descriptors(&self) -> &'static [CommandDescriptor] {
        DESCRIPTORS
    }

    fn augment(&self, root: ClapCommand) -> ClapCommand {
        root.subcommand(
            ClapCommand::new("doctor")
                .about("Diagnose thepia: versions and daemon health.")
                .subcommand(
                    // Silent dev/maintenance lifecycle verbs (SPEC-0007 DOC2); hidden from help.
                    ClapCommand::new("daemon")
                        .hide(true)
                        .subcommand_required(true)
                        .arg_required_else_help(true)
                        .subcommand(ClapCommand::new("status").about("Show thepiad status."))
                        .subcommand(
                            ClapCommand::new("start").about("Start thepiad if not running."),
                        )
                        .subcommand(ClapCommand::new("stop").about("Stop thepiad gracefully."))
                        .subcommand(ClapCommand::new("restart").about("Restart thepiad.")),
                ),
        )
    }

    fn execute(&self, inv: &Invocation, ctx: &Ctx) -> Result<Box<dyn Results>, Diagnostic> {
        let h = Human {
            term: Term {
                color: matches!(ctx.form(), Form::Ansi),
                tty: ctx.stdout().tty,
            },
            header: !ctx.no_header(),
        };
        let err_term = Term {
            color: ctx.stderr().color,
            tty: ctx.stderr().tty,
        };

        // Run a lifecycle verb if one was routed; a bare `doctor` (or `doctor daemon status`) is a
        // read-only snapshot. The result on stdout is always the current snapshot (report the truth);
        // the verb's outcome is an operational note on stderr.
        let mut notes = Vec::new();
        let mut failed = false;
        if let Some(("daemon", dm)) = inv.matches.subcommand() {
            let outcome = match dm.subcommand() {
                Some(("start", _)) => Some(daemon::start()),
                Some(("stop", _)) => Some(daemon::stop()),
                Some(("restart", _)) => Some(daemon::restart()),
                _ => None, // status / none: snapshot only
            };
            if let Some(o) = outcome {
                match o {
                    daemon::Outcome::Noted(m) => notes.push(Diagnostic::note("doctor-daemon", m)),
                    daemon::Outcome::Failed(m) => {
                        failed = true;
                        notes.push(Diagnostic::warning("doctor-daemon", m));
                    }
                }
            }
        }

        let report = Report::new().table("doctor", checks_to_table(&self.all_checks()));
        Ok(Box::new(DoctorResults {
            report,
            notes,
            exit: u8::from(failed),
            h,
            err_term,
        }))
    }
}

/// The doctor's in-process **base checks** (SPEC-0007 `DOC8` / SPEC-0009 `CAP12`): the CLI itself, the local
/// `thepiad`'s reachability, and the installed-CLI staleness (`DOC7`), produced as standardized [`Check`]s.
/// These **layer-on** with the `CheckReport`s aggregated from registered daemons (the aggregation
/// increment), so the whole doctor report is one schema judged by one common logic.
fn base_checks() -> Vec<Check> {
    let mut checks = vec![
        Check::new("cli", "thepia (CLI)", CheckState::Ok, "the")
            .version(env!("CARGO_PKG_VERSION"))
            .detail("command line"),
    ];

    match daemon::status() {
        Some(s) => {
            let short: String = s.build_id.chars().take(8).collect();
            let stale = if s.is_stale() {
                " (stale: on-disk differs, restart due)"
            } else {
                ""
            };
            checks.push(
                Check::new("thepiad", "thepiad", CheckState::Ok, "the")
                    .version(s.version)
                    .detail(format!(
                        "{} build {short}{stale}; pid {}; up {}s",
                        s.channel, s.pid, s.uptime_secs
                    )),
            );
        }
        None => {
            // A stopped hub is a Warn, not a Fail: it autostarts on demand (CFG6), so it is not a
            // problem, only a note that nothing is resident yet.
            let where_ = daemon::resolve_thepiad()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "not installed".into());
            checks.push(
                Check::new("thepiad", "thepiad", CheckState::Warn, "the")
                    .detail(format!("not running ({where_})"))
                    .fix(Fix::action(
                        "thepiad autostarts when a command needs it; start it now to keep it resident",
                        "the doctor daemon start",
                    )),
            );
        }
    }

    // SPEC-0007 DOC7: flag a stale / version-skewed install in ~/.thepia/bin (the class behind the
    // stale-re-exec LSP crash). Absent when nothing is installed (nothing to report).
    if let Some((state, version, detail)) = installed_cli_status() {
        checks.push(install_check_from(&state, version, detail));
    }
    checks
}

/// Map the `installed_cli_status` verdict (`DOC7`) to a [`Check`]: `"stale"` is a `Fail` with a reinstall
/// fix (tier-2 action); anything else is `Ok`. Pure (unit-tested) so the staleness judgment is checkable
/// without a filesystem probe.
fn install_check_from(state: &str, version: String, detail: String) -> Check {
    let cs = if state == "ok" {
        CheckState::Ok
    } else {
        CheckState::Fail
    };
    let check = Check::new("cli-install", "cli install", cs, "the")
        .version(version)
        .detail(detail);
    if cs == CheckState::Fail {
        check.fix(Fix::action("reinstall the CLI", "the use +vscode"))
    } else {
        check
    }
}

/// The human label for a check's judged state in the STATE column (`DOC8`): the verdict is uniform across
/// base and daemon-contributed checks, so STATE is always `ok` / `warn` / `fail` and the specifics live in
/// DETAIL.
fn state_label(state: CheckState) -> &'static str {
    match state {
        CheckState::Ok => "ok",
        CheckState::Warn => "warn",
        CheckState::Fail => "fail",
    }
}

/// Render an inventory of [`Check`]s to the doctor table (`DOC8`): WHAT / STATE / VERSION / DETAIL, with
/// STATE the judged [`CheckState`]. One renderer for base + aggregated daemon checks.
fn checks_to_table(checks: &[Check]) -> Table {
    let mut t = Table::new(vec![
        Column::new("what", "WHAT"),
        Column::new("state", "STATE"),
        Column::new("version", "VERSION"),
        Column::new("detail", "DETAIL").max_width(52),
    ]);
    for c in checks {
        t.push(vec![
            Cell::from(c.title.clone()),
            Cell::from(state_label(c.state)),
            Cell::from(c.version.clone().unwrap_or_else(|| "-".into())),
            Cell::from(c.detail.clone().unwrap_or_default()),
        ]);
    }
    t
}

/// The installed `the`-family CLI in `~/.thepia/bin`, checked for staleness vs the current build
/// (SPEC-0007 DOC7). Returns `(state, version, detail)` for a doctor row, or `None` when nothing is
/// installed there. The canonical **re-exec target `thepia`** is what `the proxy lsp` ultimately runs,
/// so its freshness is what matters; a bare symlink target (the INS4-violation trap that points into a
/// stale `.app`) is called out specifically.
fn installed_cli_status() -> Option<(String, String, String)> {
    let home = std::env::var_os("HOME")?;
    let bin = std::path::PathBuf::from(home).join(".thepia").join("bin");
    let thepia = bin.join("thepia");
    let the = bin.join("the");
    if !thepia.exists() && !the.exists() {
        return None;
    }
    let is_symlink = std::fs::symlink_metadata(&thepia)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);
    let installed = daemon::binary_version(&thepia).or_else(|| daemon::binary_version(&the));
    let (state, detail) =
        classify_install(installed.as_deref(), env!("CARGO_PKG_VERSION"), is_symlink);
    Some((
        state.to_string(),
        installed.unwrap_or_else(|| "?".into()),
        detail,
    ))
}

/// Pure staleness verdict for the installed CLI (unit-tested). `installed` is the re-exec target's
/// reported version, `current` the running build, `symlink` whether the re-exec target is a bare
/// symlink (the stale-`.app` trap). Stale when the target is a symlink, or older than current, or
/// unreadable; the fix is always a reinstall.
fn classify_install(
    installed: Option<&str>,
    current: &str,
    symlink: bool,
) -> (&'static str, String) {
    if symlink {
        return (
            "stale",
            "re-exec target `thepia` is a symlink (likely a stale .app); reinstall: `the use +vscode`"
                .into(),
        );
    }
    // Compare the numeric core only: a channel suffix (`0.6.0-dev` vs `0.6.0`) is the same code version,
    // not stale.
    let core = |s: &str| s.split('-').next().unwrap_or(s).to_string();
    match installed {
        Some(v) if core(v) == core(current) => {
            ("ok", format!("~/.thepia/bin (matches current {current})"))
        }
        Some(v) => (
            "stale",
            format!("installed {v}, current is {current}; reinstall: `the use +vscode`"),
        ),
        None => (
            "stale",
            "installed binary did not report a version; reinstall: `the use +vscode`".into(),
        ),
    }
}

/// A built-but-unrendered `doctor` result (mirrors `the-use`'s `UseResults`).
pub struct DoctorResults {
    report: Report,
    notes: Vec<Diagnostic>,
    exit: u8,
    h: Human,
    err_term: Term,
}

impl Results for DoctorResults {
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

    #[test]
    fn extra_checks_layer_onto_the_base_checks() {
        fn one_extra() -> Vec<Check> {
            vec![Check::new("subject-x", "Subject X", CheckState::Ok, "test")]
        }
        let all = Doctor::new(one_extra).all_checks();
        assert!(all.iter().any(|c| c.id == "cli"), "base checks present");
        assert!(
            all.iter().any(|c| c.id == "subject-x"),
            "host check layered in"
        );
        // The default doctor contributes no extra checks.
        assert!(
            !Doctor::default()
                .all_checks()
                .iter()
                .any(|c| c.id == "subject-x"),
            "default has no host checks"
        );
    }

    #[test]
    fn classify_install_flags_symlink_stale_and_skew() {
        // DOC7: a bare symlink re-exec target is the stale-.app trap (the incident).
        assert_eq!(classify_install(Some("0.6.0"), "0.6.0", true).0, "stale");
        // An older installed version is stale and names the reinstall.
        let (st, detail) = classify_install(Some("0.2.0"), "0.6.0", false);
        assert_eq!(st, "stale");
        assert!(
            detail.contains("the use +vscode"),
            "names the fix: {detail}"
        );
        // A channel suffix is the same code version, not stale.
        assert_eq!(classify_install(Some("0.6.0-dev"), "0.6.0", false).0, "ok");
        assert_eq!(classify_install(Some("0.6.0"), "0.6.0", false).0, "ok");
        // Unreadable version is treated as stale (conservative) with a fix.
        assert_eq!(classify_install(None, "0.6.0", false).0, "stale");
    }

    #[test]
    fn descriptors_match_the_clap_tree() {
        // `daemon` is hidden, so the real visible tree under `doctor` is just `doctor` itself.
        let root = Doctor::default().augment(ClapCommand::new("the"));
        let doctor = root
            .get_subcommands()
            .find(|c| c.get_name() == "doctor")
            .expect("doctor folded onto the root");
        let mut real = vec!["doctor".to_string()];
        for sub in doctor.get_subcommands().filter(|c| !c.is_hide_set()) {
            if sub.get_name() == "help" {
                continue;
            }
            real.push(format!("doctor {}", sub.get_name()));
        }
        real.sort();
        let mut declared: Vec<String> = DESCRIPTORS.iter().map(|d| d.path.to_string()).collect();
        declared.sort();
        assert_eq!(
            declared, real,
            "doctor descriptors must match the clap tree"
        );
    }

    #[test]
    fn daemon_verbs_parse_under_the_hidden_subcommand() {
        let root = || {
            Doctor::default().augment(
                ClapCommand::new("the")
                    .subcommand_required(true)
                    .arg_required_else_help(true),
            )
        };
        for verb in ["status", "start", "stop", "restart"] {
            let m = root()
                .try_get_matches_from(["the", "doctor", "daemon", verb])
                .unwrap_or_else(|e| panic!("`the doctor daemon {verb}` must parse: {e}"));
            let (_, dc) = m.subcommand().unwrap();
            let (dm_name, dm) = dc.subcommand().unwrap();
            assert_eq!(dm_name, "daemon");
            assert_eq!(dm.subcommand().unwrap().0, verb);
        }
        // Bare `the doctor` (snapshot) parses too.
        assert!(root().try_get_matches_from(["the", "doctor"]).is_ok());
    }

    #[test]
    fn base_checks_report_the_cli_and_a_thepiad_row() {
        // Env-independent: the CLI check (with its version) and a thepiad check are always present,
        // whether or not a daemon happens to be running on the test host.
        let checks = base_checks();
        assert!(
            checks
                .iter()
                .any(|c| c.id == "cli" && c.state == CheckState::Ok)
        );
        assert!(checks.iter().any(|c| c.id == "thepiad"));
        // Rendered as the judged-state table (DOC8): WHAT/STATE/VERSION/DETAIL.
        let rendered = Report::new()
            .table("doctor", checks_to_table(&checks))
            .render(
                Format::Human,
                Human {
                    term: Term {
                        color: false,
                        tty: false,
                    },
                    header: true,
                },
            );
        assert!(rendered.contains("thepia (CLI)"));
        assert!(rendered.contains(env!("CARGO_PKG_VERSION")));
        assert!(rendered.contains("thepiad"));
    }

    #[test]
    fn install_check_maps_stale_to_fail_with_a_reinstall_fix() {
        // DOC7/DOC8: a stale install is a Fail carrying a tier-2 action fix.
        let stale = install_check_from(
            "stale",
            "0.2.0".into(),
            "installed 0.2.0, current is 0.6.0".into(),
        );
        assert_eq!(stale.state, CheckState::Fail);
        let fix = stale.fix.expect("stale check carries a fix");
        assert_eq!(fix.command.as_deref(), Some("the use +vscode"));
        // An ok install is Ok with no fix.
        let ok = install_check_from("ok", "0.6.0".into(), "matches current".into());
        assert_eq!(ok.state, CheckState::Ok);
        assert!(ok.fix.is_none());
    }

    #[test]
    fn checks_to_table_shows_the_judged_state_uniformly() {
        let checks = vec![
            Check::new("a", "alpha", CheckState::Ok, "the"),
            Check::new("b", "beta", CheckState::Warn, "the").detail("heads up"),
            Check::new("c", "gamma", CheckState::Fail, "the"),
        ];
        let rendered = Report::new()
            .table("doctor", checks_to_table(&checks))
            .render(
                Format::Human,
                Human {
                    term: Term {
                        color: false,
                        tty: false,
                    },
                    header: true,
                },
            );
        // STATE column is the judged verdict (ok/warn/fail), uniform across rows.
        assert!(rendered.contains("ok"));
        assert!(rendered.contains("warn"));
        assert!(rendered.contains("fail"));
        assert!(rendered.contains("heads up"));
    }
}
