//! `the doctor` — diagnose thepia (SPEC-0007 DOC1-4).
//!
//! Bare `the doctor` prints a **health snapshot**: the CLI version, and the `thepiad` daemon's state,
//! version, build-id (+ a **stale** flag when the on-disk binary differs, the ensure-fresh signal), pid,
//! and uptime. The **silent** (hidden, dev/maintenance-only) `the doctor daemon {status|start|stop|restart}`
//! verbs manage the daemon over its control socket (graceful shutdown, never a hard kill). A routable
//! `the_output::command::Target`.

pub mod daemon;

use std::io::{self, Write};

use clap::Command as ClapCommand;
use the_output::command::{CommandDescriptor, Ctx, Form, Invocation, Results, Target, Tier};
use the_output::diag::Diagnostic;
use the_output::output::Format;
use the_output::style::Term;
use the_output::table::{Cell, Column, Human, Report, Table};

pub struct Doctor;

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

        let report = Report::new().table("doctor", snapshot_table());
        Ok(Box::new(DoctorResults {
            report,
            notes,
            exit: u8::from(failed),
            h,
            err_term,
        }))
    }
}

/// The snapshot table: the CLI, then the daemon's live state (SPEC-0007 DOC1).
fn snapshot_table() -> Table {
    let mut t = Table::new(vec![
        Column::new("what", "WHAT"),
        Column::new("state", "STATE"),
        Column::new("version", "VERSION"),
        Column::new("detail", "DETAIL").max_width(52),
    ]);
    t.push(vec![
        Cell::from("thepia (CLI)"),
        Cell::from("ok"),
        Cell::from(env!("CARGO_PKG_VERSION")),
        Cell::from("command line"),
    ]);
    match daemon::status() {
        Some(s) => {
            let short: String = s.build_id.chars().take(8).collect();
            let stale = if s.is_stale() {
                " (stale: on-disk differs, restart due)"
            } else {
                ""
            };
            t.push(vec![
                Cell::from("thepiad"),
                Cell::from("running"),
                Cell::from(s.version),
                Cell::from(format!(
                    "{} build {short}{stale}; pid {}; up {}s",
                    s.channel, s.pid, s.uptime_secs
                )),
            ]);
        }
        None => {
            let where_ = daemon::resolve_thepiad()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "not installed".into());
            t.push(vec![
                Cell::from("thepiad"),
                Cell::from("stopped"),
                Cell::from("-"),
                Cell::from(format!("not running ({where_})")),
            ]);
        }
    }
    t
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
    fn descriptors_match_the_clap_tree() {
        // `daemon` is hidden, so the real visible tree under `doctor` is just `doctor` itself.
        let root = Doctor.augment(ClapCommand::new("the"));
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
            Doctor.augment(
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
    fn snapshot_table_reports_the_cli_and_a_thepiad_row() {
        // Env-independent: the CLI row (with its version) and a thepiad row are always present,
        // whether or not a daemon happens to be running on the test host.
        let rendered = Report::new().table("doctor", snapshot_table()).render(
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
}
