//! `the config` — view and change thepia configuration (SPEC-0009 `CFG4`). A thin client of
//! [`thepiad_client::config`]: reads (`get`/`list`) prefer the daemon but fall back to a direct file
//! read when it is down; writes (`set`/`unset`) go through thepiad so they are **atomic**, and a
//! down daemon is a clean call-to-action, never a silent direct write.
//!
//! Channel discipline (R1): a read's result is stdout; a mutation has **no** stdout, only a stderr
//! note. `--format json` serializes the read result.

use std::io::{self, Write};

use clap::{Arg, Command as ClapCommand};
use serde_json::json;
use the_output::command::{CommandDescriptor, Ctx, Form, Invocation, Results, Target, Tier};
use the_output::diag::{Diagnostic, Exit};

pub struct Config;

const DESCRIPTORS: &[CommandDescriptor] = &[
    CommandDescriptor {
        path: "config get",
        group: "config",
        tier: Tier::Core,
        summary: "show a configuration value",
    },
    CommandDescriptor {
        path: "config list",
        group: "config",
        tier: Tier::Core,
        summary: "list configuration values",
    },
    CommandDescriptor {
        path: "config set",
        group: "config",
        tier: Tier::Core,
        summary: "set a configuration value through thepiad",
    },
    CommandDescriptor {
        path: "config unset",
        group: "config",
        tier: Tier::Core,
        summary: "remove a configuration value through thepiad",
    },
];

impl Target for Config {
    fn id(&self) -> &'static str {
        "config"
    }

    fn descriptors(&self) -> &'static [CommandDescriptor] {
        DESCRIPTORS
    }

    fn augment(&self, root: ClapCommand) -> ClapCommand {
        root.subcommand(
            ClapCommand::new("config")
                .about("View and change thepia configuration.")
                .subcommand_required(true)
                .arg_required_else_help(true)
                .subcommand(
                    ClapCommand::new("get")
                        .about("Show a configuration value.")
                        .arg(
                            Arg::new("key")
                                .required(true)
                                .help("Dotted key, e.g. `track`."),
                        ),
                )
                .subcommand(
                    ClapCommand::new("set")
                        .about("Set a configuration value (through thepiad, atomic).")
                        .arg(
                            Arg::new("key")
                                .required(true)
                                .help("Dotted key, e.g. `track`."),
                        )
                        .arg(Arg::new("value").required(true).help("The value to store.")),
                )
                .subcommand(ClapCommand::new("list").about("List configuration values."))
                .subcommand(
                    ClapCommand::new("unset")
                        .about("Remove a configuration value (through thepiad).")
                        .arg(Arg::new("key").required(true).help("Dotted key to remove.")),
                ),
        )
    }

    fn execute(&self, inv: &Invocation, _ctx: &Ctx) -> Result<Box<dyn Results>, Diagnostic> {
        match inv.matches.subcommand() {
            Some(("get", m)) => {
                let key = m.get_one::<String>("key").expect("required");
                match thepiad_client::config::get(key) {
                    Ok(Some(v)) => Ok(Box::new(ConfigResults::Value(v))),
                    Ok(None) => Err(Diagnostic::error(
                        "config-not-set",
                        format!("`{key}` is not set"),
                    )
                    .exit(Exit::NotFound)),
                    Err(e) => Err(read_error(e)),
                }
            }
            Some(("list", _)) => match thepiad_client::config::list() {
                Ok(entries) => Ok(Box::new(ConfigResults::List(entries))),
                Err(e) => Err(read_error(e)),
            },
            Some(("set", m)) => {
                let key = m.get_one::<String>("key").expect("required");
                let value = m.get_one::<String>("value").expect("required");
                match thepiad_client::config::set(key, value) {
                    Ok(()) => Ok(Box::new(ConfigResults::note(format!(
                        "set {key} = {value}"
                    )))),
                    Err(e) => Err(write_error(e)),
                }
            }
            Some(("unset", m)) => {
                let key = m.get_one::<String>("key").expect("required");
                match thepiad_client::config::unset(key) {
                    Ok(true) => Ok(Box::new(ConfigResults::note(format!("removed {key}")))),
                    Ok(false) => Ok(Box::new(ConfigResults::note(format!(
                        "`{key}` was not set"
                    )))),
                    Err(e) => Err(write_error(e)),
                }
            }
            // `subcommand_required` makes clap reject a bare `config` before here.
            _ => unreachable!("config requires a subcommand"),
        }
    }
}

/// A down daemon on a **write** is a clean call-to-action (writes must go through thepiad for
/// atomicity, CFG4); any other error renders plainly.
fn write_error(e: io::Error) -> Diagnostic {
    if matches!(
        e.kind(),
        io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
    ) {
        Diagnostic::error("config-no-daemon", "thepiad is not running")
            .cause("config writes go through thepiad so they are atomic (SPEC-0009 CFG4)")
            .help("start it: `the doctor daemon start`")
            .exit(Exit::NotFound)
    } else {
        Diagnostic::error("config-error", "could not update configuration").cause(e.to_string())
    }
}

/// A read error (the daemon returned an `err` frame; a down daemon already fell back to the file).
fn read_error(e: io::Error) -> Diagnostic {
    Diagnostic::error("config-error", "could not read configuration").cause(e.to_string())
}

/// The config command's result. A read carries stdout data; a mutation carries only a stderr note.
enum ConfigResults {
    Value(String),
    List(Vec<(String, String)>),
    Mutation(Vec<Diagnostic>),
}

impl ConfigResults {
    fn note(msg: String) -> Self {
        ConfigResults::Mutation(vec![Diagnostic::note("config", msg)])
    }
}

impl Results for ConfigResults {
    fn render(&self, out: &mut dyn Write, form: Form) -> io::Result<()> {
        match self {
            ConfigResults::Value(v) => match form {
                Form::Json => writeln!(out, "{}", json!({ "value": v })),
                Form::Plain | Form::Ansi => writeln!(out, "{v}"),
            },
            ConfigResults::List(entries) => match form {
                Form::Json => {
                    let arr: Vec<_> = entries
                        .iter()
                        .map(|(k, v)| json!({ "key": k, "value": v }))
                        .collect();
                    writeln!(out, "{}", json!(arr))
                }
                Form::Plain | Form::Ansi => {
                    for (k, v) in entries {
                        writeln!(out, "{k} = {v}")?;
                    }
                    Ok(())
                }
            },
            // A mutation has no stdout result (R1); its note is a stderr diagnostic.
            ConfigResults::Mutation(_) => Ok(()),
        }
    }

    fn diagnostics(&self) -> &[Diagnostic] {
        match self {
            ConfigResults::Mutation(ds) => ds,
            _ => &[],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_grammar_folds_onto_a_root() {
        Config
            .augment(
                ClapCommand::new("the")
                    .subcommand_required(true)
                    .arg_required_else_help(true),
            )
            .debug_assert();
    }

    #[test]
    fn descriptors_match_the_clap_tree() {
        let root = Config.augment(ClapCommand::new("the"));
        let config = root
            .get_subcommands()
            .find(|c| c.get_name() == "config")
            .expect("config folded onto the root");
        let mut real: Vec<String> = config
            .get_subcommands()
            .filter(|c| c.get_name() != "help")
            .map(|c| format!("config {}", c.get_name()))
            .collect();
        real.sort();
        let mut declared: Vec<String> = DESCRIPTORS.iter().map(|d| d.path.to_string()).collect();
        declared.sort();
        assert_eq!(
            declared, real,
            "config descriptors must match the clap tree"
        );
    }

    #[test]
    fn summaries_follow_the_style_guide() {
        for d in DESCRIPTORS {
            assert!(d.summary.len() <= 60, "`{}` summary too long", d.path);
            assert!(!d.summary.ends_with('.'), "`{}` trailing period", d.path);
            assert_eq!(
                d.summary,
                d.summary.to_lowercase(),
                "`{}` lowercase",
                d.path
            );
            assert_eq!(d.group, "config");
        }
    }
}
