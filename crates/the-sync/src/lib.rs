//! `the-sync` — the shared model for assistant-config **sync** (SPEC-0012).
//!
//! One shared source repo (e.g. `~/.agents`, the `thepian/agents` prototype) is projected into each
//! assistant's config directory (`~/.claude`, `~/.gemini`) through symlinks, so one version-controlled
//! checkout backs every assistant. This crate owns the two primitives every sync-aware command needs:
//!
//! - [`Source`]: resolve the configured source repo (CFG6), honoring an explicit override, the
//!   `$THEPIA_AGENTS_SOURCE` env var, the `agents.source` user-config key, then the `~/.agents` default.
//!   When none resolves to an existing directory, the sync lane is **inert**: a command still shows the
//!   plain linked / not-linked view, but there is no managed-vs-foreign distinction and the repo-setup
//!   checks are skipped (per the "only when a linked source is configured" rule).
//! - [`LinkState`]: classify a piece of assistant-dir content against the source as
//!   **managed / local / foreign** (AUD1), the shared basis for the `the skills` display, the
//!   `the agents lint` repo-setup check, induction, and `doctor` link repair.
//!
//! ## Dependency direction
//!
//! Command crates (`the-skills`, `the-agents`, `the-use`, the doctor check) depend on this crate; it
//! depends on nothing in the workspace. Classification is a pure function over paths ([`LinkState::classify`]),
//! so consumers inject the symlink target they already computed and the resolved source, and the logic
//! is unit-testable without touching a real home directory or a live assistant.

mod fs;
mod induct;
mod source;
mod state;

pub use fs::first_link;
pub use induct::{PromoteError, promote};
pub use source::Source;
pub use state::LinkState;
