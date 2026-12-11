//! Shared CLI output primitives for the Thepia command lines (`the`, `thepia`/`cli`).
//!
//! The single source of truth for the public-CLI output contract (SPEC-0001 OUT/ERR/FMT): stdout
//! carries only a command's result, diagnostics go to stderr, and `--format human|json` is the one
//! switch for both. Four modules:
//!
//! - [`diag`]: structured, rustc-shaped [`Diagnostic`](diag::Diagnostic)s (what / why / fix, a stable
//!   code, a semantic [`Exit`](diag::Exit)); human or JSON-lines on stderr.
//! - [`table`]: render-independent result data ([`Report`](table::Report) of
//!   [`Table`](table::Table)s, [`Record`](table::Record)s and text); aligned+colored for a terminal,
//!   plain when piped, fully typed in JSON.
//! - [`output`]: the [`Format`](output::Format) switch and a broken-pipe-tolerant stdout writer.
//! - [`style`]: terminal styling over `anstyle` with `NO_COLOR`/`CLICOLOR` gating and the shared
//!   glyph/colour vocabulary (cli-style-guide §8), so the user's terminal theme wins.
//!
//! Rendering only: this crate never owns a transport/wire contract. A daemon's transportable
//! diagnostic subset lives elsewhere and is rendered through [`diag`] at the CLI boundary.

pub mod check;
pub mod diag;
pub mod output;
pub mod style;
pub mod table;

// The command pipeline contract (routable invocation, uniform `Target`/`Results` interface, a live
// `Registry`, and a stream-injectable `dispatch`). Needs clap, so it rides the `cli` feature. A
// command group is a crate implementing `command::Target`; the binary registers each one.
#[cfg(feature = "cli")]
pub mod command;

// The serializable nested command grammar (SPEC-0009 CAP11): a provider declares its command tree as
// data, and `the`/thepiad reconstructs it into a clap parser. Needs clap (reconstruction), so `cli`.
// The runtime (provider) path, parallel to the compile-time `Target` registry.
#[cfg(feature = "cli")]
pub mod grammar;

// Reconstructing daemon-provided commands (SPEC-0009 CAP4/CAP11) into routable `Target`s, with the dial
// injected as a `ProviderRoute` so `the`/`cli` share the mechanism unpatched (WORK-0071). Needs clap +
// the command pipeline, so `cli`.
#[cfg(feature = "cli")]
pub mod provider;

// The command-pipeline types are re-exported at the crate root so consumers write `command::Target`,
// `command::Registry`, etc. (the crate is named `command`; the `command::command::…` path would stutter).
#[cfg(feature = "cli")]
pub use crate::command::*;
