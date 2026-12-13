//! `tractor::task`: the bounded in-memory async-task registry (SPEC-0009 TASK family, WORK-0097).
//!
//! A general daemon primitive. A long operation becomes a **task** so every control request stays
//! bounded (TASK1): `submit` returns a handle at once (TASK2), the deadline and cancellation live in the
//! task (TASK3), and the caller polls or streams the task's state and result (TASK4). This module is the
//! **pure registry + state machine**; async execution of the op and the wire surface layer on top.
//!
//! Boundedness (TASK5): the registry holds at most `max` tasks (100 in production) with a `ttl` on
//! terminal results (24h). A **running** task is never evicted; when the ring is full of running tasks a
//! `submit` is rejected (backpressure); otherwise the oldest **terminal** task is evicted to make room,
//! and any terminal task older than the TTL is swept. Submit is idempotent by key (TASK6). The registry
//! is ephemeral (TASK7): a lost id simply reads as unknown ([`Registry::get`] returns `None`).
//!
//! **Time is injected** as `u64` monotonic milliseconds on every method that needs it, so the registry
//! never reads the OS clock and the conformance vectors are deterministic. The daemon supplies `now`
//! from its own clock and applies the TASK3 deadline policy (caller value, else a per-op default, capped
//! by a hard ceiling) before passing a concrete `deadline_ms`.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

/// An opaque task handle (`t<counter>`), unique within one registry instance.
pub type TaskId = String;

/// A task's lifecycle state (SPEC-0009 TASK4). `Done`, `Failed`, and `Cancelled` are **terminal**.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Queued,
    Running,
    Done,
    Failed,
    Cancelled,
}

impl State {
    /// Whether this is a terminal state (a result/error is final; the task may be evicted).
    pub fn is_terminal(self) -> bool {
        matches!(self, State::Done | State::Failed | State::Cancelled)
    }
}

/// One task's record: its id, op, state, result-or-error, timing, deadline, and idempotency key.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    pub id: TaskId,
    pub op: String,
    pub state: State,
    /// Set iff `state == Done`.
    pub result: Option<Value>,
    /// Set iff `state == Failed | Cancelled` (the reason, e.g. `"timeout"`).
    pub error: Option<String>,
    pub submitted_ms: u64,
    pub updated_ms: u64,
    /// The task's hard deadline (TASK3); the daemon fails a running task past it as `failed("timeout")`.
    pub deadline_ms: u64,
    /// The idempotency key, if the submitter supplied one (TASK6).
    pub key: Option<String>,
}

/// Why a `submit` was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmitError {
    /// The ring is full of **running** tasks, so there is nothing to evict (TASK5 backpressure). The
    /// caller retries later; a destructive op is not started.
    Backpressure,
}

impl std::fmt::Display for SubmitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SubmitError::Backpressure => {
                write!(f, "task registry at capacity (all running); retry later")
            }
        }
    }
}

impl std::error::Error for SubmitError {}

/// Outcome of a `submit`: a fresh task, or the existing one an idempotency key matched (TASK6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Submitted {
    /// A new task was enqueued.
    New(TaskId),
    /// A task with the same idempotency key already exists; its id is returned and nothing new started.
    Existing(TaskId),
}

impl Submitted {
    /// The task id either way (the caller usually does not care which).
    pub fn id(&self) -> &TaskId {
        match self {
            Submitted::New(id) | Submitted::Existing(id) => id,
        }
    }
}

/// The bounded in-memory task registry (SPEC-0009 TASK5). Not thread-safe by itself; the daemon wraps it
/// in its own lock/actor. Insertion order is kept so the oldest terminal task is evicted first.
#[derive(Debug)]
pub struct Registry {
    max: usize,
    ttl_ms: u64,
    next: u64,
    /// Insertion order of live ids (front = oldest).
    order: Vec<TaskId>,
    tasks: HashMap<TaskId, Task>,
    by_key: HashMap<String, TaskId>,
}

impl Registry {
    /// Production defaults (SPEC-0009 TASK5): 100 tasks, 24h TTL.
    pub const DEFAULT_MAX: usize = 100;
    pub const DEFAULT_TTL_MS: u64 = 24 * 60 * 60 * 1000;

    /// A registry with the production bound (100) and TTL (24h).
    pub fn new() -> Self {
        Self::with_bounds(Self::DEFAULT_MAX, Self::DEFAULT_TTL_MS)
    }

    /// A registry with explicit bounds (tests use small values).
    pub fn with_bounds(max: usize, ttl_ms: u64) -> Self {
        Self {
            max: max.max(1),
            ttl_ms,
            next: 1,
            order: Vec::new(),
            tasks: HashMap::new(),
            by_key: HashMap::new(),
        }
    }

    /// Enqueue `op` as a new `Queued` task and return its handle (TASK2), or return the existing task if
    /// `key` matches a live one (TASK6 idempotency). First sweeps TTL-expired terminal tasks (TASK5),
    /// then enforces the bound: if the ring is full it evicts the oldest **terminal** task to make room,
    /// and if every task is **running** it refuses with [`SubmitError::Backpressure`]. `deadline_ms` is
    /// the already-capped hard deadline (TASK3); `now` is monotonic millis.
    pub fn submit(
        &mut self,
        op: impl Into<String>,
        key: Option<String>,
        deadline_ms: u64,
        now: u64,
    ) -> Result<Submitted, SubmitError> {
        self.sweep(now);

        if let Some(k) = key.as_ref()
            && let Some(id) = self.by_key.get(k).cloned()
        {
            if self.tasks.contains_key(&id) {
                return Ok(Submitted::Existing(id));
            }
            // The keyed task was evicted; the key is stale, fall through and mint a new one.
            self.by_key.remove(k);
        }

        self.make_room()?;

        let id = format!("t{}", self.next);
        self.next += 1;
        let task = Task {
            id: id.clone(),
            op: op.into(),
            state: State::Queued,
            result: None,
            error: None,
            submitted_ms: now,
            updated_ms: now,
            deadline_ms,
            key: key.clone(),
        };
        self.tasks.insert(id.clone(), task);
        self.order.push(id.clone());
        if let Some(k) = key {
            self.by_key.insert(k, id.clone());
        }
        Ok(Submitted::New(id))
    }

    /// Mark a queued task `Running`. No-op if the id is unknown or already terminal.
    pub fn start(&mut self, id: &str, now: u64) {
        if let Some(t) = self.tasks.get_mut(id)
            && t.state == State::Queued
        {
            t.state = State::Running;
            t.updated_ms = now;
        }
    }

    /// Mark a task `Done` with its result (TASK4). No-op if unknown or already terminal.
    pub fn complete(&mut self, id: &str, result: Value, now: u64) {
        self.finish(id, State::Done, Some(result), None, now);
    }

    /// Mark a task `Failed` with a reason (e.g. `"timeout"`, TASK3). No-op if unknown or already terminal.
    pub fn fail(&mut self, id: &str, error: impl Into<String>, now: u64) {
        self.finish(id, State::Failed, None, Some(error.into()), now);
    }

    /// Cancel a task by id (SPEC-0009 VERB3 / TASK3): mark it `Cancelled`. No-op if unknown or already
    /// terminal, so a cancel for an evicted/unknown id is harmless.
    pub fn cancel(&mut self, id: &str, now: u64) {
        self.finish(id, State::Cancelled, None, Some("cancelled".into()), now);
    }

    fn finish(
        &mut self,
        id: &str,
        state: State,
        result: Option<Value>,
        error: Option<String>,
        now: u64,
    ) {
        if let Some(t) = self.tasks.get_mut(id)
            && !t.state.is_terminal()
        {
            t.state = state;
            t.result = result;
            t.error = error;
            t.updated_ms = now;
        }
    }

    /// The task's current record, or `None` if it was never submitted or has been evicted/swept (TASK7:
    /// a lost id reads as unknown, the caller re-submits).
    pub fn get(&self, id: &str) -> Option<&Task> {
        self.tasks.get(id)
    }

    /// The ids of **running** tasks whose deadline has passed (`deadline_ms <= now`), for the daemon's
    /// runner to `fail(id, "timeout")` (TASK3). The registry does not act on time itself.
    pub fn expired(&self, now: u64) -> Vec<TaskId> {
        self.tasks
            .values()
            .filter(|t| t.state == State::Running && t.deadline_ms <= now)
            .map(|t| t.id.clone())
            .collect()
    }

    /// Drop terminal tasks whose result is older than the TTL (TASK5 24h). Running tasks are never
    /// swept. Idempotent; the daemon may call it on a timer or before each `submit` (submit does).
    pub fn sweep(&mut self, now: u64) {
        let ttl = self.ttl_ms;
        let expired: Vec<TaskId> = self
            .tasks
            .values()
            .filter(|t| t.state.is_terminal() && now.saturating_sub(t.updated_ms) >= ttl)
            .map(|t| t.id.clone())
            .collect();
        for id in expired {
            self.remove(&id);
        }
    }

    /// Number of live tasks (any state).
    pub fn len(&self) -> usize {
        self.tasks.len()
    }

    /// Whether the registry holds no tasks.
    pub fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }

    /// Number of tasks currently `Running`.
    pub fn running(&self) -> usize {
        self.tasks
            .values()
            .filter(|t| t.state == State::Running)
            .count()
    }

    /// Evict the oldest terminal task until there is room for one more; `Backpressure` if the ring is
    /// full and every task is running (nothing evictable, TASK5).
    fn make_room(&mut self) -> Result<(), SubmitError> {
        while self.tasks.len() >= self.max {
            match self.oldest_terminal() {
                Some(id) => self.remove(&id),
                None => return Err(SubmitError::Backpressure),
            }
        }
        Ok(())
    }

    /// The oldest (earliest-inserted) terminal task id, if any.
    fn oldest_terminal(&self) -> Option<TaskId> {
        self.order
            .iter()
            .find(|id| self.tasks.get(*id).is_some_and(|t| t.state.is_terminal()))
            .cloned()
    }

    fn remove(&mut self, id: &str) {
        if let Some(t) = self.tasks.remove(id)
            && let Some(k) = t.key
            // Only clear the key index if it still points at this id.
            && self.by_key.get(&k).is_some_and(|v| v == id)
        {
            self.by_key.remove(&k);
        }
        self.order.retain(|x| x != id);
    }
}

impl Default for Registry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const DL: u64 = 60_000; // a generous per-task deadline for tests that do not exercise it

    // TASK6: a re-submit with the same idempotency key returns the SAME task, not a duplicate; a
    // different (or absent) key starts a new one.
    #[test]
    fn idempotent_submit_by_key() {
        let mut r = Registry::with_bounds(10, 1000);
        let a = r.submit("flash", Some("k".into()), DL, 0).unwrap();
        let b = r.submit("flash", Some("k".into()), DL, 1).unwrap();
        assert!(matches!(a, Submitted::New(_)));
        assert!(matches!(b, Submitted::Existing(_)));
        assert_eq!(a.id(), b.id());
        assert_eq!(r.len(), 1, "same key must not start a duplicate");

        let c = r.submit("flash", Some("other".into()), DL, 2).unwrap();
        assert!(matches!(c, Submitted::New(_)));
        assert_ne!(a.id(), c.id());

        let d = r.submit("exec", None, DL, 3).unwrap();
        assert_ne!(c.id(), d.id(), "no key => always new");
    }

    // TASK5: at capacity of RUNNING tasks, submit is rejected (backpressure); a running task is never
    // evicted; once one frees up (completes), submit succeeds again.
    #[test]
    fn backpressure_when_full_of_running() {
        let mut r = Registry::with_bounds(2, 1000);
        let a = r.submit("exec", None, DL, 0).unwrap().id().clone();
        let b = r.submit("exec", None, DL, 0).unwrap().id().clone();
        r.start(&a, 0);
        r.start(&b, 0);
        assert_eq!(r.running(), 2);
        assert_eq!(
            r.submit("exec", None, DL, 0),
            Err(SubmitError::Backpressure)
        );

        // Completing one frees a slot (it becomes terminal and evictable).
        r.complete(&a, json!("ok"), 1);
        let c = r.submit("exec", None, DL, 2);
        assert!(c.is_ok(), "a slot opened once a running task finished");
        // The terminal `a` was evicted to make room; the running `b` survived.
        assert!(r.get(&a).is_none(), "oldest terminal evicted");
        assert_eq!(
            r.get(&b).map(|t| t.state),
            Some(State::Running),
            "running never evicted"
        );
    }

    // TASK5: the ring evicts the OLDEST TERMINAL task first; a running task in between is preserved.
    #[test]
    fn evicts_oldest_terminal_preserving_running() {
        let mut r = Registry::with_bounds(3, 1_000_000);
        let a = r.submit("x", None, DL, 0).unwrap().id().clone();
        let b = r.submit("x", None, DL, 0).unwrap().id().clone();
        let c = r.submit("x", None, DL, 0).unwrap().id().clone();
        r.complete(&a, json!(1), 1); // a terminal (oldest)
        r.start(&b, 1); // b running
        r.complete(&c, json!(3), 1); // c terminal

        // Full (3); submitting evicts the oldest TERMINAL = a, not the running b.
        let _d = r.submit("x", None, DL, 2).unwrap();
        assert!(r.get(&a).is_none(), "oldest terminal (a) evicted");
        assert_eq!(
            r.get(&b).map(|t| t.state),
            Some(State::Running),
            "running (b) preserved"
        );
        assert!(r.get(&c).is_some(), "newer terminal (c) kept");
    }

    // TASK5: a terminal task older than the TTL is swept; a running task is never swept.
    #[test]
    fn ttl_sweeps_old_terminal_only() {
        let mut r = Registry::with_bounds(10, 1000);
        let a = r.submit("x", None, DL, 0).unwrap().id().clone();
        let b = r.submit("x", None, DL, 0).unwrap().id().clone();
        r.complete(&a, json!(1), 0); // terminal at t=0
        r.start(&b, 0); // running, deadline DL

        r.sweep(500); // within TTL
        assert!(r.get(&a).is_some());
        r.sweep(1000); // a's result is now TTL-old (updated 0 + ttl 1000 <= 1000)
        assert!(r.get(&a).is_none(), "old terminal swept");
        assert!(r.get(&b).is_some(), "running never swept regardless of age");
    }

    // TASK7: an unknown or evicted id reads as None (ephemeral; caller re-submits).
    #[test]
    fn unknown_id_is_none() {
        let mut r = Registry::with_bounds(10, 1000);
        assert!(r.get("t999").is_none());
        let a = r.submit("x", None, DL, 0).unwrap().id().clone();
        r.complete(&a, json!(1), 0);
        r.sweep(10_000);
        assert!(r.get(&a).is_none(), "swept id reads as unknown");
    }

    // TASK3: a running task past its deadline is reported by `expired`; cancel marks it terminal and is
    // a no-op for an unknown id.
    #[test]
    fn deadline_expiry_and_cancel() {
        let mut r = Registry::with_bounds(10, 1_000_000);
        let a = r
            .submit("exec", None, /*deadline*/ 100, 0)
            .unwrap()
            .id()
            .clone();
        r.start(&a, 0);
        assert!(r.expired(50).is_empty(), "not yet past deadline");
        assert_eq!(r.expired(100), vec![a.clone()], "past deadline reported");

        // The daemon acts on it: fail(timeout).
        r.fail(&a, "timeout", 100);
        assert_eq!(r.get(&a).map(|t| t.state), Some(State::Failed));
        assert_eq!(
            r.get(&a).and_then(|t| t.error.clone()),
            Some("timeout".into())
        );
        assert!(
            r.expired(200).is_empty(),
            "a terminal task is not 'expired'"
        );

        // cancel of an unknown id is harmless (VERB3 idempotent).
        r.cancel("nope", 200);
        // cancel of a terminal task does not overwrite its outcome.
        r.cancel(&a, 200);
        assert_eq!(
            r.get(&a).map(|t| t.state),
            Some(State::Failed),
            "terminal not overwritten"
        );
    }

    // A fresh registry reports empty; submit/start/complete move through the lifecycle.
    #[test]
    fn lifecycle_states() {
        let mut r = Registry::with_bounds(10, 1000);
        assert!(r.is_empty());
        let a = r.submit("x", None, DL, 0).unwrap().id().clone();
        assert_eq!(r.get(&a).map(|t| t.state), Some(State::Queued));
        r.start(&a, 1);
        assert_eq!(r.get(&a).map(|t| t.state), Some(State::Running));
        r.complete(&a, json!({"ok": true}), 2);
        assert_eq!(r.get(&a).map(|t| t.state), Some(State::Done));
        assert_eq!(
            r.get(&a).and_then(|t| t.result.clone()),
            Some(json!({"ok": true}))
        );
    }
}
