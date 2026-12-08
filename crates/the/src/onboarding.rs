//! The bare `the` onboarding surface (SPEC-0009 CAP10): a read-only readiness checklist ending in one
//! next step. It is a **call to action**, not FOMO: it tells the user what to run next, never "reduced
//! mode". Mirrors cli's bare `thepia` (U4). Read-only by design: it reports state and never starts the
//! daemon (bringing the hub up is `the use`'s auto-setup job, CAP10), so merely looking is side-effect
//! free.

use std::io::Write;
use std::process::ExitCode;

/// Render the onboarding surface to stdout (the result of a bare `the`) and exit 0.
pub fn render() -> ExitCode {
    let thepia_dir = home_thepia().map(|d| d.is_dir()).unwrap_or(false);
    let hub = thepiad_client::is_reachable();
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(surface_text(thepia_dir, hub).as_bytes());
    ExitCode::SUCCESS
}

/// The checklist + next-step text. Pure (given the two facts), so it is unit-tested without touching the
/// real home dir or socket.
fn surface_text(thepia_dir: bool, hub: bool) -> String {
    let mark = |ok: bool| if ok { "[x]" } else { "[ ]" };
    let next = if !hub {
        "next: run `the use +vscode` to set up the VS Code extension, or `the use ./<daemon>` to run a \
         provider (either brings the hub up)"
    } else {
        "next: run `the use` to see what is enabled, or `the doctor` for health"
    };
    format!(
        "thepia: getting started\n\n{} ~/.thepia present\n{} thepiad running\n\n-> {next}\n",
        mark(thepia_dir),
        mark(hub),
    )
}

fn home_thepia() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME").map(|h| std::path::Path::new(&h).join(".thepia"))
}

#[cfg(test)]
mod tests {
    use super::surface_text;

    #[test]
    fn surface_lists_state_and_a_next_step() {
        let down = surface_text(true, false);
        assert!(down.contains("[x] ~/.thepia present"));
        assert!(down.contains("[ ] thepiad running"));
        assert!(
            down.contains("the use +vscode"),
            "down -> call to action: {down}"
        );

        let up = surface_text(true, true);
        assert!(up.contains("[x] thepiad running"));
        assert!(up.contains("the doctor"), "up -> next step: {up}");
        // Never framed as a deficiency/FOMO.
        assert!(!up.to_lowercase().contains("reduced"));
    }
}
