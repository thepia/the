//! Grant (and revoke) an assistant read access to the shared source repo (SPEC-0012).
//!
//! The source is projected into an assistant's config dir through symlinks, so the linked skills and
//! agents resolve to their canonical `<source>/...` path, which is outside the assistant's default
//! allow-scope. The assistant must be told that path is readable, or it cannot load the shared content
//! (observed: Gemini blocked on `~/.agents`). Each grant is idempotent (never duplicates an entry) and
//! reversible (revoke removes exactly what grant added), and edits are written atomically.
//!
//! - **Claude Code** (`<home>/.claude/settings.json`): add the source root to
//!   `permissions.additionalDirectories` and a `Read(//<source>/**)` rule to `permissions.allow`.
//! - **Gemini / Antigravity** (`<home>/.gemini/trustedFolders.json`): add the source root as a
//!   `"TRUST_FOLDER"` entry.

use std::io;
use std::path::Path;

use command::diag::{Diagnostic, Exit};
use serde_json::{Map, Value};

/// What a grant or revoke did to the settings file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantOutcome {
    /// The settings file was created or edited.
    Changed,
    /// The entry was already present (grant) or already absent (revoke): nothing to do.
    Unchanged,
    /// The assistant is not set up on this machine (its config dir is absent), so nothing was done.
    NotInstalled,
}

/// A user note for a grant: what changed, for `<assistant>` reading `source`.
pub fn grant_note(assistant: &str, outcome: GrantOutcome, source: &Path) -> Diagnostic {
    let code = "grant";
    match outcome {
        GrantOutcome::Changed => Diagnostic::note(
            code,
            format!("granted {assistant} read access to {}", source.display()),
        ),
        GrantOutcome::Unchanged => Diagnostic::note(
            code,
            format!(
                "{assistant} already has read access to {}",
                source.display()
            ),
        ),
        GrantOutcome::NotInstalled => Diagnostic::note(
            code,
            format!("{assistant} is not set up on this machine; nothing to grant"),
        ),
    }
}

/// A user note for a revoke.
pub fn revoke_note(assistant: &str, outcome: GrantOutcome) -> Diagnostic {
    let code = "revoke";
    match outcome {
        GrantOutcome::Changed => Diagnostic::note(
            code,
            format!("revoked {assistant}'s read access to the source repo"),
        ),
        GrantOutcome::Unchanged | GrantOutcome::NotInstalled => {
            Diagnostic::note(code, format!("{assistant} had no source grant to remove"))
        }
    }
}

/// Map a settings-edit IO error to a user-facing diagnostic.
pub fn edit_error(assistant: &str, e: io::Error) -> Diagnostic {
    Diagnostic::error(
        "grant-failed",
        format!("could not update {assistant} settings"),
    )
    .cause(e.to_string())
    .help("check the settings file is valid JSON and writable")
    .exit(Exit::Generic)
}

/// Claude Code's allow-rule for a source root, in its glob form (a leading `//` marks an absolute
/// path): `Read(//Users/you/.agents/**)`.
fn claude_allow_rule(source: &Path) -> String {
    format!("Read(/{}/**)", source.display())
}

/// Grant Claude Code read access to `source` under `home` (`<home>/.claude/settings.json`).
pub fn grant_claude(home: &Path, source: &Path) -> io::Result<GrantOutcome> {
    edit_claude(home, source, true)
}

/// Revoke the Claude Code grant for `source` (exactly what [`grant_claude`] added).
pub fn revoke_claude(home: &Path, source: &Path) -> io::Result<GrantOutcome> {
    edit_claude(home, source, false)
}

fn edit_claude(home: &Path, source: &Path, add: bool) -> io::Result<GrantOutcome> {
    let dir = home.join(".claude");
    if !dir.is_dir() {
        return Ok(GrantOutcome::NotInstalled);
    }
    let path = dir.join("settings.json");
    let mut doc = read_json_object(&path)?;
    let dir_entry = source.display().to_string();
    let rule = claude_allow_rule(source);

    let perms = object_entry(&mut doc, "permissions")?;
    let changed_dir = set_in_array(perms, "additionalDirectories", &dir_entry, add);
    let changed_rule = set_in_array(perms, "allow", &rule, add);
    if !(changed_dir || changed_rule) {
        return Ok(GrantOutcome::Unchanged);
    }
    write_json(&path, &Value::Object(doc))?;
    Ok(GrantOutcome::Changed)
}

/// Grant Gemini/Antigravity read access to `source` under `home`
/// (`<home>/.gemini/trustedFolders.json`).
pub fn grant_gemini(home: &Path, source: &Path) -> io::Result<GrantOutcome> {
    edit_gemini(home, source, true)
}

/// Revoke the Gemini grant for `source`.
pub fn revoke_gemini(home: &Path, source: &Path) -> io::Result<GrantOutcome> {
    edit_gemini(home, source, false)
}

fn edit_gemini(home: &Path, source: &Path, add: bool) -> io::Result<GrantOutcome> {
    let dir = home.join(".gemini");
    if !dir.is_dir() {
        return Ok(GrantOutcome::NotInstalled);
    }
    let path = dir.join("trustedFolders.json");
    let mut doc = read_json_object(&path)?;
    let key = source.display().to_string();
    let present = doc.get(&key).and_then(Value::as_str) == Some("TRUST_FOLDER");
    let changed = if add {
        if present {
            false
        } else {
            doc.insert(key, Value::String("TRUST_FOLDER".into()));
            true
        }
    } else {
        doc.remove(&key).is_some()
    };
    if !changed {
        return Ok(GrantOutcome::Unchanged);
    }
    write_json(&path, &Value::Object(doc))?;
    Ok(GrantOutcome::Changed)
}

/// Whether Claude's settings already grant read access to `source` (both the directory entry and the
/// allow rule). Used by the subject probe.
pub fn claude_granted(home: &Path, source: &Path) -> bool {
    let Ok(doc) = read_json_object(&home.join(".claude").join("settings.json")) else {
        return false;
    };
    let perms = doc.get("permissions").and_then(Value::as_object);
    let has = |key: &str, item: &str| {
        perms
            .and_then(|p| p.get(key))
            .and_then(Value::as_array)
            .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(item)))
    };
    has("additionalDirectories", &source.display().to_string())
        && has("allow", &claude_allow_rule(source))
}

/// Whether Gemini already trusts `source`.
pub fn gemini_granted(home: &Path, source: &Path) -> bool {
    let Ok(doc) = read_json_object(&home.join(".gemini").join("trustedFolders.json")) else {
        return false;
    };
    doc.get(&source.display().to_string())
        .and_then(Value::as_str)
        == Some("TRUST_FOLDER")
}

/// Read a JSON object from `path`, or an empty object if the file is absent or empty. Errors if the file
/// exists but does not parse, or parses to a non-object (so a malformed settings file is surfaced, never
/// silently overwritten).
fn read_json_object(path: &Path) -> io::Result<Map<String, Value>> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(e),
    };
    if text.trim().is_empty() {
        return Ok(Map::new());
    }
    match serde_json::from_str(&text) {
        Ok(Value::Object(m)) => Ok(m),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is not a JSON object", path.display()),
        )),
        Err(e) => Err(io::Error::new(io::ErrorKind::InvalidData, e)),
    }
}

/// Borrow (creating if needed) the object at `doc[key]`. Errors if a non-object value already sits there.
fn object_entry<'a>(
    doc: &'a mut Map<String, Value>,
    key: &str,
) -> io::Result<&'a mut Map<String, Value>> {
    let slot = doc
        .entry(key.to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    slot.as_object_mut().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("`{key}` is present but is not a JSON object"),
        )
    })
}

/// Add or remove `item` in the string array at `obj[key]` (creating the array when adding). Returns true
/// if the array changed.
fn set_in_array(obj: &mut Map<String, Value>, key: &str, item: &str, add: bool) -> bool {
    if add {
        let arr = obj
            .entry(key.to_string())
            .or_insert_with(|| Value::Array(Vec::new()));
        let Some(items) = arr.as_array_mut() else {
            // A non-array value sits here; replace it with a fresh array holding the item.
            *arr = Value::Array(vec![Value::String(item.to_string())]);
            return true;
        };
        if items.iter().any(|v| v.as_str() == Some(item)) {
            return false;
        }
        items.push(Value::String(item.to_string()));
        true
    } else if let Some(items) = obj.get_mut(key).and_then(Value::as_array_mut) {
        let before = items.len();
        items.retain(|v| v.as_str() != Some(item));
        items.len() != before
    } else {
        false
    }
}

/// Write `value` to `path` as pretty JSON, atomically (temp file + rename), creating parent dirs.
fn write_json(path: &Path, value: &Value) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut text = serde_json::to_string_pretty(value)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    text.push('\n');
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home(tag: &str) -> std::path::PathBuf {
        let h = std::env::temp_dir().join(format!("the-use-grant-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&h);
        h
    }

    #[test]
    fn claude_grant_is_idempotent_and_reversible() {
        let h = home("claude");
        std::fs::create_dir_all(h.join(".claude")).unwrap();
        // Preserve a pre-existing user setting and an unrelated allow rule.
        std::fs::write(
            h.join(".claude/settings.json"),
            "{\"permissions\":{\"allow\":[\"Read(//tmp/**)\"]},\"ui\":{\"theme\":\"dark\"}}",
        )
        .unwrap();
        let src = Path::new("/Users/x/.agents");

        assert_eq!(grant_claude(&h, src).unwrap(), GrantOutcome::Changed);
        assert_eq!(grant_claude(&h, src).unwrap(), GrantOutcome::Unchanged); // idempotent
        assert!(claude_granted(&h, src));
        let doc = read_json_object(&h.join(".claude/settings.json")).unwrap();
        // Unrelated settings and the prior allow rule survive.
        assert_eq!(doc["ui"]["theme"], "dark");
        let allow = doc["permissions"]["allow"].as_array().unwrap();
        assert!(allow.iter().any(|v| v == "Read(//tmp/**)"));
        assert!(allow.iter().any(|v| v == "Read(//Users/x/.agents/**)"));

        assert_eq!(revoke_claude(&h, src).unwrap(), GrantOutcome::Changed);
        assert_eq!(revoke_claude(&h, src).unwrap(), GrantOutcome::Unchanged);
        assert!(!claude_granted(&h, src));
        // Revoke removed only our entries; the user's rule remains.
        let doc = read_json_object(&h.join(".claude/settings.json")).unwrap();
        let allow = doc["permissions"]["allow"].as_array().unwrap();
        assert!(allow.iter().any(|v| v == "Read(//tmp/**)"));
        assert!(!allow.iter().any(|v| v == "Read(//Users/x/.agents/**)"));
        let _ = std::fs::remove_dir_all(&h);
    }

    #[test]
    fn gemini_grant_is_idempotent_and_reversible() {
        let h = home("gemini");
        std::fs::create_dir_all(h.join(".gemini")).unwrap();
        std::fs::write(
            h.join(".gemini/trustedFolders.json"),
            "{\"/some/project\":\"TRUST_FOLDER\"}",
        )
        .unwrap();
        let src = Path::new("/Users/x/.agents");

        assert_eq!(grant_gemini(&h, src).unwrap(), GrantOutcome::Changed);
        assert_eq!(grant_gemini(&h, src).unwrap(), GrantOutcome::Unchanged);
        assert!(gemini_granted(&h, src));
        let doc = read_json_object(&h.join(".gemini/trustedFolders.json")).unwrap();
        assert_eq!(doc["/some/project"], "TRUST_FOLDER"); // existing trust preserved

        assert_eq!(revoke_gemini(&h, src).unwrap(), GrantOutcome::Changed);
        assert!(!gemini_granted(&h, src));
        assert!(
            read_json_object(&h.join(".gemini/trustedFolders.json")).unwrap()["/some/project"]
                == "TRUST_FOLDER"
        );
        let _ = std::fs::remove_dir_all(&h);
    }

    #[test]
    fn not_installed_when_the_assistant_dir_is_absent() {
        let h = home("absent");
        std::fs::create_dir_all(&h).unwrap();
        let src = Path::new("/Users/x/.agents");
        assert_eq!(grant_claude(&h, src).unwrap(), GrantOutcome::NotInstalled);
        assert_eq!(grant_gemini(&h, src).unwrap(), GrantOutcome::NotInstalled);
        let _ = std::fs::remove_dir_all(&h);
    }
}
