//! The `claude` use subject (SPEC-0012, WORK-0125): configure Claude Code for the shared source repo.
//!
//! Today it grants Claude read access to the configured source so the skills and agents projected from
//! the source (through symlinks) are loadable at their canonical `<source>/...` path. The grant is
//! idempotent and reversible. Linking the source into `~/.claude`, the skill-creation refresh hook
//! (TRIG8), and the lean thepia plugin are later increments of WORK-0125; this subject does not fake
//! them, they are simply absent until built.

use command::diag::{Diagnostic, Exit};
use the_skills::sync::Source;

use crate::grant;
use crate::{Subject, SubjectOutcome, SubjectProbe, UseContext, UseEnv};

pub struct Claude;

impl Subject for Claude {
    fn id(&self) -> &'static str {
        "claude"
    }

    fn kind(&self) -> &'static str {
        "assistant"
    }

    fn summary(&self) -> &'static str {
        "grant Claude Code read access to the shared source repo"
    }

    fn probe(&self, env: &UseEnv) -> SubjectProbe {
        if !env.home().join(".claude").is_dir() {
            return SubjectProbe {
                installed: false,
                detail: Some("Claude Code is not set up (~/.claude absent)".into()),
            };
        }
        match Source::resolve_under(env.home()) {
            None => SubjectProbe {
                installed: false,
                detail: Some("no source repo configured to grant access to".into()),
            },
            Some(src) => {
                let granted = grant::claude_granted(env.home(), src.root());
                SubjectProbe {
                    installed: granted,
                    detail: Some(if granted {
                        format!("read access to {} granted", src.root().display())
                    } else {
                        format!("read access to {} not yet granted", src.root().display())
                    }),
                }
            }
        }
    }

    fn applies(&self, env: &UseEnv) -> bool {
        env.home().join(".claude").is_dir()
    }

    fn activate(&self, env: &UseEnv, _cx: &UseContext) -> Result<SubjectOutcome, Diagnostic> {
        let mut outcome = SubjectOutcome::new();
        match Source::resolve_under(env.home()) {
            None => {
                outcome = outcome.note(
                    Diagnostic::note(
                        "claude-no-source",
                        "no source repo configured; nothing to grant",
                    )
                    .help("create ~/.agents or set the `agents.source` config key, then re-run"),
                );
            }
            Some(src) => {
                let o = grant::grant_claude(env.home(), src.root())
                    .map_err(|e| grant::edit_error("Claude Code", e))?;
                outcome = outcome.note(grant::grant_note("Claude Code", o, src.root()));
            }
        }
        env.set_enabled(self.id(), true)
            .map_err(|e| enable_error(env, e))?;
        Ok(outcome)
    }

    fn deactivate(&self, env: &UseEnv) -> Result<SubjectOutcome, Diagnostic> {
        let mut outcome = SubjectOutcome::new();
        if let Some(src) = Source::resolve_under(env.home()) {
            let o = grant::revoke_claude(env.home(), src.root())
                .map_err(|e| grant::edit_error("Claude Code", e))?;
            outcome = outcome.note(grant::revoke_note("Claude Code", o));
        }
        env.set_enabled(self.id(), false)
            .map_err(|e| enable_error(env, e))?;
        Ok(outcome)
    }

    /// Health: a configured source must be read-granted. Missing grant is a `Warn` with the safe
    /// re-grant as its fix (`the use +claude`, the `attention=false` repair of DOC10).
    fn check(&self, env: &UseEnv) -> Option<command::check::Check> {
        use command::check::{Check, CheckState, Fix};
        if !env.home().join(".claude").is_dir() {
            return Some(
                Check::new("use-claude", "Claude Code", CheckState::Warn, "the")
                    .detail("enabled, but Claude Code is not set up (~/.claude absent)"),
            );
        }
        let src = Source::resolve_under(env.home())?;
        let (state, detail) = if grant::claude_granted(env.home(), src.root()) {
            (
                CheckState::Ok,
                format!("read access to {} granted", src.root().display()),
            )
        } else {
            (
                CheckState::Warn,
                format!("read access to {} not granted", src.root().display()),
            )
        };
        let mut check = Check::new("use-claude", "Claude Code", state, "the").detail(detail);
        if state.is_problem() {
            check = check.fix(Fix::action(
                "grant Claude read access to the source",
                "the use +claude",
            ));
        }
        Some(check)
    }
}

/// The config-write error shared by activate/deactivate.
fn enable_error(env: &UseEnv, e: std::io::Error) -> Diagnostic {
    Diagnostic::error(
        "claude-enable",
        format!("could not update {}", env.config_path().display()),
    )
    .cause(e.to_string())
    .exit(Exit::Generic)
}
