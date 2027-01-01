//! `the agents lint`: fix application, the instruction-file surface, the cross-cutting
//! skills-reference and sync-setup checks, and the lint / diagnostics tables.

use super::*;

/// One agent definition that `--fix` rewrote in place.
struct Fixed {
    name: String,
    path: PathBuf,
    /// 1-based line that was rewritten.
    line: usize,
    /// Short human description of the applied edit.
    what: &'static str,
}

/// Apply the safe, deterministic fixes to each agent definition in place via the shared
/// `the_skills::fix` primitive (agent frontmatter is parsed by the-skills, so the same quote-the-value
/// edit the editor and `the skills lint --fix` use applies here). Reads and writes each file once; a
/// read/write failure is collected as a warning and skipped. De-duplicates by path. Returns
/// `(applied, warnings)`.
fn apply_frontmatter_fixes(defs: &[&AgentDef]) -> (Vec<Fixed>, Vec<Diagnostic>) {
    let mut applied = Vec::new();
    let mut warnings = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for d in defs {
        if !seen.insert(d.path.clone()) {
            continue;
        }
        let text = match std::fs::read_to_string(&d.path) {
            Ok(t) => t,
            Err(e) => {
                warnings.push(fix_skip_note(&d.path, &format!("cannot read: {e}")));
                continue;
            }
        };
        let Some((new_text, lines)) = the_skills::fix::fix_frontmatter(&text) else {
            continue;
        };
        if let Err(e) = std::fs::write(&d.path, &new_text) {
            warnings.push(fix_skip_note(&d.path, &format!("cannot write: {e}")));
            continue;
        }
        for line in lines {
            applied.push(Fixed {
                name: d.name.clone(),
                path: d.path.clone(),
                line,
                what: "quoted the frontmatter value (invalid YAML)",
            });
        }
    }
    (applied, warnings)
}

/// The `--fix` summary table: one row per definition rewritten (stdout result).
fn fixed_table(fixed: &[Fixed]) -> Table {
    let mut t = Table::new(vec![
        Column::new("name", "NAME"),
        Column::new("line", "LINE"),
        Column::new("fix", "FIX"),
        Column::json_only("path"),
    ]);
    for f in fixed {
        t.push(vec![
            f.name.clone().into(),
            f.line.to_string().into(),
            Cell::toned(Tone::Ok, f.what),
            f.path.clone().into(),
        ]);
    }
    t
}

/// A one-line note summarising how many files `--fix` changed (stderr).
fn fixed_summary_note(fixed: &[Fixed]) -> Diagnostic {
    Diagnostic::note(
        "fixed",
        format!(
            "applied {} safe fix(es); review the changes with git",
            fixed.len()
        ),
    )
    .help("`the agents lint` (without `--fix`) shows any issues that remain")
}

/// The `--fix` note when nothing was auto-fixable (stderr).
fn no_autofix_note() -> Diagnostic {
    Diagnostic::note("no-autofix", "no issues had a safe automatic fix")
        .help("fix the remaining issues by hand; each finding states its fix")
}

/// A warning that one file could not be fixed (read/write error), so the run continued without it.
fn fix_skip_note(path: &Path, why: &str) -> Diagnostic {
    Diagnostic::warning("fix-skipped", format!("skipped `{}`", path.display()))
        .cause(why.to_owned())
        .help("check the file's permissions and that it still exists")
}

/// Discover and lint the instruction files (`CLAUDE.md` / `CLAUDE.local.md` / `AGENTS.md`) across the
/// project chain, user scope, and any `--dir`, honoring `--scope`. Part of `the agents lint` (there is
/// one lint command per group): a full-scope lint covers both agent definitions and instruction files.
fn gather_instruction_files(search: &SearchArgs) -> Vec<instructions::InstructionFile> {
    let Ok(env) = Env::from_process() else {
        return Vec::new();
    };
    let mut files = instructions::discover(&env, &search.dirs, search.no_user);
    if let Some(scope) = search.scope {
        files.retain(|f| f.scope == scope);
    }
    files
}

fn instructions_table(files: &[instructions::InstructionFile]) -> Table {
    let mut t = Table::new(vec![
        Column::new("file", "FILE"),
        Column::new("scope", "SCOPE"),
        Column::new("status", "STATUS"),
        Column::new("issues", "ISSUES"),
        Column::json_only("path"),
        Column::json_only("kind"),
        Column::json_only("findings"),
    ]);
    for f in files {
        let has_error = f.findings.iter().any(|x| {
            matches!(
                instructions::rule(x.code).map(|r| r.severity),
                Some(Severity::Error)
            )
        });
        let has_warning = f.findings.iter().any(|x| {
            matches!(
                instructions::rule(x.code).map(|r| r.severity),
                Some(Severity::Warn)
            )
        });
        let status = if has_error {
            Cell::toned(Tone::Fail, "error")
        } else if has_warning {
            Cell::toned(Tone::Warn, "warning")
        } else if !f.findings.is_empty() {
            Cell::toned(Tone::Dim, "note")
        } else {
            Cell::toned(Tone::Ok, "ok")
        };
        let mut codes: Vec<String> = Vec::new();
        for x in &f.findings {
            if !codes.iter().any(|c| c == x.code) {
                codes.push(x.code.to_owned());
            }
        }
        t.push(vec![
            f.kind.as_str().into(),
            f.scope.as_str().into(),
            status,
            codes.into(),
            f.path.clone().into(),
            f.kind.as_str().into(),
            Cell::Json(json!(f.findings)),
        ]);
    }
    t
}

pub(super) fn build_lint(
    target: Option<&str>,
    search: &SearchArgs,
    all: bool,
    fix: bool,
    beta: bool,
) -> Result<Built, Diagnostic> {
    // A path-like target is a scan root; a bare word is a name filter.
    let (search_owned, name): (SearchArgs, Option<&str>) = match target {
        Some(t) if is_path_like(t) => (with_root(search, PathBuf::from(t)), None),
        other => (search.clone(), other),
    };
    // Keep the caller's `search` untransformed for a post-fix re-lint (below); scan with `eff_search`.
    let eff_search = &search_owned;
    let (defs, mut notices) = catalog(eff_search)?;
    let candidates = by_scope(&defs, eff_search);
    let defs: Vec<&AgentDef> = match name {
        Some(target) => {
            let matches: Vec<&AgentDef> = candidates
                .iter()
                .copied()
                .filter(|d| d.name == target || d.file_stem == target)
                .collect();
            if matches.is_empty() {
                return Err(not_found(target, &candidates));
            }
            matches
        }
        None => candidates,
    };

    if defs.is_empty() {
        notices.push(no_agents_note());
    }

    // `--fix`: apply the safe, deterministic fixes in place (the same `the_skills::fix` primitive the
    // editor and `the skills lint --fix` use), then re-lint the now-fixed files so the report is reality.
    if fix {
        let (fixed, mut fix_errs) = apply_frontmatter_fixes(&defs);
        if fixed.is_empty() {
            notices.push(no_autofix_note());
        } else {
            let mut built = build_lint(target, search, all, false, beta)?;
            built.report = built.report.table("fixed", fixed_table(&fixed));
            let mut n = vec![fixed_summary_note(&fixed)];
            n.append(&mut fix_errs);
            n.append(&mut built.notices);
            built.notices = n;
            return Ok(built);
        }
        notices.append(&mut fix_errs);
    }

    let mut findings = collect_diagnostics(&defs, beta);
    // Cross-cutting reference check: resolve each agent's `skills:` against the real skill catalog.
    // Needs the catalog (not available per-definition at discovery), so it runs here, like the-skills'
    // corpus findings. Only built when some definition actually declares skills (no scan otherwise).
    let skillref = skills_reference_diagnostics(&defs, eff_search);
    // The definition paths carrying a skills-reference warning, so the table STATUS reflects it.
    let skillref_paths: std::collections::HashSet<String> = skillref
        .iter()
        .flat_map(|d| d.context.iter().cloned())
        .collect();
    findings.extend(skillref);

    // Static symlink / repo-setup check (SPEC-0012 AUD1, AUD3, WORK-0122 #2): only when a source repo is
    // configured. Folds into this one lint command (CMD5); it reports, never mutates.
    findings.extend(sync_setup_diagnostics(
        &defs,
        Source::resolve(None).as_ref(),
    ));

    // One lint command per group: a full-scope `the agents lint` also lints the instruction files
    // (CLAUDE.md / AGENTS.md) in the same scopes. When narrowed to a single named agent, it does not
    // (the instruction files are not that agent's), keeping a named lint focused.
    let instr_files = if name.is_none() {
        gather_instruction_files(eff_search)
    } else {
        Vec::new()
    };
    for file in &instr_files {
        for f in &file.findings {
            findings.push(instructions::diagnostic(f, file));
        }
    }

    let mut report = Report::new().table("agents", lint_table(&defs, beta, &skillref_paths));
    if !instr_files.is_empty() {
        report = report.table("instructions", instructions_table(&instr_files));
    }
    report = report.json_only("diagnostics", Block::Table(diagnostics_table(&findings)));

    let exit = if findings
        .iter()
        .any(|d| matches!(d.level, Level::Error | Level::Warning))
    {
        Exit::Generic as u8
    } else {
        0
    };
    Ok(Built {
        report,
        notices,
        findings,
        mode: DiagMode::Summarize { all },
        exit,
    })
}

/// Resolve each Claude agent's `skills:` entries against the real skill catalog, emitting
/// `agent-skill-not-found` for any that do not exist. `skills:` is a Claude subagent field, so this is
/// scoped to Claude definitions. The skill catalog is built only when some definition declares skills
/// (no scan otherwise), so the common case stays cheap.
fn skills_reference_diagnostics(defs: &[&AgentDef], search: &SearchArgs) -> Vec<Diagnostic> {
    let any_declares = defs
        .iter()
        .any(|d| d.assistant.id == "claude" && !d.skills().is_empty());
    if !any_declares {
        return Vec::new();
    }
    let known = known_skill_names(search);
    let mut out = Vec::new();
    for def in defs {
        if def.assistant.id != "claude" {
            continue;
        }
        for skill in def.skills() {
            if !known.contains(&skill) {
                out.push(lint::diagnostic(
                    &Finding {
                        code: "agent-skill-not-found",
                        message: format!(
                            "references skill `{skill}`, not found in the skill catalog"
                        ),
                        line: None,
                        col: None,
                    },
                    &def.name,
                    &def.path,
                ));
            }
        }
    }
    out
}

/// Static symlink / repo-setup findings for `the agents lint` (SPEC-0012 AUD1, AUD3; WORK-0122 #2). Only
/// produced when a source repo is configured (`source` is `Some`); with none, the sync lane is inert and
/// this is empty. It reports the two map-derived problem states, never mutating:
///
/// - **stranded** (`agent-stranded`): a real definition living only in the assistant directory, so it is
///   lost on reinstall and not shared. The resolving command is induction into the source.
/// - **foreign** (`agent-foreign`): a definition linked from outside the configured source, shared but
///   from somewhere the source does not govern. Reported for awareness; never auto-moved (AUD3).
///
/// A **managed** definition (linked into the source) is the good state and produces nothing. Dangling
/// managed links and unmanaged plugins are the outbound-drift lane of WORK-0118, not this check.
pub(super) fn sync_setup_diagnostics(
    defs: &[&AgentDef],
    source: Option<&Source>,
) -> Vec<Diagnostic> {
    let Some(source) = source else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for def in defs {
        // The source projects only into the assistant's own home directory (`~/.claude/agents`), i.e.
        // user scope. A project- or `--dir`-scoped definition is not part of that projection, so it is
        // never "stranded" against the user's personal source and is left out of this lane entirely.
        if def.scope != Scope::User {
            continue;
        }
        match def.link_state(Some(source)) {
            LinkState::Managed => {}
            LinkState::Local => out.push(
                Diagnostic::warning(
                    "agent-stranded",
                    format!(
                        "`{}` lives only in the {} directory, not in the source repo",
                        def.name,
                        def.assistant.id
                    ),
                )
                .cause(format!(
                    "it is a real file ({}), so it is lost on reinstall and shared with no other assistant",
                    def.path.display()
                ))
                .help(format!(
                    "promote it into the source and re-link with `the agents induct {}`",
                    def.name
                ))
                .context(def.path.display().to_string()),
            ),
            LinkState::Foreign => out.push(
                Diagnostic::note(
                    "agent-foreign",
                    format!(
                        "`{}` is linked from outside the configured source ({})",
                        def.name,
                        source.root().display()
                    ),
                )
                .cause(
                    def.link
                        .as_ref()
                        .map_or_else(|| "linked elsewhere".to_string(), |t| {
                            format!("its link resolves to {}", t.display())
                        }),
                )
                .help(
                    "if it should be shared through the source, move it there and re-link; otherwise leave it as is"
                        .to_string(),
                )
                .context(def.path.display().to_string()),
            ),
        }
    }
    out
}

/// The set of available skill names, discovered via the-skills over the same scopes as the agent scan
/// (project + user unless `--no-user`, plus `--dir`). Empty if the environment is unavailable.
fn known_skill_names(search: &SearchArgs) -> std::collections::HashSet<String> {
    let Ok(env) = Env::from_process() else {
        return std::collections::HashSet::new();
    };
    let mut roots = the_skills::locate::plan(&env, &search.dirs);
    if search.no_user {
        roots.retain(|r| r.scope != the_skills::Scope::User);
    }
    the_skills::resolve::build(&roots)
        .skills
        .into_iter()
        .map(|s| s.name)
        .collect()
}

/// Build the lint result table. `skillref_paths` is the set of definition paths that carry a
/// command-level `agent-skill-not-found` warning (computed from the skill catalog, not in the
/// per-definition findings), so the per-row STATUS/ISSUES reflect it and never read `ok` while the
/// summary reports a warning.
fn lint_table(
    defs: &[&AgentDef],
    beta: bool,
    skillref_paths: &std::collections::HashSet<String>,
) -> Table {
    let mut t = Table::new(vec![
        Column::new("name", "NAME"),
        Column::new("scope", "SCOPE"),
        Column::new("status", "STATUS"),
        Column::new("issues", "ISSUES"),
        Column::json_only("path"),
        Column::json_only("findings"),
    ]);
    for d in defs {
        let shown: Vec<&Finding> = visible(d, beta).collect();
        let has_skillref = skillref_paths.contains(&d.path.display().to_string());
        let has_error = shown.iter().any(|f| f.is_error());
        let has_warning = has_skillref
            || shown.iter().any(|f| {
                matches!(
                    crate::rules::rule(f.code).map(|r| r.severity),
                    Some(crate::rules::Severity::Warn)
                )
            });
        let status = if has_error {
            Cell::toned(Tone::Fail, "error")
        } else if has_warning {
            Cell::toned(Tone::Warn, "warning")
        } else if !shown.is_empty() {
            Cell::toned(Tone::Dim, "note")
        } else {
            Cell::toned(Tone::Ok, "ok")
        };
        let codes: Vec<String> = {
            let mut v: Vec<String> = Vec::new();
            for f in &shown {
                if !v.iter().any(|c| c == f.code) {
                    v.push(f.code.to_owned());
                }
            }
            if has_skillref {
                v.push("agent-skill-not-found".to_owned());
            }
            v
        };
        t.push(vec![
            d.name.clone().into(),
            d.scope.as_str().into(),
            status,
            codes.into(),
            d.path.clone().into(),
            Cell::Json(json!(shown)),
        ]);
    }
    t
}

fn diagnostics_table(diags: &[Diagnostic]) -> Table {
    let mut t = Table::new(vec![
        Column::json_only("level"),
        Column::json_only("code"),
        Column::json_only("title"),
        Column::json_only("cause"),
        Column::json_only("help"),
        Column::json_only("context"),
    ]);
    for d in diags {
        let level = match d.level {
            Level::Error => "error",
            Level::Warning => "warning",
            Level::Note => "note",
        };
        t.push(vec![
            level.into(),
            d.code.as_ref().into(),
            d.title.clone().into(),
            Cell::opt(d.cause.clone()),
            Cell::opt(d.help.clone()),
            d.context.clone().into(),
        ]);
    }
    t
}
