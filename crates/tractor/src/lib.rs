//! `tractor` — **T**hepia **R**outing **ACTOR**: the runtime-free actor-protocol crate (SPEC-0009
//! `IMPL1`). The home for the `WIRE1`/`ADDR2`/`VERB` types, the CLI routing client, correlation, and
//! (as they land) the reconnect policy and address model — one crate for the protocol surface, not a
//! crate per type. No async/actor runtime dependency, so the lean CLI can route through it; `thepiad`
//! builds on it.
//!
//! A command invocation that crosses a transport boundary — CLI → hub (thepiad) → provider daemon —
//! is one [`Envelope`]. It is the single shape all three parties agree on, so routing a daemon-backed
//! command is **one** mechanism (the hub matches a reply to its request by the `corr` token, VERB6),
//! not a per-command ad-hoc JSON blob. In-process there is no envelope (native Rust types; `WIRE1`);
//! this type appears only at the socket/mesh boundary.
//!
//! Codec is JSON here — the human/debug control plane (`WIRE3`); postcard (the `WIRE3` default) is the
//! boundary codec a later increment swaps in. The fields are `WIRE1` verbatim so that swap is codec-only.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

// Runtime-free: the reconnect backoff policy (SPEC-0009 SUP7). The loop that uses it is in `provider`
// (runtime feature); the policy itself needs no runtime, so it lives in the core and is always built.
#[cfg(unix)]
pub mod buffers;
pub mod reconnect;
pub use reconnect::ReconnectPolicy;

// The CLI-side client that routes a command through the hub lives in its own crate, `thepiad-client`
// (consumer-facing), not here: `tractor` is the protocol + runtime core. It depends on `tractor` for
// the wire envelope + `hub_socket_path`.

// Runtime-free: the daemon manifest CONTRACT (SPEC-0009 CAP3, WORK-0073 identify layer) — what a
// provider embeds in its binary so a host can read, without running it, what it claims to provide.
// Lean (no `object` dep); the sniffer that reads it out of a binary is behind the `sniff` feature.
pub mod manifest;
pub use manifest::Manifest;

/// The bounded async-task registry (SPEC-0009 TASK, WORK-0097): a daemon embeds it so a long op becomes
/// a task and no control request is unbounded. Pure (no runtime), so it is un-gated like `manifest`.
pub mod task;
pub use task::{
    Registry as TaskRegistry, State as TaskState, SubmitError, Submitted, Task, TaskId,
};

// The static manifest sniffer (reads a binary's section via the `object` crate). Feature-gated so the
// base lean CLI does not pull `object`; a consumer that inspects binaries enables `tractor/sniff`.
#[cfg(feature = "sniff")]
pub mod sniff;

use std::path::PathBuf;

/// The hub control-socket path every party agrees on: a `--socket <path>` CLI arg, else
/// `$THEPIA_DAEMON_SOCKET`, else `<tmp>/thepiad.sock`. One source of truth so providers and the CLI
/// never hand-roll socket discovery (the "zero per-provider infra" shape). Matches `thepiad`'s own
/// default so a dev run can isolate the socket with the env var.
pub fn hub_socket_path() -> PathBuf {
    let args: Vec<String> = std::env::args().collect();
    if let Some(i) = args.iter().position(|a| a == "--socket")
        && let Some(p) = args.get(i + 1)
    {
        return PathBuf::from(p);
    }
    if let Some(p) = std::env::var_os("THEPIA_DAEMON_SOCKET") {
        return PathBuf::from(p);
    }
    // Otherwise the socket is selected by the track (SPEC-0009 CFG2): an explicit `THEPIA_TRACK`, else
    // this binary's build channel (so a `-dev` build talks to the dev daemon, never production).
    let track = std::env::var("THEPIA_TRACK")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| Channel::current().track().to_string());
    socket_for_track(&track)
}

/// The control-socket path for a `track` (SPEC-0009 `CFG2`): the bare `thepiad.sock` for the `default`
/// track, `thepiad-<track>.sock` for a named track (`rc` / `uat` / `dev` / …), in the temp dir.
pub fn socket_for_track(track: &str) -> PathBuf {
    let name = if track.is_empty() || track == "default" {
        "thepiad.sock".to_string()
    } else {
        format!("thepiad-{track}.sock")
    };
    std::env::temp_dir().join(name)
}

/// The build channel (SPEC-0009 `CFG2`): which release line a binary belongs to, fixed at compile time
/// by a cargo feature (default [`Channel::Release`]). One source for the version suffix, the default
/// track, and a daemon's self-reported channel, so `-dev`/`-uat`/`-rc` builds isolate onto their own
/// track and a client can confirm the channel of the daemon it reached.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Channel {
    Release,
    Rc,
    Uat,
    Dev,
}

impl Channel {
    /// This binary's channel, from its compile-time feature (`dev` > `uat` > `rc` > default `release`).
    pub fn current() -> Self {
        if cfg!(feature = "dev") {
            Channel::Dev
        } else if cfg!(feature = "uat") {
            Channel::Uat
        } else if cfg!(feature = "rc") {
            Channel::Rc
        } else {
            Channel::Release
        }
    }

    /// The track this channel defaults to (`release` → the default track).
    pub fn track(self) -> &'static str {
        match self {
            Channel::Release => "default",
            Channel::Rc => "rc",
            Channel::Uat => "uat",
            Channel::Dev => "dev",
        }
    }

    /// The channel label, for `DaemonInfo` / the `status` edge.
    pub fn label(self) -> &'static str {
        match self {
            Channel::Release => "release",
            Channel::Rc => "rc",
            Channel::Uat => "uat",
            Channel::Dev => "dev",
        }
    }

    /// The version suffix for this channel (`release` → none; the release pipeline owns any finer
    /// pre-release numbering like `-rc.1`).
    pub fn version_suffix(self) -> &'static str {
        match self {
            Channel::Release => "",
            Channel::Rc => "-rc",
            Channel::Uat => "-uat",
            Channel::Dev => "-dev",
        }
    }
}

#[cfg(test)]
mod channel_tests {
    use super::*;

    #[test]
    fn socket_for_track_maps_default_bare_and_named_suffixed() {
        let tmp = std::env::temp_dir();
        assert_eq!(socket_for_track("default"), tmp.join("thepiad.sock"));
        assert_eq!(socket_for_track(""), tmp.join("thepiad.sock"));
        assert_eq!(socket_for_track("dev"), tmp.join("thepiad-dev.sock"));
        assert_eq!(socket_for_track("uat"), tmp.join("thepiad-uat.sock"));
        assert_eq!(socket_for_track("rc"), tmp.join("thepiad-rc.sock"));
    }

    #[test]
    fn channel_mapping_is_consistent() {
        // The test build enables no channel feature, so it is Release.
        assert_eq!(Channel::current(), Channel::Release);
        assert_eq!(Channel::Release.track(), "default");
        assert_eq!(Channel::Dev.track(), "dev");
        assert_eq!(Channel::Dev.version_suffix(), "-dev");
        assert_eq!(Channel::Release.version_suffix(), "");
        assert_eq!(Channel::Rc.label(), "rc");
    }
}

// The daemon-side runtime layer (SPEC-0009 IMPL1 `runtime` feature). The lean CLI takes tractor at
// default features and never compiles this.
#[cfg(feature = "runtime")]
pub mod provider;
#[cfg(feature = "runtime")]
pub mod router;
// The transport port (SPEC-0009 IMPL5): the pluggable seam by which an envelope is carried to a peer node.
// The local-socket impl ships here; the iroh impl is cli-side (the core stays iroh-free).
#[cfg(feature = "runtime")]
pub mod transport;
#[cfg(feature = "runtime")]
pub use provider::{
    Capability, CapabilityActor, PromptError, Prompter, PromptingCapability, run_provider,
    serve_prompting_provider, serve_provider,
};
#[cfg(feature = "runtime")]
pub use router::{InvokeError, InvokeResult, LocalCapability, Router, RouterMsg, StreamFrame};
#[cfg(feature = "runtime")]
pub use transport::{LocalSocketTransport, Transport, TransportError};

/// The envelope version byte (`WIRE6`): migrations are mechanical, old frames distinguishable.
pub const WIRE_V: u8 = 1;

/// The reserved capability name for an interactive prompt (SPEC-0009 `WIRE8`). A provider-originated
/// envelope with this `cap` on a live invocation `corr` is a **prompt** (`verb: Request`) the hub
/// reverse-delivers to the parked caller, or the caller's **answer** (`verb: Reply`) the hub forwards
/// back to the owning provider; neither releases the correlation. The router inspects only this marker
/// (a routing decision, like `verb`); the `PromptSpec`/`PromptAnswer` payload stays opaque to it.
pub const PROMPT_CAP: &str = "prompt";

/// The reserved capability name for the **doctor/health** inventory (SPEC-0009 `CAP12`). A provider
/// **opts in** by answering a `Request` on this cap with a `CheckReport` payload; thepiad fans a
/// `cap: DOCTOR_CAP` request out to every registered provider and aggregates the reports so `the doctor`
/// renders one judged inventory. A provider that does not answer contributes nothing (silent default).
pub const DOCTOR_CAP: &str = "doctor";

/// The three message verbs (SPEC-0009 VERB), plus `Reply` for the correlated response (a reply is a
/// new one-way message matched by `corr`, VERB6) and `Cast` (fire-and-forget, VERB4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Verb {
    Request,
    Reply,
    Stream,
    Cancel,
    Cast,
}

/// An opaque **node identity** (SPEC-0009 `ADDR2`): the 32-byte ed25519 public key, byte-identical to an
/// iroh `NodeId`. `tractor`'s core treats it **opaquely** (iroh-free, `IMPL5`); the cli-side iroh transport
/// interprets it. Serializes as lowercase hex.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct NodeId(pub [u8; 32]);

impl NodeId {
    /// Lowercase hex (64 chars).
    pub fn to_hex(&self) -> String {
        use fmt::Write as _;
        let mut s = String::with_capacity(64);
        for b in self.0 {
            let _ = write!(s, "{b:02x}");
        }
        s
    }

    /// Parse 64 lowercase/uppercase hex chars into a `NodeId`; `None` if malformed.
    pub fn from_hex(s: &str) -> Option<Self> {
        if s.len() != 64 {
            return None;
        }
        let mut out = [0u8; 32];
        for (i, byte) in out.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
        }
        Some(NodeId(out))
    }
}

impl fmt::Debug for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "NodeId({})", self.to_hex())
    }
}

impl fmt::Display for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl Serialize for NodeId {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for NodeId {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        NodeId::from_hex(&s)
            .ok_or_else(|| serde::de::Error::custom("NodeId: expected 64 hex chars"))
    }
}

/// Where an actor lives (SPEC-0009 `ADDR2`): the local node, or a remote node by [`NodeId`]. `Local` is the
/// default and the common case (same-host in-process / local-socket legs); a `Node` selects the mesh
/// transport (`IMPL5`). Serializes as the string `"local"` or the node's hex, so it is one compact token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NodeRef {
    #[default]
    Local,
    Node(NodeId),
}

impl NodeRef {
    /// Whether this is the local node (used to omit `Local` from the wire, keeping a bare Address unchanged).
    pub fn is_local(&self) -> bool {
        matches!(self, NodeRef::Local)
    }
}

impl Serialize for NodeRef {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            NodeRef::Local => s.serialize_str("local"),
            NodeRef::Node(id) => s.serialize_str(&id.to_hex()),
        }
    }
}

impl<'de> Deserialize<'de> for NodeRef {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        if s == "local" {
            Ok(NodeRef::Local)
        } else {
            NodeId::from_hex(&s).map(NodeRef::Node).ok_or_else(|| {
                serde::de::Error::custom("NodeRef: expected \"local\" or 64 hex chars")
            })
        }
    }
}

/// An actor address (SPEC-0009 `ADDR2`). `actor` names the capability/command (a `Named` id); `node` is
/// which node it lives on (`Local` by default). A `Local` node is omitted from the wire, so a bare
/// `{actor}` Address is unchanged (backward-compatible, `WIRE6`), and the mesh transport (`IMPL5`) is
/// selected by a non-`Local` `node` without the sender branching on location (`ADDR1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Address {
    #[serde(default, skip_serializing_if = "NodeRef::is_local")]
    pub node: NodeRef,
    pub actor: String,
}

impl Address {
    /// A **local-node** address for `actor` (the common case).
    pub fn new(actor: impl Into<String>) -> Self {
        Self {
            node: NodeRef::Local,
            actor: actor.into(),
        }
    }

    /// An address for `actor` on a specific `node` (`ADDR2` remote).
    pub fn at(node: NodeRef, actor: impl Into<String>) -> Self {
        Self {
            node,
            actor: actor.into(),
        }
    }
}

/// The `WIRE1` envelope. `to`/`reply_to` are addresses, `corr` is the correlation token (unique among
/// the hub's in-flight requests to a provider), `verb` the message verb, `cap` the capability name
/// (the routing key), `payload` the serialized arguments / result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Envelope {
    pub v: u8,
    pub to: Address,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<Address>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub corr: Option<u64>,
    pub verb: Verb,
    pub cap: String,
    pub payload: Value,
}

impl Envelope {
    /// A request to capability `cap` carrying `payload`, replying to `reply_to` (the caller). `corr` is
    /// unset by the caller; the hub assigns it for the provider leg (VERB6).
    pub fn request(cap: impl Into<String>, payload: Value) -> Self {
        let cap = cap.into();
        Self {
            v: WIRE_V,
            to: Address::new(cap.clone()),
            reply_to: Some(Address::new("cli")),
            corr: None,
            verb: Verb::Request,
            cap,
            payload,
        }
    }

    /// The correlated reply to a request: same `corr`, carrying the result `payload`.
    pub fn reply(corr: u64, cap: impl Into<String>, payload: Value) -> Self {
        Self {
            v: WIRE_V,
            to: Address::new("cli"),
            reply_to: None,
            corr: Some(corr),
            verb: Verb::Reply,
            cap: cap.into(),
            payload,
        }
    }

    /// This envelope with `corr` set (the hub stamping the provider-leg correlation token).
    pub fn with_corr(mut self, corr: u64) -> Self {
        self.corr = Some(corr);
        self
    }

    /// A **stream** subscription request to `cap` (VERB2/`WIRE7`): like [`Envelope::request`] but
    /// `verb: Stream`, so the hub keeps the correlation open for N stream frames plus a terminal reply.
    pub fn subscribe(cap: impl Into<String>, payload: Value) -> Self {
        let cap = cap.into();
        Self {
            v: WIRE_V,
            to: Address::new(cap.clone()),
            reply_to: Some(Address::new("cli")),
            corr: None,
            verb: Verb::Stream,
            cap,
            payload,
        }
    }

    /// One intermediate **stream item** from a provider (VERB2/`WIRE7`): `verb: Stream` carrying the
    /// request's `corr`. The stream ends with an [`Envelope::reply`] on the same `corr` (the terminal).
    pub fn stream_frame(corr: u64, cap: impl Into<String>, payload: Value) -> Self {
        Self {
            v: WIRE_V,
            to: Address::new("cli"),
            reply_to: None,
            corr: Some(corr),
            verb: Verb::Stream,
            cap: cap.into(),
            payload,
        }
    }

    /// A provider→caller **prompt** on the live invocation `corr` (SPEC-0009 `WIRE8`): `verb: Request`,
    /// `cap: PROMPT_CAP`, carrying a `PromptSpec` payload. The hub reverse-delivers it to the parked
    /// caller of `corr` without releasing the correlation; the caller answers with [`Envelope::prompt_answer`].
    pub fn prompt(corr: u64, payload: Value) -> Self {
        Self {
            v: WIRE_V,
            to: Address::new("cli"),
            reply_to: None,
            corr: Some(corr),
            verb: Verb::Request,
            cap: PROMPT_CAP.to_string(),
            payload,
        }
    }

    /// The caller's **answer** to a `WIRE8` prompt on the live invocation `corr`: `verb: Reply`,
    /// `cap: PROMPT_CAP`, carrying a `PromptAnswer` payload. The hub forwards it to `corr`'s owning
    /// provider without releasing the correlation (the `cap: PROMPT_CAP` marker keeps it off the terminal
    /// path).
    pub fn prompt_answer(corr: u64, payload: Value) -> Self {
        Self {
            v: WIRE_V,
            to: Address::new("provider"),
            reply_to: None,
            corr: Some(corr),
            verb: Verb::Reply,
            cap: PROMPT_CAP.to_string(),
            payload,
        }
    }

    /// **Cancel** an in-flight request/stream by its `corr` (VERB3/`WIRE7`). The hub forwards it to the
    /// owning provider and resolves the caller terminally; routing no further frames for that `corr`.
    pub fn cancel(corr: u64, cap: impl Into<String>) -> Self {
        let cap = cap.into();
        Self {
            v: WIRE_V,
            to: Address::new(cap.clone()),
            reply_to: None,
            corr: Some(corr),
            verb: Verb::Cancel,
            cap,
            payload: Value::Null,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn request_round_trips_through_json() {
        let e = Envelope::request("chat", json!({ "text": "ping" }));
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(v["v"], 1);
        assert_eq!(v["cap"], "chat");
        assert_eq!(v["to"]["actor"], "chat");
        assert_eq!(v["verb"], "request");
        assert!(v.get("corr").is_none(), "unset corr is omitted");
        let back: Envelope = serde_json::from_value(v).unwrap();
        assert_eq!(back.cap, "chat");
        assert_eq!(back.payload["text"], "ping");
    }

    #[test]
    fn reply_carries_corr_and_payload() {
        let e = Envelope::reply(7, "chat", json!("pong"));
        assert_eq!(e.corr, Some(7));
        assert_eq!(e.verb, Verb::Reply);
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(v["corr"], 7);
        assert_eq!(v["payload"], "pong");
    }

    #[test]
    fn with_corr_stamps_the_token() {
        let e = Envelope::request("chat", json!(null)).with_corr(42);
        assert_eq!(e.corr, Some(42));
    }

    #[test]
    fn deserialize_ignores_unknown_fields_like_op() {
        // The CLI->hub frame adds `op:"invoke"` for edge routing; it must not break envelope decoding.
        let v = json!({
            "op": "invoke", "v": 1, "to": {"actor": "chat"}, "verb": "request",
            "cap": "chat", "payload": {"text": "hi"}
        });
        let e: Envelope = serde_json::from_value(v).unwrap();
        assert_eq!(e.cap, "chat");
    }
}
