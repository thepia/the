//! `the proxy lsp` — the editor-facing language-server endpoint (ADR-0008).
//!
//! The VS Code extension (and any editor) spawns **only `the proxy lsp`**, never `thepiad` directly
//! (POL-07: the extension routes, it does not know the backend). This command resolves the thepiad
//! backend and runs the agent-config language server over stdio. The name mirrors Biome's
//! `biome lsp-proxy`.
//!
//! **Backend resolution (ADR-0008):** the designed default is to connect to the resident `thepiad`
//! daemon and relay the LSP session over its socket (Approach B), falling back to a parent-controlled
//! `thepiad --lsp` **worker** (Approach A) when no healthy daemon is reachable. Approach B needs the
//! socket LSP transport, which is not built yet and the daemon is conditionally forbidden from the FS
//! work until its reliability invariants hold, so **today this always runs the worker path** (the mode
//! ADR-0008 says ships first). The connect path slots in here later with no change to the editor.

use std::path::PathBuf;
use std::process::Command;

use clap::{Arg, ArgAction, Command as ClapCommand};
use the_output::command::{CommandDescriptor, Ctx, Invocation, Results, Target, Tier};
use the_output::diag::{Diagnostic, Exit};

/// The binary that hosts the language server.
const BINARY: &str = "thepiad";

pub struct Proxy;

const DESCRIPTORS: &[CommandDescriptor] = &[
    CommandDescriptor {
        path: "proxy",
        group: "proxy",
        tier: Tier::Aux,
        summary: "editor / tool integration endpoints",
    },
    CommandDescriptor {
        path: "proxy lsp",
        group: "proxy",
        tier: Tier::Aux,
        summary: "run the agent-config language server for an editor (stdio)",
    },
];

impl Target for Proxy {
    fn id(&self) -> &'static str {
        "proxy"
    }

    fn descriptors(&self) -> &'static [CommandDescriptor] {
        DESCRIPTORS
    }

    fn augment(&self, root: ClapCommand) -> ClapCommand {
        root.subcommand(
            ClapCommand::new("proxy")
                .about("Editor / tool integration endpoints (the editor spawns `the proxy lsp`).")
                .subcommand_required(true)
                .arg_required_else_help(true)
                .subcommand(
                    ClapCommand::new("lsp")
                        .about(
                            "Run the agent-config language server over stdio for an editor client.",
                        )
                        // `vscode-languageclient` appends `--stdio` to the server command for the
                        // stdio transport. Accept (and ignore) it: the transport is always stdio.
                        // Without this, strict clap parsing rejects it and the server never starts.
                        .arg(
                            Arg::new("stdio")
                                .long("stdio")
                                .action(ArgAction::SetTrue)
                                .hide(true),
                        ),
                ),
        )
    }

    fn execute(&self, inv: &Invocation, _ctx: &Ctx) -> Result<Box<dyn Results>, Diagnostic> {
        match inv.matches.subcommand() {
            Some(("lsp", _)) => run_lsp(&resolve_backend()?),
            _ => Err(
                Diagnostic::error("proxy-usage", "unknown `proxy` subcommand")
                    .help("the editor language-server endpoint is `the proxy lsp`")
                    .exit(Exit::Usage),
            ),
        }
    }
}

/// Run the language server against `thepiad`. Worker path (ADR-0008 Approach A): on unix, `exec` so the
/// editor's server process *is* `thepiad` (clean process tree, no relay hop); elsewhere, spawn and
/// forward the exit code. Either way this does not return to the caller on success. (The resident-daemon
/// connect path, Approach B, lands here later: try the socket first, fall back to this worker.)
fn run_lsp(thepiad: &PathBuf) -> Result<Box<dyn Results>, Diagnostic> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // `exec` only returns on failure.
        let err = Command::new(thepiad).arg("--lsp").exec();
        Err(Diagnostic::error(
            "proxy-lsp",
            format!("could not run {} --lsp", thepiad.display()),
        )
        .cause(err.to_string())
        .exit(Exit::Generic))
    }
    #[cfg(not(unix))]
    {
        let status = Command::new(thepiad).arg("--lsp").status().map_err(|e| {
            Diagnostic::error(
                "proxy-lsp",
                format!("could not run {} --lsp", thepiad.display()),
            )
            .cause(e.to_string())
            .exit(Exit::Generic)
        })?;
        std::process::exit(status.code().unwrap_or(1));
    }
}

/// Resolve the `thepiad` backend: a sibling of the running `the` executable (they are distributed
/// together), else the `thepia use +language-server` install at `~/.thepia/bin/thepiad`, else `$PATH`.
fn resolve_backend() -> Result<PathBuf, Diagnostic> {
    if let Ok(exe) = std::env::current_exe()
        && let Some(sibling) = exe.parent().map(|d| d.join(BINARY))
        && sibling.is_file()
    {
        return Ok(sibling);
    }
    if let Some(home) = std::env::var_os("HOME") {
        let installed = PathBuf::from(home).join(".thepia").join("bin").join(BINARY);
        if installed.is_file() {
            return Ok(installed);
        }
    }
    if let Some(on_path) = which(BINARY) {
        return Ok(on_path);
    }
    Err(Diagnostic::error(
        "thepiad-not-found",
        "cannot find the `thepiad` language-server backend",
    )
    .cause("not beside `the`, not in ~/.thepia/bin, and not on PATH")
    .help("install it with `the use +language-server`")
    .exit(Exit::NotFound))
}

/// Locate an executable named `name` on `$PATH` (first match). A small built-in `which`, no dependency.
fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_backend_errors_clearly_when_absent() {
        // With no sibling, no ~/.thepia/bin, and (typically) no thepiad on the test PATH, resolution
        // gives a precise, fixable diagnostic. If a real thepiad happens to be on PATH, skip.
        if which(BINARY).is_some() {
            return;
        }
        let prev = std::env::var_os("HOME");
        // Point HOME at a dir with no .thepia/bin so the install check misses.
        let empty = std::env::temp_dir().join(format!("the-proxy-noenv-{}", std::process::id()));
        std::fs::create_dir_all(&empty).unwrap();
        unsafe { std::env::set_var("HOME", &empty) };
        let err = resolve_backend().unwrap_err();
        assert_eq!(err.code, "thepiad-not-found");
        assert_eq!(err.exit, Exit::NotFound);
        match prev {
            Some(v) => unsafe { std::env::set_var("HOME", v) },
            None => unsafe { std::env::remove_var("HOME") },
        }
        let _ = std::fs::remove_dir_all(&empty);
    }

    #[test]
    fn descriptors_cover_proxy_and_proxy_lsp() {
        let paths: Vec<&str> = DESCRIPTORS.iter().map(|d| d.path).collect();
        assert_eq!(paths, vec!["proxy", "proxy lsp"]);
    }

    /// Regression: `vscode-languageclient` appends `--stdio` to the server command; the grammar MUST
    /// accept it, else the editor's language server never starts.
    #[test]
    fn proxy_lsp_accepts_the_stdio_flag_vscode_appends() {
        let root = || {
            Proxy.augment(
                ClapCommand::new("the")
                    .subcommand_required(true)
                    .arg_required_else_help(true),
            )
        };
        // With --stdio (the VS Code invocation) it parses and routes to `proxy lsp`.
        let m = root()
            .try_get_matches_from(["the", "proxy", "lsp", "--stdio"])
            .expect("`the proxy lsp --stdio` must parse");
        let (top, pm) = m.subcommand().expect("a routed subcommand");
        assert_eq!(top, "proxy");
        let (lsp, lm) = pm.subcommand().expect("a proxy subcommand");
        assert_eq!(lsp, "lsp");
        assert!(lm.get_flag("stdio"));
        // And it still parses without it.
        assert!(root().try_get_matches_from(["the", "proxy", "lsp"]).is_ok());
    }
}
