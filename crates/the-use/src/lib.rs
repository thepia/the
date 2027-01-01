//! `thepia use` — install and enable Thepia features ("use subjects").
//!
//! The command is a thin front door over a central **registry of use subjects**: each subject is one
//! installable/enable-able feature (a descriptor row + an impl of [`Subject`]), and the registry is
//! the single source of truth that routing, listing, and the drift check all read, rather than a set
//! of per-feature match arms (see the rust-metadata-tables norm; this mirrors the daemon's
//! `OpRegistry` and the command catalog).
//!
//! - `thepia use` — register the app on the machine ([`register`]), repair the enabled subjects as
//!   far as that needs no attention, then list them. It adds no feature.
//! - `thepia use +<subject>` — install the feature and configure it to run from then on (enable).
//! - `thepia use -<subject>` — disable it (stop configuring it to run; the install is left in place).
//!
//! A subject's **intended state** is recorded in `~/.thepia/config.toml` as its [`Intent`]: `[use]
//! enabled`, `[use] attempted` (begun but unfinished, recorded at attempt time), or `[use] disabled`.
//! Each subject may also own a `[use.<id>]` detail table beside its intent. The file is edited in place
//! so the user's own config and comments survive. A subject's *installed* state is probed from the
//! system (e.g. the presence of the installed binary), independent of intent: a feature can be
//! installed-but-disabled or enabled-but-not-yet-installed, and the listing shows both.
//!
//! The first subject is [`vscode::VscodeExtension`] (the thepiad agent-config LSP, WORK-0046
//! #6). It installs via the phased "front door" model: it places the `thepiad` binary on a stable
//! path and records the enable, so the editor runs it from then on. The resident-daemon /
//! OS-service hosting (launchd/systemd, socket transport) is the designed end-state it grows into.

use std::path::PathBuf;

use command::diag::Diagnostic;

pub mod claude;
pub mod cli;
pub mod cmd;
pub mod gemini;
pub mod grant;
pub mod install;
pub mod register;
pub mod service;
pub mod vscode;

pub use cmd::{Flag, Hub, NoHub, Use};

/// What a subject probe found on this machine (the subject-specific half of status). The generic
/// `enabled` half is read from `~/.thepia/config.toml` by the command, not here.
#[derive(Debug, Clone, Default)]
pub struct SubjectProbe {
    /// The feature's artifacts are present (e.g. the installed binary exists).
    pub installed: bool,
    /// A one-line human detail (e.g. the installed path, or why it is not installed).
    pub detail: Option<String>,
}

/// The notes produced by activating/deactivating a subject: note/warning diagnostics rendered on
/// stderr (what happened, PATH guidance, the next manual step). The result itself (the new state)
/// goes to stdout; these are the operational narration, per the channel-discipline rule.
#[derive(Debug, Default)]
pub struct SubjectOutcome {
    pub notes: Vec<Diagnostic>,
    /// Facts about the result (an account id, a node id), shown on stdout and, under `--format json`,
    /// as top-level keys beside `subjects`.
    pub details: Vec<(&'static str, serde_json::Value)>,
}

/// How a subject is being activated.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UseContext {
    /// The user asked for this subject, so it may prompt (a permission dialog, biometric, a password).
    /// False for a bare `use`, where only work that needs no attention may run.
    pub attention: bool,
    /// `--force`: set up again even when already complete. Offered only by a host that asks for it.
    pub force: bool,
    /// `--update`: replace an existing install with the latest. Offered only by a host that asks for it.
    pub update: bool,
}

impl SubjectOutcome {
    pub fn new() -> Self {
        Self::default()
    }
    #[must_use]
    pub fn note(mut self, d: Diagnostic) -> Self {
        self.notes.push(d);
        self
    }
    #[must_use]
    pub fn detail(mut self, key: &'static str, value: impl Into<serde_json::Value>) -> Self {
        self.details.push((key, value.into()));
        self
    }
}

/// A subject's **intended state** in `~/.thepia/config.toml` (SPEC-0007 SUBJ2, ADR-0011): the user's
/// declared commitment, recorded **at attempt time** and independent of what a probe finds on the
/// machine. `doctor` reconciles the *intended* set (enabled + attempted) against reality, so a setup
/// that was begun but did not complete is never silently lost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Intent {
    /// Fully set up and committed to run (`[use] enabled`).
    Enabled,
    /// `use +X` was attempted but setup did not complete, so it needs the user to finish
    /// (`[use] attempted`). Still part of the intended set `doctor` reports on.
    Attempted,
    /// Explicitly turned off (`[use] disabled`); a bare `use` leaves it alone.
    Disabled,
}

/// One installable/enable-able feature. The registry holds these as trait objects and routes by
/// [`id`](Subject::id); adding a feature is one `register`, not a dispatch arm.
pub trait Subject {
    /// Stable routing id, the token after `use` (e.g. `"vscode"`).
    fn id(&self) -> &'static str;

    /// The subject's kind, shown in the catalog's KIND column (e.g. `"extension"`, `"plugin"`). A
    /// running provider daemon is also a catalog row but of kind `"provider"`, sourced from thepiad's
    /// register rather than a compile-time [`Subject`] (SPEC-0009 CAP10).
    fn kind(&self) -> &'static str;

    /// A one-line summary for the listing (lowercase, imperative-ish, no trailing period).
    fn summary(&self) -> &'static str;

    /// Whether this subject's `probe` / `activate` need the user's **interactive session** (login-shell
    /// PATH, a GUI editor CLI), which a launchd/systemd daemon does not have (SPEC-0007 SUBJ8). `false`
    /// (the default) means daemon-safe: the implementing daemon can probe and activate it itself. `true`
    /// (e.g. `vscode`, which shells out to `code`) means the installed-state must be probed command-side
    /// and the session-bound step of `activate` runs in the user session; the daemon does the
    /// session-independent work (fetch + verify) and hands the command the one in-session step.
    fn session_bound(&self) -> bool {
        false
    }

    /// Probe the system for the feature's installed state (artifacts present) and a human detail.
    fn probe(&self, env: &UseEnv) -> SubjectProbe;

    /// Install the feature and configure it to run from then on. Idempotent: re-running on an
    /// already-active subject re-verifies and reports, it does not error. With `cx.attention` false it
    /// MUST NOT prompt: it does the silent part and leaves the rest for [`pending`](Subject::pending).
    fn activate(&self, env: &UseEnv, cx: &UseContext) -> Result<SubjectOutcome, Diagnostic>;

    /// Whether there is anything on this machine for a bare `use` to set up.
    fn applies(&self, _env: &UseEnv) -> bool {
        true
    }

    /// What still needs the user, if anything; the listing points at `use +<id>` for it.
    fn pending(&self, _env: &UseEnv) -> Option<String> {
        None
    }

    /// Why this subject cannot be disabled, for one that cannot.
    fn refuses_disable(&self) -> Option<&'static str> {
        None
    }

    /// Stop configuring the feature to run (disable). The install is left in place.
    fn deactivate(&self, env: &UseEnv) -> Result<SubjectOutcome, Diagnostic>;

    /// An optional health check, mapping this subject's current state into the shared doctor check
    /// schema (SPEC-0007 DOC9 / SUBJ4; ADR-0011). `None` (the default) means the subject contributes no
    /// doctor row. `doctor` calls this only for subjects in the intended set (enabled/attempted), so it
    /// reconciles what the user committed to against reality. The check reports, it does not mutate; the
    /// safe repair is `activate` with `cx.attention = false` (DOC10), run by `doctor --fix`.
    fn check(&self, _env: &UseEnv) -> Option<command::check::Check> {
        None
    }
}

/// The built-in registry of use subjects. One source of truth for routing, listing, and the drift
/// test; registration order is listing order.
pub struct SubjectRegistry {
    subjects: Vec<Box<dyn Subject>>,
}

impl SubjectRegistry {
    /// An **empty** registry (no built-ins). A consumer that wants only its own subjects starts here;
    /// most compose onto [`with_builtins`](SubjectRegistry::with_builtins) via [`register`](SubjectRegistry::register).
    pub fn new() -> Self {
        Self {
            subjects: Vec::new(),
        }
    }

    /// The registry with every built-in subject registered.
    pub fn with_builtins() -> Self {
        Self {
            subjects: vec![
                Box::new(vscode::VscodeExtension),
                Box::new(claude::Claude),
                Box::new(gemini::Gemini),
            ],
        }
    }

    /// Register a subject: the **public extension seam** (WORK-0071) so a consumer (e.g. `cli`)
    /// composes its own subjects (identity / iCloud / mesh) **onto** the built-ins instead of forking the
    /// registry. Chainable, mirroring `command::Registry::register`; registration order is listing order.
    /// A subject with an id already registered **replaces** it in place, so a host can put its more
    /// capable version of a built-in in the same row.
    #[must_use]
    pub fn register(mut self, subject: Box<dyn Subject>) -> Self {
        match self.subjects.iter_mut().find(|s| s.id() == subject.id()) {
            Some(existing) => *existing = subject,
            None => self.subjects.push(subject),
        }
        self
    }

    /// The subject addressed by `id`, if registered.
    pub fn get(&self, id: &str) -> Option<&dyn Subject> {
        self.subjects
            .iter()
            .find(|s| s.id() == id)
            .map(|s| s.as_ref())
    }

    /// Every registered subject, in registration order.
    pub fn iter(&self) -> impl Iterator<Item = &dyn Subject> {
        self.subjects.iter().map(|s| s.as_ref())
    }

    /// The registered subject ids, in registration order.
    pub fn ids(&self) -> Vec<&'static str> {
        self.subjects.iter().map(|s| s.id()).collect()
    }

    /// The doctor checks contributed by the **intended** subjects (SPEC-0007 DOC9): for each subject the
    /// user committed to (enabled **or** attempted, SUBJ2) that opts into a [`Subject::check`], its
    /// `Check`. Including `attempted` is the point: a setup begun but not finished still gets reconciled,
    /// not dropped. The binary composes these into the `doctor` report, keeping the use->doctor seam at
    /// the shared `Check` type with no cross-crate dependency (ADR-0011).
    pub fn intended_checks(&self, env: &UseEnv) -> Vec<command::check::Check> {
        let intended = env.intended_subjects();
        self.subjects
            .iter()
            .filter(|s| intended.iter().any(|e| e == s.id()))
            .filter_map(|s| s.check(env))
            .collect()
    }
}

impl Default for SubjectRegistry {
    fn default() -> Self {
        Self::with_builtins()
    }
}

/// The filesystem environment `thepia use` operates in: the home directory it derives `~/.thepia`
/// from, and the path of the running executable (used to find a sibling binary to install). Carried
/// as a value so tests can point it at a temp home with no real `$HOME` or install side effects.
#[derive(Debug, Clone)]
pub struct UseEnv {
    home: PathBuf,
    exe: Option<PathBuf>,
    manage_services: bool,
    /// The user's shell (`zsh`, `bash`), for the `PATH` line. `None` leaves every profile alone.
    shell: Option<String>,
    zdotdir: Option<PathBuf>,
    xdg_config_home: Option<PathBuf>,
    path: Option<std::ffi::OsString>,
    /// `$THEPIA_CONFIG_FILE` names the config, so its location is the user's to manage.
    config_override: bool,
    /// The release track of a host's dev or UAT build; `None` is the release.
    track: Option<String>,
    /// The command name the running host is suggested under.
    program: &'static str,
}

impl UseEnv {
    /// Detect the real environment: `$HOME` (falling back to the current dir) and the running exe.
    /// A real run manages system services (systemd `--user` registration on Linux).
    pub fn detect() -> Self {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        Self {
            home,
            exe: std::env::current_exe().ok(),
            manage_services: std::env::var_os("THEPIA_NO_AUTOSTART").is_none(),
            shell: std::env::var_os("SHELL").and_then(|s| {
                PathBuf::from(s)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
            }),
            zdotdir: absolute("ZDOTDIR"),
            xdg_config_home: absolute("XDG_CONFIG_HOME"),
            path: std::env::var_os("PATH"),
            config_override: std::env::var_os("THEPIA_CONFIG_FILE").is_some(),
            track: None,
            program: "the",
        }
    }

    /// A test/override environment rooted at `home`, with no known executable. System-service
    /// management is **off** so unit tests never shell out to `systemctl`/`loginctl` on the real
    /// session; file-scoped side effects (into the temp `home`) are still exercised.
    pub fn at(home: impl Into<PathBuf>) -> Self {
        Self {
            home: home.into(),
            exe: None,
            manage_services: false,
            shell: None,
            zdotdir: None,
            xdg_config_home: None,
            path: None,
            config_override: false,
            track: None,
            program: "the",
        }
    }

    /// Keep a dev or UAT build apart from the release: its folders carry the track
    /// (`~/.thepia.<track>`, `com.thepia.<track>`), and registering it leaves `PATH` and the service
    /// alone. A host with tracks sets this; an empty track is the release.
    #[must_use]
    pub fn with_track(mut self, track: impl Into<String>) -> Self {
        self.track = Some(track.into()).filter(|t| !t.is_empty());
        self
    }

    pub fn track(&self) -> Option<&str> {
        self.track.as_deref()
    }

    /// The command name suggestions use (`the`, `thepia`).
    #[must_use]
    pub fn with_program(mut self, program: &'static str) -> Self {
        self.program = program;
        self
    }

    pub fn program(&self) -> &'static str {
        self.program
    }

    /// `name` with the track after it, as in `com.thepia.dev`.
    fn tracked(&self, name: &str) -> String {
        match &self.track {
            Some(track) => format!("{name}.{track}"),
            None => name.to_string(),
        }
    }

    /// Override the shell (for tests of the `PATH` line).
    #[must_use]
    pub fn with_shell(mut self, shell: impl Into<String>) -> Self {
        self.shell = Some(shell.into());
        self
    }

    pub fn shell(&self) -> Option<&str> {
        self.shell.as_deref()
    }

    /// Where zsh reads its profile from.
    fn zsh_dir(&self) -> PathBuf {
        self.zdotdir.clone().unwrap_or_else(|| self.home.clone())
    }

    /// Whether `dir` is one of the entries on `$PATH` (compared by canonical path when possible).
    fn on_path(&self, dir: &std::path::Path) -> bool {
        let canonical = |p: &std::path::Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        let want = canonical(dir);
        self.path
            .as_ref()
            .is_some_and(|path| std::env::split_paths(path).any(|p| canonical(&p) == want))
    }

    /// Where the config file really lives (SPEC-0001 `USE8`). `None` where no location is settled, or
    /// when `$THEPIA_CONFIG_FILE` names one.
    pub fn os_config_path(&self) -> Option<PathBuf> {
        if self.config_override {
            return None;
        }
        let dir = if cfg!(target_os = "macos") {
            self.home
                .join("Library/Application Support")
                .join(self.tracked("com.thepia"))
        } else if cfg!(target_os = "linux") {
            self.xdg_config_home
                .clone()
                .unwrap_or_else(|| self.home.join(".config"))
                .join(self.tracked("thepia"))
        } else {
            return None;
        };
        Some(dir.join("config.toml"))
    }

    /// Whether this environment manages system services (systemd `--user` registration on Linux).
    /// True for a real [`detect`](Self::detect)ed run, false for the test constructor.
    pub fn manage_services(&self) -> bool {
        self.manage_services
    }

    /// Override the executable path (for tests that exercise sibling-binary discovery).
    #[must_use]
    pub fn with_exe(mut self, exe: impl Into<PathBuf>) -> Self {
        self.exe = Some(exe.into());
        self
    }

    pub fn home(&self) -> &std::path::Path {
        &self.home
    }
    pub fn exe(&self) -> Option<&std::path::Path> {
        self.exe.as_deref()
    }

    /// `~/.thepia`, the Thepia per-user base directory.
    pub fn thepia_dir(&self) -> PathBuf {
        self.home.join(self.tracked(".thepia"))
    }
    /// `~/.thepia/bin`, where `thepia use` installs feature binaries (PATH-reachable).
    pub fn bin_dir(&self) -> PathBuf {
        self.thepia_dir().join("bin")
    }
    /// `~/.thepia/config.toml`, the user-editable config recording enabled subjects and more.
    pub fn config_path(&self) -> PathBuf {
        self.thepia_dir().join("config.toml")
    }

    /// The subject ids currently enabled per `~/.thepia/config.toml` (`[use] enabled = [...]`).
    /// A missing or malformed file reads as "none enabled" rather than an error, so the listing and
    /// status always work; a write is what surfaces a real config problem.
    pub fn enabled_subjects(&self) -> Vec<String> {
        self.read_list("enabled")
    }

    /// The subject ids the user has disabled (`[use] disabled = [...]`), which a bare `use` leaves alone.
    pub fn disabled_subjects(&self) -> Vec<String> {
        self.read_list("disabled")
    }

    /// The subject ids whose setup was **attempted** but did not complete (`[use] attempted = [...]`,
    /// SUBJ2). They need the user to finish (`use +<id>`), and `doctor` still reconciles them.
    pub fn attempted_subjects(&self) -> Vec<String> {
        self.read_list("attempted")
    }

    /// The **intended** set the user committed to: enabled ∪ attempted (ADR-0011). This is what `doctor`
    /// reconciles against reality, so a begun-but-unfinished setup is reported rather than dropped.
    pub fn intended_subjects(&self) -> Vec<String> {
        let mut set = self.enabled_subjects();
        set.extend(self.attempted_subjects());
        set.sort();
        set.dedup();
        set
    }

    fn read_list(&self, key: &str) -> Vec<String> {
        std::fs::read_to_string(self.config_path())
            .ok()
            .and_then(|t| t.parse::<toml_edit::DocumentMut>().ok())
            .map(|doc| list(&doc, key))
            .unwrap_or_default()
    }

    /// A per-subject config value `[use.<id>] <key>` (SUBJ3): the detail a subject owns beyond its bare
    /// intent, read as a string. `None` if the file, the `[use.<id>]` table, or the key is absent. The
    /// central store is **lenient** (SPEC-0009 CAP7): an unknown table or malformed value reads as
    /// absent, never an error. Writing detail lands with the first subject that needs to persist it.
    pub fn subject_detail(&self, id: &str, key: &str) -> Option<String> {
        let text = std::fs::read_to_string(self.config_path()).ok()?;
        let doc = text.parse::<toml_edit::DocumentMut>().ok()?;
        doc.get("use")?
            .get(id)?
            .get(key)?
            .as_str()
            .map(str::to_string)
    }

    /// Record `id` as enabled (`on = true`) or disabled (`on = false`), the two-state convenience over
    /// [`set_state`](Self::set_state).
    pub fn set_enabled(&self, id: &str, on: bool) -> std::io::Result<()> {
        self.set_state(
            id,
            if on {
                Intent::Enabled
            } else {
                Intent::Disabled
            },
        )
    }

    /// Record `id`'s [`Intent`] in `~/.thepia/config.toml` (SUBJ2), editing the file in place so other
    /// config, the user's comments, and any `[use.<id>]` detail tables are preserved. Creates `~/.thepia`
    /// and the file if absent. `id` is moved into exactly one of the `enabled`/`attempted`/`disabled`
    /// arrays; an array left empty is removed so the file stays clean. Arrays are sorted and deduplicated.
    pub fn set_state(&self, id: &str, intent: Intent) -> std::io::Result<()> {
        use toml_edit::{Array, DocumentMut, Item, Value, value};

        std::fs::create_dir_all(self.thepia_dir())?;
        let path = self.config_path();
        let mut doc = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| t.parse::<DocumentMut>().ok())
            .unwrap_or_default();

        // Ensure a `[use]` table exists, then move `id` into exactly one of its three intent arrays.
        if !doc.contains_key("use") {
            doc["use"] = Item::Table(toml_edit::Table::new());
        }
        for (key, member) in [
            ("enabled", intent == Intent::Enabled),
            ("attempted", intent == Intent::Attempted),
            ("disabled", intent == Intent::Disabled),
        ] {
            let mut set = list(&doc, key);
            set.retain(|s| s != id);
            if member {
                set.push(id.to_string());
            }
            set.sort();
            set.dedup();
            if set.is_empty() {
                if let Some(t) = doc["use"].as_table_mut() {
                    t.remove(key);
                }
                continue;
            }
            let mut arr = Array::new();
            for s in set {
                arr.push(Value::from(s));
            }
            doc["use"][key] = value(arr);
        }
        // Keep `[use]`'s intent arrays (leaf values) ahead of any `[use.<id>]` detail sub-table, so the
        // serialized TOML is valid regardless of the order keys were written in (a leaf emitted after a
        // sub-table header would otherwise parse as belonging to that sub-table).
        if let Some(t) = doc["use"].as_table_mut() {
            t.sort_values();
        }

        std::fs::write(&path, doc.to_string())
    }
}

/// An environment variable holding an absolute path.
fn absolute(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

/// The strings of `[use] <key>`.
fn list(doc: &toml_edit::DocumentMut, key: &str) -> Vec<String> {
    doc.get("use")
        .and_then(|u| u.get(key))
        .and_then(|e| e.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// Locate an executable named `name` on `$PATH`, returning the first match. A small built-in `which`
/// so a subject can find a sibling/installed binary without a dependency.
pub(crate) fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|p| p.is_file())
}

#[cfg(test)]
mod registry_tests {
    use super::*;

    // `intended_checks` surfaces subjects in the config's intended set (enabled OR attempted), and only
    // those that opt into a `check`. Exercises the `claude` subject's health check end to end (its
    // `~/.claude` present, source `~/.agents` present but not granted -> a `use-claude` Warn check), and
    // proves an *attempted* subject is reconciled too (SUBJ2), not just an enabled one.
    #[test]
    fn intended_checks_cover_enabled_and_attempted_subjects() {
        let home =
            std::env::temp_dir().join(format!("the-use-intended-checks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::create_dir_all(home.join(".gemini")).unwrap();
        std::fs::create_dir_all(home.join(".agents").join("skills")).unwrap();
        let env = UseEnv::at(&home);
        let reg = SubjectRegistry::with_builtins();

        assert!(
            reg.intended_checks(&env).is_empty(),
            "nothing intended -> no checks"
        );

        env.set_enabled("claude", true).unwrap();
        let checks = reg.intended_checks(&env);
        assert!(
            checks.iter().any(|c| c.id == "use-claude"),
            "enabled claude contributes a check: {checks:?}"
        );
        assert!(
            !checks.iter().any(|c| c.id == "use-gemini"),
            "gemini is neither enabled nor attempted, so it is not checked"
        );

        // A subject whose setup was only *attempted* is still reconciled by doctor (SUBJ2).
        env.set_state("gemini", Intent::Attempted).unwrap();
        let checks = reg.intended_checks(&env);
        assert!(
            checks.iter().any(|c| c.id == "use-gemini"),
            "attempted gemini contributes a check: {checks:?}"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A stand-in for a cli-overlay subject (identity/iCloud/mesh), registered by composition.
    struct FakeSubject;
    impl Subject for FakeSubject {
        fn id(&self) -> &'static str {
            "identity"
        }
        fn kind(&self) -> &'static str {
            "overlay"
        }
        fn summary(&self) -> &'static str {
            "a composed host subject"
        }
        fn probe(&self, _env: &UseEnv) -> SubjectProbe {
            SubjectProbe::default()
        }
        fn activate(&self, _: &UseEnv, _: &UseContext) -> Result<SubjectOutcome, Diagnostic> {
            Ok(SubjectOutcome::default())
        }
        fn deactivate(&self, _env: &UseEnv) -> Result<SubjectOutcome, Diagnostic> {
            Ok(SubjectOutcome::default())
        }
    }

    /// SPEC-0007 ONB6: a host composes its own subject onto the built-ins via the public `register` seam
    /// (no fork), and it is a first-class catalog row routed by id, in registration order.
    #[test]
    fn register_composes_a_host_subject_onto_the_builtins() {
        let reg = SubjectRegistry::with_builtins().register(Box::new(FakeSubject));
        // The composed subject is routable by id and present in the listing after the built-in.
        assert!(
            reg.get("identity").is_some(),
            "composed subject routes by id"
        );
        assert!(reg.get("vscode").is_some(), "built-in still present");
        assert_eq!(
            reg.ids(),
            vec!["vscode", "claude", "gemini", "identity"],
            "registration order is listing order (built-ins precede)"
        );
        // A second registration of an id replaces it where it stood.
        let reg = reg.register(Box::new(FakeSubject));
        assert_eq!(reg.ids(), vec!["vscode", "claude", "gemini", "identity"]);
        // An empty registry starts with nothing; composition builds it up.
        assert!(SubjectRegistry::new().ids().is_empty());
    }
}

#[cfg(test)]
mod config_tests {
    use super::*;

    fn temp_home(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("the-use-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn enabled_round_trips_and_preserves_other_config() {
        let home = temp_home("cfg");
        let env = UseEnv::at(&home);
        assert!(env.enabled_subjects().is_empty());

        // Seed the config with unrelated content + a comment to prove it survives.
        std::fs::create_dir_all(env.thepia_dir()).unwrap();
        std::fs::write(
            env.config_path(),
            "# my thepia config\n[mesh]\nname = \"laptop\"\n",
        )
        .unwrap();

        env.set_enabled("vscode", true).unwrap();
        assert_eq!(env.enabled_subjects(), vec!["vscode".to_string()]);

        let text = std::fs::read_to_string(env.config_path()).unwrap();
        assert!(text.contains("# my thepia config"), "comment preserved");
        assert!(text.contains("name = \"laptop\""), "other table preserved");

        // Enabling again is idempotent (no duplicate).
        env.set_enabled("vscode", true).unwrap();
        assert_eq!(env.enabled_subjects(), vec!["vscode".to_string()]);

        // Disabling removes it, leaving an empty array.
        env.set_enabled("vscode", false).unwrap();
        assert!(env.enabled_subjects().is_empty());
        assert_eq!(env.disabled_subjects(), vec!["vscode".to_string()]);

        // Enabling again takes it back out of the disabled list.
        env.set_enabled("vscode", true).unwrap();
        assert!(env.disabled_subjects().is_empty());

        let _ = std::fs::remove_dir_all(&home);
    }

    // Intent is three-state (SUBJ2): `id` lives in exactly one of enabled/attempted/disabled, and an
    // array left empty is removed so the file stays clean. Attempted ⊆ intended; enabled ⊆ intended.
    #[test]
    fn intent_is_three_state_and_feeds_the_intended_set() {
        let home = temp_home("intent");
        let env = UseEnv::at(&home);

        env.set_state("claude", Intent::Attempted).unwrap();
        assert_eq!(env.attempted_subjects(), vec!["claude".to_string()]);
        assert!(env.enabled_subjects().is_empty());
        assert_eq!(env.intended_subjects(), vec!["claude".to_string()]);

        // Promote to enabled: it leaves `attempted` (now empty, so removed) and enters `enabled`.
        env.set_state("claude", Intent::Enabled).unwrap();
        assert!(env.attempted_subjects().is_empty());
        assert_eq!(env.enabled_subjects(), vec!["claude".to_string()]);
        let text = std::fs::read_to_string(env.config_path()).unwrap();
        assert!(!text.contains("attempted"), "empty array removed: {text}");

        // Disable: it leaves `enabled` and enters `disabled`; intended is then empty.
        env.set_state("claude", Intent::Disabled).unwrap();
        assert_eq!(env.disabled_subjects(), vec!["claude".to_string()]);
        assert!(env.intended_subjects().is_empty());

        let _ = std::fs::remove_dir_all(&home);
    }

    // A hand-authored `[use.<id>]` detail table (SUBJ3) must survive an intent write: the serialized
    // TOML stays valid (leaf arrays kept ahead of the sub-table header) and the detail is still readable.
    #[test]
    fn subject_detail_coexists_with_intent_writes() {
        let home = temp_home("detail");
        let env = UseEnv::at(&home);
        std::fs::create_dir_all(env.thepia_dir()).unwrap();
        std::fs::write(
            env.config_path(),
            "# user config\n[use.agents-repo]\nsource = \"~/work/agents\"\n",
        )
        .unwrap();
        assert_eq!(
            env.subject_detail("agents-repo", "source").as_deref(),
            Some("~/work/agents")
        );

        // An intent write must not corrupt the pre-existing detail table.
        env.set_state("claude", Intent::Enabled).unwrap();
        let text = std::fs::read_to_string(env.config_path()).unwrap();
        assert!(
            text.parse::<toml_edit::DocumentMut>().is_ok(),
            "still valid TOML after the intent write: {text}"
        );
        assert_eq!(
            env.subject_detail("agents-repo", "source").as_deref(),
            Some("~/work/agents"),
            "detail preserved through the intent write: {text}"
        );
        assert_eq!(env.enabled_subjects(), vec!["claude".to_string()]);
        assert!(text.contains("# user config"), "comment preserved: {text}");

        // A missing table or key reads as absent (lenient, CAP7), never a panic.
        assert!(env.subject_detail("nope", "source").is_none());
        assert!(env.subject_detail("agents-repo", "nope").is_none());

        let _ = std::fs::remove_dir_all(&home);
    }
}
