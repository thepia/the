//! thepiad — the Thepia communications-hub daemon (WORK-0047 spike).
//!
//! The daemon is an **actor system** (ADR-0007: Tokio + ractor). Every protocol op, session, and
//! worker is an actor; this crate holds the thin core (the stand-in demo actors + the supervisor) and
//! the registration points ops attach to (WORK-0046). The spike proves that heterogeneous ops
//! (AHP, MCP, ACP, LSP, the CLI RPC socket, tail) all route onto one core via the three verbs
//! request/reply, stream, and cancel, plus supervision and location transparency.
//!
//! **Increment 1 (this crate as it stands):** the ractor core and its verb-proving tests —
//! [`actors::echo`] (request/reply), [`actors::ticker`] (stream), [`actors::slow`] (cancel), and
//! [`actors::hub`] supervising [`actors::faulty`] (crash isolation). Subsequent increments add the
//! control socket (CLI-RPC + tail), the iroh node bridge, forked-instance supervision, and the AHP host.

pub mod actors;
pub mod ahp;
pub mod build;
pub mod launch;
pub mod lsp;
// The daemon entry point as a library function, so `the`'s bin and the `cli` bin build the same daemon
// (WORK-0094). The bin is a one-line `fn main() { thepiad::run() }`.
pub mod run;
pub mod singleton;
pub mod socket;
pub mod watchdog;

pub use run::{ChildSpec, StartupConfig, run, run_with};

pub use launch::{LaunchManager, Launched, Relationship};
pub use socket::{Core, DaemonInfo};
pub use the_config::{ConfigStore, KeySpec, Kind, Schema};
pub use watchdog::StallMonitor;

/// thepiad's own config keys as a **lenient** [`Schema`] (SPEC-0009 CAP7): the daemon's known keys are
/// type-validated while the-use's `[use]` table and any user keys in the shared `~/.thepia/config.toml`
/// are left alone. `track` is a free-form track name; `autostart` is a bool the launch path reads;
/// `daemons` is the `array<string>` of daemons thepiad starts + supervises (SUP10/CFG7), so a
/// `config set daemons "agentd,hwd"` is type-checked and stored as a canonical TOML array.
pub const CONFIG_KEYS: &[KeySpec] = &[
    KeySpec {
        key: "autostart",
        kind: Kind::Bool,
    },
    KeySpec {
        key: "track",
        kind: Kind::Str,
    },
    KeySpec {
        key: "daemons",
        kind: Kind::Array,
    },
];

/// The daemon's [`ConfigStore`] bound to the default path with thepiad's lenient schema ([`CONFIG_KEYS`]).
/// The one place the daemon constructs its store, so the schema is applied uniformly.
pub fn config_store() -> ConfigStore {
    ConfigStore::with_schema(ConfigStore::default_path(), Schema::lenient(CONFIG_KEYS))
}

/// Conformance self-report (WORK-0047), compiled only behind the `conformance` cargo feature.
#[cfg(feature = "conformance")]
pub mod conformance;

/// Performance harness (WORK-0047), compiled only behind the `conformance` cargo feature.
#[cfg(feature = "conformance")]
pub mod perf;

pub use actors::echo::{Echo, EchoMsg};
pub use actors::faulty::{Faulty, FaultyMsg};
pub use actors::hub::{Hub, HubMsg};
pub use actors::slow::{Slow, SlowMsg, SlowOutcome};
pub use actors::ticker::{Ticker, TickerMsg};
