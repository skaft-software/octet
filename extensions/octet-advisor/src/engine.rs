//! The advisor state machine: observe primary model turns, ask the reviewer
//! child session, guard its answer, and inject the accepted notes back into the
//! primary session.
//!
//! One engine thread owns all advisor state and never blocks on a review: each
//! review runs on its own worker thread and answers with an `EngineMsg`, so a
//! delivery decision always sees the run state as it is at delivery time (a run
//! that ended while the reviewer was thinking gets a follow-up, not a steer).

use crate::config::{self, Priorities, Settings, Severity};
use crate::conn::{Conn, HostResult};
use crate::guard::Guard;
use crate::prompt::{self, Note};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Reverse-request answer deadline for ordinary host calls.
const CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// `agent/spawn` may build a child session; allow a little more.
const SPAWN_TIMEOUT: Duration = Duration::from_secs(60);
/// `agent/wait` blocks up to 60 s in the host.
const WAIT_TIMEOUT: Duration = Duration::from_secs(70);
/// One `agent/wait` slice.
const WAIT_SLICE_MS: u64 = 20_000;
/// Bounded review log kept for `/advisor dump`.
const LOG_CAPACITY: usize = 200;
/// Advisor child name and profile (lowercase ASCII, at most 48 characters).
const CHILD_TASK_NAME: &str = "advisor";
const CHILD_PROFILE: &str = "advisor";
/// Bound on the reviewer's returned summary, in UTF-8 bytes.
const CHILD_OUTPUT_BYTES: usize = 16_384;

/// Messages the reader thread forwards to the engine.
pub enum EngineMsg {
    /// The issued resource owner from a session-owned host request context.
    Owner(Value),
    /// One committed `model_turn_end` delta and its host request id.
    TurnDelta { payload: Value, parent_id: u64 },
    /// One completed primary run boundary.
    TurnSettled { outcome: String },
    /// Compaction, session switch or resume: rewrite the reviewer's context.
    SessionReset,
    /// One `/advisor` slash command invocation.
    Command {
        id: Value,
        arguments: Vec<String>,
        context: Value,
    },
    /// A reviewer worker finished (or failed) one review.
    ReviewDone(Box<ReviewOutcome>),
    /// The host is shutting the process down.
    Shutdown,
}

/// The live reviewer child session as the host last reported it.
#[derive(Clone, Debug)]
struct Child {
    id: String,
    state: String,
    model: Option<String>,
    usage: Option<Value>,
    cost_microdollars: Option<u64>,
}

/// What one reviewer worker hands back to the engine.
pub struct ReviewOutcome {
    epoch: u64,
    child: Option<Child>,
    notes: Vec<Note>,
    parsed: bool,
    answer: String,
    error: Option<String>,
    elapsed_ms: u128,
    spawned: bool,
}

impl std::fmt::Debug for ReviewOutcome {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ReviewOutcome")
            .field("epoch", &self.epoch)
            .field("notes", &self.notes.len())
            .field("error", &self.error)
            .finish()
    }
}

/// One review's immutable inputs, cloned onto its worker thread.
struct ReviewRequest {
    epoch: u64,
    body: String,
    system: String,
    settings: Settings,
    child: Option<Child>,
    owner: Option<Value>,
    parent_id: u64,
    session_tag: String,
    spawn_index: u64,
}

/// One review-log line.
#[derive(Clone, Debug)]
struct LogLine {
    seq: u64,
    kind: &'static str,
    text: String,
}

#[derive(Debug, Default)]
struct Stats {
    reviews: u64,
    review_failures: u64,
    notes_delivered: u64,
    dropped_noise: u64,
    dropped_duplicates: u64,
    dropped_over_budget: u64,
    steered: u64,
    woken: u64,
    carded: u64,
}

struct Engine {
    conn: Arc<Conn>,
    sender: Sender<EngineMsg>,
    workspace: PathBuf,
    home: Option<PathBuf>,
    settings: Settings,
    priorities: Vec<Priorities>,
    warnings: Vec<String>,
    enabled: bool,
    owner: Option<Value>,
    parent_id: u64,
    pending: Vec<String>,
    steps: u64,
    turns: u64,
    child: Option<Child>,
    spawn_count: u64,
    review_in_flight: bool,
    epoch: u64,
    run_active: bool,
    stopped_by_user: bool,
    immune: u32,
    guard: Guard,
    stats: Stats,
    last_error: Option<String>,
    log: VecDeque<LogLine>,
    log_seq: u64,
}

fn workspace_from_env() -> PathBuf {
    if let Some(value) = std::env::var_os("OCTET_WORKSPACE") {
        let path = PathBuf::from(value);
        if !path.as_os_str().is_empty() {
            return path;
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn home_from_env() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
}

impl Engine {
    fn new(conn: Arc<Conn>, sender: Sender<EngineMsg>) -> Self {
        let workspace = workspace_from_env();
        let home = home_from_env();
        let files = config::load(&workspace, home.as_deref());
        let enabled = files.settings.enabled;
        let mut engine = Self {
            conn,
            sender,
            workspace,
            home,
            settings: files.settings,
            priorities: files.priorities,
            warnings: files.warnings,
            enabled,
            owner: None,
            parent_id: 0,
            pending: Vec::new(),
            steps: 0,
            turns: 0,
            child: None,
            spawn_count: 0,
            review_in_flight: false,
            epoch: 0,
            run_active: false,
            stopped_by_user: false,
            immune: 0,
            guard: Guard::default(),
            stats: Stats::default(),
            last_error: None,
            log: VecDeque::new(),
            log_seq: 0,
        };
        for warning in engine.warnings.clone() {
            engine.log("config", warning);
        }
        engine
    }

    fn log(&mut self, kind: &'static str, text: impl Into<String>) {
        self.log_seq += 1;
        if self.log.len() >= LOG_CAPACITY {
            self.log.pop_front();
        }
        self.log.push_back(LogLine {
            seq: self.log_seq,
            kind,
            text: text.into(),
        });
    }

    fn session_tag(&self) -> String {
        self.owner
            .as_ref()
            .and_then(|owner| owner.get("session_id"))
            .and_then(Value::as_str)
            .map(|value| value.chars().take(12).collect::<String>())
            .unwrap_or_else(|| "session".to_owned())
    }

    fn handle(&mut self, message: EngineMsg) {
        match message {
            EngineMsg::Owner(owner) => {
                let changed = self
                    .owner
                    .as_ref()
                    .and_then(|current| current.get("session_id"))
                    != owner.get("session_id");
                self.owner = Some(owner);
                if changed {
                    // A different durable session: the reviewer child belongs
                    // to the previous one.
                    self.reset_session();
                }
            }
            EngineMsg::TurnDelta { payload, parent_id } => {
                self.parent_id = parent_id;
                self.stopped_by_user = false;
                self.run_active = true;
                self.turns += 1;
                if self.immune > 0 {
                    self.immune -= 1;
                }
                if !self.enabled {
                    return;
                }
                let text = prompt::render_model_turn(&payload);
                if text.trim().is_empty() {
                    return;
                }
                self.pending.push(text);
                self.steps += 1;
            }
            EngineMsg::TurnSettled { outcome } => {
                self.run_active = false;
                if !matches!(outcome.as_str(), "completed") {
                    self.stopped_by_user = true;
                }
                if self.enabled && self.settings.review_mode == config::ReviewMode::AgentEnd {
                    self.steps += 1;
                }
            }
            EngineMsg::SessionReset => self.reset_session(),
            EngineMsg::Command {
                id,
                arguments,
                context,
            } => {
                if let Some(owner) = context.get("resource_owner") {
                    if owner.is_object() {
                        let changed = self
                            .owner
                            .as_ref()
                            .and_then(|current| current.get("session_id"))
                            != owner.get("session_id");
                        self.owner = Some(owner.clone());
                        if changed {
                            self.reset_session();
                        }
                    }
                }
                let (text, notifications) = self.command(&arguments);
                self.conn.respond(
                    &id,
                    json!({"text": text, "notifications": notifications, "context": []}),
                );
            }
            EngineMsg::ReviewDone(outcome) => self.review_done(*outcome),
            EngineMsg::Shutdown => {}
        }
    }

    /// Stop the reviewer child if one is alive, and forget it.
    fn stop_child(&mut self) {
        let Some(child) = self.child.take() else {
            return;
        };
        let mut params = json!({ "parent_request_id": self.parent_id });
        if let Some(owner) = &self.owner {
            params["resource_owner"] = owner.clone();
        }
        params["target"] = json!(child.id);
        if let Err(error) = self.conn.call("agent/stop", params, CALL_TIMEOUT) {
            self.log("stop", format!("reviewer stop: {error}"));
        }
    }

    /// Forget the reviewer session and every delta tied to the old transcript.
    fn reset_session(&mut self) {
        self.epoch += 1;
        self.stop_child();
        self.pending.clear();
        self.steps = 0;
        self.immune = 0;
        self.stopped_by_user = false;
        self.review_in_flight = false;
        self.guard.reset();
        self.log(
            "reset",
            "advisor context reset (compaction or session change)",
        );
    }

    /// Reload `advisor.toml` and `ADVISOR.md` from disk.
    fn reload(&mut self) {
        let files = config::load(&self.workspace, self.home.as_deref());
        self.settings = files.settings;
        self.priorities = files.priorities;
        self.warnings = files.warnings;
        for warning in self.warnings.clone() {
            self.log("config", warning);
        }
    }

    fn command(&mut self, arguments: &[String]) -> (String, Vec<Value>) {
        let action = arguments
            .first()
            .map(|value| value.trim().to_ascii_lowercase())
            .unwrap_or_default();
        match action.as_str() {
            "" => {
                if self.enabled {
                    (self.disable(), Vec::new())
                } else {
                    (self.enable(), Vec::new())
                }
            }
            "on" => (self.enable(), Vec::new()),
            "off" => (self.disable(), Vec::new()),
            "status" => (self.status(), Vec::new()),
            "dump" => (self.dump(), Vec::new()),
            "configure" => (
                format!(
                    "The advisor has no TUI editor. Edit {} or {} and run /advisor on again.",
                    self.workspace.join(".octet/advisor.toml").display(),
                    self.home
                        .clone()
                        .unwrap_or_else(|| PathBuf::from("~/.octet"))
                        .join("advisor.toml")
                        .display()
                ),
                Vec::new(),
            ),
            other => (
                format!(
                    "Unknown /advisor argument {other:?}.\nUsage: /advisor [on|off|status|dump|configure]"
                ),
                Vec::new(),
            ),
        }
    }

    fn enable(&mut self) -> String {
        self.reload();
        self.enabled = true;
        self.epoch += 1;
        // `/advisor on` again restarts the reviewer: stop the child we drop so
        // it does not linger in the host's extension-child budget.
        self.stop_child();
        self.pending.clear();
        self.steps = 0;
        self.immune = 0;
        self.stopped_by_user = false;
        self.review_in_flight = false;
        self.guard.reset();
        self.log("enable", "advisor enabled for this session");
        let mut text = format!(
            "Advisor is enabled ({}). Review mode: {} every {} {}; continue at {}; at most {} non-blocker notes per review.",
            self.settings.model.describe(),
            match self.settings.review_mode {
                config::ReviewMode::Turn => "turn",
                config::ReviewMode::AgentEnd => "agent-end",
            },
            self.settings.review_interval,
            if self.settings.review_interval == 1 { "step" } else { "steps" },
            self.settings.continue_severity.as_str(),
            self.settings.max_notes_per_update,
        );
        if !self.priorities.is_empty() {
            text.push_str(&format!(
                "\nReview priorities: {} file(s) loaded.",
                self.priorities.len()
            ));
        }
        for warning in &self.warnings {
            text.push_str(&format!("\nwarning: {warning}"));
        }
        text
    }

    fn disable(&mut self) -> String {
        self.epoch += 1;
        self.review_in_flight = false;
        self.stop_child();
        self.enabled = false;
        self.pending.clear();
        self.steps = 0;
        self.immune = 0;
        self.log("disable", "advisor disabled for this session");
        "Advisor is disabled for this session.".to_owned()
    }

    fn status(&self) -> String {
        let mut text = String::new();
        if self.enabled {
            text.push_str(&format!(
                "Advisor is enabled ({}).\n",
                self.settings.model.describe()
            ));
        } else {
            text.push_str("Advisor is disabled.\n");
        }
        text.push_str(&format!(
            "Review mode: {} every {} {}; continue at {}; immune turns {}; max non-blockers {}; reviewer tools [{}].\n",
            match self.settings.review_mode {
                config::ReviewMode::Turn => "turn",
                config::ReviewMode::AgentEnd => "agent-end",
            },
            self.settings.review_interval,
            if self.settings.review_interval == 1 { "step" } else { "steps" },
            self.settings.continue_severity.as_str(),
            self.settings.immune_turns,
            self.settings.max_notes_per_update,
            self.settings.tools.join(", "),
        ));
        text.push_str(&format!(
            "Reviews: {} ({} failed). Notes delivered: {} (steered {}, woke {}, cards {}). Dropped: {} noise, {} duplicate, {} over budget.\n",
            self.stats.reviews,
            self.stats.review_failures,
            self.stats.notes_delivered,
            self.stats.steered,
            self.stats.woken,
            self.stats.carded,
            self.stats.dropped_noise,
            self.stats.dropped_duplicates,
            self.stats.dropped_over_budget,
        ));
        text.push_str(&format!(
            "Pending deltas: {}; steps since last review: {}; run active: {}; review in flight: {}.\n",
            self.pending.len(),
            self.steps,
            self.run_active,
            self.review_in_flight
        ));
        match &self.child {
            Some(child) => {
                text.push_str(&format!("Reviewer: {} (state {})", child.id, child.state));
                if let Some(model) = &child.model {
                    text.push_str(&format!(", model {model}"));
                }
                if let Some(cost) = child.cost_microdollars {
                    text.push_str(&format!(", cost ${:.4}", cost as f64 / 1_000_000.0));
                }
                if let Some(usage) = &child.usage {
                    text.push_str(&format!(", usage {usage}"));
                }
                text.push('\n');
            }
            None => text.push_str("Reviewer: not started yet.\n"),
        }
        if let Some(error) = &self.last_error {
            text.push_str(&format!("Last error: {error}\n"));
        }
        for warning in &self.warnings {
            text.push_str(&format!("warning: {warning}\n"));
        }
        text.trim_end().to_owned()
    }

    fn dump(&self) -> String {
        if self.log.is_empty() {
            return "The advisor log is empty.".to_owned();
        }
        self.log
            .iter()
            .map(|line| format!("#{} {}: {}", line.seq, line.kind, line.text))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Advance one pending review when the cadence allows it.
    fn tick(&mut self) {
        if !self.enabled || self.review_in_flight || self.pending.is_empty() {
            return;
        }
        if self.steps < self.settings.review_interval.max(1) {
            return;
        }
        if self.settings.review_mode == config::ReviewMode::AgentEnd && self.run_active {
            return;
        }
        self.start_review();
    }

    fn start_review(&mut self) {
        let delta = self.pending.join("\n---\n");
        let body = prompt::review_message(self.turns, &delta);
        self.pending.clear();
        self.steps = 0;
        self.stats.reviews += 1;
        self.review_in_flight = true;
        self.spawn_count += 1;
        let request = ReviewRequest {
            epoch: self.epoch,
            body,
            system: prompt::system_prompt(&self.priorities),
            settings: self.settings.clone(),
            child: self.child.clone(),
            owner: self.owner.clone(),
            parent_id: self.parent_id,
            session_tag: self.session_tag(),
            spawn_index: self.spawn_count,
        };
        let conn = Arc::clone(&self.conn);
        let sender = self.sender.clone();
        let spawned = std::thread::Builder::new()
            .name("advisor-review".into())
            .spawn(move || {
                let outcome = run_review(&conn, &request);
                let _ = sender.send(EngineMsg::ReviewDone(Box::new(outcome)));
            });
        if let Err(error) = spawned {
            self.review_in_flight = false;
            self.stats.review_failures += 1;
            self.last_error = Some(format!("review thread: {error}"));
            self.log("review", format!("review thread refused: {error}"));
        }
    }

    fn review_done(&mut self, outcome: ReviewOutcome) {
        if outcome.epoch != self.epoch {
            self.log("review", "stale review answer dropped (context was reset)");
            return;
        }
        self.review_in_flight = false;
        self.child = outcome.child;
        if let Some(error) = &outcome.error {
            self.stats.review_failures += 1;
            self.last_error = Some(error.clone());
            self.log("review", format!("review failed: {error}"));
            return;
        }
        self.log(
            "review",
            format!(
                "review {} answered in {} ms ({}): {}",
                self.stats.reviews,
                outcome.elapsed_ms,
                if outcome.spawned {
                    "spawned reviewer"
                } else {
                    "resumed reviewer"
                },
                clip_for_log(&outcome.answer)
            ),
        );
        if !outcome.parsed {
            self.log(
                "parse",
                format!(
                    "unparsable reviewer answer: {}",
                    clip_for_log(&outcome.answer)
                ),
            );
            return;
        }
        let verdict = self
            .guard
            .review(&outcome.notes, self.settings.max_notes_per_update);
        self.stats.dropped_noise += verdict.noise as u64;
        self.stats.dropped_duplicates += verdict.duplicates as u64;
        self.stats.dropped_over_budget += verdict.over_budget as u64;
        if verdict.accepted.is_empty() {
            self.log("guard", "no notes to deliver");
            return;
        }
        let accepted = verdict.accepted.clone();
        self.deliver(&accepted);
    }

    /// Route accepted notes into the primary session using the run state as it
    /// is now, not as it was when the review started.
    fn deliver(&mut self, notes: &[Note]) {
        let text = prompt::advisory_text(notes);
        let loudest = notes
            .iter()
            .map(|note| note.severity)
            .max()
            .unwrap_or(Severity::Nit);
        let immune = self.immune > 0 && loudest != Severity::Blocker;
        let wants_wake =
            !self.stopped_by_user && !immune && loudest >= self.settings.continue_severity;
        let mut delivered = false;
        if self.run_active && !immune {
            match self.inject_user(&text, "steer") {
                Ok(()) => {
                    self.stats.steered += 1;
                    delivered = true;
                }
                Err(error) => self.log("deliver", format!("steer refused: {error}")),
            }
        } else if wants_wake {
            match self.inject_user(&text, "follow_up") {
                Ok(()) => {
                    self.stats.woken += 1;
                    delivered = true;
                }
                Err(error) => self.log("deliver", format!("follow-up refused: {error}")),
            }
        } else {
            match self.inject_card(&text) {
                Ok(()) => {
                    self.stats.carded += 1;
                    delivered = true;
                }
                Err(error) => self.log("deliver", format!("card refused: {error}")),
            }
        }
        if delivered {
            self.stats.notes_delivered += notes.len() as u64;
            self.log(
                "deliver",
                format!(
                    "{} note(s) delivered ({}; run_active {}, stopped {}, immune {})",
                    notes.len(),
                    loudest.as_str(),
                    self.run_active,
                    self.stopped_by_user,
                    self.immune
                ),
            );
            if loudest >= Severity::Concern {
                self.immune = self.settings.immune_turns;
            }
        }
    }

    fn inject_user(&mut self, text: &str, deliver_as: &str) -> HostResult<()> {
        let mut params = json!({ "parent_request_id": self.parent_id });
        if let Some(owner) = &self.owner {
            params["resource_owner"] = owner.clone();
        }
        params["text"] = json!(text);
        params["deliver_as"] = json!(deliver_as);
        self.conn
            .call("session/send_user_message", params, CALL_TIMEOUT)
            .map(|_| ())
    }

    /// A context-only custom message: the primary sees the note with its next
    /// prompt instead of being woken for it.
    fn inject_card(&mut self, text: &str) -> HostResult<()> {
        let mut params = json!({ "parent_request_id": self.parent_id });
        if let Some(owner) = &self.owner {
            params["resource_owner"] = owner.clone();
        }
        params["custom_type"] = json!("advisory");
        params["content"] = json!(text);
        params["display"] = json!(true);
        params["deliver_as"] = json!("steer");
        params["trigger_turn"] = json!(false);
        self.conn
            .call("session/send_message", params, CALL_TIMEOUT)
            .map(|_| ())
    }
}

fn base_params(owner: Option<&Value>, parent_id: u64) -> Value {
    let mut params = json!({ "parent_request_id": parent_id });
    if let Some(owner) = owner {
        params["resource_owner"] = owner.clone();
    }
    params
}

/// One reviewer worker: spawn or resume the child, wait for its answer, parse it.
fn run_review(conn: &Conn, request: &ReviewRequest) -> ReviewOutcome {
    let started = Instant::now();
    let mut child = request.child.clone();
    let mut spawned = false;
    let error: Option<String>;

    if child.is_none() {
        match spawn_reviewer(conn, request) {
            Ok(new_child) => {
                child = Some(new_child);
                spawned = true;
            }
            Err(spawn_error) => {
                return ReviewOutcome {
                    epoch: request.epoch,
                    child: None,
                    notes: Vec::new(),
                    parsed: false,
                    answer: String::new(),
                    error: Some(spawn_error),
                    elapsed_ms: started.elapsed().as_millis(),
                    spawned: false,
                };
            }
        }
    } else if let Some(current) = child.clone() {
        let mut params = base_params(request.owner.as_ref(), request.parent_id);
        params["target"] = json!(current.id);
        params["message"] = json!(request.body);
        if let Err(follow_error) = conn.call("agent/follow_up", params, CALL_TIMEOUT) {
            // A child that cannot be resumed is replaced once.
            match spawn_reviewer(conn, request) {
                Ok(new_child) => {
                    child = Some(new_child);
                    spawned = true;
                }
                Err(spawn_error) => {
                    return ReviewOutcome {
                        epoch: request.epoch,
                        child: None,
                        notes: Vec::new(),
                        parsed: false,
                        answer: String::new(),
                        error: Some(format!(
                            "agent/follow_up: {follow_error}; agent/spawn: {spawn_error}"
                        )),
                        elapsed_ms: started.elapsed().as_millis(),
                        spawned: false,
                    };
                }
            }
        }
    }

    let Some(current) = child.clone() else {
        return ReviewOutcome {
            epoch: request.epoch,
            child: None,
            notes: Vec::new(),
            parsed: false,
            answer: String::new(),
            error: Some("no reviewer child".into()),
            elapsed_ms: started.elapsed().as_millis(),
            spawned,
        };
    };

    let deadline =
        Instant::now() + Duration::from_secs(request.settings.review_timeout_secs.max(10));
    loop {
        let mut params = base_params(request.owner.as_ref(), request.parent_id);
        params["timeout_ms"] = json!(WAIT_SLICE_MS);
        let result = match conn.call("agent/wait", params, WAIT_TIMEOUT) {
            Ok(result) => result,
            Err(wait_error) => {
                error = Some(format!("agent/wait: {wait_error}"));
                break;
            }
        };
        let record = result
            .get("snapshot")
            .and_then(|snapshot| snapshot.get("agents"))
            .and_then(Value::as_array)
            .and_then(|agents| {
                agents.iter().find(|agent| {
                    agent.get("agent_id").and_then(Value::as_str) == Some(current.id.as_str())
                })
            })
            .cloned();
        let Some(record) = record else {
            error = Some(format!("reviewer {} is no longer listed", current.id));
            child = None;
            break;
        };
        let status = record.get("status").cloned().unwrap_or(Value::Null);
        let state = status
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned();
        if let Some(live) = child.as_mut() {
            live.state = state.clone();
            live.usage = record.get("usage").cloned();
            live.cost_microdollars = record.get("cost_microdollars").and_then(Value::as_u64);
        }
        match state.as_str() {
            "completed" | "limit_reached" => {
                let output = status
                    .get("output")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                if state == "limit_reached" && output.trim().is_empty() {
                    error = Some("reviewer stopped at its turn limit".into());
                    break;
                }
                let (notes, parsed) = prompt::parse_notes(&output);
                return ReviewOutcome {
                    epoch: request.epoch,
                    child,
                    notes,
                    parsed,
                    answer: output,
                    error: None,
                    elapsed_ms: started.elapsed().as_millis(),
                    spawned,
                };
            }
            "failed" | "timed_out" | "interrupted" | "shutdown" | "detached" => {
                let detail = status
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("reviewer stopped before answering")
                    .to_owned();
                // The next review starts from a fresh child.
                child = None;
                error = Some(format!("reviewer {state}: {detail}"));
                break;
            }
            _ => {}
        }
        if Instant::now() >= deadline {
            // A stuck reviewer is interrupted, never waited on forever.
            let mut stop = base_params(request.owner.as_ref(), request.parent_id);
            stop["target"] = json!(current.id);
            let _ = conn.call("agent/interrupt", stop, CALL_TIMEOUT);
            error = Some("reviewer did not answer before the review deadline".into());
            break;
        }
    }

    ReviewOutcome {
        epoch: request.epoch,
        child,
        notes: Vec::new(),
        parsed: false,
        answer: String::new(),
        error,
        elapsed_ms: started.elapsed().as_millis(),
        spawned,
    }
}

fn spawn_reviewer(conn: &Conn, request: &ReviewRequest) -> Result<Child, String> {
    let mut params = base_params(request.owner.as_ref(), request.parent_id);
    params["task_name"] = json!(CHILD_TASK_NAME);
    params["profile"] = json!(CHILD_PROFILE);
    params["message"] = json!(format!("{}\n\n{}", request.system, request.body));
    params["idempotency_key"] = json!(format!(
        "advisor-{}-{}",
        request.session_tag, request.spawn_index
    ));
    params["policy"] = json!({
        "tools": request.settings.tools,
        "max_depth": 1,
        "max_concurrent_children": 1,
        "max_turns": request.settings.max_turns,
        "max_tokens": Value::Null,
        "max_cost_microdollars": Value::Null,
        "max_output_bytes": CHILD_OUTPUT_BYTES,
        "timeout_ms": Value::Null,
        "model_selection": request.settings.model.wire(),
    });
    let result = conn
        .call("agent/spawn", params, SPAWN_TIMEOUT)
        .map_err(|error| format!("agent/spawn: {error}"))?;
    let id = result
        .get("agent_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "agent/spawn returned no agent_id".to_owned())?
        .to_owned();
    let model = result.get("resolved_model").and_then(|value| {
        let provider = value.get("provider").and_then(Value::as_str);
        let model = value.get("model").and_then(Value::as_str);
        match (provider, model) {
            (Some(provider), Some(model)) => Some(format!("{provider}/{model}")),
            (_, Some(model)) => Some(model.to_owned()),
            _ => None,
        }
    });
    Ok(Child {
        id,
        state: "running".into(),
        model,
        usage: None,
        cost_microdollars: None,
    })
}

fn clip_for_log(text: &str) -> String {
    let mut line: String = text.trim().chars().take(400).collect();
    line = line.replace('\n', " / ");
    if text.chars().count() > 400 {
        line.push('…');
    }
    line
}

/// Own the engine loop on its own thread.
pub fn run(conn: Arc<Conn>, sender: Sender<EngineMsg>, receiver: Receiver<EngineMsg>) {
    let mut engine = Engine::new(conn, sender);
    loop {
        match receiver.recv_timeout(Duration::from_millis(120)) {
            Ok(EngineMsg::Shutdown) => break,
            Ok(message) => engine.handle(message),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        engine.tick();
    }
}
