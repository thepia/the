//! Host wiring for daemon-provided commands on `the` (SPEC-0009 `CAP4`/`CAP11`). The **reconstruction**
//! of a provider registration into a routable command (the opaque + nested-grammar tiers, the stdin
//! convention, the outcome→diagnostic mapping) is generic mechanism and lives in
//! [`command::provider`]; this module supplies only the two `the`-specific pieces:
//!
//! - [`live_commands`]: ask the live hub (thepiad) which commands are attached and parse the reply.
//! - [`ThepiadRoute`]: the [`ProviderRoute`] dial over `thepiad_client`, injected into the reconstructed
//!   targets so the command crate never learns the transport.
//!
//! There is **no** command compiled into the binary: a provider's command exists on `the` iff a provider
//! is attached right now (honest absence when the hub is down or nothing is attached).

use std::sync::Arc;

use command::provider::{ProviderCommand, ProviderRoute, RouteOutcome, parse_commands};
use serde_json::{Value, json};

/// The dial to a daemon-provided command over `the`'s hub client (`thepiad_client`), injected into the
/// reconstructed [`command::provider`] targets. Maps the client's `Reply`/`io::Error` onto the
/// transport-free [`RouteOutcome`] the command crate renders.
pub struct ThepiadRoute;

impl ProviderRoute for ThepiadRoute {
    fn invoke(&self, name: &str, payload: Value) -> RouteOutcome {
        match thepiad_client::invoke(name, payload) {
            Ok(thepiad_client::Reply::Ok(v)) => RouteOutcome::Ok(v),
            Ok(thepiad_client::Reply::NoProvider) => RouteOutcome::NoProvider,
            Ok(thepiad_client::Reply::Timeout) => RouteOutcome::Timeout,
            Ok(thepiad_client::Reply::ProviderGone) => RouteOutcome::Gone,
            Ok(thepiad_client::Reply::Err(msg)) => RouteOutcome::Err(msg),
            // Any failure to reach the control socket is "no daemon": the actionable fix is to start it.
            Err(e) => RouteOutcome::NoDaemon(format!("cannot reach the control socket: {e}")),
        }
    }
}

/// The injected route for `the`'s daemon-provided commands.
pub fn provider_route() -> Arc<dyn ProviderRoute> {
    Arc::new(ThepiadRoute)
}

/// The commands currently contributed by providers attached to the live hub. Any failure (no hub, a
/// malformed reply) yields an empty list: daemon-provided commands are simply absent, never an error that
/// blocks the built-in CLI.
pub fn live_commands() -> Vec<ProviderCommand> {
    match thepiad_client::request("commands", json!({})) {
        Ok(reply) => parse_commands(&reply),
        Err(_) => Vec::new(),
    }
}
