//! The `gemini` use subject (SPEC-0012, WORK-0125/WORK-0120): configure Gemini / Antigravity for the
//! shared source repo.
//!
//! It adds the configured source as a trusted folder in `~/.gemini/trustedFolders.json`, so Gemini can
//! read the skills and agents projected from the source at their canonical `<source>/...` path (folder
//! trust is Gemini's file-access gate). Idempotent and reversible. Linking is a later increment; this
//! subject does not fake it.

use command::diag::{Diagnostic, Exit};
use the_skills::sync::Source;

use crate::grant;
use crate::{Subject, SubjectOutcome, SubjectProbe, UseContext, UseEnv};

pub struct Gemini;

impl Subject for Gemini {
    fn id(&self) -> &'static str {
        "gemini"
    }

    fn kind(&self) -> &'static str {
        "assistant"
    }

    fn summary(&self) -> &'static str {
        "trust the shared source repo in Gemini / Antigravity"
    }

    fn probe(&self, env: &UseEnv) -> SubjectProbe {
        if !env.home().join(".gemini").is_dir() {
            return SubjectProbe {
                installed: false,
                detail: Some("Gemini is not set up (~/.gemini absent)".into()),
            };
        }
        match Source::resolve_under(env.home()) {
            None => SubjectProbe {
                installed: false,
                detail: Some("no source repo configured to trust".into()),
            },
            Some(src) => {
                let granted = grant::gemini_granted(env.home(), src.root());
                SubjectProbe {
                    installed: granted,
                    detail: Some(if granted {
                        format!("{} trusted", src.root().display())
                    } else {
                        format!("{} not yet trusted", src.root().display())
                    }),
                }
            }
        }
    }

    fn applies(&self, env: &UseEnv) -> bool {
        env.home().join(".gemini").is_dir()
    }

    fn activate(&self, env: &UseEnv, _cx: &UseContext) -> Result<SubjectOutcome, Diagnostic> {
        let mut outcome = SubjectOutcome::new();
        match Source::resolve_under(env.home()) {
            None => {
                outcome = outcome.note(
                    Diagnostic::note(
                        "gemini-no-source",
                        "no source repo configured; nothing to trust",
                    )
                    .help("create ~/.agents or set the `agents.source` config key, then re-run"),
                );
            }
            Some(src) => {
                let o = grant::grant_gemini(env.home(), src.root())
                    .map_err(|e| grant::edit_error("Gemini", e))?;
                outcome = outcome.note(grant::grant_note("Gemini", o, src.root()));
            }
        }
        env.set_enabled(self.id(), true)
            .map_err(|e| enable_error(env, e))?;
        Ok(outcome)
    }

    fn deactivate(&self, env: &UseEnv) -> Result<SubjectOutcome, Diagnostic> {
        let mut outcome = SubjectOutcome::new();
        if let Some(src) = Source::resolve_under(env.home()) {
            let o = grant::revoke_gemini(env.home(), src.root())
                .map_err(|e| grant::edit_error("Gemini", e))?;
            outcome = outcome.note(grant::revoke_note("Gemini", o));
        }
        env.set_enabled(self.id(), false)
            .map_err(|e| enable_error(env, e))?;
        Ok(outcome)
    }

    /// Health: a configured source must be trusted as a folder. Missing trust is a `Warn` with the safe
    /// re-trust as its fix (`the use +gemini`, the `attention=false` repair of DOC10).
    fn check(&self, env: &UseEnv) -> Option<command::check::Check> {
        use command::check::{Check, CheckState, Fix};
        if !env.home().join(".gemini").is_dir() {
            return Some(
                Check::new("use-gemini", "Gemini", CheckState::Warn, "the")
                    .detail("enabled, but Gemini is not set up (~/.gemini absent)"),
            );
        }
        let src = Source::resolve_under(env.home())?;
        let (state, detail) = if grant::gemini_granted(env.home(), src.root()) {
            (CheckState::Ok, format!("{} trusted", src.root().display()))
        } else {
            (
                CheckState::Warn,
                format!("{} not trusted", src.root().display()),
            )
        };
        let mut check = Check::new("use-gemini", "Gemini", state, "the").detail(detail);
        if state.is_problem() {
            check = check.fix(Fix::action("trust the source in Gemini", "the use +gemini"));
        }
        Some(check)
    }
}

fn enable_error(env: &UseEnv, e: std::io::Error) -> Diagnostic {
    Diagnostic::error(
        "gemini-enable",
        format!("could not update {}", env.config_path().display()),
    )
    .cause(e.to_string())
    .exit(Exit::Generic)
}
