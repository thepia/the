//! `the agents rules`: the lint-rule registry listing.

use super::*;

/// `the agents rules`: a static listing of the agent lint-rule registry. No scan, no discovery.
pub(super) fn build_rules() -> Result<Built, Diagnostic> {
    Ok(Built {
        report: Report::new().table("rules", rules_table()),
        notices: Vec::new(),
        findings: Vec::new(),
        mode: DiagMode::Stream,
        exit: 0,
    })
}

/// One row per [`crate::rules::RULES`] entry. The JSON form is the machine-readable surface a
/// conformance check reconciles against the spec register (every shipped `code` with its severity,
/// gate, and kind), so it reads the one metadata table rather than restating the set anywhere. Mirrors
/// the-skills' `rules_table`.
fn rules_table() -> Table {
    use crate::rules::{Kind, Severity, Stability};
    let mut t = Table::new(vec![
        Column::new("code", "CODE"),
        Column::new("severity", "SEVERITY"),
        Column::new("gate", "GATE"),
        Column::new("what", "WHAT"),
        Column::json_only("kind"),
        Column::json_only("why"),
        Column::json_only("fix"),
    ]);
    for r in crate::rules::RULES {
        let (sev, tone) = match r.severity {
            Severity::Error => ("error", Tone::Fail),
            Severity::Warn => ("warning", Tone::Warn),
            Severity::Note => ("note", Tone::Dim),
        };
        let gate = match r.stability {
            Stability::Default => "default",
            Stability::Beta => "beta",
        };
        let kind = match r.kind {
            Kind::Breaking => "breaking",
            Kind::Spec => "spec",
            Kind::Security => "security",
        };
        t.push(vec![
            r.code.into(),
            Cell::toned(tone, sev),
            gate.into(),
            r.label.into(),
            kind.into(),
            r.why.into(),
            r.fix.into(),
        ]);
    }
    t
}
