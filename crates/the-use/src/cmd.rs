//! `the use [+SUBJECT | -SUBJECT]` as a routable [`Target`]. A bare `use` registers the app on the
//! machine, repairs the enabled subjects and lists them all; `+SUBJECT` installs and enables a feature, `-SUBJECT` disables it. The result (the
//! resulting state, as a table) goes to stdout; the operational notes (what was installed, PATH and
//! editor next steps) go to stderr, per the channel-discipline rule.

use std::io::{self, Write};

use clap::{Arg, ArgAction, Args, Command, FromArgMatches};
use command::diag::{Diagnostic, Exit};
use command::output::Format;
use command::style::Term;
use command::table::{Cell, Column, Human, Report, Table, Tone};
use command::{CommandDescriptor, Ctx, Form, Invocation, Results, Target, Tier};

use crate::cli::{Action, UseArgs};
use crate::{Subject, SubjectOutcome, SubjectRegistry, UseContext, UseEnv};

/// How the app is registered on the machine: [`crate::register::register`], or a host's extension of it.
pub type Registration = fn(&UseEnv, &UseContext) -> SubjectOutcome;

/// The daemon operations the `use` front-door needs from the hub (`the use <path>` launch, the provider
/// catalog). This is the **port** that keeps `the-use` off the control-socket transport: the crate
/// compiles into both the client binary and thepiad, so it MUST NOT depend on `thepiad-client`. Each
/// binary injects its adapter (the client a `thepiad-client`-backed one, thepiad a direct in-process
/// one) — dependency inversion / ports & adapters, SPEC-0007 SUBJ7 / POL-09. The trait mirrors one
/// control-socket request: an op name + a JSON payload in, a JSON reply out.
pub trait Hub {
    /// Send one op to the hub. A transport failure (e.g. `ConnectionRefused` when the hub is down) is an
    /// `Err`; an application-level failure is carried in the JSON reply (`{"err": ...}`), as the socket
    /// protocol does.
    fn request(&self, op: &str, payload: serde_json::Value) -> io::Result<serde_json::Value>;
}

/// The default [`Hub`]: no transport wired, so every op reads as "the hub is down" (`ConnectionRefused`).
/// A `the-use` built without a binary's adapter (a unit test, or the daemon-side registry before its
/// in-process hub is injected) degrades exactly as an offline hub does, never panics.
pub struct NoHub;

impl Hub for NoHub {
    fn request(&self, _op: &str, _payload: serde_json::Value) -> io::Result<serde_json::Value> {
        Err(io::Error::from(io::ErrorKind::ConnectionRefused))
    }
}

/// A subject lifecycle **write** verb (SPEC-0007 SUBJ4). `use +X` activates, `use -X` deactivates. Routed
/// over the actor protocol to the implementing daemon (SPEC-0009 RES6): the client asks thepiad to run it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lifecycle {
    Activate,
    Deactivate,
}

impl Lifecycle {
    /// The control-socket `op` token (`"activate"` / `"deactivate"`), as the `invoke` payload carries it.
    pub fn op(self) -> &'static str {
        match self {
            Lifecycle::Activate => "activate",
            Lifecycle::Deactivate => "deactivate",
        }
    }
    /// Parse the token back (for the daemon side). Unknown tokens are `None`.
    pub fn parse(op: &str) -> Option<Self> {
        match op {
            "activate" => Some(Lifecycle::Activate),
            "deactivate" => Some(Lifecycle::Deactivate),
            _ => None,
        }
    }
}

/// Execute one subject's lifecycle verb **in the implementing daemon** (thepiad, SUBJ6): look it up,
/// enforce `refuses_disable`, record the SUBJ2 intent at attempt time, and activate/deactivate it against
/// the one registry. thepiad calls this from its `SubjectCapability`; the client never does (it routes the
/// verb to the hub, SUBJ7). The `Ok` outcome and the `Err` diagnostic are both encoded into the reply
/// ([`outcome_to_json`] / [`diag_to_json`], RES6) and the client renders them. This is the execution that
/// used to run client-side in `run_action`'s enable/disable arms, now owned by the hub.
pub fn run_lifecycle(
    reg: &SubjectRegistry,
    env: &UseEnv,
    id: &str,
    op: Lifecycle,
    cx: &UseContext,
) -> Result<SubjectOutcome, Diagnostic> {
    let subject = lookup(reg, id)?;
    match op {
        Lifecycle::Activate => {
            // Record intent at attempt time (SUBJ2) so an explicit `+X` setup that errors is still tracked;
            // a successful `activate` promotes it to `enabled` itself. Only on the attention path: a bare
            // `use` repair (attention=false) must NOT downgrade an already-`enabled` subject to `attempted`.
            if cx.attention {
                let _ = env.set_state(subject.id(), crate::Intent::Attempted);
            }
            subject.activate(env, cx)
        }
        Lifecycle::Deactivate => {
            if let Some(reason) = subject.refuses_disable() {
                return Err(Diagnostic::error(
                    "use-required",
                    format!("`{}` cannot be disabled", subject.id()),
                )
                .cause(reason)
                .exit(Exit::Usage));
            }
            subject.deactivate(env)
        }
    }
}

/// Encode a subject outcome for the control-socket reply (SPEC-0009 RES6). `notes` are the informational
/// diagnostics (the client prints them to stderr), `details` the result facts (stdout). The diagnostics
/// round-trip because [`Diagnostic`] is `Serialize`/`Deserialize`.
pub fn outcome_to_json(outcome: &SubjectOutcome) -> serde_json::Value {
    let notes: Vec<serde_json::Value> = outcome
        .notes
        .iter()
        .map(|d| serde_json::to_value(d).unwrap_or(serde_json::Value::Null))
        .collect();
    let details: Vec<serde_json::Value> = outcome
        .details
        .iter()
        .map(|(k, v)| serde_json::json!({ "key": k.as_ref(), "value": v }))
        .collect();
    serde_json::json!({ "ok": true, "notes": notes, "details": details })
}

/// Decode a subject outcome from thepiad's reply (the inverse of [`outcome_to_json`]). A malformed note
/// is dropped rather than failing the whole reply; detail keys come back owned off the wire (the `Cow`).
pub fn outcome_from_json(v: &serde_json::Value) -> SubjectOutcome {
    let notes = v
        .get("notes")
        .and_then(|n| n.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|d| serde_json::from_value::<Diagnostic>(d.clone()).ok())
                .collect()
        })
        .unwrap_or_default();
    let details = v
        .get("details")
        .and_then(|d| d.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|e| {
                    let key = e.get("key")?.as_str()?.to_string();
                    let value = e.get("value")?.clone();
                    Some((std::borrow::Cow::Owned(key), value))
                })
                .collect()
        })
        .unwrap_or_default();
    SubjectOutcome { notes, details }
}

/// Encode a diagnostic for the `{"err": ...}` reply branch (RES6): the subject's `activate`/`deactivate`
/// failed in thepiad, and the client rebuilds the diagnostic with [`diag_from_json`] to render and exit.
pub fn diag_to_json(d: &Diagnostic) -> serde_json::Value {
    serde_json::to_value(d).unwrap_or(serde_json::Value::Null)
}

/// Decode a diagnostic from a reply's `err` field (the inverse of [`diag_to_json`]). `None` when the value
/// is not a diagnostic shape, so the caller can fall back to a generic error.
pub fn diag_from_json(v: &serde_json::Value) -> Option<Diagnostic> {
    serde_json::from_value::<Diagnostic>(v.clone()).ok()
}

/// Route one subject's lifecycle verb to the implementing daemon and decode its reply (SPEC-0007 SUBJ7:
/// the client does not run the subject, it asks thepiad to). Sends the `invoke` op carrying a WIRE1
/// envelope addressed to the subject (`cap = id`), and unwraps the three reply shapes:
/// a transport failure (hub down) -> a `use-hub-down` diagnostic the caller can detect and degrade on;
/// a routing error (`{"err": ...}`: the subject is not registered in the hub, or timed out) -> an error;
/// a reply envelope whose `payload` is either the subject's own error diagnostic (RES6) or its outcome.
fn hub_lifecycle(
    hub: &dyn Hub,
    id: &str,
    op: Lifecycle,
    cx: &UseContext,
    program: &str,
) -> Result<SubjectOutcome, Diagnostic> {
    let env = tractor::Envelope::request(
        id,
        serde_json::json!({
            "op": op.op(),
            "attention": cx.attention,
            "force": cx.force,
            "update": cx.update,
        }),
    );
    let req = serde_json::to_value(&env).unwrap_or_else(|_| serde_json::json!({}));
    let reply = hub.request("invoke", req).map_err(|e| {
        // Hub down (or its socket unreachable): an honest, detectable diagnostic. The caller degrades
        // (a bare `use` skips the repair; an explicit `+X`/`-X` reports it), never runs the subject itself.
        if matches!(
            e.kind(),
            io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
        ) {
            Diagnostic::error("use-hub-down", "thepiad is not running")
                .cause(format!("cannot reach the control socket: {e}"))
                .help(format!("start it with `{program} use`, then retry"))
                .exit(Exit::NotFound)
        } else {
            Diagnostic::error("use-hub-io", format!("could not ask thepiad to run `{id}`"))
                .cause(e.to_string())
        }
    })?;
    // A routing-level error from the `invoke` op (no provider for this subject, timeout, gone).
    if let Some(err) = reply.get("err").and_then(|e| e.as_str()) {
        return Err(
            Diagnostic::error("use-hub-route", format!("thepiad could not run `{id}`"))
                .cause(format!("the hub reported `{err}`"))
                .help(format!(
                    "the subject may not be registered in this thepiad; run `{program} use` to list subjects"
                )),
        );
    }
    // The reply envelope's payload is the subject's result (RES6).
    let payload = reply
        .get("payload")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    if let Some(errv) = payload.get("err") {
        return Err(diag_from_json(errv)
            .unwrap_or_else(|| Diagnostic::error("use-subject", format!("`{id}` failed"))));
    }
    Ok(outcome_from_json(&payload))
}

/// An option a host's subjects act on. It is in the grammar only when the host offers it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flag {
    Force,
    Update,
}

impl Flag {
    fn id(self) -> &'static str {
        match self {
            Flag::Force => "force",
            Flag::Update => "update",
        }
    }
    fn help(self) -> &'static str {
        match self {
            Flag::Force => "Set up again even when already complete",
            Flag::Update => "Replace an existing install with the latest",
        }
    }
}

/// The `use` command group as a routable [`Target`]. [`Use::default`] is the public command; a host
/// builds on it with its own subjects, setup step, options and aliases.
pub struct Use {
    program: &'static str,
    subjects: fn() -> SubjectRegistry,
    setup: fn(),
    hub: fn() -> Box<dyn Hub>,
    registration: Registration,
    env: fn() -> UseEnv,
    flags: &'static [Flag],
    aliases: &'static [&'static str],
}

impl Default for Use {
    fn default() -> Self {
        Self {
            program: "the",
            subjects: SubjectRegistry::with_builtins,
            // The public default does no setup and wires no transport: `the-use` carries no
            // `thepiad-client` dependency (SUBJ7). The binary injects both — the auto-setup trigger
            // (SPEC-0009 CAP10: base dir + hub autostart, via `thepiad_client::ensure_setup`) through
            // `setup`, and the control-socket [`Hub`] adapter through `hub`.
            setup: || {},
            hub: || Box::new(NoHub),
            registration: crate::register::register,
            env: UseEnv::detect,
            flags: &[],
            aliases: &[],
        }
    }
}

impl Use {
    /// The name the host's commands are suggested under.
    #[must_use]
    pub fn program(mut self, program: &'static str) -> Self {
        self.program = program;
        self
    }
    /// The subjects, built-ins included if the host wants them.
    #[must_use]
    pub fn subjects(mut self, subjects: fn() -> SubjectRegistry) -> Self {
        self.subjects = subjects;
        self
    }
    /// What runs before anything else, in place of the public setup.
    #[must_use]
    pub fn setup(mut self, setup: fn()) -> Self {
        self.setup = setup;
        self
    }
    /// The hub adapter: how `use` reaches thepiad for the ops it routes (`launch`, `daemons`). The binary
    /// injects a transport-backed one ([`Hub`]); the default [`NoHub`] degrades as an offline hub (SUBJ7).
    #[must_use]
    pub fn hub(mut self, hub: fn() -> Box<dyn Hub>) -> Self {
        self.hub = hub;
        self
    }
    /// What registers the app, in place of the public tasks. A host that registers more calls
    /// [`crate::register::register`] and adds to its outcome.
    #[must_use]
    pub fn registration(mut self, registration: Registration) -> Self {
        self.registration = registration;
        self
    }
    /// The environment the command works in. A host with release tracks returns
    /// `UseEnv::detect().with_track(..)`, and replaces [`setup`](Use::setup) too, since the public one
    /// prepares the release's folders.
    #[must_use]
    pub fn env(mut self, env: fn() -> UseEnv) -> Self {
        self.env = env;
        self
    }
    #[must_use]
    pub fn offering(mut self, flags: &'static [Flag]) -> Self {
        self.flags = flags;
        self
    }
    /// Other names for the command itself.
    #[must_use]
    pub fn aliases(mut self, aliases: &'static [&'static str]) -> Self {
        self.aliases = aliases;
        self
    }
}

const DESCRIPTORS: &[CommandDescriptor] = &[CommandDescriptor {
    path: "use",
    group: "use",
    tier: Tier::Core,
    summary: "install and enable thepia features (use subjects)",
}];

impl Target for Use {
    fn id(&self) -> &'static str {
        "use"
    }

    fn descriptors(&self) -> &'static [CommandDescriptor] {
        DESCRIPTORS
    }

    fn augment(&self, root: Command) -> Command {
        let mut cmd = UseArgs::augment_args(Command::new("use"))
            .about("Install and enable Thepia features (use subjects), e.g. `+vscode`.");
        for alias in self.aliases {
            cmd = cmd.alias(*alias);
        }
        for flag in self.flags {
            cmd = cmd.arg(
                Arg::new(flag.id())
                    .long(flag.id())
                    .action(ArgAction::SetTrue)
                    .help(flag.help()),
            );
        }
        root.subcommand(cmd)
    }

    fn execute(&self, inv: &Invocation, ctx: &Ctx) -> Result<Box<dyn Results>, Diagnostic> {
        let args = UseArgs::from_arg_matches(&inv.matches).map_err(|e| {
            Diagnostic::error("use-args", "could not parse `use` arguments")
                .cause(e.to_string())
                .exit(Exit::Usage)
        })?;
        // `--inspect <path>` is a distinct read-only mode: sniff a candidate daemon's embedded manifest
        // without running it (CAP8 identify layer), before any trust/host decision. It needs no hub, so
        // it runs before setup.
        if let Some(path) = args.inspect {
            return inspect(&path);
        }
        (self.setup)();
        let hub = (self.hub)();
        // A path-shaped positional (`the use ./chatd`) is the "run" tier: sniff it, then ask the running
        // thepiad to spawn it as a supervised child (the-side run, vs the cli managed install; IMPL4).
        // A bare name stays a use-subject.
        if let Some(sub) = args.subject.as_deref()
            && looks_like_path(sub)
        {
            return run_daemon(hub.as_ref(), std::path::Path::new(sub), self.program);
        }
        let action = Action::parse(args.subject.as_deref()).map_err(|bad| {
            Diagnostic::error(
                "use-subject",
                format!("not a usable subject token: `{bad}`"),
            )
            .cause("a subject is a name, optionally prefixed `+` (enable) or `-` (disable)")
            .help(format!(
                "e.g. `{0} use +vscode`; run `{0} use` to list subjects",
                self.program
            ))
            .exit(Exit::Usage)
        })?;

        let colored = matches!(ctx.form(), Form::Ansi);
        let h = Human {
            term: Term {
                color: colored,
                tty: ctx.stdout().tty,
            },
            header: !ctx.no_header(),
        };
        let err_term = Term {
            color: ctx.stderr().color,
            tty: ctx.stderr().tty,
        };

        let set = |flag: Flag| self.flags.contains(&flag) && inv.matches.get_flag(flag.id());
        let cx = UseContext {
            attention: !matches!(action, Action::List),
            force: set(Flag::Force),
            update: set(Flag::Update),
        };
        let reg = (self.subjects)();
        let env = (self.env)().with_program(self.program);
        // `the use` renders exactly ONE catalog table across kinds. The list view renders thepiad's
        // subject catalog (the `subjects` op: the registry is moving hub-side, SUBJ6) and folds in the
        // provider daemons thepiad has configured (the `daemons` op). When the hub is down both are
        // absent: subjects fall back to the in-process registry (SUBJ7), providers are simply empty. The
        // `+`/`-` action view renders the acted subject locally. thepiad the *hub* is not a catalog row.
        let rows_override = if matches!(action, Action::List) {
            hub_subjects(hub.as_ref())
        } else {
            None
        };
        let providers = if matches!(action, Action::List) {
            provider_rows(hub.as_ref())
        } else {
            Vec::new()
        };
        let built = run_action(
            &reg,
            &env,
            self.registration,
            action,
            cx,
            hub.as_ref(),
            Catalog {
                rows: rows_override,
                providers,
            },
        )?;
        Ok(Box::new(UseResults {
            report: built.report,
            details: built.details,
            notes: built.notes,
            exit: built.exit,
            h,
            err_term,
        }))
    }
}

/// `the use --inspect <path>`: sniff the binary's embedded manifest (SPEC-0009 CAP8) WITHOUT running
/// it, and render what it declares. A missing manifest is a RESULT ("not a thepia daemon"), not an
/// error; an unreadable or unparseable file is a diagnostic.
fn inspect(path: &std::path::Path) -> Result<Box<dyn Results>, Diagnostic> {
    match tractor::sniff::read_manifest(path) {
        Ok(manifest) => Ok(Box::new(InspectResults {
            path: path.display().to_string(),
            manifest,
        })),
        Err(e) => Err(Diagnostic::error(
            "use-inspect",
            format!("cannot inspect {}", path.display()),
        )
        .cause(e.to_string())
        .help(
            "give a filesystem path (e.g. `./chatd` or an absolute path), relative to the \
                     current directory; `--inspect` reads a file, it does not search `$PATH`",
        )
        .exit(Exit::NotFound)),
    }
}

/// The result of `--inspect`: the path and the manifest it carries (`None` = not a thepia daemon).
/// stdout only (the result); the "not a thepia daemon" case is a normal result, exit 0.
struct InspectResults {
    path: String,
    manifest: Option<tractor::Manifest>,
}

impl Results for InspectResults {
    fn render(&self, out: &mut dyn Write, form: Form) -> io::Result<()> {
        match (form, &self.manifest) {
            (Form::Json, Some(m)) => writeln!(
                out,
                "{}",
                serde_json::json!({
                    "path": self.path, "thepia_daemon": true,
                    "proto": m.proto, "commands": m.commands,
                })
            ),
            (Form::Json, None) => writeln!(
                out,
                "{}",
                serde_json::json!({ "path": self.path, "thepia_daemon": false })
            ),
            (_, Some(m)) => writeln!(
                out,
                "{}: thepia daemon (actor protocol v{}); declares: {}",
                self.path,
                m.proto,
                m.commands.join(", ")
            ),
            (_, None) => writeln!(
                out,
                "{}: not a thepia daemon (no embedded manifest)",
                self.path
            ),
        }
    }
}

/// Does this `use` positional look like a filesystem path (so it means "run this daemon") rather than
/// a subject name? A path contains a separator or a leading `.`/`~`; a bare name (`vscode`)
/// does not. Keeps `the use ./chatd` (run) distinct from `the use +vscode` (enable).
fn looks_like_path(s: &str) -> bool {
    s.contains('/') || s.starts_with('.') || s.starts_with('~')
}

/// `the use <path>`: the **run** tier (the-side). Sniff the binary's manifest (CAP8), then ask the
/// running thepiad to spawn it as a supervised child (SUP3/SUP4) so it connects + registers. Ephemeral
/// (lives with the hub); the persistent managed-service **install** is the `cli` tier (IMPL4). Refuses
/// a binary that carries no thepia manifest (nothing to run).
fn run_daemon(
    hub: &dyn Hub,
    path: &std::path::Path,
    program: &'static str,
) -> Result<Box<dyn Results>, Diagnostic> {
    let manifest = match tractor::sniff::read_manifest(path) {
        Ok(Some(m)) => m,
        Ok(None) => {
            return Err(Diagnostic::error(
                "use-run-not-daemon",
                format!("{} is not a thepia daemon", path.display()),
            )
            .cause("the binary carries no embedded thepia manifest (CAP8)")
            .help(format!(
                "inspect it first: `{program} use --inspect <path>`; only a thepia daemon can be run"
            ))
            .exit(Exit::Usage));
        }
        Err(e) => {
            return Err(Diagnostic::error(
                "use-run-read",
                format!("cannot read {}", path.display()),
            )
            .cause(e.to_string())
            .help("give a filesystem path to a daemon binary")
            .exit(Exit::NotFound));
        }
    };
    // thepiad runs with its own CWD, so hand it an absolute path.
    let abs = std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .display()
        .to_string();
    let name = manifest.commands.first().cloned().unwrap_or_else(|| {
        path.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    });

    let reply = hub
        .request("launch", serde_json::json!({ "path": abs, "name": name }))
        .map_err(|e| {
            if matches!(
                e.kind(),
                io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
            ) {
                Diagnostic::error("use-run-no-daemon", "thepiad is not running")
                    .cause(format!("cannot reach the control socket: {e}"))
                    .help(format!(
                        "start it: `{program} doctor daemon start`, then retry"
                    ))
                    .exit(Exit::NotFound)
            } else {
                Diagnostic::error("use-run-io", "could not ask thepiad to run the daemon")
                    .cause(e.to_string())
            }
        })?;

    if let Some(err) = reply.get("err").and_then(|e| e.as_str()) {
        let cause = match reply.get("detail").and_then(|d| d.as_str()) {
            Some(detail) => format!("{err}: {detail}"),
            None => err.to_string(),
        };
        return Err(
            Diagnostic::error("use-run", format!("thepiad could not run `{name}`")).cause(cause),
        );
    }
    let pid = reply.get("pid").and_then(|p| p.as_u64()).unwrap_or(0);
    Ok(Box::new(RunResults {
        program,
        name,
        path: abs,
        pid,
    }))
}

/// The result of `the use <path>` (run): the provider now running as a thepiad child.
struct RunResults {
    program: &'static str,
    name: String,
    path: String,
    pid: u64,
}

impl Results for RunResults {
    fn render(&self, out: &mut dyn Write, form: Form) -> io::Result<()> {
        match form {
            Form::Json => writeln!(
                out,
                "{}",
                serde_json::json!({ "ran": self.name, "path": self.path, "pid": self.pid })
            ),
            _ => writeln!(
                out,
                "running `{}` from {} (pid {}); `{} {}` is now available",
                self.name, self.path, self.pid, self.program, self.name
            ),
        }
    }
}

/// A built-but-unrendered `use` result.
pub(crate) struct Built {
    report: Report,
    details: Vec<(std::borrow::Cow<'static, str>, serde_json::Value)>,
    notes: Vec<Diagnostic>,
    exit: u8,
}

/// What to render in the one `use` catalog table. `rows` is the subject set: `Some` = thepiad's catalog
/// (the list view, hub up); `None` = build from the in-process registry (the action view, and the list
/// view's hub-down fallback, SUBJ7). `providers` are the configured provider daemons thepiad reported.
pub(crate) struct Catalog {
    pub rows: Option<Vec<Row>>,
    pub providers: Vec<(String, String)>,
}

/// Run a parsed [`Action`] against the subject registry and environment, producing the report (the
/// resulting state as a table), the subjects' details and the stderr notes. Split out so the action ->
/// result mapping is unit-testable against a temp environment, without the real `~/.thepia`. The subject
/// lifecycle runs in thepiad (SUBJ6): the enable/disable/repair verbs are routed through `hub`, never
/// executed in-process; the client keeps the registry only for metadata (token validation, listing, the
/// action-view row).
pub(crate) fn run_action(
    reg: &SubjectRegistry,
    env: &UseEnv,
    register: Registration,
    action: Action,
    cx: UseContext,
    hub: &dyn Hub,
    catalog: Catalog,
) -> Result<Built, Diagnostic> {
    let Catalog {
        rows: rows_override,
        providers,
    } = catalog;
    let program = env.program();
    let mut details = Vec::new();
    let mut notes = Vec::new();
    let only = match action {
        // Bare `use`: register the app, then repair what is enabled, without attention. It adds no
        // feature. The repair is routed to thepiad (SUBJ6/SUBJ7): one subject failing is reported and
        // does not stop the others; if the hub is down, repair is skipped with one honest note (the
        // features are hub-managed and will be repaired once it is up), never run client-side.
        Action::List => {
            let registered = register(env, &cx);
            details.extend(registered.details);
            notes.extend(registered.notes);
            let enabled = env.enabled_subjects();
            for s in reg.iter() {
                if !enabled.iter().any(|e| e == s.id()) || !s.applies(env) {
                    continue;
                }
                match hub_lifecycle(hub, s.id(), Lifecycle::Activate, &cx, program) {
                    Ok(outcome) => {
                        details.extend(outcome.details);
                        notes.extend(outcome.notes);
                    }
                    // Hub down: stop repairing (it is a global condition, not per-subject) and say so once.
                    Err(e) if e.code.as_ref() == "use-hub-down" => {
                        notes.push(e);
                        break;
                    }
                    Err(e) => notes.push(
                        Diagnostic::warning(
                            "use-incomplete",
                            format!("`{}` is not set up", s.id()),
                        )
                        .cause(e.title.clone())
                        .help(format!("run `{program} use +{}` to see why", s.id())),
                    ),
                }
            }
            None
        }
        Action::Enable(id) => {
            // Validate the token against the known subjects (metadata, client-side), then bootstrap and
            // route the activate to thepiad. The intent (SUBJ2) and the work are recorded hub-side.
            let subject = lookup(reg, &id)?;
            let registered = register(env, &cx);
            let outcome = hub_lifecycle(hub, subject.id(), Lifecycle::Activate, &cx, program)?;
            details.extend(registered.details);
            details.extend(outcome.details);
            notes.extend(registered.notes);
            notes.extend(outcome.notes);
            Some(subject.id())
        }
        Action::Disable(id) => {
            // `refuses_disable` is enforced hub-side (the hub owns the lifecycle); the client only
            // validates the token exists before routing.
            let subject = lookup(reg, &id)?;
            let outcome = hub_lifecycle(hub, subject.id(), Lifecycle::Deactivate, &cx, program)?;
            details = outcome.details;
            notes = outcome.notes;
            Some(subject.id())
        }
    };
    let disabled = env.disabled_subjects();
    for s in reg.iter().filter(|s| only.is_none_or(|id| s.id() == id)) {
        if !disabled.iter().any(|d| d == s.id())
            && let Some(what) = s.pending(env)
        {
            notes.push(
                Diagnostic::note("use-pending", format!("{}: {what}", s.id()))
                    .help(format!("{program} use +{}", s.id())),
            );
        }
    }
    let providers: &[(String, String)] = if only.is_none() { &providers } else { &[] };
    let rows = rows_override.unwrap_or_else(|| rows_from_registry(reg, env, only));
    Ok(Built {
        report: Report::new().table("subjects", catalog_table(&rows, providers)),
        details,
        notes,
        exit: 0,
    })
}

/// Resolve a subject id, or a `NotFound` diagnostic that lists the valid ones.
fn lookup<'a>(reg: &'a SubjectRegistry, id: &str) -> Result<&'a dyn Subject, Diagnostic> {
    reg.get(id).ok_or_else(|| {
        Diagnostic::error("unknown-subject", format!("no use subject named `{id}`"))
            .cause("not a registered use subject")
            .help(format!("valid subjects: {}", reg.ids().join(", ")))
            .exit(Exit::NotFound)
    })
}

/// One catalog row: a subject's listing state, independent of where it was built (the in-process
/// registry or thepiad's `subjects` op). `installed = None` renders as "unknown" (a malformed/old reply);
/// both builders fill it with a real probe.
#[derive(Clone)]
pub(crate) struct Row {
    id: String,
    kind: String,
    summary: String,
    enabled: bool,
    installed: Option<bool>,
}

/// Build catalog rows from the **in-process** registry: the bootstrap/fallback path (hub down) and the
/// `+`/`-` action view (`only` limits to one subject). Probes every subject.
fn rows_from_registry(reg: &SubjectRegistry, env: &UseEnv, only: Option<&str>) -> Vec<Row> {
    let enabled = env.enabled_subjects();
    reg.iter()
        .filter(|s| only.is_none_or(|id| s.id() == id))
        .map(|s| Row {
            id: s.id().to_string(),
            kind: s.kind().to_string(),
            summary: s.summary().to_string(),
            enabled: enabled.iter().any(|e| e == s.id()),
            installed: Some(s.probe(env).installed),
        })
        .collect()
}

/// Parse thepiad's `subjects` op reply into catalog rows.
fn parse_subjects(reply: &serde_json::Value) -> Vec<Row> {
    reply
        .get("subjects")
        .and_then(|s| s.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|r| {
                    let id = r.get("id")?.as_str()?.to_string();
                    Some(Row {
                        id,
                        kind: r
                            .get("kind")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        summary: r
                            .get("summary")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        enabled: r.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false),
                        installed: r.get("installed").and_then(|v| v.as_bool()),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Fetch thepiad's subject catalog (the `subjects` op) for the list view. `None` when the hub is down or
/// serves nothing, so the caller falls back to the in-process registry (SUBJ7 bootstrap-degrade). thepiad
/// probes every subject itself (it runs in the user's LaunchAgent session and locates `code`), so there
/// is no command-side merge.
fn hub_subjects(hub: &dyn Hub) -> Option<Vec<Row>> {
    let reply = hub.request("subjects", serde_json::json!({})).ok()?;
    let rows = parse_subjects(&reply);
    if rows.is_empty() { None } else { Some(rows) }
}

/// The one `the use` catalog table: every enable/disable-able thing and its state, across kinds
/// (`extension` / `plugin` subjects, `provider` daemons from thepiad's runtime register). Columns:
/// SUBJECT · KIND · ENABLED · STATE · SUMMARY, where STATE is the kind-appropriate liveness (an
/// extension: installed/not-installed/unknown; a provider: running/stopped). `rows` are the subject rows
/// (from the hub or the in-process registry, already filtered for the action); `providers` are the
/// daemon rows (empty for the action view and when the hub is down).
fn catalog_table(rows: &[Row], providers: &[(String, String)]) -> Table {
    let mut t = Table::new(vec![
        Column::new("subject", "SUBJECT"),
        Column::new("kind", "KIND"),
        Column::new("enabled", "ENABLED"),
        Column::new("state", "STATE"),
        Column::new("summary", "SUMMARY").max_width(56),
    ]);
    for row in rows {
        let state = match row.installed {
            Some(true) => Cell::toned(Tone::Ok, "installed"),
            Some(false) => Cell::toned(Tone::Dim, "not installed"),
            None => Cell::toned(Tone::Dim, "unknown"),
        };
        t.push(vec![
            Cell::from(row.id.clone()),
            Cell::from(row.kind.clone()),
            yes_no(row.enabled),
            state,
            Cell::from(row.summary.clone()),
        ]);
    }
    // Provider daemons configured via `the use <path>` (thepiad's runtime register): always enabled
    // (they are configured), state is the reconciled running/stopped from thepiad.
    for (name, state) in providers {
        let running = state == "running";
        t.push(vec![
            Cell::from(name.clone()),
            Cell::from("provider"),
            yes_no(true),
            if running {
                Cell::toned(Tone::Ok, "running")
            } else {
                Cell::toned(Tone::Dim, state.clone())
            },
            Cell::from(""),
        ]);
    }
    t
}

/// The provider daemons thepiad has configured (via `the use <path>`), as `(name, state)`, from the
/// `daemons` op. Live detection; an unreachable hub yields an empty list (providers simply absent,
/// never an error that blocks the catalog). Kept out of [`run_action`] so that stays deterministic.
fn provider_rows(hub: &dyn Hub) -> Vec<(String, String)> {
    match hub.request("daemons", serde_json::json!({})) {
        Ok(reply) => parse_daemons(&reply),
        Err(_) => Vec::new(),
    }
}

/// The subject catalog rows the implementing daemon serves (SPEC-0007 SUBJ6): one row per registered
/// subject with its listing state — `id`, `kind`, `summary`, the config-intent `enabled` (SUBJ2), and the
/// probed `installed`. thepiad probes every subject itself (it runs in the user's LaunchAgent session and
/// locates `code`, so even the `vscode` subject is probed hub-side). A pure function of registry + env,
/// serialized over the hub's `subjects` op.
pub fn subject_rows(reg: &SubjectRegistry, env: &UseEnv) -> Vec<serde_json::Value> {
    let enabled = env.enabled_subjects();
    reg.iter()
        .map(|s| {
            let on = enabled.iter().any(|e| e == s.id());
            let p = s.probe(env);
            serde_json::json!({
                "id": s.id(), "kind": s.kind(), "summary": s.summary(),
                "enabled": on, "installed": p.installed, "detail": p.detail,
            })
        })
        .collect()
}

/// Pure: parse the `daemons` op reply `{"daemons":[{"name","state",...}]}` into `(name, state)` pairs.
fn parse_daemons(reply: &serde_json::Value) -> Vec<(String, String)> {
    reply
        .get("daemons")
        .and_then(|d| d.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|d| {
                    let name = d.get("name").and_then(|n| n.as_str())?;
                    let state = d.get("state").and_then(|s| s.as_str()).unwrap_or("stopped");
                    Some((name.to_string(), state.to_string()))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn yes_no(b: bool) -> Cell {
    if b {
        Cell::toned(Tone::Ok, "yes")
    } else {
        Cell::toned(Tone::Dim, "no")
    }
}

/// The `use` command result: the state table (stdout) and the action notes (stderr).
pub struct UseResults {
    report: Report,
    details: Vec<(std::borrow::Cow<'static, str>, serde_json::Value)>,
    notes: Vec<Diagnostic>,
    exit: u8,
    h: Human,
    err_term: Term,
}

impl Results for UseResults {
    fn render(&self, out: &mut dyn Write, form: Form) -> io::Result<()> {
        let report = self.report.render(form.format(), self.h);
        if self.details.is_empty() {
            return out.write_all(report.as_bytes());
        }
        if matches!(form, Form::Json) {
            let mut all: serde_json::Value = serde_json::from_str(&report)?;
            for (key, value) in &self.details {
                all[key.as_ref()] = value.clone();
            }
            return writeln!(out, "{all}");
        }
        out.write_all(report.as_bytes())?;
        writeln!(out)?;
        for (key, value) in &self.details {
            match value {
                serde_json::Value::Null => {}
                serde_json::Value::String(s) => writeln!(out, "{key}: {s}")?,
                other => writeln!(out, "{key}: {other}")?,
            }
        }
        Ok(())
    }

    fn render_diagnostics(&self, err: &mut dyn Write, format: Format) -> io::Result<()> {
        for d in &self.notes {
            err.write_all(d.render(format, self.err_term).as_bytes())?;
        }
        Ok(())
    }

    fn diagnostics(&self) -> &[Diagnostic] {
        &self.notes
    }

    fn exit_code(&self) -> u8 {
        self.exit
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn plain_human() -> Human {
        Human {
            term: Term {
                color: false,
                tty: false,
            },
            header: true,
        }
    }

    fn render_plain(r: &dyn Results) -> String {
        let mut buf = Vec::new();
        r.render(&mut buf, Form::Plain).unwrap();
        String::from_utf8(buf).unwrap()
    }

    #[test]
    fn inspect_reports_not_a_thepia_daemon_for_a_plain_binary() {
        // The test binary itself carries no thepia manifest section.
        let exe = std::env::current_exe().unwrap();
        let out = inspect(&exe).expect("inspect ok");
        assert!(
            render_plain(out.as_ref()).contains("not a thepia daemon"),
            "a binary with no manifest reads as not-a-thepia-daemon"
        );
    }

    #[test]
    fn path_shaped_positionals_are_run_not_subjects() {
        assert!(looks_like_path("./chatd"));
        assert!(looks_like_path("target/debug/chatd"));
        assert!(looks_like_path("/abs/chatd"));
        assert!(looks_like_path("~/chatd"));
        assert!(!looks_like_path("vscode"));
        assert!(!looks_like_path("chatd"));
    }

    #[test]
    fn inspect_of_a_missing_path_is_a_diagnostic() {
        let err = inspect(std::path::Path::new("/no/such/binary"))
            .err()
            .expect("missing path is an error");
        let plain = Term {
            color: false,
            tty: false,
        };
        assert!(err.render(Format::Human, plain).contains("use-inspect"));
    }

    fn temp_home(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("the-use-cmd-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn descriptors_match_the_clap_tree() {
        let root = Use::default().augment(Command::new("the"));
        let use_cmd = root
            .get_subcommands()
            .find(|c| c.get_name() == "use")
            .expect("use subcommand folded onto the root");

        let mut real = vec!["use".to_string()];
        for sub in use_cmd.get_subcommands().filter(|c| !c.is_hide_set()) {
            if sub.get_name() == "help" {
                continue;
            }
            real.push(format!("use {}", sub.get_name()));
        }
        real.sort();

        let mut declared: Vec<String> = DESCRIPTORS.iter().map(|d| d.path.to_string()).collect();
        declared.sort();

        assert_eq!(declared, real, "use descriptors must match the clap tree");
    }

    #[test]
    fn descriptor_summaries_follow_the_style_guide() {
        for d in DESCRIPTORS {
            assert!(d.summary.len() <= 60, "`{}` summary too long", d.path);
            assert!(!d.summary.ends_with('.'), "`{}` trailing period", d.path);
            assert_eq!(
                d.summary,
                d.summary.to_lowercase(),
                "`{}` lowercase",
                d.path
            );
            assert_eq!(d.group, "use");
        }
    }

    #[test]
    fn list_renders_the_registered_subjects() {
        let home = temp_home("list");
        let env = UseEnv::at(&home);
        let reg = SubjectRegistry::with_builtins();
        // A couple of provider rows stand in for thepiad's register (no live hub in a unit test).
        let providers = vec![
            ("chat".to_string(), "running".to_string()),
            ("weather".to_string(), "stopped".to_string()),
        ];
        // No subject is enabled, so the repair loop never routes to the hub; NoHub is enough.
        let built = run_action(
            &reg,
            &env,
            unregistered,
            Action::List,
            UseContext::default(),
            &NoHub,
            Catalog {
                rows: None,
                providers,
            },
        )
        .unwrap();
        let mut buf = Vec::new();
        UseResults {
            report: built.report,
            details: built.details,
            notes: built.notes,
            exit: built.exit,
            h: plain_human(),
            err_term: Term {
                color: false,
                tty: false,
            },
        }
        .render(&mut buf, Form::Plain)
        .unwrap();
        let text = String::from_utf8(buf).unwrap();
        // One table carrying every kind: the extension subject and the provider daemons.
        assert!(text.contains("SUBJECT"), "has the catalog header: {text}");
        assert!(text.contains("KIND"), "has the KIND column: {text}");
        assert!(text.contains("STATE"), "has the STATE column: {text}");
        assert!(
            text.contains("vscode"),
            "lists the extension subject: {text}"
        );
        assert!(
            text.contains("extension"),
            "vscode is kind extension: {text}"
        );
        assert!(text.contains("chat"), "lists the provider: {text}");
        assert!(text.contains("running"), "chat state running: {text}");
        assert!(
            text.contains("weather"),
            "lists the stopped provider: {text}"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn subject_rows_probe_every_subject_and_reflect_enabled() {
        let home = temp_home("rows");
        let env = UseEnv::at(&home);
        env.set_enabled("claude", true).unwrap();
        let reg = SubjectRegistry::with_builtins();
        let rows = subject_rows(&reg, &env);

        let by_id = |id: &str| {
            rows.iter()
                .find(|r| r["id"] == id)
                .unwrap_or_else(|| panic!("row {id} present"))
                .clone()
        };
        // Every subject is probed hub-side — vscode included (thepiad locates `code`), no special case.
        for id in ["vscode", "claude", "gemini"] {
            assert!(
                by_id(id)["installed"].is_boolean(),
                "{id} is probed: {}",
                by_id(id)
            );
        }
        // enabled reflects the config intent (SUBJ2).
        assert_eq!(by_id("claude")["enabled"], true);
        assert_eq!(by_id("gemini")["enabled"], false);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A hub whose `subjects` op returns a canned catalog (stands in for thepiad in a unit test).
    struct FakeHub(serde_json::Value);
    impl Hub for FakeHub {
        fn request(&self, op: &str, _: serde_json::Value) -> io::Result<serde_json::Value> {
            if op == "subjects" {
                Ok(self.0.clone())
            } else {
                Ok(serde_json::json!({}))
            }
        }
    }

    #[test]
    fn hub_subjects_reads_the_catalog_and_falls_back_when_down() {
        // thepiad serves the catalog, already probed (vscode included — no command-side merge).
        let reply = serde_json::json!({ "subjects": [
            { "id": "claude", "kind": "plugin", "summary": "s", "enabled": true, "installed": true },
            { "id": "vscode", "kind": "extension", "summary": "s", "enabled": false, "installed": false },
        ]});
        let rows = hub_subjects(&FakeHub(reply)).expect("hub up");
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows.iter().find(|r| r.id == "vscode").unwrap().installed,
            Some(false),
            "vscode's installed comes from the hub, probed there"
        );
        // Hub down -> None, so the caller falls back to the in-process registry (SUBJ7).
        assert!(
            hub_subjects(&NoHub).is_none(),
            "a down hub falls back to the local registry"
        );
    }

    #[test]
    fn parse_daemons_reads_name_and_state_pairs() {
        let reply = serde_json::json!({
            "daemons": [
                { "name": "chat", "kind": "provider", "state": "running", "pid": 5 },
                { "name": "weather", "state": "stopped" },
                { "kind": "provider" },          // no name -> skipped
            ]
        });
        assert_eq!(
            parse_daemons(&reply),
            vec![
                ("chat".to_string(), "running".to_string()),
                ("weather".to_string(), "stopped".to_string()),
            ]
        );
        assert!(parse_daemons(&serde_json::json!({})).is_empty());
    }

    #[test]
    fn enable_then_list_reflects_enabled_state() {
        let home = temp_home("enable");
        // Sibling fake thepiad so activate can install without a real build.
        let dist = home.join("dist");
        std::fs::create_dir_all(&dist).unwrap();
        std::fs::write(dist.join("thepiad"), b"#!/bin/sh\n").unwrap();
        let env = UseEnv::at(&home).with_exe(dist.join("thepia"));
        let reg = SubjectRegistry::with_builtins();
        // thepiad (the DaemonHub) runs vscode's activate against the same env, then the client renders it.
        let hub = DaemonHub {
            env: env.clone(),
            build: SubjectRegistry::with_builtins,
        };

        let built = run_action(
            &reg,
            &env,
            unregistered,
            Action::Enable("vscode".to_string()),
            asked(),
            &hub,
            Catalog {
                rows: None,
                providers: vec![],
            },
        )
        .unwrap();
        assert_eq!(built.exit, 0);
        assert!(!built.notes.is_empty(), "activate produced notes");
        assert_eq!(env.enabled_subjects(), vec!["vscode".to_string()]);

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn unknown_subject_is_a_not_found_diagnostic() {
        let home = temp_home("unknown");
        let env = UseEnv::at(&home);
        let reg = SubjectRegistry::with_builtins();
        // The token is validated client-side before any routing, so the hub is never reached.
        let err = run_action(
            &reg,
            &env,
            unregistered,
            Action::Enable("nope".to_string()),
            asked(),
            &NoHub,
            Catalog {
                rows: None,
                providers: vec![],
            },
        )
        .err()
        .expect("unknown subject is an error");
        assert_eq!(err.code.as_ref(), "unknown-subject");
        assert_eq!(err.exit, Exit::NotFound);
        assert!(err.help.unwrap().contains("vscode"));
        let _ = std::fs::remove_dir_all(&home);
    }

    /// No registration: these tests are about the subjects.
    fn unregistered(_: &UseEnv, _: &UseContext) -> SubjectOutcome {
        SubjectOutcome::new()
    }

    fn asked() -> UseContext {
        UseContext {
            attention: true,
            ..UseContext::default()
        }
    }

    /// Records how it was activated in `~/.thepia/probe.log`, as a host's subject would act on it.
    struct Probe;
    impl Subject for Probe {
        fn id(&self) -> &'static str {
            "identity"
        }
        fn kind(&self) -> &'static str {
            "overlay"
        }
        fn summary(&self) -> &'static str {
            "a host subject"
        }
        fn probe(&self, _: &UseEnv) -> crate::SubjectProbe {
            crate::SubjectProbe::default()
        }
        fn activate(
            &self,
            env: &UseEnv,
            cx: &UseContext,
        ) -> Result<crate::SubjectOutcome, Diagnostic> {
            std::fs::write(env.home().join("probe.log"), format!("{}", cx.attention)).unwrap();
            Ok(crate::SubjectOutcome::new().detail("node_id", "abc"))
        }
        fn pending(&self, _: &UseEnv) -> Option<String> {
            Some("needs Touch ID".to_string())
        }
        fn refuses_disable(&self) -> Option<&'static str> {
            Some("there is no logout")
        }
        fn deactivate(&self, _: &UseEnv) -> Result<crate::SubjectOutcome, Diagnostic> {
            unreachable!("refused before this")
        }
    }

    /// Fails to activate.
    struct Broken;
    impl Subject for Broken {
        fn id(&self) -> &'static str {
            "broken"
        }
        fn kind(&self) -> &'static str {
            "overlay"
        }
        fn summary(&self) -> &'static str {
            "a subject that fails"
        }
        fn probe(&self, _: &UseEnv) -> crate::SubjectProbe {
            crate::SubjectProbe::default()
        }
        fn activate(
            &self,
            _: &UseEnv,
            _: &UseContext,
        ) -> Result<crate::SubjectOutcome, Diagnostic> {
            Err(Diagnostic::error("broke", "it broke"))
        }
        fn deactivate(&self, _: &UseEnv) -> Result<crate::SubjectOutcome, Diagnostic> {
            Ok(crate::SubjectOutcome::new())
        }
    }

    fn host() -> SubjectRegistry {
        SubjectRegistry::new()
            .register(Box::new(Broken))
            .register(Box::new(Probe))
    }

    /// A test hub standing in for thepiad: it runs the routed lifecycle verb **in the "daemon"** against
    /// the same registry + env the client sees (via [`run_lifecycle`]) and returns the RES6-shaped reply,
    /// so the client's routing and decoding (`hub_lifecycle`) are exercised end to end with no real socket.
    struct DaemonHub {
        env: UseEnv,
        build: fn() -> SubjectRegistry,
    }
    impl Hub for DaemonHub {
        fn request(&self, op: &str, payload: serde_json::Value) -> io::Result<serde_json::Value> {
            if op != "invoke" {
                return Err(io::Error::from(io::ErrorKind::ConnectionRefused));
            }
            let envelope: tractor::Envelope =
                serde_json::from_value(payload).map_err(|e| io::Error::other(e.to_string()))?;
            let id = envelope.cap.clone();
            let op = envelope
                .payload
                .get("op")
                .and_then(|v| v.as_str())
                .unwrap_or("probe");
            let cx = UseContext {
                attention: envelope
                    .payload
                    .get("attention")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true),
                force: envelope
                    .payload
                    .get("force")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                update: envelope
                    .payload
                    .get("update")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
            };
            let reg = (self.build)();
            let payload = match Lifecycle::parse(op) {
                Some(lc) => match run_lifecycle(&reg, &self.env, &id, lc, &cx) {
                    Ok(o) => outcome_to_json(&o),
                    Err(d) => serde_json::json!({ "err": diag_to_json(&d) }),
                },
                None => serde_json::json!({ "err": "bad-op" }),
            };
            Ok(serde_json::json!({ "cap": id, "payload": payload }))
        }
    }

    fn run(env: &UseEnv, action: Action, cx: UseContext) -> Result<Built, Diagnostic> {
        let env = env.clone().with_program("thepia");
        let hub = DaemonHub {
            env: env.clone(),
            build: host,
        };
        run_action(
            &host(),
            &env,
            unregistered,
            action,
            cx,
            &hub,
            Catalog {
                rows: None,
                providers: vec![],
            },
        )
    }

    fn rendered(built: Built, form: Form) -> String {
        let mut buf = Vec::new();
        UseResults {
            report: built.report,
            details: built.details,
            notes: built.notes,
            exit: built.exit,
            h: plain_human(),
            err_term: Term {
                color: false,
                tty: false,
            },
        }
        .render(&mut buf, form)
        .unwrap();
        String::from_utf8(buf).unwrap()
    }

    #[test]
    fn bare_use_repairs_what_is_enabled_past_a_failure_and_says_what_is_left() {
        let home = temp_home("repair");
        let env = UseEnv::at(&home);
        env.set_enabled("broken", true).unwrap();
        env.set_enabled("identity", true).unwrap();
        let built = run(&env, Action::List, UseContext::default()).unwrap();
        assert_eq!(
            std::fs::read_to_string(home.join("probe.log")).unwrap(),
            "false",
            "the subject after the failing one ran, without attention"
        );
        let codes: Vec<&str> = built.notes.iter().map(|n| n.code.as_ref()).collect();
        assert_eq!(codes, vec!["use-incomplete", "use-pending"]);
        assert_eq!(built.notes[1].help.as_deref(), Some("thepia use +identity"));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn bare_use_adds_no_feature() {
        let home = temp_home("adds-nothing");
        let env = UseEnv::at(&home);
        let built = run(&env, Action::List, UseContext::default()).unwrap();
        assert!(!home.join("probe.log").exists(), "nothing was activated");
        assert!(env.enabled_subjects().is_empty());
        let codes: Vec<&str> = built.notes.iter().map(|n| n.code.as_ref()).collect();
        assert_eq!(codes, vec!["use-pending"], "it says how to add one");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn registration_runs_for_a_bare_use_and_an_enable_but_not_a_disable() {
        fn marked(_: &UseEnv, _: &UseContext) -> SubjectOutcome {
            SubjectOutcome::new().detail("registered", true)
        }
        let home = temp_home("registers");
        let env = UseEnv::at(&home);
        let registered = |action| {
            let hub = DaemonHub {
                env: env.clone(),
                build: host,
            };
            run_action(
                &host(),
                &env,
                marked,
                action,
                asked(),
                &hub,
                Catalog {
                    rows: None,
                    providers: vec![],
                },
            )
            .map(|built| !built.details.is_empty() && built.details[0].0 == "registered")
            .unwrap()
        };
        assert!(registered(Action::List));
        assert!(registered(Action::Enable("identity".to_string())));
        assert!(!registered(Action::Disable("broken".to_string())));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn bare_use_leaves_a_disabled_subject_alone() {
        let home = temp_home("disabled");
        let env = UseEnv::at(&home);
        env.set_enabled("identity", false).unwrap();
        let built = run(&env, Action::List, UseContext::default()).unwrap();
        assert!(!home.join("probe.log").exists());
        assert!(
            !built.notes.iter().any(|n| n.code.as_ref() == "use-pending"),
            "nothing is asked of the user for what they turned off"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn details_reach_both_text_and_json() {
        let home = temp_home("details");
        let env = UseEnv::at(&home);
        let enable = || Action::Enable("identity".to_string());
        let text = rendered(run(&env, enable(), asked()).unwrap(), Form::Plain);
        assert!(text.contains("node_id: abc"), "{text}");
        let json = rendered(run(&env, enable(), asked()).unwrap(), Form::Json);
        let json: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(json["node_id"], "abc");
        assert!(json["subjects"].is_array(), "{json}");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_subject_can_refuse_to_be_disabled() {
        let home = temp_home("refuse");
        let env = UseEnv::at(&home);
        // `refuses_disable` is enforced hub-side now (run_lifecycle), and the diagnostic round-trips back.
        let err = run(&env, Action::Disable("identity".to_string()), asked())
            .err()
            .expect("refused");
        assert_eq!(err.code.as_ref(), "use-required");
        assert_eq!(err.cause.as_deref(), Some("there is no logout"));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn enable_with_the_hub_down_is_honest_and_runs_nothing() {
        // SUBJ7: with no daemon, an explicit `+X` does NOT execute the subject client-side; it reports the
        // hub is down and exits. `NoHub` stands in for an offline hub.
        let home = temp_home("hub-down");
        let env = UseEnv::at(&home).with_program("thepia");
        let err = run_action(
            &host(),
            &env,
            unregistered,
            Action::Enable("identity".to_string()),
            asked(),
            &NoHub,
            Catalog {
                rows: None,
                providers: vec![],
            },
        )
        .err()
        .expect("hub down is an error, not a client-side run");
        assert_eq!(err.code.as_ref(), "use-hub-down");
        assert!(
            !home.join("probe.log").exists(),
            "the subject must NOT have run in the client"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[cfg(unix)]
    #[test]
    fn messages_name_the_host_program() {
        // The test binary is a program that exists everywhere and is not a daemon. A build sandbox
        // may have no `/bin/echo`.
        let other = std::env::current_exe().unwrap();
        let err = run_daemon(&NoHub, &other, "thepia")
            .err()
            .expect("not a daemon");
        assert!(err.help.unwrap().contains("`thepia use --inspect"));
    }

    #[test]
    fn a_host_offers_its_own_flags_and_aliases() {
        let parse = |target: Use, line: &str| {
            target
                .augment(Command::new("the"))
                .try_get_matches_from(line.split(' '))
        };
        let host = || {
            Use::default()
                .offering(&[Flag::Force, Flag::Update])
                .aliases(&["login"])
        };
        let m = parse(host(), "the login +vscode --force").unwrap();
        let (name, sub) = m.subcommand().unwrap();
        assert_eq!(name, "use");
        assert!(sub.get_flag("force") && !sub.get_flag("update"));
        // The public command has none of them, so the word is left as a subject, which is refused.
        let public = parse(Use::default(), "the use --force").unwrap();
        let (_, sub) = public.subcommand().unwrap();
        let subject = sub.get_one::<String>("subject").map(String::as_str);
        assert!(Action::parse(subject).is_err());
        assert!(parse(Use::default(), "the login").is_err());
    }
}
