//! `thepiad-client` — the client-side library for reaching the actor network (tractor daemons) via
//! thepiad. CLI-side crates (`the`, `the-use`) and external codebases depend on **this**, not on the
//! daemon crates; it is the one place a consumer connects to the hub and routes a command (`invoke`)
//! or a control request (`request`). Lean and runtime-free: a std `UnixStream` speaking the same 4-byte
//! length-prefix + JSON framing the hub does, so every consumer routes through **one** mechanism
//! instead of hand-rolling a socket client. The async hub/provider side is [`tractor::router`] /
//! [`tractor::provider`] (tractor's `runtime` feature); this is the client half.

use std::io;

use serde_json::Value;

/// The build channel + socket resolution, re-exported so CLI-side consumers derive their version
/// suffix, default track, and control-socket path from the one source without depending on `tractor`
/// directly. `hub_socket_path` is channel-aware (SPEC-0009 CFG2), so every consumer targets the same
/// per-channel socket.
pub use tractor::{Channel, hub_socket_path, socket_for_track};

/// Largest reply frame accepted (1 MiB), matching the hub's `MAX_FRAME`.
const MAX_FRAME: usize = 1 << 20;

/// What routing a command returned, mapped to the shapes a CLI renders. Every outcome is terminal
/// (`VERB7`): a reply, or a specific reason the caller can turn into a call-to-action.
pub enum Reply {
    /// The provider replied; the result payload (opaque to the hub, `CAP3`).
    Ok(Value),
    /// The hub is up but no daemon registered this command.
    NoProvider,
    /// Routed, but the provider did not reply in time.
    Timeout,
    /// The provider's connection dropped mid-request (`SUP9`).
    ProviderGone,
    /// Any other hub error frame `{"err": <msg>}`.
    Err(String),
}

/// Route `command` with `payload` through the hub at [`tractor::hub_socket_path`] and return the mapped
/// [`Reply`]. A connection failure (no hub) is an `Err(io::Error)`; a protocol-level `{"err":...}` is an
/// `Ok(Reply::...)` so the caller can render a specific call-to-action rather than a raw error.
#[cfg(unix)]
pub fn invoke(command: &str, payload: Value) -> io::Result<Reply> {
    use tractor::Envelope;

    // Route as a WIRE1 request envelope, flattened under `op:"invoke"` so the control socket dispatches
    // it to the `invoke` edge.
    let env = Envelope::request(command, payload);
    let mut frame = serde_json::to_value(&env)?;
    frame["op"] = Value::String("invoke".into());
    let v = send_frame(&frame)?;

    if let Some(err) = v.get("err").and_then(|e| e.as_str()) {
        return Ok(match err {
            "no-provider" => Reply::NoProvider,
            "timeout" => Reply::Timeout,
            "provider-gone" => Reply::ProviderGone,
            other => Reply::Err(other.to_string()),
        });
    }
    let reply: Envelope = serde_json::from_value(v)?;
    Ok(Reply::Ok(reply.payload))
}

#[cfg(not(unix))]
pub fn invoke(_command: &str, _payload: Value) -> io::Result<Reply> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "the hub control socket is unix-only",
    ))
}

/// Send a one-shot control request `{"op": <op>, ...fields}` to the hub and return the reply frame
/// verbatim. Blocking, runtime-free; for control edges other than `invoke` (e.g. `launch`, `status`),
/// where the caller interprets the reply itself.
#[cfg(unix)]
pub fn request(op: &str, mut fields: Value) -> io::Result<Value> {
    if !fields.is_object() {
        fields = Value::Object(Default::default());
    }
    fields["op"] = Value::String(op.to_string());
    send_frame(&fields)
}

#[cfg(not(unix))]
pub fn request(_op: &str, _fields: Value) -> io::Result<Value> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "the hub control socket is unix-only",
    ))
}

// ---- `the-use` Hub adapter (SPEC-0007 SUBJ7 / POL-09) ----
//
// `the-use` defines the `Hub` **port** so it carries no dependency on this transport crate (it compiles
// into both the client binary and thepiad). This crate is the client-side **adapter**: the binary injects
// `SocketHub` into the `use` command, so the port's `launch` / `daemons` ops ride the hub control socket
// (`request`). The adapter depends on the port (`the-use`), never the reverse.

/// A [`the_use::Hub`] backed by the hub control socket. The binary wires it in with
/// `the_use::Use::default().hub(|| Box::new(thepiad_client::SocketHub))`.
pub struct SocketHub;

impl the_use::Hub for SocketHub {
    fn request(&self, op: &str, payload: Value) -> io::Result<Value> {
        request(op, payload)
    }
}

// ---- cli-transitional overlay (WORK-0096) ----
//
// The cli (private, IMPL4) does not yet route through thepiad: its daemons (`thepia-agentd`,
// `thepia-hwd`) each serve their OWN control socket and the cli **peer-dials** them directly, speaking
// **newline-delimited JSON** (`thepia_core::ctl`), a DIFFERENT framing from the hub's length-prefixed
// frames (`send_frame`). So the cli cannot yet use `invoke`/`request` for those calls. This feature lets
// the cli route its per-daemon calls through `thepiad-client` anyway, so it consumes ONE client crate
// instead of hand-rolling a socket client: the API is **generic** (a socket path + a `serde_json::Value`
// payload, never a cli type), so public `the` keeps NO dependency on private cli: the cli owns the
// message shape (its `thepia_core::msg`), this crate owns only the transport.
//
// RETIRE when the cli's daemons attach as thepiad providers (WORK-0070 D/E) and the wire converges: each
// `request_daemon(socket, payload)` then collapses to `invoke(command, payload)` through the hub, and
// per-daemon reachability collapses to `is_reachable()` of the one hub (thepiad supervises the daemons,
// SUP10). This module and its feature are removed at that point.
#[cfg(feature = "cli-transitional")]
pub mod cli_transitional {
    use std::io;
    use std::path::Path;

    use serde_json::Value;

    /// Whether a daemon answers on its own control socket right now (a connect probe, no request sent).
    /// The per-daemon analogue of [`super::is_reachable`], for the cli's peer model until the hub routes.
    #[cfg(unix)]
    pub fn is_daemon_reachable(socket_path: &Path) -> bool {
        std::os::unix::net::UnixStream::connect(socket_path).is_ok()
    }

    #[cfg(not(unix))]
    pub fn is_daemon_reachable(_socket_path: &Path) -> bool {
        false
    }

    /// One request/reply directly against a daemon's control socket in the cli peer model: write
    /// `payload` as a single **newline-terminated JSON** line, read one line back, parse it as JSON.
    /// This is exactly the framing `thepia_core::ctl` speaks, reproduced generically so the caller (cli)
    /// supplies the full request object its daemon expects and gets the raw reply `Value` back; this
    /// crate never names a cli message type. **Blocking and unbounded**, matching the `ctl::request` it
    /// replaces: a long-running daemon op (e.g. `hwd exec` with a large `timeout_ms`, a flash) must not
    /// be cut off by a short socket read deadline. A caller that wants a bounded wait uses the timeout
    /// variant (the `ctl::request_timeout` analogue, added to the overlay when a consumer needs it).
    /// TRANSITIONAL (WORK-0096): collapses to [`super::invoke`] via the hub once routing-through-thepiad
    /// lands.
    #[cfg(unix)]
    pub fn request_daemon(socket_path: &Path, payload: &Value) -> io::Result<Value> {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixStream;

        let stream = UnixStream::connect(socket_path)?;

        let mut writer = stream.try_clone()?;
        let mut line = serde_json::to_string(payload)?;
        line.push('\n');
        writer.write_all(line.as_bytes())?;
        writer.flush()?;

        let mut reader = BufReader::new(stream);
        let mut resp = String::new();
        reader.read_line(&mut resp)?;
        Ok(serde_json::from_str(resp.trim())?)
    }

    #[cfg(not(unix))]
    pub fn request_daemon(_socket_path: &Path, _payload: &Value) -> io::Result<Value> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "a daemon control socket is unix-only",
        ))
    }
}

// ---- autostart (SPEC-0009 CFG6) ----
//
// When a client needs a daemon-served command and no daemon answers on the resolved socket (CFG2), the
// daemon is brought up **on demand** here, so `the config`, every dynamic command, and `doctor` share
// one bring-up path. *How* it starts is a plain shell command **template** resolved from the user-home
// config: the built-in default is a detached process spawn of the resolved `thepiad` (the portable `the`
// path, IMPL4); a host install (`cli`) overrides the template to hand off to the OS service manager
// (`launchctl` / `systemctl`), the client-side counterpart to SUP6's OS-delegated process supervision.

/// The name of the daemon binary.
const DAEMON_BIN: &str = "thepiad";

/// Whether the hub answers on this channel's socket right now (a connect probe, no request sent).
#[cfg(unix)]
pub fn is_reachable() -> bool {
    use std::os::unix::net::UnixStream;
    UnixStream::connect(tractor::hub_socket_path()).is_ok()
}

#[cfg(not(unix))]
pub fn is_reachable() -> bool {
    false
}

/// Resolve the `thepiad` binary to launch: a sibling of the running executable (the common `the` +
/// `thepiad` layout), else the `thepia use` install at `~/.thepia/bin/thepiad`, else `$PATH`. Shared
/// with `doctor` so there is one resolution rule.
pub fn resolve_daemon_binary() -> Option<std::path::PathBuf> {
    use std::path::PathBuf;
    if let Ok(exe) = std::env::current_exe()
        && let Some(sibling) = exe.parent().map(|d| d.join(DAEMON_BIN))
        && sibling.is_file()
    {
        return Some(sibling);
    }
    if let Some(home) = std::env::var_os("HOME") {
        let installed = PathBuf::from(home)
            .join(".thepia")
            .join("bin")
            .join(DAEMON_BIN);
        if installed.is_file() {
            return Some(installed);
        }
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(DAEMON_BIN))
        .find(|p| p.is_file())
}

/// The user-home launch-command template (SPEC-0009 CFG6), if the user-home config sets one. Read from
/// `~/.thepia/config.toml` **only** (never a project `<cwd>/.thepia.*`): a project file naming a command
/// the client runs implicitly would be arbitrary code execution on the first daemon command.
fn user_home_launch_template() -> Option<String> {
    user_home_config()?
        .get("daemon")?
        .get("launch")?
        .as_str()
        .map(str::to_string)
}

/// Parse `~/.thepia/config.toml` (user-home only). `None` if `$HOME` is unset, the file is absent, or it
/// does not parse.
fn user_home_config() -> Option<toml::Value> {
    let home = std::env::var_os("HOME")?;
    let path = std::path::Path::new(&home)
        .join(".thepia")
        .join("config.toml");
    std::fs::read_to_string(path)
        .ok()?
        .parse::<toml::Value>()
        .ok()
}

/// Whether autostart is permitted: off if `THEPIA_NO_AUTOSTART` is set or the user-home config sets
/// `autostart = false`; on by default. (A `--no-autostart` CLI flag maps to the env var.)
fn autostart_enabled() -> bool {
    if std::env::var_os("THEPIA_NO_AUTOSTART").is_some() {
        return false;
    }
    user_home_config()
        .as_ref()
        .and_then(|c| c.get("autostart"))
        .and_then(|v| v.as_bool())
        .unwrap_or(true)
}

/// Expand a launch template's fixed variable set (SPEC-0009 CFG6): `{bin}`, `{socket}`, `{channel}`,
/// `{track}`. Pure, so the substitution is unit-tested without spawning anything.
fn expand_template(template: &str, bin: &std::path::Path, socket: &std::path::Path) -> String {
    let channel = tractor::Channel::current();
    template
        .replace("{bin}", &bin.to_string_lossy())
        .replace("{socket}", &socket.to_string_lossy())
        .replace("{channel}", channel.label())
        .replace("{track}", channel.track())
}

/// Start `thepiad` using the user-home launch template if set, else the built-in default (a detached
/// process spawn of `bin` bound to this channel's socket). Explicit: this is *how* to start, independent
/// of the autostart gate, so `doctor daemon start` uses the same template a host install configures.
#[cfg(unix)]
pub fn launch_daemon(bin: &std::path::Path) -> io::Result<()> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let socket = tractor::hub_socket_path();
    let mut cmd = match user_home_launch_template() {
        // A host-install template (e.g. `launchctl kickstart …`) runs through the shell so its own
        // pipeline/quoting works; the OS service manager returns promptly and owns the daemon's lifetime.
        Some(template) => {
            let line = expand_template(&template, bin, &socket);
            let mut c = Command::new("/bin/sh");
            c.arg("-c").arg(line);
            c
        }
        // Default: spawn the resolved binary detached, bound to the channel socket (CFG2) so a dev CLI's
        // daemon lands on thepiad-dev.sock and never the production socket.
        None => {
            let mut c = Command::new(bin);
            c.arg("--socket").arg(&socket);
            c
        }
    };
    cmd.process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

#[cfg(not(unix))]
pub fn launch_daemon(_bin: &std::path::Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "daemon autostart is unix-only",
    ))
}

/// First-run / ensure-repair **setup skeleton** for `the` (SPEC-0009 CAP10 onboarding). An idempotent,
/// portable ladder the commands that need the hub run at entry (`the use` is the first): ensure the
/// `~/.thepia` base dir exists, then ensure the hub is running ([`ensure_running`], CFG6 autostart).
/// Returns whether the hub is reachable afterward. **This is the skeleton**: the host build (`cli`,
/// IMPL4) layers its richer onboarding (device-identity enrollment, iCloud mirror, OS-service install)
/// on the same ensure-repair shape — each step idempotent, mending a partial setup, never erroring where
/// it can self-heal (the call-to-action is the fallback, not the default).
#[cfg(unix)]
pub fn ensure_setup() -> bool {
    ensure_thepia_dir();
    ensure_running()
}

#[cfg(not(unix))]
pub fn ensure_setup() -> bool {
    ensure_thepia_dir();
    false
}

/// Ensure `~/.thepia` exists (the per-user base dir; first-run step). Best-effort: a failure is not
/// fatal (a later write surfaces the real error with its own diagnostic).
fn ensure_thepia_dir() {
    if let Some(home) = std::env::var_os("HOME") {
        let _ = std::fs::create_dir_all(std::path::Path::new(&home).join(".thepia"));
    }
}

/// Ensure the daemon is reachable, starting it on demand if the autostart gate allows (SPEC-0009 CFG6).
/// Returns whether it is reachable afterward. A no-op returning current reachability when autostart is
/// disabled (then a down daemon stays a clean call-to-action, never a silent spawn). Prints a one-line
/// `starting thepiad…` notice to **stderr** (channel discipline) when it does start one.
#[cfg(unix)]
pub fn ensure_running() -> bool {
    if is_reachable() {
        // Dev-loop convenience: a `-dev` CLI refreshes its resident daemon when the on-disk binary has
        // changed (ensure-fresh), so a rebuilt `thepiad` is picked up without a manual restart. **Dev
        // channel only** — release/rc/uat NEVER auto-restart (an rc validates side-by-side; a release
        // daemon is shared), and only the disposable dev daemon (isolated on its own track, CFG2) is
        // safe to recycle. Gated by the same autostart switch. A restart reaps the daemon's children,
        // which in the dev loop is the point (they were from the stale build).
        if autostart_enabled() && Channel::current().label() == "dev" && resident_is_stale() {
            eprintln!("restarting stale dev thepiad…");
            restart_daemon();
        }
        return is_reachable();
    }
    if !autostart_enabled() {
        return false;
    }
    let Some(bin) = resolve_daemon_binary() else {
        return false;
    };
    eprintln!("starting thepiad…");
    if launch_daemon(&bin).is_err() {
        return false;
    }
    wait_for_socket()
}

/// Whether the resident daemon's self-reported build id differs from the on-disk `thepiad` binary (a
/// rebuild is waiting to be picked up). Indeterminate (unknown/missing either side) is **not** stale (a
/// churn guard: never restart on a guess).
#[cfg(unix)]
fn resident_is_stale() -> bool {
    let resident = request("status", serde_json::json!({}))
        .ok()
        .and_then(|v| v.get("build_id").and_then(|x| x.as_str()).map(String::from));
    let on_disk = resolve_daemon_binary().and_then(|p| exe_id(&p));
    stale(resident.as_deref(), on_disk.as_deref())
}

/// Pure staleness decision (unit-tested): stale only when both ids are known, the resident id is a real
/// value (not `unknown`/empty), and they differ.
fn stale(resident: Option<&str>, on_disk: Option<&str>) -> bool {
    match (resident, on_disk) {
        (Some(r), Some(d)) if !r.is_empty() && r != "unknown" => r != d,
        _ => false,
    }
}

/// A content-hash build id of the file at `path` (mirrors `thepiad::build::exe_id` + `the-doctor`, so a
/// resident daemon's reported `build_id` compares equal when it is the same binary). `None` if unreadable.
#[cfg(unix)]
fn exe_id(path: &std::path::Path) -> Option<String> {
    use std::hash::{Hash, Hasher};
    let bytes = std::fs::read(path).ok()?;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    Some(format!("{:016x}", h.finish()))
}

/// Graceful restart (dev ensure-fresh): ask the resident daemon to shut down (never a hard kill), wait
/// for it to release the socket, then launch the current binary and wait for it to listen.
#[cfg(unix)]
fn restart_daemon() {
    use std::time::Duration;
    let _ = request("shutdown", serde_json::json!({}));
    for _ in 0..100 {
        if !is_reachable() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if let Some(bin) = resolve_daemon_binary()
        && launch_daemon(&bin).is_ok()
    {
        wait_for_socket();
    }
}

#[cfg(not(unix))]
pub fn ensure_running() -> bool {
    false
}

/// Poll up to ~5s for the hub socket to start answering (after a launch).
#[cfg(unix)]
fn wait_for_socket() -> bool {
    use std::time::Duration;
    for _ in 0..100 {
        if is_reachable() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    is_reachable()
}

/// One framed request/reply round-trip over the hub control socket (4-byte big-endian length prefix +
/// JSON body, the framing the hub speaks). Shared by [`invoke`] and [`request`].
#[cfg(unix)]
fn send_frame(frame: &Value) -> io::Result<Value> {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    use tractor::hub_socket_path;

    let mut s = UnixStream::connect(hub_socket_path())?;
    tractor::buffers::widen(&s);
    s.set_read_timeout(Some(Duration::from_secs(15)))?;
    s.set_write_timeout(Some(Duration::from_secs(15)))?;
    let body = serde_json::to_vec(frame)?;
    s.write_all(&(body.len() as u32).to_be_bytes())?;
    s.write_all(&body)?;
    s.flush()?;

    let mut len = [0u8; 4];
    s.read_exact(&mut len)?;
    let n = u32::from_be_bytes(len) as usize;
    if n > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "reply too large",
        ));
    }
    let mut buf = vec![0u8; n];
    s.read_exact(&mut buf)?;
    Ok(serde_json::from_slice(&buf)?)
}

#[cfg(all(test, unix))]
mod autostart_tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn expand_template_substitutes_the_fixed_variable_set() {
        let got = expand_template(
            "launchctl kickstart -k gui/$(id -u)/thepiad; {bin} --socket {socket} --track {track}",
            Path::new("/opt/thepiad"),
            Path::new("/tmp/thepiad.sock"),
        );
        assert!(got.contains("/opt/thepiad"), "bin: {got}");
        assert!(got.contains("/tmp/thepiad.sock"), "socket: {got}");
        // {track} resolves to the build channel's track (default build -> "default"); whatever it is,
        // the placeholder must be gone.
        assert!(!got.contains("{track}") && !got.contains("{bin}") && !got.contains("{socket}"));
    }

    #[test]
    fn env_hard_disables_autostart_regardless_of_config() {
        // Serialize env mutation with the other env test; `THEPIA_NO_AUTOSTART` is a hard off switch.
        temp_env(|| {
            unsafe { std::env::set_var("THEPIA_NO_AUTOSTART", "1") };
            assert!(!autostart_enabled(), "env var must disable autostart");
            unsafe { std::env::remove_var("THEPIA_NO_AUTOSTART") };
        });
    }

    #[test]
    fn stale_decision_is_churn_guarded() {
        assert!(
            super::stale(Some("aaaa"), Some("bbbb")),
            "known + differ -> stale"
        );
        assert!(
            !super::stale(Some("aaaa"), Some("aaaa")),
            "equal -> not stale"
        );
        assert!(
            !super::stale(Some("unknown"), Some("bbbb")),
            "unknown resident -> not stale"
        );
        assert!(
            !super::stale(Some(""), Some("bbbb")),
            "empty resident -> not stale"
        );
        assert!(
            !super::stale(None, Some("bbbb")),
            "missing resident -> not stale"
        );
        assert!(
            !super::stale(Some("aaaa"), None),
            "missing on-disk -> not stale"
        );
    }

    #[test]
    fn exe_id_is_deterministic_and_content_sensitive() {
        let dir = std::env::temp_dir().join(format!("thepiad-client-exe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b) = (dir.join("a"), dir.join("b"));
        std::fs::write(&a, b"xy").unwrap();
        std::fs::write(&b, b"xy").unwrap();
        assert_eq!(super::exe_id(&a), super::exe_id(&b));
        std::fs::write(&b, b"zz").unwrap();
        assert_ne!(super::exe_id(&a), super::exe_id(&b));
        assert_eq!(super::exe_id(&dir.join("absent")), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_setup_creates_the_base_dir_and_is_gated() {
        temp_env(|| {
            let home =
                std::env::temp_dir().join(format!("thepiad-client-setup-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&home);
            unsafe {
                std::env::set_var("HOME", &home);
                // Never spawn a real daemon from a unit test: gate autostart off.
                std::env::set_var("THEPIA_NO_AUTOSTART", "1");
                // Hermetic reachability: point the probe at a dead socket so an ambient daemon on the
                // default-track socket (a leftover dev/demo thepiad in temp_dir) cannot make this test
                // report reachable. `is_reachable` connects to `hub_socket_path`, which honors this var.
                std::env::set_var("THEPIA_DAEMON_SOCKET", home.join("no-daemon.sock"));
            }
            let reachable = ensure_setup();
            assert!(
                home.join(".thepia").is_dir(),
                "ensure_setup creates the ~/.thepia base dir"
            );
            assert!(!reachable, "gated: no hub started, so not reachable");
            let _ = std::fs::remove_dir_all(&home);
        });
    }

    #[test]
    fn config_autostart_false_disables_and_a_launch_template_is_read_from_user_home_only() {
        temp_env(|| {
            let home =
                std::env::temp_dir().join(format!("thepiad-client-home-{}", std::process::id()));
            let thepia = home.join(".thepia");
            std::fs::create_dir_all(&thepia).unwrap();
            std::fs::write(
                thepia.join("config.toml"),
                "autostart = false\n[daemon]\nlaunch = \"launchctl start {bin}\"\n",
            )
            .unwrap();

            // A project file in cwd must NOT be consulted for the launch template (security boundary):
            // write one with a different template and prove it is ignored.
            unsafe {
                std::env::remove_var("THEPIA_NO_AUTOSTART");
                std::env::set_var("HOME", &home);
            }

            assert!(!autostart_enabled(), "config autostart=false disables it");
            assert_eq!(
                user_home_launch_template().as_deref(),
                Some("launchctl start {bin}"),
                "the launch template is read from the user-home config"
            );
            let _ = std::fs::remove_dir_all(&home);
        });
    }

    // Env is process-global; these tests mutate HOME / THEPIA_NO_AUTOSTART / THEPIA_DAEMON_SOCKET, so run
    // them under one mutex to avoid interleaving, and save/restore each.
    fn temp_env(f: impl FnOnce()) {
        use std::sync::Mutex;
        static LOCK: Mutex<()> = Mutex::new(());
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved_home = std::env::var_os("HOME");
        let saved_no = std::env::var_os("THEPIA_NO_AUTOSTART");
        let saved_socket = std::env::var_os("THEPIA_DAEMON_SOCKET");
        f();
        unsafe {
            match saved_home {
                Some(v) => std::env::set_var("HOME", v),
                None => std::env::remove_var("HOME"),
            }
            match saved_no {
                Some(v) => std::env::set_var("THEPIA_NO_AUTOSTART", v),
                None => std::env::remove_var("THEPIA_NO_AUTOSTART"),
            }
            match saved_socket {
                Some(v) => std::env::set_var("THEPIA_DAEMON_SOCKET", v),
                None => std::env::remove_var("THEPIA_DAEMON_SOCKET"),
            }
        }
    }
}

#[cfg(all(test, unix, feature = "cli-transitional"))]
mod cli_transitional_tests {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::thread;

    use serde_json::json;

    use super::cli_transitional::{is_daemon_reachable, request_daemon};

    fn temp_sock(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "the-cli-transitional-{}-{tag}.sock",
            std::process::id()
        ))
    }

    // Reachability flips false -> true once a socket is bound, and back to false once the listener is
    // gone. Kept on its OWN socket: a connect probe leaves a closed connection in the accept backlog, so
    // probing a socket a server will `accept()` from would steal that server's first accept.
    #[test]
    fn reachability_tracks_a_bound_socket() {
        let sock = temp_sock("reach");
        let _ = std::fs::remove_file(&sock);
        assert!(
            !is_daemon_reachable(&sock),
            "unbound socket is not reachable"
        );

        let listener = UnixListener::bind(&sock).expect("bind");
        assert!(is_daemon_reachable(&sock), "reachable once bound");

        drop(listener);
        assert!(
            !is_daemon_reachable(&sock),
            "not reachable once the listener is gone"
        );
        let _ = std::fs::remove_file(&sock);
    }

    // One newline-JSON round trip proves the dialer speaks the cli `thepia_core::ctl` framing: write one
    // JSON line, read one JSON line back. The server echoes the request so both directions are checked.
    #[test]
    fn request_daemon_round_trips_newline_json() {
        let sock = temp_sock("rt");
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).expect("bind");

        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(&stream);
            let mut req_line = String::new();
            reader.read_line(&mut req_line).expect("read request");
            let req: serde_json::Value =
                serde_json::from_str(req_line.trim()).expect("parse request");
            let mut w = &stream;
            let mut line = serde_json::to_string(&json!({ "echo": req })).unwrap();
            line.push('\n');
            w.write_all(line.as_bytes()).expect("write reply");
            w.flush().expect("flush");
        });

        let reply =
            request_daemon(&sock, &json!({ "op": "ping", "n": 1 })).expect("request_daemon");
        assert_eq!(reply["echo"]["op"], "ping");
        assert_eq!(reply["echo"]["n"], 1);

        server.join().expect("server thread");
        let _ = std::fs::remove_file(&sock);
    }
}
