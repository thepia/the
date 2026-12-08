//! The daemon **manifest contract** (SPEC-0009 `CAP3`; the identify layer of WORK-0073). A provider
//! daemon embeds a manifest in a dedicated binary section so a host can read, **without executing it**,
//! whether it is a thepia-compatible daemon and what command(s) it claims to provide. This module owns
//! the *contract* (the versioned section format + the `Manifest` type + emit/parse); reading the
//! section out of a binary file is [`crate::sniff`] (behind the `sniff` feature). Trust (is this binary
//! signed by an allowed identity) is **not** here, it is the proprietary host layer's job (IMPL4).
//!
//! The manifest is identification, **not** a security boundary: anyone can stamp the section, so it
//! answers "is this a thepia daemon and what does it claim" for compat-gating, and the authenticate /
//! handshake layers (host side) establish trust.
//!
//! Section bytes (a versioned wire format, so old binaries stay distinguishable):
//!
//! ```text
//! [0..6]  magic  = b"THEPIA"
//! [6]     format = FORMAT_VERSION (currently 1)
//! [7..]   body   = JSON { "proto": <u32>, "commands": [<string>, ...] }
//! ```

use serde::{Deserialize, Serialize};

/// The 6-byte magic that opens the manifest section.
pub const MAGIC: &[u8; 6] = b"THEPIA";
/// The section **format** version (the encoding of these bytes), bumped if the framing changes.
pub const FORMAT_VERSION: u8 = 1;
/// The canonical section name a daemon embeds the manifest under, per platform. Mach-O is
/// `segment,section`; ELF is a note-style section name.
pub const MACHO_SECTION: &str = "__THEPIA,__manifest";
/// The ELF section name (Linux).
pub const ELF_SECTION: &str = ".note.thepia.manifest";

/// What a provider daemon declares about itself, statically (`CAP3`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    /// The actor-protocol version it implements (SPEC-0009 `WIRE_V`), for ABI-compat gating.
    pub proto: u32,
    /// The command(s) it will register with the hub once running.
    pub commands: Vec<String>,
}

/// Why a byte blob is not a valid manifest section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestError {
    /// The leading magic did not match (not a thepia manifest section).
    BadMagic,
    /// The section is too short to carry magic + format byte.
    TooShort,
    /// The format byte names a version this build does not understand.
    UnsupportedFormat(u8),
    /// The JSON body did not parse into a [`Manifest`].
    BadBody,
}

impl std::fmt::Display for ManifestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ManifestError::BadMagic => write!(f, "not a thepia manifest (bad magic)"),
            ManifestError::TooShort => write!(f, "manifest section too short"),
            ManifestError::UnsupportedFormat(v) => {
                write!(
                    f,
                    "unsupported manifest format version {v} (this build understands {FORMAT_VERSION})"
                )
            }
            ManifestError::BadBody => write!(f, "manifest body is not valid JSON"),
        }
    }
}

impl std::error::Error for ManifestError {}

impl Manifest {
    /// A manifest for the current actor protocol, declaring `commands`.
    pub fn new(commands: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            proto: crate::WIRE_V as u32,
            commands: commands.into_iter().map(Into::into).collect(),
        }
    }

    /// Serialize to the section bytes a daemon embeds (magic + format + JSON body).
    pub fn to_section_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(32);
        out.extend_from_slice(MAGIC);
        out.push(FORMAT_VERSION);
        // Body cannot fail: Manifest is plain data.
        out.extend_from_slice(&serde_json::to_vec(self).unwrap_or_default());
        out
    }

    /// Parse section bytes read from a binary. Validates magic + format version before the body, so a
    /// foreign or stale section is a precise error, never a mis-decode.
    pub fn parse(bytes: &[u8]) -> Result<Manifest, ManifestError> {
        if bytes.len() < MAGIC.len() + 1 {
            return Err(ManifestError::TooShort);
        }
        if &bytes[..MAGIC.len()] != MAGIC {
            return Err(ManifestError::BadMagic);
        }
        let format = bytes[MAGIC.len()];
        if format != FORMAT_VERSION {
            return Err(ManifestError::UnsupportedFormat(format));
        }
        let body = &bytes[MAGIC.len() + 1..];
        serde_json::from_slice(body).map_err(|_| ManifestError::BadBody)
    }
}

/// Emit the `#[used]` `#[link_section]` static that embeds a daemon's manifest in its binary, so a host
/// can sniff it without executing the daemon (`CAP3`). Call once at a provider bin's top level:
///
/// ```ignore
/// tractor::embed_manifest!(["chat"]);
/// ```
///
/// `#[used]` keeps the linker from dropping the otherwise-unreferenced static. The byte array is built
/// at compile time from the magic + format + a hand-written JSON body (a macro cannot call
/// [`Manifest::to_section_bytes`] in a const), so the macro and [`Manifest::parse`] must agree on the
/// format, which the round-trip conformance test pins.
#[macro_export]
macro_rules! embed_manifest {
    ([$($cmd:literal),* $(,)?]) => {
        #[used]
        #[cfg_attr(target_os = "macos", unsafe(link_section = "__THEPIA,__manifest"))]
        #[cfg_attr(target_os = "linux", unsafe(link_section = ".note.thepia.manifest"))]
        static THEPIA_MANIFEST: [u8; {
            // magic(6) + format(1) + body length, computed from the same body string built below.
            let body = concat!("{\"proto\":", 1, ",\"commands\":[",
                $crate::embed_manifest!(@csv $($cmd),*), "]}");
            6 + 1 + body.len()
        }] = {
            // Rebuild the bytes as a const array: magic, format, then the JSON body.
            const BODY: &str = concat!("{\"proto\":", 1, ",\"commands\":[",
                $crate::embed_manifest!(@csv $($cmd),*), "]}");
            const MAGIC_LEN: usize = 6;
            const N: usize = MAGIC_LEN + 1 + BODY.len();
            let mut arr = [0u8; N];
            arr[0] = b'T'; arr[1] = b'H'; arr[2] = b'E'; arr[3] = b'P'; arr[4] = b'I'; arr[5] = b'A';
            arr[6] = 1; // FORMAT_VERSION
            let body = BODY.as_bytes();
            let mut i = 0;
            while i < body.len() {
                arr[MAGIC_LEN + 1 + i] = body[i];
                i += 1;
            }
            arr
        };
    };
    // Join command literals into a quoted, comma-separated JSON array body.
    (@csv $first:literal $(, $rest:literal)*) => {
        concat!("\"", $first, "\"" $(, ",\"", $rest, "\"")*)
    };
    (@csv) => { "" };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_through_section_bytes() {
        let m = Manifest::new(["chat", "adder"]);
        let bytes = m.to_section_bytes();
        assert_eq!(&bytes[..6], MAGIC);
        assert_eq!(bytes[6], FORMAT_VERSION);
        assert_eq!(Manifest::parse(&bytes).unwrap(), m);
    }

    #[test]
    fn new_stamps_the_current_protocol_version() {
        assert_eq!(Manifest::new(["chat"]).proto, crate::WIRE_V as u32);
    }

    #[test]
    fn parse_rejects_foreign_and_stale_sections() {
        assert_eq!(
            Manifest::parse(b"nope").unwrap_err(),
            ManifestError::TooShort
        );
        assert_eq!(
            Manifest::parse(b"NOTTHEPIA...").unwrap_err(),
            ManifestError::BadMagic
        );
        let mut bytes = Manifest::new(["chat"]).to_section_bytes();
        bytes[6] = 99; // a future format version
        assert_eq!(
            Manifest::parse(&bytes).unwrap_err(),
            ManifestError::UnsupportedFormat(99)
        );
    }

    /// The macro and `parse` must agree on the byte format. Build the bytes the macro would emit for
    /// `["chat"]` by hand and confirm they parse back to the same manifest.
    #[test]
    fn macro_body_format_matches_parse() {
        // The exact body the macro's `@csv` + concat produces for ["chat"].
        let body = r#"{"proto":1,"commands":["chat"]}"#;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(MAGIC);
        bytes.push(FORMAT_VERSION);
        bytes.extend_from_slice(body.as_bytes());
        assert_eq!(Manifest::parse(&bytes).unwrap(), Manifest::new(["chat"]));
    }
}
