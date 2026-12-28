//! `the agents induct`: promote a stranded definition into the source and link it back.

use super::*;

/// `the agents induct <name>`: promote a stranded (user-scope, assistant-only) definition into the source
/// repo and symlink it back (SPEC-0012 IND1-IND3). Dry-run by default; `--apply` performs the move. It
/// never commits in the source repo (that is the repo's own concern); it reports the next step.
pub(super) fn build_induct(
    name: &str,
    search: &SearchArgs,
    apply: bool,
) -> Result<Built, Diagnostic> {
    let Some(source) = Source::resolve(None) else {
        return Err(Diagnostic::error(
            "no-source",
            "no source repo is configured, so there is nowhere to induct into",
        )
        .cause("neither $THEPIA_AGENTS_SOURCE, the `agents.source` config key, nor ~/.agents resolved to a directory")
        .help("configure a source repo first (e.g. `the use agents-repo`), or set `agents.source`")
        .exit(Exit::Usage));
    };

    let (defs, mut notices) = catalog(search)?;
    let defs = by_scope(&defs, search);
    // Induction applies only to a real assistant's own user-scope directory (what the source projects
    // into). Exclude the source repo's own pseudo-assistant (`id == "agents"`, `~/.agents/agents`): its
    // entries ARE the source, so they are induction targets, never candidates. A project- or dir-scoped
    // definition is likewise never inducted into the user's personal source.
    let matches: Vec<&AgentDef> = defs
        .iter()
        .copied()
        .filter(|d| {
            (d.name == name || d.file_stem == name)
                && d.scope == Scope::User
                && d.assistant.id != "agents"
        })
        .collect();
    let def = match matches.as_slice() {
        [] => {
            return Err(Diagnostic::error(
                "agent-not-found",
                format!("no user-scope agent definition named `{name}` to induct"),
            )
            .cause("induction only applies to the assistant's own (user-scope) definitions")
            .help("run `the agents lint --scope user` to see which definitions are stranded")
            .exit(Exit::Usage));
        }
        [one] => *one,
        many => {
            let mut d = Diagnostic::error(
                "agent-ambiguous",
                format!("{} user-scope definitions are named `{name}`", many.len()),
            )
            .exit(Exit::Usage);
            for a in many {
                d = d.context(a.path.display().to_string());
            }
            return Err(d.help("induct the right one by its file stem"));
        }
    };

    // Only a stranded (Local) definition can be inducted; managed is already shared, foreign lives
    // elsewhere and must not be moved into our source (AUD3).
    match def.link_state(Some(&source)) {
        LinkState::Local => {}
        LinkState::Managed => {
            return Err(Diagnostic::error(
                "already-managed",
                format!("`{}` is already shared through the source repo", def.name),
            )
            .cause(format!("it resolves inside {}", source.root().display()))
            .help("nothing to induct")
            .exit(Exit::Usage));
        }
        LinkState::Foreign => {
            return Err(Diagnostic::error(
                "foreign-not-inducted",
                format!("`{}` is linked from outside the source repo", def.name),
            )
            .cause("inducting would not move the real content, which lives in another repo")
            .help("move it into the source repo by hand if it should be shared there")
            .exit(Exit::Usage));
        }
    }

    let file_name = def.path.file_name().ok_or_else(|| {
        Diagnostic::error("bad-path", "the definition has no file name").exit(Exit::Generic)
    })?;
    let dest = source.root().join("agents").join(file_name);

    let mut rec = Record::new()
        .field("name", def.name.clone())
        .field("from", def.path.clone())
        .field("dest", dest.clone());

    if apply {
        promote(&def.path, &dest).map_err(|e| promote_error(&def.name, &dest, e))?;
        rec = rec.field("action", "inducted");
        notices.push(
            Diagnostic::note(
                "inducted",
                format!("moved `{}` into the source and linked it back", def.name),
            )
            .help(format!(
                "commit it in the source repo: cd {} && git add -A && git commit",
                source.root().display()
            )),
        );
    } else {
        rec = rec.field("action", "dry-run (nothing changed)");
        notices.push(
            Diagnostic::note(
                "dry-run",
                format!("would move `{}` into the source and link it back", def.name),
            )
            .help(format!(
                "re-run with `the agents induct {} --apply` to perform it",
                def.name
            )),
        );
    }

    Ok(Built {
        report: Report::new().record("induct", rec),
        notices,
        findings: Vec::new(),
        mode: DiagMode::Stream,
        exit: 0,
    })
}

/// Render a [`PromoteError`] as a user-facing diagnostic at the CLI boundary.
fn promote_error(name: &str, dest: &Path, e: PromoteError) -> Diagnostic {
    let base = Diagnostic::error("induct-failed", format!("could not induct `{name}`"))
        .cause(e.to_string());
    match e {
        PromoteError::DestExists => base.help(format!(
            "the source already has `{}`; remove or rename it first, or induct under a different name",
            dest.display()
        )),
        PromoteError::AlreadyLinked => {
            base.help("it is already linked, so it is already shared; nothing to induct")
        }
        PromoteError::MissingSource => base.help("re-run `the agents lint` to refresh the view"),
        PromoteError::Io(_) => base.help("check permissions on the assistant directory and the source"),
    }
}
