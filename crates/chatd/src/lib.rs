//! `chatd` — the hello-world **provider daemon** demo (WORK-0070 / SPEC-0009 `CAP3`/`VERB6`/`IMPL3`).
//! It proves, in reality, that a daemon can connect to thepiad, register a command, and answer invokes
//! the hub routes to it. The daemon lives in `src/bin/chatd.rs`: a [`tractor::Capability`] plus one
//! [`tractor::run_provider`] call, carrying **zero infra of its own** (socket discovery, framing,
//! correlation, the capability actor, reconnect, and shutdown all live in `tractor`). Copy that shape
//! to build a real provider.
//!
//! This library crate holds only the pure chat logic ([`chat::reply_to`]) the daemon's capability
//! calls, so it is unit-tested in the normal gate without the `daemon` feature. It intentionally
//! contributes **no** CLI grammar to `the`: a daemon-provided command is surfaced on `the`
//! dynamically from the live registration (SPEC-0009 `CAP4`/`CAP7`), never by compiling a command
//! into the shipping binary.

pub mod chat;
