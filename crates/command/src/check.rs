//! The standardized doctor/health check schema (SPEC-0009 `CAP12`).
//!
//! The response every actor/daemon returns so `the doctor` can **inventory checks across every registered
//! daemon** and **one common logic** judges + renders them with no per-daemon knowledge. Serde-derived: a
//! [`CheckReport`] travels as a payload over the actor protocol AND is used in-process. Deliberately **not**
//! behind the `cli` feature, so a daemon producer emits it without pulling the command-pipeline / clap
//! surface.
//!
//! The judging is knowledge-free: [`CheckState`] is a closed, ordered set (`Fail` > `Warn` > `Ok`), so the
//! common logic ranks the overall verdict and picks the next action without understanding any check. A
//! [`Fix`] is **graduated and forward-compatible**, anchored by an always-present [`text`](Fix::text): each
//! richer tier is an additive optional field, so a newer producer never breaks an older interpreter (serde
//! ignores unknown fields; the interpreter always has `text`).

use serde::{Deserialize, Serialize};

/// The judged state of one check (closed set, `CAP12`). The declaration order makes it **`Ord`** so common
/// logic ranks the overall verdict by `.max()`: `Fail` > `Warn` > `Ok`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckState {
    Ok,
    Warn,
    Fail,
}

impl CheckState {
    /// The process exit contribution (common judging): `Ok` = 0, anything worse = non-zero.
    pub fn is_problem(self) -> bool {
        self != CheckState::Ok
    }
}

/// A graduated, forward-compatible fix (`CAP12`), anchored by an always-present [`text`](Fix::text). Each
/// richer tier is an **additive optional field**, so a newer producer never breaks an older interpreter: it
/// renders `text` and ignores fields it does not know. Tier 1 = `text`; tier 2 adds `command` (a runnable
/// action); tier 3 adds `options` (choose one of several); tier 4 adds `steps` (an ordered process).
/// `options` / `steps` are recursively [`Fix`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Fix {
    /// A human description of the fix. **Always present** (tier 1); the stable common denominator.
    pub text: String,
    /// A single runnable command that applies the fix (tier 2).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub command: Option<String>,
    /// Alternative fixes, one of which the user picks (tier 3).
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub options: Vec<Fix>,
    /// An ordered multi-step process (tier 4).
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub steps: Vec<Fix>,
}

impl Fix {
    /// Tier 1: a suggested description only.
    pub fn describe(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            command: None,
            options: Vec::new(),
            steps: Vec::new(),
        }
    }

    /// Tier 2: a description plus a runnable command.
    pub fn action(text: impl Into<String>, command: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            command: Some(command.into()),
            options: Vec::new(),
            steps: Vec::new(),
        }
    }

    /// Tier 3: choose one of several fixes.
    pub fn options(text: impl Into<String>, options: Vec<Fix>) -> Self {
        Self {
            text: text.into(),
            command: None,
            options,
            steps: Vec::new(),
        }
    }

    /// Tier 4: an ordered multi-step process.
    pub fn steps(text: impl Into<String>, steps: Vec<Fix>) -> Self {
        Self {
            text: text.into(),
            command: None,
            options: Vec::new(),
            steps,
        }
    }
}

/// One standardized health check (`CAP12`). The fields map to the doctor table's WHAT / STATE / VERSION /
/// DETAIL columns, plus a graduated [`Fix`] and the reporting `source`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Check {
    /// Stable id for this check (e.g. `"cli-install"`).
    pub id: String,
    /// Human label (the WHAT column).
    pub title: String,
    /// Judged state (common logic ranks it; no per-check knowledge needed).
    pub state: CheckState,
    /// A one-line human detail (the DETAIL column).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub detail: Option<String>,
    /// An optional version value (the VERSION column).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub version: Option<String>,
    /// Which actor/daemon reported this check.
    pub source: String,
    /// A graduated fix, present when the check is not `Ok` (optionally a hint on a `Warn`).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub fix: Option<Fix>,
}

impl Check {
    /// A check in the given state; chain [`detail`](Check::detail) / [`version`](Check::version) /
    /// [`fix`](Check::fix) to fill the rest.
    pub fn new(
        id: impl Into<String>,
        title: impl Into<String>,
        state: CheckState,
        source: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            state,
            detail: None,
            version: None,
            source: source.into(),
            fix: None,
        }
    }

    #[must_use]
    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }
    #[must_use]
    pub fn version(mut self, version: impl Into<String>) -> Self {
        self.version = Some(version.into());
        self
    }
    #[must_use]
    pub fn fix(mut self, fix: Fix) -> Self {
        self.fix = Some(fix);
        self
    }
}

/// The current [`CheckReport`] schema version (`WIRE6` / `EVO`): migrations are mechanical, old reports
/// distinguishable.
pub const CHECK_REPORT_V: u8 = 1;

/// A daemon/actor's standardized health response (`CAP12`): a versioned, sourced list of [`Check`]s that
/// `the doctor` inventories and judges.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CheckReport {
    /// Schema version (`WIRE6`).
    pub v: u8,
    /// The reporting daemon/actor.
    pub source: String,
    pub checks: Vec<Check>,
}

impl CheckReport {
    /// A report stamped with the current schema version.
    pub fn new(source: impl Into<String>, checks: Vec<Check>) -> Self {
        Self {
            v: CHECK_REPORT_V,
            source: source.into(),
            checks,
        }
    }

    /// The overall verdict: the **worst** state across the report's checks (`Fail` > `Warn` > `Ok`), `Ok`
    /// when empty. Common judging (`CAP12`); maps to the doctor exit code.
    pub fn overall(&self) -> CheckState {
        self.checks
            .iter()
            .map(|c| c.state)
            .max()
            .unwrap_or(CheckState::Ok)
    }
}

/// The worst state across an **aggregated** set of checks (from many reports), and the **next** action to
/// surface: the first `Fail`, else the first `Warn`, else `None` (SPEC-0007 `DOC5` `pick_next`). Common
/// cross-daemon judging with no per-check knowledge.
pub fn pick_next(checks: &[Check]) -> Option<&Check> {
    checks
        .iter()
        .find(|c| c.state == CheckState::Fail)
        .or_else(|| checks.iter().find(|c| c.state == CheckState::Warn))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_state_ranks_fail_over_warn_over_ok() {
        assert!(CheckState::Fail > CheckState::Warn);
        assert!(CheckState::Warn > CheckState::Ok);
        let states = [CheckState::Ok, CheckState::Fail, CheckState::Warn];
        assert_eq!(states.into_iter().max(), Some(CheckState::Fail));
    }

    #[test]
    fn todays_checks_round_trip_through_json() {
        // The three checks the-doctor renders today (CLI version, thepiad state, install staleness).
        let report = CheckReport::new(
            "the",
            vec![
                Check::new("cli", "thepia (CLI)", CheckState::Ok, "the")
                    .version("0.7.0")
                    .detail("command line"),
                Check::new("thepiad", "thepiad", CheckState::Warn, "the")
                    .detail("not running")
                    .fix(Fix::action("start thepiad", "the doctor daemon start")),
                Check::new("cli-install", "cli install", CheckState::Fail, "the")
                    .version("0.6.0")
                    .detail("installed 0.6.0, current is 0.7.0")
                    .fix(Fix::action("reinstall the CLI", "the use +vscode")),
            ],
        );
        let v = serde_json::to_value(&report).unwrap();
        assert_eq!(v["v"], 1);
        assert_eq!(v["checks"][0]["state"], "ok");
        assert_eq!(v["checks"][2]["fix"]["command"], "the use +vscode");
        let back: CheckReport = serde_json::from_value(v).unwrap();
        assert_eq!(back, report);
        // Overall verdict is the worst state present.
        assert_eq!(report.overall(), CheckState::Fail);
        // pick_next surfaces the first Fail.
        assert_eq!(pick_next(&report.checks).unwrap().id, "cli-install");
    }

    #[test]
    fn fix_ladder_serializes_each_tier() {
        // Tier 1: text only, omits the richer fields on the wire.
        let d = serde_json::to_value(Fix::describe("read the docs")).unwrap();
        assert_eq!(d, serde_json::json!({ "text": "read the docs" }));
        // Tier 2: + command.
        let a = serde_json::to_value(Fix::action("start it", "the doctor daemon start")).unwrap();
        assert_eq!(a["command"], "the doctor daemon start");
        // Tier 3: options are recursively Fix.
        let o = Fix::options(
            "install one of",
            vec![
                Fix::action("via brew", "brew install thepia"),
                Fix::action("via download", "curl ... | sh"),
            ],
        );
        let ov = serde_json::to_value(&o).unwrap();
        assert_eq!(ov["options"][0]["command"], "brew install thepia");
        // Tier 4: ordered steps.
        let s = Fix::steps(
            "migrate",
            vec![
                Fix::action("stop", "the doctor daemon stop"),
                Fix::describe("edit config"),
            ],
        );
        let sv = serde_json::to_value(&s).unwrap();
        assert_eq!(sv["steps"][1], serde_json::json!({ "text": "edit config" }));
    }

    #[test]
    fn fix_is_forward_compatible_an_older_interpreter_still_reads_text() {
        // A newer producer sends a Fix with a field this version does not know. Serde ignores unknown
        // fields, so the older interpreter still parses it and always has `text` to render (CAP12).
        let from_future = serde_json::json!({
            "text": "run the setup wizard",
            "command": "the setup",
            "wizard": { "id": "net", "panes": 3 }
        });
        let fix: Fix = serde_json::from_value(from_future).unwrap();
        assert_eq!(fix.text, "run the setup wizard");
        assert_eq!(fix.command.as_deref(), Some("the setup"));
    }
}
