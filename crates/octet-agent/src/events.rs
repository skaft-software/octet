//! The agent event surface and run-control messages.

use std::time::Duration;

use octet_ai::{AssistantMessage, Cost, Media, ProviderLifecycle, ToolCallId, Usage};
use serde::Serialize;

use crate::agent::AgentError;
use crate::effect::{EffectAuthorization, ToolEffect, ToolPolicyDenialCode};
use crate::sandbox::EffectiveToolPolicy;
use crate::session::EntryId;
use crate::tool::{ToolError, ToolOutput, ToolProgress};
use crate::tools::deferred::{DeferredHandle, DeferredStopReason};

/// Whether a delegated child inherited an orchestration setting or supplied a
/// host-admitted child-session override.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DelegationPolicySource {
    /// The child uses the parent-owned setting unchanged.
    ParentInherited,
    /// The child-session policy explicitly narrowed this setting.
    ChildOverride,
}

/// Bounded source-only provenance for a delegated child's host-owned runtime.
///
/// This records orchestration inheritance separately from the configuration
/// layer that selected the parent value. It never contains paths, environment
/// values, approval tokens, extension identifiers, or model arguments.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DelegationOrchestrationProvenance {
    /// Source for the child sandbox capability gates.
    pub sandbox: DelegationPolicySource,
    /// Source for the effect-broker policy.
    pub effect_policy: DelegationPolicySource,
    /// Source for exact human-grant/approval authority.
    pub approval_authority: DelegationPolicySource,
    /// Source for the child process environment policy.
    pub environment: DelegationPolicySource,
    /// Source for the workspace and default working directory.
    pub working_directory: DelegationPolicySource,
    /// Source for executable-extension trust.
    pub extension_trust: DelegationPolicySource,
    /// Source for the installed tool scope.
    pub tool_scope: DelegationPolicySource,
    /// Source for child wall-time, token, cost, and output limits.
    pub execution_limits: DelegationPolicySource,
}

impl DelegationOrchestrationProvenance {
    /// Attribute every child orchestration setting to one source.
    pub const fn all(source: DelegationPolicySource) -> Self {
        Self {
            sandbox: source,
            effect_policy: source,
            approval_authority: source,
            environment: source,
            working_directory: source,
            extension_trust: source,
            tool_scope: source,
            execution_limits: source,
        }
    }
}

/// A bounded, host-owned live view of one delegated child.
///
/// The fields are observations from the child session, not extension-supplied
/// prose. Token buckets are disjoint; `reasoning_tokens` is a subset of
/// `output_tokens`. The opaque session reference is safe for a frontend to pass
/// back to the host for read-only inspection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DelegationTelemetryChild {
    /// Stable host-created child ID.
    pub child_id: String,
    /// Public task name selected by the orchestrator.
    pub task_name: String,
    /// Orchestrator profile, when the child was created by an extension.
    pub profile: Option<String>,
    /// Effective inherited model identifier.
    pub model: String,
    /// Current lifecycle state (`pending`, `running`, or a terminal state).
    pub state: String,
    /// Structured phase such as `queued`, `thinking`, or `using_tool`.
    pub phase: String,
    /// Current child tool, if one is executing.
    pub current_tool: Option<String>,
    /// Host-observed child tool starts. The spawn call itself is not included.
    pub tool_use_count: u64,
    /// Prompt tokens billed at the uncached input rate.
    pub input_tokens: u64,
    /// Prompt tokens read from cache.
    pub cache_read_tokens: u64,
    /// Prompt tokens written to cache.
    pub cache_write_tokens: u64,
    /// Generated output tokens reported by the provider for settled turns.
    pub output_tokens: u64,
    /// UI-only estimate including the current provisional text/reasoning stream.
    /// Never used for billing, budgets, or durable usage; absent between streams.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_output_tokens: Option<u64>,
    /// Reasoning tokens, a subset of output tokens.
    pub reasoning_tokens: u64,
    /// Provider-reported total tokens for the child session.
    pub total_tokens: u64,
    /// Exact priced cost when the inherited model has pricing.
    pub cost: Option<Cost>,
    /// Whole microdollar cost for compact frontend rendering.
    pub cost_microdollars: Option<u64>,
    /// Elapsed child wall time in milliseconds.
    pub elapsed_ms: u64,
    /// Bounded machine-readable terminal failure class.
    pub failure_class: Option<String>,
    /// Bounded authoritative terminal failure reason, when applicable.
    pub failure_reason: Option<String>,
    /// Effective inherited capability gates and policy-layer provenance.
    pub effective_tool_policy: EffectiveToolPolicy,
    /// Parent inheritance versus child-session override provenance.
    pub orchestration_provenance: DelegationOrchestrationProvenance,
    /// Opaque host-owned child transcript reference.
    pub session: Option<String>,
}

/// Complete monotonic telemetry for the current delegation team.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DelegationTelemetrySnapshot {
    /// Monotonic revision within the owning delegation manager.
    pub revision: u64,
    /// Host capture time in Unix milliseconds.
    pub captured_at_ms: u64,
    /// Current children in stable manager order.
    pub children: Vec<DelegationTelemetryChild>,
    /// Sum of the currently observed child whole-microdollar costs.
    pub total_cost_microdollars: Option<u64>,
    /// Bounded failure outside a child row, such as a rejected spawn.
    pub failure_reason: Option<String>,
    /// Bounded machine-readable class for `failure_reason`.
    pub failure_class: Option<String>,
}

/// Secret-safe result of the host-owned tool admission check.
///
/// The decision never contains model arguments, tool output, host paths, shell
/// paths, credentials, or provider payloads. `authorization` is present only
/// when `allowed` is true; `denial_code` is present only when it is false.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ToolPolicyDecision {
    /// The trusted effect classification, absent when the tool rejected the
    /// call before classification could complete (for example, an argument or
    /// capability gate).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effect: Option<ToolEffect>,
    /// Whether this exact call passed effect admission.
    pub allowed: bool,
    /// The authority that admitted the effect.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authorization: Option<EffectAuthorization>,
    /// Stable denial code, intentionally distinct from model-facing error text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub denial_code: Option<ToolPolicyDenialCode>,
    /// Effective capability gates, limits, and configuration-layer provenance.
    pub policy: EffectiveToolPolicy,
}

/// Auxiliary provider operation whose recovery must not invalidate main output.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderOperation {
    /// Local handoff-summary inference.
    LocalCompaction,
    /// Tool-free abandoned-branch handoff summary.
    BranchSummary,
    /// Native Responses compact endpoint.
    NativeCompaction,
    /// Tool-free final-answer acceptance gate.
    TerminalGate,
}

/// Events emitted by a [`Run`](crate::Run).
///
/// All events are non-error: a successfully started run always emits exactly
/// one [`AgentEvent::RunFinished`] as its final event, even when it fails or
/// is aborted. Errors that occur *before* a run starts are returned by
/// [`Agent::prompt`](crate::Agent::prompt) instead. Tool failures are not run
/// failures. Transport/execution failures arrive as `Err` inside
/// [`AgentEvent::ToolFinished`]; a completed rich result may instead be
/// `Ok(output)` with [`ToolOutput::is_error`](crate::ToolOutput::is_error)
/// set, preserving structured media/details while still becoming an error
/// tool result for the model.
///
/// Streaming events are never persisted in the session; only completed
/// messages and tool results are.
#[derive(Debug)]
pub enum AgentEvent {
    /// An extension observation failed without changing the run's outcome.
    /// This is host-authored, payload-free diagnostic text, never model input.
    ExtensionObservationWarning {
        /// Bounded diagnostic identifying the failed observation boundary.
        message: String,
    },
    /// The provider refused audio, so octet left it out and kept the session usable.
    AudioLeftOut {
        /// Clips no longer sent. The session still holds the originals.
        clips: usize,
        /// What happened and what to do, in octet's own words.
        message: String,
    },
    /// A custom message has been durably committed, including native image preparation.
    CustomMessageCommitted {
        /// Actual session entry identity.
        entry_id: EntryId,
        /// Prepared persisted custom content and inert metadata.
        message: crate::session::CustomMessage,
        /// Actual durable entry timestamp.
        timestamp_unix_ms: u64,
    },
    /// A text or reasoning delta from the model. Raw tool-argument deltas are
    /// never exposed; assembled arguments arrive in [`AgentEvent::ToolStarted`].
    OutputDelta {
        /// Whether this is visible text or reasoning output.
        channel: OutputChannel,
        /// The delta text.
        text: String,
    },

    /// Uncommitted text recovered from an interrupted previous attempt.
    /// This is historical progress, never part of the current answer, usage,
    /// or provider replay. Consumers may display it in a separate recovery view.
    RecoveredOutput {
        /// The recovered content's channel.
        channel: OutputChannel,
        /// The durable partial prefix, not a completed assistant response.
        text: String,
    },

    /// A complete generated media part from the current provider attempt.
    ///
    /// Like [`AgentEvent::OutputDelta`], this is provisional until the matching
    /// [`AgentEvent::TurnFinished`]. A later `ProviderRetry` or
    /// `CandidateRejected` discards it.
    OutputMedia {
        /// Canonical content-part index within the assistant message.
        index: usize,
        /// Complete generated image or audio payload.
        media: Media,
    },

    /// The current provider attempt ended transiently and the same logical
    /// model turn will be started again after a bounded backoff.
    ///
    /// Any [`AgentEvent::OutputDelta`] events emitted since the previous
    /// `TurnFinished` or `ProviderRetry` belong to the failed attempt and must
    /// be discarded. They were never committed to the session, and no tool
    /// represented by that partial stream has been executed.
    ProviderRetry {
        /// One-based retry attempt number.
        attempt: usize,
        /// Cumulative ceiling for the current failure class. Separate admission
        /// and stream allowances may change this ceiling; it never exceeds the
        /// shared finite replacement cap.
        max_attempts: usize,
        /// Backoff before opening the replacement provider stream.
        delay: Duration,
        /// Sanitized cause of the interrupted attempt.
        error: String,
    },

    /// A host-qualified request could not be sent and is waiting for network.
    /// No finite inference replacement budget is consumed. Cancellation and
    /// externally owned job deadlines remain authoritative. This event carries
    /// no rejected answer content: provisional output was already invalidated
    /// by `ProviderRetry` before any preceding inference replacement.
    ProviderWaitingForNetwork {
        /// One-based connection wait count in this logical model turn.
        attempt: usize,
        /// Minimum delay before re-preparing the next physical request.
        delay: Duration,
        /// Bounded, sanitized pre-send failure diagnostic.
        error: String,
    },

    /// The session has accepted provider work whose usage could not be settled.
    /// Sticky across successful turns and resume: subsequent usage/cost values
    /// are known subtotals, not complete totals. Never cleared by a retry.
    ProviderUsageUncertain,

    /// One cache refresh's provider usage was durably charged to the session.
    /// Its generated response is discarded and no local tool is executed.
    CacheWarmed {
        /// Provider-reported refresh usage, separate from assistant turns.
        usage: Usage,
        /// Exact known refresh cost; absent means unpriced, never free.
        cost: Option<Cost>,
        /// Whether an extension changed the cost-policy decision.
        extension_override: bool,
    },

    /// Operation-scoped auxiliary recovery; never discards main-answer output.
    ProviderOperationRetry {
        /// Actual provider operation being retried.
        operation: ProviderOperation,
        /// One-based replacement or connection-wait count for this operation.
        attempt: usize,
        /// Finite replacement limit, or no count limit for pre-send waiting.
        max_attempts: Option<usize>,
        /// Cancellable minimum backoff.
        delay: Duration,
        /// Sanitized diagnostic containing the actual operation's route/model.
        error: String,
    },

    /// Steering messages were appended together before the next model turn.
    ///
    /// The messages are emitted as one batch after the preceding assistant
    /// turn's tool calls have completed, so a caller can remove all of them
    /// from its pending-steering display at the same boundary the model sees
    /// them.
    SteeringDelivered {
        /// Single-line summaries of the delivered inputs, in FIFO order.
        messages: Vec<String>,
    },

    /// Follow-up messages were appended after the preceding assistant turn
    /// completed and before the next model turn starts.
    FollowUpDelivered {
        /// Single-line summaries of the delivered inputs, in FIFO order.
        messages: Vec<String>,
    },

    /// Autonomous context compaction has started and the next provider call
    /// is the tool-free summary request, not a normal model turn.
    CompactionStarted {
        /// Why the run loop requested compaction.
        reason: CompactionReason,
    },

    /// Autonomous context compaction ended. A successful summary and boundary
    /// have already been persisted when this event is observed. Failures are
    /// reported here before the run's terminal failure/abort event.
    CompactionFinished {
        /// Why the run loop requested compaction.
        reason: CompactionReason,
        /// Durable result, or a concise diagnostic when summarization failed.
        result: Result<CompactionInfo, String>,
    },

    /// A new provider request for the current model turn is starting.
    ///
    /// Emitted when the agent opens the provider stream for a turn's first
    /// attempt, and again once a retry's replacement stream is established.
    /// The elapsed time from this event to the first
    /// [`OutputDelta`](Self::OutputDelta) of the same attempt is that
    /// attempt's agent-observed first-output latency (legacy TTFT label), not
    /// a server first-token or terminal-paint timestamp.
    ///
    /// Advisory only: never persisted in the session.
    TurnStarted,

    /// Transient provider readiness feedback from an explicitly opted-in
    /// transport extension.
    ///
    /// This is neither assistant content nor a retry signal. It is forwarded
    /// only while the current provider stream is live and is never persisted in
    /// the session or replayed to a model.
    ProviderLifecycle {
        /// Bounded, credential-redacted endpoint status.
        lifecycle: ProviderLifecycle,
    },
    /// Attempt-scoped client observations and optional native server timing.
    /// Advisory only; not durable assistant content or usage authority.
    ProviderInference {
        /// Frozen observations taken before agent settlement and UI rendering.
        metrics: octet_ai::inference::InferenceMetrics,
    },

    /// A tool call was emitted by the model and host-side admission begins now.
    /// A matching [`ToolFinished`](Self::ToolFinished) is emitted even when
    /// argument validation or the effect broker denies execution.
    ToolStarted {
        /// The provider-assigned tool call ID.
        id: ToolCallId,
        /// The tool name.
        name: String,
        /// The parsed tool arguments (`null` when they failed to parse; the
        /// parse failure is then reported in the matching `ToolFinished`).
        args: serde_json::Value,
    },

    /// The tool's host-owned admission decision.
    ///
    /// Emitted once after [`ToolStarted`](Self::ToolStarted) and before its
    /// matching [`ToolFinished`](Self::ToolFinished). Unlike tool output, the
    /// decision is secret-safe diagnostic metadata and is never persisted as a
    /// model-visible session entry.
    ToolPolicyDecision {
        /// The provider-assigned tool call ID.
        id: ToolCallId,
        /// The tool name.
        name: String,
        /// The safe admission decision and effective policy snapshot.
        decision: ToolPolicyDecision,
    },

    /// Live progress from a running tool.
    ///
    /// Emitted zero or more times between [`AgentEvent::ToolStarted`] and
    /// the matching [`AgentEvent::ToolFinished`]. Never persisted in the
    /// session. Delivered to registered [`EventObserver`](crate::EventObserver)s
    /// alongside the stream consumer.
    ToolProgress {
        /// The tool call this progress belongs to.
        id: ToolCallId,
        /// The progress update.
        progress: ToolProgress,
    },

    /// A tool call completed execution. Its result has already been appended
    /// to the session when this event is observed.
    ToolFinished {
        /// The tool call ID this result answers.
        id: ToolCallId,
        /// The execution outcome. `Err` and a marked rich `Ok` output both
        /// become error tool results.
        result: Result<ToolOutput, ToolError>,
        /// Wall time taken for the call.
        duration: Duration,
    },

    /// A complete host-owned snapshot of delegated child activity.
    ///
    /// This is emitted on the owning root run stream. It is never persisted in
    /// the conversation and does not represent a model-visible tool result.
    DelegationUpdated {
        /// Monotonic child/session telemetry for the current delegation team.
        snapshot: DelegationTelemetrySnapshot,
    },

    /// A complete no-tool assistant turn was rejected by the terminal gate.
    /// Deltas emitted since the previous `TurnFinished` are provisional and
    /// must be discarded before the autonomous loop continues.
    CandidateRejected {
        /// Cumulative billable token usage, including terminal-gate calls.
        usage: Usage,
        /// Known cost subtotal during this run, including terminal-gate calls.
        run_cost_microdollars: u64,
        /// Cumulative host-session cost when pricing is known, so owner
        /// surfaces can track spend between accepted turns.
        session_cost_microdollars: Option<u64>,
    },

    /// The model finished a turn. The assembled assistant message has already
    /// been appended to the session.
    TurnFinished {
        /// The complete assistant message for the turn.
        message: AssistantMessage,
        /// Provider-reported reason this turn stopped.
        stop_reason: octet_ai::StopReason,
        /// Provider-reported usage for this single request/response turn.
        ///
        /// Prompt buckets are disjoint; `reasoning_tokens` is a subset of
        /// `output_tokens`. `total_tokens` is therefore the actual context
        /// consumed by this turn, not a session or run total.
        turn_usage: Usage,
        /// Exact settled cost of this assistant response, as persisted with its
        /// usage. Includes fractional total cost; excludes auxiliary requests,
        /// children and other turns. `None` means unpriced, never a known zero.
        turn_cost: Option<Cost>,
        /// Cumulative billable token usage across the run so far. This is for
        /// run accounting only and must not be used as context-window usage.
        usage: Usage,
        /// Cumulative session cost in microdollars (1/1,000,000 USD).
        /// `None` when pricing is unavailable for any completed operation.
        session_cost_microdollars: Option<u64>,
        /// Known cost subtotal for this run only, in microdollars; unpriced
        /// operations and uncertain attempts are not fictional zero charges.
        run_cost_microdollars: u64,
    },

    /// The run finished. Always the last event of a started run.
    RunFinished {
        /// The session head entry after the run.
        head: EntryId,
        /// How the run ended.
        reason: FinishReason,
    },
}

/// `run_suspend`: one provider response durably parked a deferred run.
///
/// This is a host-lifecycle notification rather than a frontend stream event:
/// the parked run does no provider work until a later permitted pass polls it,
/// and the durable leaf is the authority across a restart. It carries only
/// host-selected identities and the provider's own handle; it is never
/// model-visible context and never usage accounting.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DeferredRunSuspended {
    /// Durable operation identity of the parked request.
    pub operation_id: String,
    /// Assistant entry whose response most recently carried the handle.
    pub source_entry_id: String,
    /// Normalized stop reason that parked the run.
    pub stop_reason: DeferredStopReason,
    /// Provider handle the next permitted pass must poll.
    pub handle: DeferredHandle,
    /// Poll number the parked leaf is at (`0` after the first suspension).
    pub poll: u64,
    /// Durable generation of the parked leaf.
    pub generation: u64,
}

/// `run_resume`: one admitted poll durably resumed a parked deferred run.
///
/// Exactly one permit was consumed for this driving pass, and the poll's
/// effect-pending intent was durable before this notification. `recovery` is
/// true when the admitted poll replaced an unknown-outcome
/// `deferred.effect_pending` leaf under fresh reserved ids.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DeferredRunResumed {
    /// Durable operation identity of the parked request.
    pub operation_id: String,
    /// Unique driving pass that owned the single poll permit.
    pub pass_id: String,
    /// Poll number being polled (unchanged from the parked leaf).
    pub poll: u64,
    /// Generation the permit was minted for.
    pub generation: u64,
    /// Whether the poll replaced an unknown-outcome poll.
    pub recovery: bool,
}

/// Reason an autonomous run compacted its active context.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactionReason {
    /// The configured proactive context threshold was reached.
    Threshold,
    /// The estimated request exceeded local capacity or the provider rejected
    /// it as exceeding the model context window.
    Overflow,
}

/// Durable result of one autonomous compaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactionInfo {
    /// Provider-independent local summary or native Responses checkpoint.
    pub kind: CompactionKind,
    /// Summary injected at the front of reconstructed provider context.
    /// Empty for native Responses compaction, whose opaque output is the base.
    pub summary: String,
    /// Oldest entry retained at full fidelity.
    /// For native Responses compaction this is the covered-through head.
    pub first_kept: EntryId,
    /// Provider usage consumed by the compaction operation(s).
    pub usage: Usage,
    /// Wall time spent in the compaction operation(s).
    pub elapsed: Duration,
    /// Priced whole-microdollar cost when the compaction route has trusted pricing.
    pub cost_microdollars: Option<u64>,
}

/// Durable compaction representation selected by the agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompactionKind {
    /// A local canonical summary and retained full-fidelity tail.
    Local,
    /// A deterministic bitmap checkpoint and retained full-fidelity tail.
    Snapcompact,
    /// A route-affine opaque Responses checkpoint.
    NativeResponses {
        /// Session entry containing the opaque compact output.
        checkpoint: EntryId,
        /// Active-branch head covered by the compact request.
        covered_through: EntryId,
    },
}

/// Distinguishes normal text from reasoning output in [`AgentEvent::OutputDelta`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputChannel {
    /// Visible assistant text.
    Text,
    /// Model reasoning / thinking text.
    Reasoning,
}

/// Terminal outcome of a run, carried by [`AgentEvent::RunFinished`].
#[derive(Debug)]
pub enum FinishReason {
    /// The model completed without further tool calls (and no follow-up was queued).
    Completed,
    /// The run was aborted via [`RunControl::abort`](crate::RunControl::abort).
    Aborted,
    /// The run failed. This is the only asynchronous error channel.
    Failed(AgentError),
    /// The maximum turn count was reached.
    MaxTurns,
}

/// How queued user messages are delivered at an agent turn boundary.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum QueueDeliveryMode {
    /// Deliver one queued message per eligible boundary.
    #[default]
    OneAtATime,
    /// Deliver every message currently queued at the same boundary.
    All,
}

/// Control messages accepted by an active run via [`RunControl`](crate::RunControl).
#[derive(Debug)]
pub enum Control {
    /// Inject input into the conversation at the next model-turn boundary of
    /// the active run.
    Steer(crate::input::UserInput),
    /// Queue input for after the current run settles (the model completes a
    /// turn without tool calls). The run then continues with this input
    /// instead of finishing.
    FollowUp(crate::input::UserInput),
    /// Request a final answer from the evidence already gathered. The input is
    /// delivered at the next safe turn boundary and all subsequent requests in
    /// this run expose no tools.
    FinishNow(crate::input::UserInput),
    /// Change how pending steering messages are delivered.
    SetSteeringMode(QueueDeliveryMode),
    /// Change how pending follow-up messages are delivered.
    SetFollowUpMode(QueueDeliveryMode),
    /// Abort the run at the next safe boundary.
    Abort,
}
