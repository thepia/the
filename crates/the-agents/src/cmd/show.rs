//! `the agents show`: one definition's metadata, findings, and body.

use super::*;

pub(super) fn build_show(name: &str, search: &SearchArgs, beta: bool) -> Result<Built, Diagnostic> {
    let (defs, notices) = catalog(search)?;
    let defs = by_scope(&defs, search);
    let matches: Vec<&AgentDef> = defs
        .iter()
        .copied()
        .filter(|d| d.name == name || d.file_stem == name)
        .collect();

    let def = match matches.as_slice() {
        [] => return Err(not_found(name, &defs)),
        [one] => *one,
        many => {
            let mut d = Diagnostic::error(
                "agent-ambiguous",
                format!("{} agent definitions are named `{name}`", many.len()),
            )
            .exit(Exit::Usage);
            for a in many {
                d = d.context(format!("{} ({})", a.path.display(), a.scope.as_str()));
            }
            return Err(d.help("narrow it with `--scope <project|user|dir>`"));
        }
    };

    let findings = collect_diagnostics(&[def], beta);
    Ok(Built {
        report: show_report(def),
        notices,
        findings,
        mode: DiagMode::Stream,
        exit: 0,
    })
}

fn show_report(d: &AgentDef) -> Report {
    let mut rec = Record::new()
        .field("name", d.name.clone())
        .field("description", Cell::opt(d.description().map(str::trim)))
        .field("scope", d.scope.as_str())
        .field("assistant", d.assistant.id)
        .field("model", Cell::opt(d.model()))
        .field("path", d.path.clone());
    let tools = d.tools();
    if !tools.is_empty() {
        rec = rec.field("tools", tools);
    }
    // Any other frontmatter keys, in parsed order, surfaced as fields (skip the ones already shown).
    for (k, v) in &d.parsed.frontmatter {
        if matches!(k.as_str(), "name" | "description" | "model" | "tools") {
            continue;
        }
        let v = match v {
            serde_json::Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        rec = rec.field(k.clone(), v);
    }
    rec = rec.json_only(
        "frontmatter",
        Cell::Json(serde_json::Value::Object(d.parsed.frontmatter.clone())),
    );
    rec = rec.json_only("findings", Cell::Json(json!(d.findings)));

    Report::new()
        .record("agent", rec)
        .text("body", d.parsed.body.clone())
}
