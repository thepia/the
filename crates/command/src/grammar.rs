//! A serializable **nested command grammar** — the wire form of a [`Target`](crate::command::Target)'s
//! grammar (SPEC-0009 `CAP11`, realizing SPEC-0001 `CMD7` across the provider contract).
//!
//! A compile-time command group contributes its grammar by implementing [`Target`](crate::command::Target)
//! directly (clap types, `&'static` descriptors). A **provider daemon** owns a rich command tree it cannot
//! compile into `the` (e.g. `hwd msp flash`, a `--board` flag global across the subtree), so it declares
//! that tree as **data** — a [`CommandSpec`] — and `the` / thepiad **reconstructs** it into a clap
//! [`Command`] with [`CommandSpec::to_clap`], folds it onto the root parser, and parses / `--help`s /
//! validates / routes a leaf invocation to the owning actor. This is the dynamic (provider) path
//! (`CAP4`/`CAP9`): it is runtime data, deliberately NOT the `&'static` compile-time `Target` contract, so
//! a provider grammar never has to fake a static lifetime.
//!
//! This module is grammar-as-data + reconstruction only. Emitting a spec from a provider and carrying it
//! over the wire (the manifest / registration) is the `tractor` / thepiad side.

use clap::{Arg, ArgAction, Command};
use serde::{Deserialize, Serialize};

/// The declared value shape of one argument — the serializable subset a provider can declare, mapped to
/// clap on reconstruction. Kept minimal and honest (extend with `Int` / `Enum` when a real consumer needs
/// them, not speculatively).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArgKind {
    /// A single string value (`--board <V>` or a positional `<PATH>`).
    Str,
    /// A boolean flag: presence = true, takes no value (`--force`). A flag is never `required`.
    Flag,
}

/// One declared argument of a command. `long: Some("board")` makes it an option/flag `--board`;
/// `long: None` makes it a positional. `global` propagates a flag/option to every leaf in this command's
/// subtree (the group-global flag, e.g. `--board` across `hwd`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArgSpec {
    /// The arg id (also the positional's value name).
    pub name: String,
    pub kind: ArgKind,
    /// Required (ignored for a [`ArgKind::Flag`], which is presence-optional by nature).
    #[serde(default)]
    pub required: bool,
    /// The long flag name without dashes (`"board"` for `--board`); `None` = positional.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub long: Option<String>,
    /// Propagate to this command's whole subtree so a leaf reads it wherever it was given.
    #[serde(default)]
    pub global: bool,
    /// One-line help (omitted from the wire when empty).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub help: String,
}

impl ArgSpec {
    /// Reconstruct this declared arg as a clap [`Arg`].
    fn to_clap(&self) -> Arg {
        let mut a = Arg::new(self.name.clone());
        match self.kind {
            ArgKind::Flag => a = a.action(ArgAction::SetTrue),
            // Str: clap's default single-value action.
            ArgKind::Str if self.required => a = a.required(true),
            ArgKind::Str => {}
        }
        if let Some(long) = &self.long {
            a = a.long(long.clone());
        }
        if self.global {
            a = a.global(true);
        }
        if !self.help.is_empty() {
            a = a.help(self.help.clone());
        }
        a
    }
}

/// One node of a provider's command grammar: a name, an `about`, its args, and nested subcommands. A node
/// with no `subcommands` is a **leaf** (it runs); a node with subcommands is a group that requires one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandSpec {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub about: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<ArgSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subcommands: Vec<CommandSpec>,
}

impl CommandSpec {
    /// Reconstruct this grammar node and its whole subtree as a clap [`Command`]. A group (has
    /// subcommands) requires one and shows help with none, so parsing a provider's tree behaves exactly
    /// like a compiled-in group. Fold the result onto the root parser with
    /// [`Command::subcommand`](clap::Command::subcommand).
    pub fn to_clap(&self) -> Command {
        let mut c = Command::new(self.name.clone());
        if !self.about.is_empty() {
            c = c.about(self.about.clone());
        }
        for arg in &self.args {
            c = c.arg(arg.to_clap());
        }
        if !self.subcommands.is_empty() {
            c = c.subcommand_required(true).arg_required_else_help(true);
            for sub in &self.subcommands {
                c = c.subcommand(sub.to_clap());
            }
        }
        c
    }

    /// The space-joined command paths of this tree, for governance / help / drift (the runtime analog of
    /// [`CommandDescriptor::path`](crate::command::CommandDescriptor)). Root first, depth-first, e.g.
    /// `["hwd", "hwd msp", "hwd msp flash", "hwd console", "hwd console tail"]`.
    pub fn paths(&self) -> Vec<String> {
        let mut out = Vec::new();
        self.collect_paths("", &mut out);
        out
    }

    fn collect_paths(&self, prefix: &str, out: &mut Vec<String>) {
        let path = if prefix.is_empty() {
            self.name.clone()
        } else {
            format!("{prefix} {}", self.name)
        };
        out.push(path.clone()); // root-first (pre-order)
        for sub in &self.subcommands {
            sub.collect_paths(&path, out);
        }
    }

    /// The leaf paths only (the invocable commands), e.g. `["hwd msp flash", "hwd console tail"]`.
    pub fn leaves(&self) -> Vec<String> {
        let mut out = Vec::new();
        self.collect_leaves("", &mut out);
        out
    }

    fn collect_leaves(&self, prefix: &str, out: &mut Vec<String>) {
        let path = if prefix.is_empty() {
            self.name.clone()
        } else {
            format!("{prefix} {}", self.name)
        };
        if self.subcommands.is_empty() {
            out.push(path);
        } else {
            for sub in &self.subcommands {
                sub.collect_leaves(&path, out);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 2-level provider grammar with a group-global `--board` option: `demo --board <V> msp flash` and
    /// a second leaf `demo console`. The hwd shape in miniature.
    fn demo_spec() -> CommandSpec {
        CommandSpec {
            name: "demo".into(),
            about: "demo board control".into(),
            args: vec![ArgSpec {
                name: "board".into(),
                kind: ArgKind::Str,
                required: false,
                long: Some("board".into()),
                global: true,
                help: "target board".into(),
            }],
            subcommands: vec![
                CommandSpec {
                    name: "msp".into(),
                    about: String::new(),
                    args: vec![],
                    subcommands: vec![CommandSpec {
                        name: "flash".into(),
                        about: "flash the board".into(),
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
                },
                CommandSpec {
                    name: "console".into(),
                    about: "attach the console".into(),
                    args: vec![],
                    subcommands: vec![],
                },
            ],
        }
    }

    #[test]
    fn spec_round_trips_through_json() {
        let spec = demo_spec();
        let json = serde_json::to_string(&spec).expect("serialize");
        let back: CommandSpec = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(spec, back, "the grammar is a faithful wire value");
        // Empty fields are omitted from the wire (dense), e.g. `console` has no args/subcommands.
        assert!(
            !json.contains("\"args\":[]"),
            "empty vecs are skipped: {json}"
        );
    }

    #[test]
    fn paths_and_leaves_enumerate_the_tree() {
        let spec = demo_spec();
        let mut paths = spec.paths();
        paths.sort();
        assert_eq!(
            paths,
            vec![
                "demo".to_string(),
                "demo console".to_string(),
                "demo msp".to_string(),
                "demo msp flash".to_string(),
            ]
        );
        let mut leaves = spec.leaves();
        leaves.sort();
        assert_eq!(
            leaves,
            vec!["demo console".to_string(), "demo msp flash".to_string()]
        );
    }

    #[test]
    fn reconstructed_grammar_parses_a_nested_leaf() {
        let root = Command::new("test")
            .subcommand_required(true)
            .arg_required_else_help(true)
            .subcommand(demo_spec().to_clap());
        let m = root
            .try_get_matches_from(["test", "demo", "msp", "flash", "boot.elf"])
            .expect("nested leaf parses");
        // Navigate to the leaf and read its positional.
        let (s1, m1) = m.subcommand().expect("demo");
        assert_eq!(s1, "demo");
        let (s2, m2) = m1.subcommand().expect("msp");
        assert_eq!(s2, "msp");
        let (s3, leaf) = m2.subcommand().expect("flash");
        assert_eq!(s3, "flash");
        assert_eq!(
            leaf.get_one::<String>("image").map(String::as_str),
            Some("boot.elf")
        );
    }

    #[test]
    fn group_global_flag_reaches_the_leaf_in_both_positions() {
        let build = || {
            Command::new("test")
                .subcommand_required(true)
                .arg_required_else_help(true)
                .subcommand(demo_spec().to_clap())
        };
        // Global flag given at the group level...
        let before = build()
            .try_get_matches_from(["test", "demo", "--board", "b1", "msp", "flash", "x.elf"])
            .expect("global before parses");
        // ...and at the leaf level.
        let after = build()
            .try_get_matches_from(["test", "demo", "msp", "flash", "x.elf", "--board", "b1"])
            .expect("global after parses");
        for m in [before, after] {
            let leaf = m
                .subcommand()
                .and_then(|(_, m)| m.subcommand())
                .and_then(|(_, m)| m.subcommand())
                .map(|(_, leaf)| leaf)
                .expect("leaf matches");
            assert_eq!(
                leaf.get_one::<String>("board").map(String::as_str),
                Some("b1"),
                "a group-global flag is readable at the leaf wherever it was given (CAP11)"
            );
        }
    }

    #[test]
    fn a_group_requires_a_subcommand() {
        let root = Command::new("test")
            .subcommand_required(true)
            .arg_required_else_help(true)
            .subcommand(demo_spec().to_clap());
        // `demo` alone (a group) must not parse to a runnable command: with subcommand_required +
        // arg_required_else_help (exactly how a compiled-in group is built, see `conformance::root`),
        // clap shows the group's help instead of routing — never a silent empty run.
        let err = root
            .try_get_matches_from(["test", "demo"])
            .expect_err("a group with no leaf does not run");
        assert_eq!(
            err.kind(),
            clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand,
            "a provider group requires a leaf, just like a compiled-in one"
        );
    }
}
