//! The shared model for assistant-config **sync** (SPEC-0012). This is a model, not a user-facing
//! command: one shared source repo (e.g. `~/.agents`) is projected into each assistant's config
//! directory (`~/.claude`, `~/.gemini`) through symlinks, and this module owns the primitives every
//! sync-aware command needs. It lives in `the-skills` (which already owns the scan/link primitives);
//! `the-agents` reaches it through its dependency on this crate.
//!
//! - [`Source`]: resolve the configured source repo (CFG6: `~/.agents` default, `$THEPIA_AGENTS_SOURCE`
//!   or the `agents.source` user-config key as overrides). `None` when none resolves, so the sync lane
//!   is inert and a command falls back to the plain linked / not-linked view.
//! - [`LinkState`]: classify assistant-dir content as **managed / local / foreign** (AUD1) by where it
//!   truly lives (its canonical path relative to the source), the basis for the `the skills` display,
//!   the `the agents lint` repo-setup check, induction, and `doctor` link repair.
//! - [`first_link`]: the symlink a path is reached through (for classification).
//! - [`promote`]: the induction mutation (move a stranded item into the source, link it back).
//!
//! Classification is a pure function over paths, so consumers inject the paths they already computed and
//! the logic is unit-testable without a real home directory or a live assistant.

mod fs;
mod induct;
mod source;
mod state;

pub use fs::first_link;
pub use induct::{PromoteError, promote};
pub use source::Source;
pub use state::LinkState;

/// A process-wide lock serializing tests that mutate or read **process-global** environment
/// (`$HOME`, `$THEPIA_AGENTS_SOURCE`, `$THEPIA_CONFIG_FILE`). [`Source::resolve`] reads these and the
/// source-resolution tests mutate them, so any test whose output depends on the ambient source (notably
/// the form-stability matrix, where a flip between the ansi and plain render would break the
/// differ-only-by-color assertion) must hold this lock across its assertions. Poisoning is ignored so a
/// panicking test never wedges the rest. Test-only.
#[cfg(test)]
pub(crate) fn env_guard() -> std::sync::MutexGuard<'static, ()> {
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}
