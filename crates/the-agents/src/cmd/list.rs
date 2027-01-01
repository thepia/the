//! `the agents list`: the definitions table and the known-assistants install-state table.

use super::*;

pub(super) fn build_list(search: &SearchArgs, h: Human, beta: bool) -> Result<Built, Diagnostic> {
    let (defs, notices) = catalog(search)?;
    let defs = by_scope(&defs, search);
    let mut findings = collect_diagnostics(&defs, beta);
    if defs.is_empty() {
        findings.push(no_agents_note());
    }
    let env = Env::from_process().ok();
    let report = present_list(&defs, env.as_ref(), h);
    Ok(Built {
        report,
        notices,
        findings,
        mode: DiagMode::Stream,
        exit: 0,
    })
}

fn present_list(defs: &[&AgentDef], env: Option<&Env>, _h: Human) -> Report {
    Report::new()
        .table("agents", agents_table(defs))
        .table("assistants", assistants_table(defs, env))
}

/// A second table for `the agents`: every known assistant and its install state (WORK-0114). Shows
/// whether its config dir is present, how many definitions were found for it, and whether its loaded set
/// can be audited (`the skills audit`). The `agents` source pseudo-assistant is excluded (it is the
/// shared source repo, not an installed assistant).
fn assistants_table(defs: &[&AgentDef], env: Option<&Env>) -> Table {
    let mut t = Table::new(vec![
        Column::new("assistant", "ASSISTANT"),
        Column::new("installed", "INSTALLED"),
        Column::new("config_dir", "CONFIG DIR"),
        Column::new("definitions", "DEFINITIONS"),
        Column::new("audit", "AUDIT"),
    ]);
    for a in crate::assistants::ASSISTANTS {
        if a.id == "agents" {
            continue;
        }
        let dir = env
            .and_then(|e| e.home.as_deref())
            .and_then(|home| Path::new(a.user_subdir).parent().map(|rel| home.join(rel)));
        let installed = dir.as_deref().is_some_and(Path::is_dir);
        let count = defs.iter().filter(|d| d.assistant.id == a.id).count();
        let audit = the_skills::audit::auditor(a.id)
            .and_then(|x| x.list_cmd)
            .map_or_else(|| "unavailable".to_string(), |c| c.join(" "));
        t.push(vec![
            a.id.into(),
            Cell::Bool(installed),
            dir.filter(|d| d.is_dir())
                .map_or(Cell::Empty, |d| d.display().to_string().into()),
            count.to_string().into(),
            audit.into(),
        ]);
    }
    t
}

fn agents_table(defs: &[&AgentDef]) -> Table {
    let mut t = Table::new(vec![
        Column::new("name", "NAME"),
        Column::new("scope", "SCOPE"),
        Column::new("assistant", "ASSISTANT"),
        Column::new("model", "MODEL"),
        Column::new("tools", "TOOLS"),
        Column::new("description", "DESCRIPTION").max_width(DESCRIPTION_WIDTH),
        Column::json_only("path"),
        Column::json_only("file_stem"),
        Column::json_only("findings"),
    ]);
    for d in defs {
        t.push(vec![
            d.name.clone().into(),
            d.scope.as_str().into(),
            d.assistant.id.into(),
            Cell::opt(d.model()),
            d.tools().into(),
            Cell::opt(d.description().map(str::trim)),
            d.path.clone().into(),
            d.file_stem.clone().into(),
            Cell::Json(json!(d.findings)),
        ]);
    }
    t
}
