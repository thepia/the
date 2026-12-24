//! Fix advice (WORK-0012 Phase 1, FIX4): classify each detected skill issue by how safely it can be
//! repaired and recommend an approach. **Write-nothing** — this plans and explains fixes, it never
//! applies them (applying is Phase 2's `--fix`). The class tells a user or a coding agent which issues
//! are mechanical, which need a human decision, and which are advice-only.
//!
//! No advice ever fabricates content: a missing or over-long `description`, a security finding, a
//! broken link are all [`FixClass::Manual`] (the no-dummy-values norm — a value a tool cannot derive
//! losslessly is for a human to author). Only a deterministic, lossless edit is [`FixClass::Auto`].
//!
//! The classification follows the biome/ruff safe-vs-unsafe split and is kept **separate from
//! presentation** (the subcommand rule): [`plan_advice`] is pure and testable; `cmd.rs` renders it.

use std::path::PathBuf;

use crate::parse::{Problem, name_format_ok};
use crate::resolve::{Skill, Status};

/// How safely an issue can be repaired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixClass {
    /// Deterministic and lossless: safe to apply automatically (a future `--fix`).
    Auto,
    /// Identity-changing or needing a choice: applied only behind a future `--fix --unsafe`.
    Assisted,
    /// Advice only — no safe mechanical edit exists; a human (or agent) must decide and author it.
    Manual,
}

impl FixClass {
    pub fn as_str(self) -> &'static str {
        match self {
            FixClass::Auto => "auto",
            FixClass::Assisted => "assisted",
            FixClass::Manual => "manual",
        }
    }
}

/// One issue's repair advice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Advice {
    /// The skill the issue belongs to (its displayed name).
    pub skill: String,
    /// The skill's SKILL.md path.
    pub path: PathBuf,
    /// The diagnostic code the advice is for.
    pub code: &'static str,
    pub class: FixClass,
    /// The recommended approach.
    pub strategy: String,
}

impl Advice {
    /// Whether the fix is safe to apply without `--unsafe` (i.e. [`FixClass::Auto`]).
    pub fn safe(&self) -> bool {
        self.class == FixClass::Auto
    }
}

/// Plan repair advice for every issue in `skills`, one [`Advice`] per distinct (skill, code). Pure:
/// it reads the already-computed verdicts and lint problems and classifies them, touching nothing.
pub fn plan_advice(skills: &[&Skill]) -> Vec<Advice> {
    let mut out = Vec::new();
    for s in skills {
        let name = s.parsed.str_field("name").filter(|n| !n.is_empty());
        let push = |out: &mut Vec<Advice>,
                    seen: &mut Vec<&'static str>,
                    code: &'static str,
                    problem: Option<&Problem>| {
            if seen.contains(&code) {
                return;
            }
            seen.push(code);
            out.push(Advice {
                skill: s.name.clone(),
                path: s.path.clone(),
                code,
                class: classify(code, name, s.parsed.str_field("description")),
                strategy: strategy(code, name, s.parsed.str_field("description"), problem),
            });
        };
        let mut seen: Vec<&'static str> = Vec::new();
        // Agent-breaking / can't-tell verdicts carry the actionable problem.
        for v in &s.agents {
            if let Status::Skipped(p) | Status::Unknown(p) = &v.status {
                push(&mut out, &mut seen, p.code, Some(p));
            }
        }
        if s.agents
            .iter()
            .any(|v| matches!(v.status, Status::Conflict { .. }))
        {
            push(&mut out, &mut seen, "skill-conflict", None);
        }
        if !s.claude_alias_with.is_empty() {
            push(&mut out, &mut seen, "claude-alias-collision", None);
        }
        for p in &s.lint {
            push(&mut out, &mut seen, p.code, Some(p));
        }
    }
    out
}

/// The repair class for `code`, given the skill's `name` and `description`. Two codes depend on the
/// value: a purely-uppercase name lowercases losslessly (`Auto`) where any other malformation needs a
/// human-chosen replacement (`Assisted`), and angle brackets are `Auto` when all of them have a plain
/// equivalent.
fn classify(code: &str, name: Option<&str>, description: Option<&str>) -> FixClass {
    match code {
        "description-angle-brackets" if description.is_some_and(brackets_fixable) => FixClass::Auto,
        "name-format" if lowercasing_fixes_name(name) => FixClass::Auto,
        "name-format" | "name-mismatch" | "name-missing" => FixClass::Assisted,
        _ => FixClass::Manual,
    }
}

/// True when the name's only format violation is uppercase ASCII letters, so lowercasing it yields a
/// valid name with no other change (the lossless `Auto` case).
fn lowercasing_fixes_name(name: Option<&str>) -> bool {
    let Some(name) = name else { return false };
    let lower = name.to_ascii_lowercase();
    lower != name && name_format_ok(&lower)
}

/// The recommended approach for `code`. Where a [`Problem`] exists its `fix` is the base guidance; the
/// `Auto` name-format case names the exact lowercased value, and the cross-skill codes
/// (`skill-conflict`, `claude-alias-collision`) carry their own advice since they have no single
/// `Problem`.
fn strategy(
    code: &str,
    name: Option<&str>,
    description: Option<&str>,
    problem: Option<&Problem>,
) -> String {
    match code {
        "description-angle-brackets" if description.is_some_and(brackets_fixable) => {
            "`--fix` writes a `<name>` in a path or command as `{name}`, and arrows or comparisons as single characters"
                .to_owned()
        }
        "name-format" if lowercasing_fixes_name(name) => {
            let lower = name.unwrap_or_default().to_ascii_lowercase();
            format!("lowercase `name:` to `{lower}` (the only issue is capitalisation)")
        }
        "skill-conflict" => {
            "rename all but one of the duplicate-named skills to a unique `name:`, or remove the duplicates".to_owned()
        }
        "claude-alias-collision" => {
            "give each skill a unique `name:` (ideally its directory name), or remove `name:`".to_owned()
        }
        _ => problem
            .map(|p| p.fix.to_owned())
            .unwrap_or_else(|| "no automatic fix; review and correct manually".to_owned()),
    }
}

/// A concrete, deterministic single-line edit for an editor quick-fix (an LSP code action). Unlike
/// [`Advice`] (which only classifies and explains), this is directly applicable: replace the whole of
/// 1-based `line` with `new_line`. Produced only for losslessly-repairable shapes, so applying it never
/// fabricates content (the no-dummy-values norm): it only re-shapes text the author already wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineEdit {
    /// 1-based line to replace in full.
    pub line: usize,
    /// The replacement line (no trailing newline).
    pub new_line: String,
}

/// Quick-fix for the most common `frontmatter-invalid` cause: an unquoted scalar value that itself
/// contains `: ` (colon-space) or a trailing colon, which YAML reads as a nested mapping and rejects
/// with *"mapping values are not allowed in this context"*. The lossless fix is to double-quote the
/// value. Returns `None` unless `line` (1-based) is exactly that shape — a plain `key: value` whose
/// unquoted value carries the offending colon and is not already quoted — so the action is offered only
/// when it is both safe and correct. `url: https://x` (colon not followed by space) is valid YAML and is
/// deliberately not matched.
pub fn quote_value_fix(text: &str, line: usize) -> Option<LineEdit> {
    let raw = text.lines().nth(line.checked_sub(1)?)?;
    let indent_len = raw.len() - raw.trim_start().len();
    let (indent, rest) = raw.split_at(indent_len);
    // The first colon splits key from value; a plain top-level key is alphanumerics/`-`/`_` only.
    let (key, value) = rest.split_once(':')?;
    let key = key.trim_end();
    if key.is_empty()
        || !key
            .chars()
            .all(|c| c.is_alphanumeric() || c == '-' || c == '_')
    {
        return None;
    }
    let value = value.trim();
    // The trigger is a colon followed by a space, or a trailing colon — the nested-mapping ambiguity. A
    // bare `foo:bar` / `http://x` colon (not followed by space) is valid YAML and is not this error.
    if value.is_empty() || !(value.contains(": ") || value.ends_with(':')) {
        return None;
    }
    // Already quoted (single or double quotes wrapping the whole value): quoting is not the fix.
    let wrapped =
        |q: char| value.starts_with(q) && value.ends_with(q) && value.chars().count() >= 2;
    if wrapped('"') || wrapped('\'') {
        return None;
    }
    // Double-quote the value, escaping `\` then `"` so the quoted scalar is valid YAML.
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    Some(LineEdit {
        line,
        new_line: format!("{indent}{key}: \"{escaped}\""),
    })
}

/// Apply the available deterministic frontmatter fixes to `text`, returning the fixed text and the
/// 1-based lines fixed, or `None` when nothing applies. Pure (no I/O): the caller reads and writes.
/// Today the one concrete fixer is the `frontmatter-invalid` quote-the-value fix ([`quote_value_fix`]);
/// it re-shapes text the author already wrote and never fabricates content (the no-dummy-values norm).
/// The YAML parser reports one error at a time, so this repeats until the frontmatter parses or the
/// reported line is not one that can safely be quoted. It ends because a quoted line is never matched
/// again. More `Auto` fixers plug in here as they gain a concrete edit.
pub fn fix_frontmatter(text: &str) -> Option<(String, Vec<usize>)> {
    let mut fixed = text.to_owned();
    let mut lines = Vec::new();
    loop {
        let parsed = crate::parse::parse(&fixed);
        let Some(line) = parsed
            .frontmatter_error
            .as_ref()
            .filter(|e| e.code == "frontmatter-invalid")
            .and_then(|e| e.line)
        else {
            break;
        };
        let Some(edit) = quote_value_fix(&fixed, line) else {
            break;
        };
        fixed = replace_line(&fixed, edit.line, &edit.new_line)?;
        lines.push(edit.line);
    }
    (!lines.is_empty()).then_some((fixed, lines))
}

/// A rewritten file: the new text and the 1-based lines changed.
pub type Edited = (String, Vec<usize>);

/// One fix `--fix` can apply to a `SKILL.md`: the rule it clears, what it says it did, and the pure
/// edit.
pub struct SkillFixer {
    pub code: &'static str,
    pub what: &'static str,
    pub apply: fn(&str) -> Option<Edited>,
}

/// Every skill fix, in the order to apply them: the frontmatter has to parse before a field can be
/// rewritten. Skills only: an agent definition's description uses tags such as `<example>` on purpose.
pub const SKILL_FIXERS: &[SkillFixer] = &[
    SkillFixer {
        code: "frontmatter-invalid",
        what: "quoted the frontmatter value (invalid YAML)",
        apply: fix_frontmatter,
    },
    SkillFixer {
        code: "description-angle-brackets",
        what: "rewrote angle brackets in the description",
        apply: fix_angle_brackets,
    },
];

/// `text` with the angle brackets that have a plain equivalent rewritten: a placeholder `<name>` in a
/// path, filename or command becomes `{name}`, and the arrows and comparisons become their single
/// characters. A bracket that means, or may mean, something else (`a < b`, `Vec<String>`, a tag such
/// as `<div>` named in prose) is left.
fn plain_brackets(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('<') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let glued = out.chars().next_back().is_some_and(char::is_alphanumeric);
        match after.find('>').map(|close| &after[..close]) {
            Some(inner)
                if !glued
                    && is_placeholder(inner)
                    && in_path_or_command(&out, &after[inner.len() + 1..]) =>
            {
                out.push('{');
                out.push_str(inner);
                out.push('}');
                rest = &after[inner.len() + 1..];
            }
            _ => {
                out.push('<');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    // Longest first, so `<=>` is not read as `<=` followed by `>`.
    for (ascii, plain) in [
        ("<=>", "⇔"),
        ("<->", "↔"),
        ("->", "→"),
        ("=>", "⇒"),
        (">=", "≥"),
        ("<=", "≤"),
    ] {
        out = out.replace(ascii, plain);
    }
    out
}

/// Whether the text around a `<name>` shows that it stands for a value: it is part of a path or
/// filename, or follows other text inside a code span (a command). The same word alone may be a tag the
/// description is about, which only its author can tell.
fn in_path_or_command(before: &str, after: &str) -> bool {
    let mut following = after.chars();
    let path = before.ends_with(['/', '_', '.'])
        || match following.next() {
            Some('/' | '_') => true,
            Some('.') => following.next().is_some_and(char::is_alphanumeric),
            _ => false,
        };
    let command = before.matches('`').count() % 2 == 1
        && before
            .rsplit('`')
            .next()
            .is_some_and(|span| !span.is_empty() && !span.starts_with('<'));
    path || command
}

/// A name between brackets: words, not an operator or a closing tag.
fn is_placeholder(inner: &str) -> bool {
    inner.starts_with(|c: char| c.is_alphanumeric())
        && !inner.ends_with(' ')
        && inner
            .chars()
            .all(|c| c.is_alphanumeric() || " _-.|/".contains(c))
}

/// Whether every angle bracket in `description` has a plain equivalent.
fn brackets_fixable(description: &str) -> bool {
    !plain_brackets(description).contains(['<', '>'])
}

/// Rewrite the angle brackets in the `description` field (see [`plain_brackets`]), editing only that
/// field's lines. `None` unless every bracket has an equivalent and the field then reads exactly as the
/// old one with those replaced, so a half-rewritten or reshaped value is never written.
pub fn fix_angle_brackets(text: &str) -> Option<(String, Vec<usize>)> {
    let before = crate::parse::parse(text);
    let old = before.str_field("description")?;
    if before.frontmatter_error.is_some() || !old.contains(['<', '>']) || !brackets_fixable(old) {
        return None;
    }
    let mut fixed = text.to_owned();
    let mut lines = Vec::new();
    let mut in_description = false;
    // Line 1 is the opening `---`.
    for (index, line) in text.lines().enumerate().skip(1) {
        if line.trim_end() == "---" {
            break;
        }
        let value = if let Some(value) = line.strip_prefix("description:") {
            in_description = true;
            // A block header (`>-`, `|`) is YAML syntax, not part of the text.
            if value.trim_start().starts_with(['>', '|']) {
                continue;
            }
            value
        } else if in_description && (line.starts_with([' ', '\t']) || line.is_empty()) {
            line
        } else {
            in_description = false;
            continue;
        };
        let plain = plain_brackets(value);
        if plain != value {
            let key = &line[..line.len() - value.len()];
            fixed = replace_line(&fixed, index + 1, &format!("{key}{plain}"))?;
            lines.push(index + 1);
        }
    }
    let after = crate::parse::parse(&fixed);
    let same = after.frontmatter_error.is_none()
        && after.str_field("description") == Some(plain_brackets(old).as_str());
    (same && !lines.is_empty()).then_some((fixed, lines))
}

/// Replace the 1-based `line`'s content in `text` with `new_line`, preserving every other byte (other
/// lines, the trailing newline or its absence). Returns `None` if `line` is out of range.
fn replace_line(text: &str, line: usize, new_line: &str) -> Option<String> {
    let mut start = 0;
    for _ in 1..line {
        let nl = text[start..].find('\n')?;
        start += nl + 1;
    }
    let end = text[start..].find('\n').map_or(text.len(), |i| start + i);
    let mut out = String::with_capacity(text.len() + new_line.len());
    out.push_str(&text[..start]);
    out.push_str(new_line);
    out.push_str(&text[end..]);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fix_frontmatter_quotes_the_value_and_preserves_the_file() {
        let text = "---\nname: demo\ndescription: Use when the user says: hi\n---\n\n# Body\n";
        let (fixed, lines) = fix_frontmatter(text).expect("the mapping-values error is fixable");
        assert_eq!(lines, [3]);
        assert_eq!(
            fixed,
            "---\nname: demo\ndescription: \"Use when the user says: hi\"\n---\n\n# Body\n"
        );
        // The fixed text now parses (no frontmatter error), so a re-run is a no-op.
        assert_eq!(fix_frontmatter(&fixed), None);
    }

    #[test]
    fn fix_frontmatter_repairs_every_broken_line() {
        // Regression: only the first reported line was quoted, leaving the file still invalid.
        let text = "---\nname: demo\ndescription: Use when: publishing\nlicense: MIT\n\
                    compatibility: needs: node\n---\n";
        let (fixed, lines) = fix_frontmatter(text).expect("both lines are quotable");
        assert_eq!(lines, [3, 5]);
        assert_eq!(
            fixed,
            "---\nname: demo\ndescription: \"Use when: publishing\"\nlicense: MIT\n\
             compatibility: \"needs: node\"\n---\n"
        );
        assert!(crate::parse::parse(&fixed).frontmatter_error.is_none());
    }

    #[test]
    fn fix_frontmatter_keeps_what_it_can_when_another_line_is_beyond_it() {
        let text = "---\nname: demo\ndescription: Use when: publishing\ntags: [unclosed\n---\n";
        let (fixed, lines) = fix_frontmatter(text).expect("line 3 is quotable");
        assert_eq!(lines, [3]);
        assert!(fixed.contains("tags: [unclosed\n"));
        assert!(crate::parse::parse(&fixed).frontmatter_error.is_some());
    }

    #[test]
    fn angle_brackets_become_plain_text_in_the_description_only() {
        let text = "---\nname: demo\ndescription: Plan in `.plans/<branch>.md`, a -> b, n >= 2\n---\n\
                    \n# <Body> stays\n";
        let (fixed, lines) = fix_angle_brackets(text).expect("every bracket has an equivalent");
        assert_eq!(lines, [3]);
        assert_eq!(
            fixed,
            "---\nname: demo\ndescription: Plan in `.plans/{branch}.md`, a → b, n ≥ 2\n---\n\
             \n# <Body> stays\n"
        );
        assert_eq!(fix_angle_brackets(&fixed), None);
    }

    #[test]
    fn angle_brackets_in_a_block_description_keep_the_block_header() {
        let text =
            "---\nname: demo\ndescription: >-\n  Use for `run <thing>`\n  and x => y.\n---\n";
        let (fixed, lines) = fix_angle_brackets(text).expect("fixable");
        assert_eq!(lines, [4, 5]);
        assert_eq!(
            fixed,
            "---\nname: demo\ndescription: >-\n  Use for `run {thing}`\n  and x ⇒ y.\n---\n"
        );
    }

    #[test]
    fn angle_brackets_without_an_equivalent_are_left_to_the_author() {
        for description in [
            "latency < 5ms",
            "a Vec<String> helper",
            "Render </div> blocks",
            "Use .plans/<name>.md when x > y",
            "Render <div> blocks",
            "Write <important if> blocks",
            "Wrap it in `<div>`.",
            "Ends a sentence with <br>.",
        ] {
            let text = format!("---\nname: demo\ndescription: {description}\n---\n");
            assert_eq!(fix_angle_brackets(&text), None, "{description}");
            assert!(!brackets_fixable(description), "{description}");
        }
        for (description, plain) in [
            ("see tooling/<dim>/rules", "see tooling/{dim}/rules"),
            ("writes <name>.yaml", "writes {name}.yaml"),
            ("run `thepia use <tool>`", "run `thepia use {tool}`"),
            ("branch <prefix>/<slug>", "branch {prefix}/{slug}"),
        ] {
            assert_eq!(plain_brackets(description), plain);
        }
        // Rewriting would turn the value into a YAML mapping.
        assert_eq!(
            fix_angle_brackets("---\nname: demo\ndescription: <name> does it\n---\n"),
            None
        );
    }

    #[test]
    fn fix_frontmatter_declines_when_nothing_is_wrong() {
        assert_eq!(
            fix_frontmatter("---\nname: demo\ndescription: a fine value\n---\n"),
            None
        );
    }

    #[test]
    fn quote_fix_wraps_an_unquoted_value_with_a_colon() {
        // The classic case: a `: ` inside the value (line 3) makes YAML see a nested mapping.
        let text = "---\nname: demo\ndescription: Use this when the user says: do the thing\n---\n";
        let e = quote_value_fix(text, 3).expect("line 3 is the quotable shape");
        assert_eq!(e.line, 3);
        assert_eq!(
            e.new_line,
            "description: \"Use this when the user says: do the thing\""
        );
    }

    #[test]
    fn quote_fix_preserves_indentation_and_escapes_quotes() {
        let text = "  key: a: b \"c\"\n";
        let e = quote_value_fix(text, 1).expect("quotable");
        assert_eq!(e.new_line, "  key: \"a: b \\\"c\\\"\"");
    }

    #[test]
    fn quote_fix_declines_non_matching_lines() {
        // Already quoted, no offending colon, a bare scheme colon, and a missing line: all `None`.
        assert_eq!(
            quote_value_fix("key: \"a: b\"\n", 1),
            None,
            "already quoted"
        );
        assert_eq!(
            quote_value_fix("name: demo\n", 1),
            None,
            "no offending colon"
        );
        assert_eq!(
            quote_value_fix("url: https://x.com\n", 1),
            None,
            "scheme colon is valid YAML"
        );
        assert_eq!(quote_value_fix("key: v\n", 99), None, "no such line");
    }

    #[test]
    fn uppercase_only_name_is_auto_lowercase_and_names_the_value() {
        // A name whose only fault is capitalisation lowercases losslessly: the one Auto case.
        assert_eq!(classify("name-format", Some("PDF"), None), FixClass::Auto);
        let s = strategy("name-format", Some("PDF"), None, None);
        assert!(s.contains("lowercase"), "{s}");
        assert!(s.contains("`pdf`"), "names the exact lowercased value: {s}");
    }

    #[test]
    fn structurally_bad_name_is_assisted_not_auto() {
        // Lowercasing cannot fix a leading hyphen, an internal space, or a double hyphen: a human
        // must choose a valid name, so these are Assisted (never Auto), and never Manual.
        for name in ["-bad", "a b", "a--b", "endshyphen-"] {
            assert_eq!(
                classify("name-format", Some(name), None),
                FixClass::Assisted,
                "name `{name}` needs a human-chosen replacement"
            );
            assert!(
                !lowercasing_fixes_name(Some(name)),
                "`{name}` is not lowercase-fixable"
            );
        }
    }

    #[test]
    fn name_identity_codes_are_assisted() {
        assert_eq!(
            classify("name-mismatch", Some("x"), None),
            FixClass::Assisted
        );
        assert_eq!(classify("name-missing", None, None), FixClass::Assisted);
    }

    #[test]
    fn description_security_asset_and_shape_issues_are_manual_never_fabricated() {
        // Nothing here has a lossless mechanical fix: a description can't be invented or safely
        // truncated, a secret/broken link/over-broad Bash grant is a human decision.
        for code in [
            "description-missing",
            "description-too-long",
            "description-not-string",
            "unrestricted-bash",
            "exposed-secret",
            "trojan-source",
            "symlink-escape",
            "broken-link",
            "link-escapes-skill",
            "compatibility-invalid",
            "metadata-not-map",
            "allowed-tools-invalid",
            "unknown-frontmatter-key",
            "no-frontmatter",
            "frontmatter-invalid",
        ] {
            assert_eq!(
                classify(code, Some("x"), None),
                FixClass::Manual,
                "`{code}` must be advice-only"
            );
        }
    }

    #[test]
    fn strategy_uses_the_problems_own_fix_when_present() {
        let p = Problem::new("description-too-long", "too long");
        let s = strategy("description-too-long", Some("x"), None, Some(&p));
        assert_eq!(s, p.fix);
    }

    #[test]
    fn cross_skill_codes_have_their_own_advice_without_a_problem() {
        assert!(strategy("skill-conflict", None, None, None).contains("rename"));
        assert!(strategy("claude-alias-collision", None, None, None).contains("unique `name:`"));
    }

    #[test]
    fn safe_is_exactly_the_auto_class() {
        let auto = Advice {
            skill: "s".into(),
            path: PathBuf::new(),
            code: "name-format",
            class: FixClass::Auto,
            strategy: String::new(),
        };
        assert!(auto.safe());
        let manual = Advice {
            class: FixClass::Manual,
            ..auto.clone()
        };
        assert!(!manual.safe());
    }
}
