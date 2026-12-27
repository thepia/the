//! `the agents audit` (SPEC-0012 AUD2): cross-check what an assistant **actually loads**, by invoking the
//! assistant's own CLI, against the configured source. The map-derived view (`the agents lint`, AUD1)
//! says what the source *projects*; this says what the assistant *reports*, and surfaces the difference.
//!
//! Registry-driven (one descriptor row per assistant, the metadata-table norm), not scattered match arms.
//! The premise is asymmetric in reality (verified 2026-12-27, WORK-0123): Gemini exposes
//! `gemini skills list` (parseable), while Claude Code exposes no list of the skills/agents it loads. An
//! assistant with no list command carries a `None` invocation and is reported as **unavailable**, never
//! faked.

use std::path::PathBuf;

use the_skills::sync::{LinkState, Source};

/// One item an assistant reports that it loads (a skill, with where it resolves from).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedItem {
    pub name: String,
    pub enabled: bool,
    pub location: PathBuf,
}

/// How to audit one assistant: the CLI invocation that lists what it loads, and the parser for its
/// output. `list_cmd: None` means the assistant exposes no such command (not auditable via CLI today).
pub struct AuditDescriptor {
    pub assistant_id: &'static str,
    /// The argv to list loaded items, or `None` if the CLI has no list command.
    pub list_cmd: Option<&'static [&'static str]>,
    /// Parse the command's stdout into the common row shape.
    pub parse: fn(&str) -> Vec<LoadedItem>,
}

/// The per-assistant audit registry. Each row is verified on a real machine before it is trusted
/// (SPEC-0012 MAP5); the mirror of the `assistants/` spec registry (WORK-0123).
pub const AUDITORS: &[AuditDescriptor] = &[
    AuditDescriptor {
        assistant_id: "gemini",
        list_cmd: Some(&["gemini", "skills", "list"]),
        parse: parse_gemini_skills,
    },
    AuditDescriptor {
        // Claude Code 2.1.258+ exposes no command to list the skills/agents it loads (`claude agents`
        // is background sessions). Not auditable via CLI; use `the agents lint` (the map view) instead.
        assistant_id: "claude",
        list_cmd: None,
        parse: parse_none,
    },
];

/// Look up the audit descriptor for an assistant id.
pub fn auditor(assistant_id: &str) -> Option<&'static AuditDescriptor> {
    AUDITORS.iter().find(|a| a.assistant_id == assistant_id)
}

fn parse_none(_: &str) -> Vec<LoadedItem> {
    Vec::new()
}

/// Parse `gemini skills list` output. Each item is a top-level `>name< [Enabled|Disabled]` line followed
/// by indented `Description:` / `Location: <abs path>` lines; trust warnings and the header are ignored.
pub fn parse_gemini_skills(out: &str) -> Vec<LoadedItem> {
    let mut items = Vec::new();
    let mut current: Option<(String, bool)> = None;
    for line in out.lines() {
        let indented = line.starts_with(char::is_whitespace);
        if indented {
            if let Some(rest) = line.trim_start().strip_prefix("Location:")
                && let Some((name, enabled)) = current.take()
            {
                items.push(LoadedItem {
                    name,
                    enabled,
                    location: PathBuf::from(rest.trim()),
                });
            }
        } else if let Some(parsed) = parse_name_state(line) {
            current = Some(parsed);
        }
    }
    items
}

/// Parse a `name [Enabled]` / `name [Disabled]` header line. `None` for any other line (header, blank).
fn parse_name_state(line: &str) -> Option<(String, bool)> {
    let line = line.trim_end();
    let inner = line.strip_suffix(']')?;
    let open = inner.rfind(" [")?;
    let enabled = match &inner[open + 2..] {
        "Enabled" => true,
        "Disabled" => false,
        _ => return None,
    };
    let name = inner[..open].trim();
    (!name.is_empty()).then(|| (name.to_string(), enabled))
}

/// The audit verdict for one reported item: its state against the source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Audited {
    pub item: LoadedItem,
    pub state: LinkState,
}

/// Cross-check reported items against the source: classify each by where it resolves (managed if inside
/// the source, else foreign), preserving its enabled flag. The caller adds the inverse direction (source
/// items the assistant did not report) from the source listing.
pub fn cross_check(items: Vec<LoadedItem>, source: Option<&Source>) -> Vec<Audited> {
    items
        .into_iter()
        .map(|item| {
            let canonical =
                std::fs::canonicalize(&item.location).unwrap_or_else(|_| item.location.clone());
            let state = LinkState::classify(&canonical, true, source);
            Audited { item, state }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
Skipping project agents due to untrusted folder. To enable, ensure that the project root is trusted.
Discovered Agent Skills:

actor-ai [Enabled]
  Description: Doctrine for organizing an AI system.
  Location:    /Users/x/.agents/skills/actor-ai/SKILL.md

legacy-helper [Disabled]
  Description: An old one.
  Location:    /Users/x/.claude/skills/legacy-helper/SKILL.md
";

    #[test]
    fn parses_gemini_skills_list_with_state_and_location() {
        let items = parse_gemini_skills(SAMPLE);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].name, "actor-ai");
        assert!(items[0].enabled);
        assert_eq!(
            items[0].location,
            PathBuf::from("/Users/x/.agents/skills/actor-ai/SKILL.md")
        );
        assert_eq!(items[1].name, "legacy-helper");
        assert!(!items[1].enabled);
    }

    #[test]
    fn ignores_warnings_and_header_lines() {
        assert!(parse_gemini_skills("just a warning\nDiscovered Agent Skills:\n").is_empty());
        assert!(parse_none(SAMPLE).is_empty());
    }

    #[test]
    fn cross_check_classifies_location_against_source() {
        // A source rooted at a real temp dir; one item inside it (managed), one outside (foreign).
        let base = std::env::temp_dir().join(format!("the-agents-audit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join(".agents");
        std::fs::create_dir_all(root.join("skills/in")).unwrap();
        std::fs::write(root.join("skills/in/SKILL.md"), b"x").unwrap();
        let outside = base.join("other");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("SKILL.md"), b"x").unwrap();
        let src = Source::at(&root).unwrap();

        let items = vec![
            LoadedItem {
                name: "in".into(),
                enabled: true,
                location: root.join("skills/in/SKILL.md"),
            },
            LoadedItem {
                name: "out".into(),
                enabled: true,
                location: outside.join("SKILL.md"),
            },
        ];
        let audited = cross_check(items, Some(&src));
        assert_eq!(audited[0].state, LinkState::Managed);
        assert_eq!(audited[1].state, LinkState::Foreign);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn registry_covers_gemini_and_marks_claude_unavailable() {
        assert!(auditor("gemini").unwrap().list_cmd.is_some());
        assert!(auditor("claude").unwrap().list_cmd.is_none());
        assert!(auditor("nope").is_none());
    }
}
