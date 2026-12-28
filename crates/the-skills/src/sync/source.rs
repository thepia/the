//! The configured shared source repo (SPEC-0012 CFG6): where assistant config dirs are projected from.

use std::path::{Path, PathBuf};

/// The configured shared source repo (e.g. `~/.agents`) that assistant config directories are projected
/// from through symlinks. "Configured" means it resolves to an existing directory; [`Source::resolve`]
/// returns `None` when none does, which is how a consumer tells the sync lane is inert on this machine.
///
/// The stored root is canonicalized so it compares correctly against a symlink's canonical target in
/// [`Source::contains`].
#[derive(Debug, Clone)]
pub struct Source {
    root: PathBuf,
}

impl Source {
    /// The default source location, `~/.agents` (CFG6). `None` if `$HOME` is unset or empty.
    pub fn default_root() -> Option<PathBuf> {
        std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(|h| PathBuf::from(h).join(".agents"))
    }

    /// Resolve the configured source (CFG6), in precedence order: an explicit `override_` (a `--source`
    /// flag), then `$THEPIA_AGENTS_SOURCE`, then the `agents.source` user-config key
    /// (`~/.thepia/config.toml`), then the `~/.agents` default. Returns `Some` only when the chosen
    /// path exists as a directory, so an unconfigured machine resolves to `None`.
    pub fn resolve(override_: Option<PathBuf>) -> Option<Source> {
        let candidate = override_
            .or_else(|| std::env::var_os("THEPIA_AGENTS_SOURCE").map(PathBuf::from))
            .or_else(config_source)
            .or_else(Self::default_root)?;
        Self::at(candidate)
    }

    /// Like [`resolve`](Source::resolve), but rooted at an explicit `home` instead of the process
    /// `$HOME`: the `agents.source` key is read from `<home>/.thepia/config.toml` and the default is
    /// `<home>/.agents`. Use this when a caller already has the home (e.g. a `use` subject's `UseEnv`),
    /// so it never reads the developer's real home in a test. `$THEPIA_AGENTS_SOURCE` still wins.
    pub fn resolve_under(home: &Path) -> Option<Source> {
        let candidate = std::env::var_os("THEPIA_AGENTS_SOURCE")
            .map(PathBuf::from)
            .or_else(|| config_source_under(home))
            .or_else(|| Some(home.join(".agents")))?;
        Self::at(candidate)
    }

    /// A source rooted at an explicit path, iff it exists as a directory. The root is canonicalized
    /// (falling back to the given path if canonicalization fails, e.g. in a sandbox).
    pub fn at(root: impl Into<PathBuf>) -> Option<Source> {
        let root = root.into();
        if !root.is_dir() {
            return None;
        }
        let root = std::fs::canonicalize(&root).unwrap_or(root);
        Some(Source { root })
    }

    /// The canonical source root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Does `target` (a canonical symlink target) resolve inside this source? A link whose target is in
    /// the source is **managed**; one outside is **foreign** (see [`super::LinkState`]).
    pub fn contains(&self, target: &Path) -> bool {
        target.starts_with(&self.root)
    }
}

/// The user-home config file, `$THEPIA_CONFIG_FILE` else `~/.thepia/config.toml` (the same file the-use
/// records `[use] enabled` in, and the same resolution the-config uses for its default path).
fn config_file() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("THEPIA_CONFIG_FILE") {
        return Some(PathBuf::from(p));
    }
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
    Some(PathBuf::from(home).join(".thepia").join("config.toml"))
}

/// Read the configured source path from the user-home config (CFG6). The canonical location is the
/// `agents-repo` subject's detail, `[use.agents-repo] source` (SUBJ3); the loose top-level
/// `[agents] source` is read as one-release compatibility for configs written before the re-home. Lean
/// `toml` reader; `None` if the file is absent, unparsable, or neither key is present. A leading `~/` is
/// expanded against `$HOME` so the stored value may be written the way a user would type it.
fn config_source() -> Option<PathBuf> {
    let text = std::fs::read_to_string(config_file()?).ok()?;
    let doc = text.parse::<toml::Value>().ok()?;
    let raw = source_key(&doc)?;
    Some(expand_home(raw))
}

/// The `source` path string from either the canonical `[use.agents-repo]` detail table or the legacy
/// top-level `[agents]` table (read-compat), canonical first.
fn source_key(doc: &toml::Value) -> Option<&str> {
    doc.get("use")
        .and_then(|u| u.get("agents-repo"))
        .and_then(|a| a.get("source"))
        .or_else(|| doc.get("agents").and_then(|a| a.get("source")))
        .and_then(|s| s.as_str())
}

/// Read the configured source from `<home>/.thepia/config.toml` (CFG6), expanding a leading `~/` against
/// `home`. Reads `[use.agents-repo] source` (canonical, SUBJ3) then the legacy `[agents] source`
/// (read-compat). `None` if absent/unparsable/missing. The home-rooted twin of [`config_source`].
fn config_source_under(home: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(home.join(".thepia").join("config.toml")).ok()?;
    let doc = text.parse::<toml::Value>().ok()?;
    let raw = source_key(&doc)?;
    Some(if raw == "~" {
        home.to_path_buf()
    } else if let Some(rest) = raw.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(raw)
    })
}

/// Expand a leading `~/` (or a bare `~`) against `$HOME`; otherwise return the path unchanged.
fn expand_home(raw: &str) -> PathBuf {
    let home = std::env::var_os("HOME");
    match (raw, raw.strip_prefix("~/"), home) {
        ("~", _, Some(home)) => PathBuf::from(home),
        (_, Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => PathBuf::from(raw),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh, isolated `$HOME` with `$THEPIA_AGENTS_SOURCE` / `$THEPIA_CONFIG_FILE` cleared, so the
    /// resolution tests never read the developer's real environment. Holds the process-wide
    /// [`env_guard`](crate::sync::env_guard) for its whole lifetime, so no other test reads the ambient
    /// source (e.g. the form-stability matrix) while this one has `$HOME` pointed at a temp dir.
    struct Env {
        dir: PathBuf,
        _lock: std::sync::MutexGuard<'static, ()>,
    }
    impl Env {
        fn new(tag: &str) -> Env {
            let lock = crate::sync::env_guard();
            let dir = std::env::temp_dir().join(format!("the-sync-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            // SAFETY: the env lock we hold serializes every test that touches these process-global vars.
            unsafe {
                std::env::set_var("HOME", &dir);
                std::env::remove_var("THEPIA_AGENTS_SOURCE");
                std::env::remove_var("THEPIA_CONFIG_FILE");
            }
            Env { dir, _lock: lock }
        }
    }
    impl Drop for Env {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    // Env-var mutation is process-global; every case that sets `$HOME` lives in THIS one test so they
    // never race each other (cargo runs a module's tests concurrently on threads). The `contains` test
    // deliberately touches no env, so it is safe to run alongside.
    #[test]
    fn source_resolution_precedence() {
        // --- default: ~/.agents when it exists ---
        let env = Env::new("default");
        let agents = env.dir.join(".agents");
        std::fs::create_dir_all(&agents).unwrap();
        let src = Source::resolve(None).expect("default ~/.agents resolves");
        assert_eq!(src.root(), std::fs::canonicalize(&agents).unwrap());
        drop(env);

        // --- no source: ~/.agents absent resolves to None ---
        let env = Env::new("none");
        assert!(Source::resolve(None).is_none(), "absent ~/.agents -> None");
        drop(env);

        // --- explicit override wins over the default ---
        let env = Env::new("override");
        std::fs::create_dir_all(env.dir.join(".agents")).unwrap();
        let other = env.dir.join("elsewhere");
        std::fs::create_dir_all(&other).unwrap();
        let src = Source::resolve(Some(other.clone())).expect("override resolves");
        assert_eq!(src.root(), std::fs::canonicalize(&other).unwrap());
        drop(env);

        // --- env var beats config and default ---
        let env = Env::new("envvar");
        std::fs::create_dir_all(env.dir.join(".agents")).unwrap();
        let env_src = env.dir.join("env-src");
        std::fs::create_dir_all(&env_src).unwrap();
        unsafe { std::env::set_var("THEPIA_AGENTS_SOURCE", &env_src) };
        let src = Source::resolve(None).expect("env source resolves");
        assert_eq!(src.root(), std::fs::canonicalize(&env_src).unwrap());
        unsafe { std::env::remove_var("THEPIA_AGENTS_SOURCE") };
        drop(env);

        // --- legacy `[agents] source` config key, with ~/ expansion, beats the default (read-compat) ---
        let env = Env::new("config");
        std::fs::create_dir_all(env.dir.join(".agents")).unwrap();
        let cfg_src = env.dir.join("cfg-src");
        std::fs::create_dir_all(&cfg_src).unwrap();
        let cfg = env.dir.join("config.toml");
        std::fs::write(&cfg, "[agents]\nsource = \"~/cfg-src\"\n").unwrap();
        unsafe { std::env::set_var("THEPIA_CONFIG_FILE", &cfg) };
        let src = Source::resolve(None).expect("legacy config source resolves");
        assert_eq!(src.root(), std::fs::canonicalize(&cfg_src).unwrap());
        unsafe { std::env::remove_var("THEPIA_CONFIG_FILE") };
        drop(env);

        // --- canonical `[use.agents-repo] source` (SUBJ3) resolves, and wins over the legacy key ---
        let env = Env::new("config-subj");
        std::fs::create_dir_all(env.dir.join(".agents")).unwrap();
        let repo_src = env.dir.join("repo-src");
        std::fs::create_dir_all(&repo_src).unwrap();
        let legacy_src = env.dir.join("legacy-src");
        std::fs::create_dir_all(&legacy_src).unwrap();
        let cfg = env.dir.join("config.toml");
        std::fs::write(
            &cfg,
            "[agents]\nsource = \"~/legacy-src\"\n\n[use.agents-repo]\nsource = \"~/repo-src\"\n",
        )
        .unwrap();
        unsafe { std::env::set_var("THEPIA_CONFIG_FILE", &cfg) };
        let src = Source::resolve(None).expect("canonical config source resolves");
        assert_eq!(
            src.root(),
            std::fs::canonicalize(&repo_src).unwrap(),
            "`[use.agents-repo] source` wins over legacy `[agents] source`"
        );
        unsafe { std::env::remove_var("THEPIA_CONFIG_FILE") };
        drop(env);
    }

    // Touches no process env (uses `Source::at` directly), so it is race-free beside the precedence test.
    #[test]
    fn contains_discriminates_inside_from_outside() {
        let base = std::env::temp_dir().join(format!("the-sync-contains-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let agents = base.join(".agents");
        std::fs::create_dir_all(agents.join("skills").join("foo")).unwrap();
        let src = Source::at(&agents).unwrap();
        let inside = std::fs::canonicalize(agents.join("skills").join("foo")).unwrap();
        assert!(
            src.contains(&inside),
            "a path under the source is contained"
        );
        let outside = std::fs::canonicalize(&base).unwrap();
        assert!(
            !src.contains(&outside),
            "the source's parent is not contained"
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
