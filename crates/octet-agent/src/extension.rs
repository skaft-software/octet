//! The extension spine: one trait, one registration boundary, two hooks.
//!
//! Deliberately small. There are no context providers, commands, UI widgets,
//! service containers, or lifecycle callbacks — those can be added as new
//! `ExtensionHost` methods later without breaking the [`Extension`] trait.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock, Weak};
use std::time::Duration;

#[cfg(feature = "agent")]
use crate::cache_warmer::{CacheWarmingAction, CacheWarmingDecision};
#[cfg(feature = "agent")]
use crate::events::AgentEvent;
#[cfg(feature = "agent")]
use crate::extension_operations::OperationSelection;
use crate::extension_operations::{
    cursor_binding, cursor_offset, matching_slots, ApplicableOperationsPage,
    ApplicableOperationsRequest, OperationDiscovery, DISCOVERY_TOOL_NAME,
};
use crate::extension_process::{ExtensionProcess, ExtensionResourceOwner};
#[cfg(feature = "agent")]
use crate::input::UserInput;
use crate::tool::{Tool, ToolContext, ToolError};
use octet_ai::ToolDef;
#[cfg(feature = "agent")]
use octet_ai::{Model, ModelId, Protocol, StopReason};
use tokio::sync::Notify;

type ToolPolicy = Arc<dyn Fn(&str) -> bool + Send + Sync>;
#[cfg(feature = "agent")]
type ModelAndCallableTools = (u64, Vec<Arc<dyn Tool>>, Vec<Arc<dyn Tool>>);

/// Implemented by any extension the agent loads.
///
/// The core tools register through this same boundary (see
/// [`CoreTools`](crate::tools::CoreTools)); extensions are first-class from
/// day one.
pub trait Extension: Send + Sync {
    /// Registers the extension's tools and observers with the host.
    fn register(&self, host: &mut ExtensionHost);
}

#[cfg(feature = "agent")]
/// Observes agent events without modifying them.
///
/// Observers are invoked synchronously, in registration order, immediately
/// before each event is delivered to the run's consumer.
pub trait EventObserver: Send + Sync {
    /// Called immediately after a user prompt is durably appended and before
    /// the first provider turn. Implementations should hash or summarize the
    /// input rather than retaining its contents when collecting diagnostics.
    ///
    /// This lifecycle hook is intentionally separate from [`on_event`]: it
    /// gives optional telemetry a stable run identity and model binding without
    /// adding a user-visible event to the frontend stream.
    fn on_run_started_for_owner(
        &self,
        _run_id: &str,
        _input: &UserInput,
        _model: &Model,
        _resource_owner: &str,
    ) {
    }

    #[doc(hidden)]
    fn bind_run_system_prompt(
        &self,
        _resource_owner: &str,
        _system_prompt: &str,
        _cancellation: crate::CancellationToken,
    ) -> Option<Box<dyn Send>> {
        None
    }

    /// Called for every [`AgentEvent`] the run emits.
    fn on_event(&self, event: &AgentEvent);

    #[doc(hidden)]
    fn on_tool_call_stream(&self, _event: &octet_ai::StreamEvent, _resource_owner: &str) {}

    #[doc(hidden)]
    fn on_assistant_message_committed(
        &self,
        _entry: &crate::session::Entry,
        _metadata: &crate::compaction::ModelTurnAssistantMetadata,
        _resource_owner: &str,
    ) {
    }

    /// Called with the host-derived durable resource owner of the Agent that
    /// emitted the event. Implementations that do not own session-scoped
    /// state retain the original unscoped callback by default.
    fn on_event_for_owner(&self, event: &AgentEvent, _resource_owner: &str) {
        self.on_event(event);
    }

    /// Called once when a provider response durably parks a deferred run
    /// (`run_suspend`).
    ///
    /// Like [`Self::on_run_started_for_owner`], this hook is intentionally
    /// separate from [`Self::on_event`]: it gives a host a typed, durable
    /// suspension identity (operation, handle, poll, generation) without adding
    /// a frontend stream variant. No provider work is in flight for the parked
    /// operation until a later permitted pass polls it.
    fn on_run_suspend(&self, _suspension: &crate::events::DeferredRunSuspended) {}

    /// Called once after an admitted deferred poll durably resumes a parked run
    /// (`run_resume`).
    ///
    /// The poll's `deferred.effect_pending` intent is durable before this
    /// callback, and exactly one permit was consumed for the driving pass; a
    /// stale, duplicate, foreign, or expired poll never reaches this hook
    /// because it is refused before any provider work.
    fn on_run_resume(&self, _resume: &crate::events::DeferredRunResumed) {}
}

/// Typed interception point around every broker-admitted, successfully resolved
/// tool call. Hooks receive semantic values only and cannot reach private agent
/// state. They are observers and secondary deny inputs, not the authority
/// boundary: the deterministic effect broker always runs first.
#[async_trait::async_trait]
pub trait ToolCallHook: Send + Sync {
    /// Requires the owning Session writer to service invocation-scoped hook
    /// reads and appends. Such hooks use ordered dispatch instead of detached
    /// or parallel read waves, which do not poll that writer.
    fn requires_session_driver(&self) -> bool {
        false
    }

    /// Runs after argument validation and before effect admission. Returns
    /// replacement arguments, or `None` to keep them; hooks run in order and
    /// each sees the previous replacement. The broker then classifies and
    /// authorizes the final arguments, and the tool receives exactly those.
    /// Returning an error denies the call before any effect is reserved.
    async fn transform_tool_call(
        &self,
        _name: &str,
        _arguments: &serde_json::Value,
        _context: &ToolContext<'_>,
    ) -> Result<Option<serde_json::Value>, ToolError> {
        Ok(None)
    }

    /// Runs after argument validation and effect admission, before the tool receives control.
    /// Returning an error denies the call and produces a normal tool error for
    /// the model; no side effect has occurred at this boundary.
    async fn before_tool_call(
        &self,
        name: &str,
        arguments: &serde_json::Value,
        context: &ToolContext<'_>,
    ) -> Result<(), ToolError>;

    /// Runs after the tool has resolved, before observers and before the model
    /// sees the result. Returns the result to use: hooks run in order and each
    /// sees the previous one. Effects already happened; only what the model
    /// sees changes. The default keeps the result.
    async fn transform_tool_result(
        &self,
        _name: &str,
        _arguments: &serde_json::Value,
        result: Result<crate::tool::ToolOutput, ToolError>,
        _context: &ToolContext<'_>,
    ) -> Result<crate::tool::ToolOutput, ToolError> {
        result
    }

    /// Runs after the tool has resolved. Failures here are diagnostic only:
    /// an observer cannot erase or relabel an already completed side effect.
    async fn after_tool_call(
        &self,
        name: &str,
        arguments: &serde_json::Value,
        output: &str,
        is_error: bool,
        context: &ToolContext<'_>,
    );
}

#[cfg(feature = "agent")]
/// Reason a host-controlled provider retry is being considered.
///
/// The host derives this classification from a redacted provider failure. It
/// intentionally omits request content, endpoints, credentials, and arbitrary
/// provider diagnostics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderRetryKind {
    /// Opening a replacement stream failed before any provider generation.
    BeforeGeneration,
    /// A stream ended before generating any provider content.
    StreamStart,
    /// A host-qualified local-tool inference was interrupted before commit.
    InterruptedInference,
    /// A qualified request could not be sent; waiting has no finite retry count.
    WaitingForNetwork,
}

#[cfg(feature = "agent")]
/// Largest additional delay a provider-retry hook may add to one host retry.
///
/// Hooks can only add delay; they cannot shorten a provider `Retry-After` or
/// the host's deterministic backoff.
pub const MAX_PROVIDER_RETRY_ADDITIONAL_DELAY: Duration = Duration::from_secs(5);

#[cfg(feature = "agent")]
/// Read-only context for a typed provider-retry advisory hook.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderRetryContext {
    /// Auxiliary operation, or `None` for the main assistant request.
    pub operation: Option<crate::events::ProviderOperation>,
    /// Host-created run identity.
    pub run_id: String,
    /// Host-derived resource owner for the session/run.
    pub resource_owner: String,
    /// One-based replacement-attempt number about to be made.
    pub attempt: usize,
    /// Cumulative ceiling given the current failure class's remaining allowance,
    /// or `None` for cancellable definitely-pre-send network waiting. The ceiling
    /// may change with failure class, never exceeding the host's shared cap.
    pub max_attempts: Option<usize>,
    /// Host-selected minimum delay, including any provider `Retry-After`.
    pub host_delay: Duration,
    /// Safe failure classification.
    pub kind: ProviderRetryKind,
}

#[cfg(feature = "agent")]
/// Non-authoritative advice returned by a provider-retry hook.
///
/// [`Retry`](Self::Retry) cannot create a retry when the host has exhausted a
/// budget, decided the failure is unsafe to replay, or observed cancellation.
/// [`Stop`](Self::Stop) can only decline the retry currently under
/// consideration; it never changes terminal error classification.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ProviderRetryAdvice {
    /// Leave the host's retry decision unchanged.
    #[default]
    NoOpinion,
    /// Record support for the host-proposed retry without expanding its budget.
    Retry,
    /// Add a bounded delay to the host-selected retry time. The host clamps the
    /// value to [`MAX_PROVIDER_RETRY_ADDITIONAL_DELAY`]; hooks cannot shorten
    /// a provider `Retry-After` or host backoff.
    Delay {
        /// Additional delay before the host opens the replacement stream.
        additional: Duration,
    },
    /// Decline the host-proposed retry.
    Stop,
}

#[cfg(feature = "agent")]
/// Typed, bounded advisory hook invoked only after the host has independently
/// established that a provider retry is safe and within its retry budget.
#[async_trait::async_trait]
pub trait ProviderRetryHook: Send + Sync {
    /// Advises on the single retry under consideration.
    async fn provider_retry(&self, context: &ProviderRetryContext) -> ProviderRetryAdvice;
}

#[cfg(feature = "agent")]
/// Read-only economics and owner identity for one due cache refresh.
///
/// No prompt, provider credentials, transport, or mutable session is exposed.
#[derive(Clone, Debug)]
pub struct CacheWarmingDecisionContext {
    /// The host's current decision and cost estimates.
    pub decision: CacheWarmingDecision,
    /// Host-selected model identity, without transport configuration.
    pub model: ModelId,
    /// Host-derived durable session owner.
    pub resource_owner: String,
}

#[cfg(feature = "agent")]
/// Optional advice before each due, independently eligible cache refresh.
///
/// The host invokes hooks in registration order; the last returned action wins.
/// `None`, failure, or timeout leaves the preceding decision unchanged. Advice
/// cannot widen refresh deadlines, budgets, cancellation, or replay eligibility.
#[async_trait::async_trait]
pub trait CacheWarmingDecisionHook: Send + Sync {
    /// Return `warm`, `stop`, or no opinion on this single refresh.
    async fn cache_warming_decision(
        &self,
        context: &CacheWarmingDecisionContext,
    ) -> Option<CacheWarmingAction>;
}

#[cfg(feature = "agent")]
/// Host-derived identity for one effective provider-context preparation.
///
/// These values fence a projection to the session branch and advertised tool
/// snapshot the host is preparing. They do not grant permission to mutate the
/// session or execute a tool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderContextProjectionContext {
    /// Durable resource owner of the request being prepared.
    pub resource_owner: String,
    /// Host session identity, independent of provider cache affinity.
    pub session_id: String,
    /// Durable active-branch anchor observed before preparation.
    pub head: Option<crate::session::EntryId>,
    /// Revision of the host-policed advertised tool snapshot.
    pub tool_generation: u64,
}

/// Proposed replacement of only the model-visible context of a request.
///
/// The canonical session is not rewritten. Tools, route, credentials, output
/// caps and transport configuration cannot be replaced through this value.
#[derive(Clone, Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderContextProjection {
    /// Complete effective message history, using canonical roles.
    pub messages: Vec<octet_ai::Message>,
    /// Complete effective system prompt; `None` explicitly clears it.
    pub system: Option<String>,
    /// Request-local declared tools. Only description changes and omissions are accepted.
    #[serde(default)]
    pub tools: Option<Vec<octet_ai::ToolDef>>,
}

#[cfg(feature = "agent")]
/// Outcome for a context callback, keeping remote cancellation distinct from
/// ordinary extension failures.
pub enum ProviderContextHookError {
    /// The callback failed; the message is internal and never shown to users.
    /// A hook that opts into failure isolation continues with the prior request.
    Failed(String),
    /// The extension returned JSON-RPC request-cancelled (-32800).
    Cancelled,
    /// Host authority or native validation refused preparation; never fall back.
    /// A refused append grant or session-lease check happens before queue
    /// admission, so no later guard can catch it: dispatching inference anyway
    /// would continue after an authoritative session operation was refused.
    Refused,
}

#[cfg(feature = "agent")]
/// Run-owned service for authoritative private session appends while a context
/// hook is pending. Implementations own a bounded typed queue, not a writer.
/// Dropping the service must revoke its grants and refuse all unclaimed leaves.
/// A persistence receipt may report success only after the supplied Session
/// has durably committed the append. This is not an event/broadcast service.
pub trait ProviderContextSessionWait: Send {
    /// Optional guard-owned process hook future. It must own its pinned lease
    /// and request snapshot, never borrow the owning Session or expose a writer.
    fn projection_future(
        &mut self,
        _request: &octet_ai::Request,
        _context: &ProviderContextProjectionContext,
    ) -> Option<
        futures_util::future::BoxFuture<
            'static,
            Result<Option<ProviderContextProjection>, ProviderContextHookError>,
        >,
    > {
        None
    }

    /// Borrow-free readiness; an empty queue must remain pending.
    fn ready(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'static>>;
    /// Consume one admitted leaf on the sole Session owner. The implementation
    /// must validate its activation/owner/namespace/operation binding before
    /// claiming a commit and resolve rejected leaves without reporting success.
    fn consume_next(
        &mut self,
        session: &mut crate::Session,
        context: &ProviderContextProjectionContext,
    ) -> Result<(), String>;
}

#[cfg(feature = "agent")]
/// Context preparation before provider planning, admission and request freeze.
///
/// Hooks run in registration order against the last validated effective
/// request. `Ok(None)` leaves that request unchanged. Host-owned hooks fail
/// closed by default; extension hooks may opt into Pi's failure-isolation policy.
/// The caller owns cancellation, deadlines, request-size bounds, and canonical
/// role/tool-pair validation before any projection reaches the next hook or
/// provider. Persistence acknowledgements must precede activation of durable
/// projection state; this hook does not itself supply a persistence service. The native driver may activate the optional
/// run-owned `begin_session_wait` service; process-backed projection dispatch must
/// use its guard-owned future instead of an unbound foreground RPC.
#[async_trait::async_trait]
pub trait ProviderContextHook: Send + Sync {
    /// Whether delegation templates inherit this hook for a child's own session.
    /// A frontend-only authority guard may opt out when children consume an
    /// already-authorized frozen resource snapshot instead of its live binding.
    /// Inherited hooks must derive authority from the child's context, not reuse
    /// the parent's session lease. This does not relax failure policy.
    fn inherit_in_child_session(&self) -> bool {
        true
    }

    /// Extension-owned hooks continue with the prior projection if handler
    /// execution fails. Host authority guards retain the default fail-closed policy.
    fn continues_on_failure(&self) -> bool {
        false
    }

    /// Stable extension identity used to deduplicate failure notices per session.
    fn failure_notice_id(&self) -> Option<&str> {
        None
    }

    /// Hook or extension name for payload-free failure diagnostics, when available.
    fn failure_notice_name(&self) -> Option<&str> {
        None
    }

    /// Activate an optional bounded append service for this exact preparation.
    /// The host calls this synchronously before polling the hook. A process
    /// adapter may publish its grant only after returning a real consumer here;
    /// it must not offer synchronous append through the foreground event queue.
    /// Pure native projection hooks need no append service.
    /// Activation refusals may return the payload-free codes
    /// `session_append_authority_unavailable`, `session_append_lease_busy`,
    /// `session_append_process_retired`, `session_snapshot_too_large`, or
    /// `session_snapshot_unavailable`. The driver redacts every other error;
    /// arbitrary hook error strings must not become session or UI diagnostics.
    fn begin_session_wait(
        &self,
        _session: &crate::Session,
        _context: &ProviderContextProjectionContext,
    ) -> Result<Option<Box<dyn ProviderContextSessionWait>>, String> {
        Ok(None)
    }

    /// Propose a model-visible context without changing execution authority.
    async fn project_context(
        &self,
        request: &octet_ai::Request,
        context: &ProviderContextProjectionContext,
    ) -> Result<Option<ProviderContextProjection>, String>;
}

#[cfg(feature = "agent")]
/// Optional API 0.4 replacement for local parent-model summarization.
/// The host selects this only for a vision-capable active model and owns the
/// history boundary, validation, checkpoint and subsequent replay.
#[async_trait::async_trait]
pub trait CompactionStrategy: Send + Sync {
    /// Render the complete supplied transcript slice as PNG frames. A failed
    /// slice aborts compaction; partial frames must never become a checkpoint.
    async fn render(&self, model_id: &str, text: &str, owner: &str)
        -> Result<Vec<Vec<u8>>, String>;
}

#[cfg(feature = "agent")]
/// Stable semantic summary of a completed assistant turn before it becomes a
/// durable session entry.
///
/// This is deliberately not a mutable message or event. Extensions receive no
/// message text, tool arguments, provider sidecar, or session internals here;
/// they can return only their own bounded metadata value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssistantPersistenceContext {
    /// Host-created run identity.
    pub run_id: String,
    /// Host-derived resource owner for the session/run.
    pub resource_owner: String,
    /// Canonical model that produced the completed turn.
    pub model: ModelId,
    /// Provider protocol used for the completed turn.
    pub protocol: Protocol,
    /// Semantic terminal reason supplied by the provider.
    pub stop_reason: StopReason,
    /// Number of text bytes in the completed assistant response.
    pub text_bytes: usize,
    /// Number of tool-call parts in the completed assistant response.
    pub tool_call_count: usize,
    /// Number of reasoning parts in the completed assistant response.
    pub reasoning_part_count: usize,
    /// Number of non-text media parts in the completed assistant response.
    pub media_part_count: usize,
}

#[cfg(feature = "agent")]
/// Extension-owned value proposed for one completed assistant entry.
///
/// The host validates shape and size at the session append boundary, adds the
/// registered namespace/provenance, and ignores malformed or late output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PersistenceMetadataProposal {
    /// Whether regular frontend/export projections may expose this value.
    pub public: bool,
    /// Inert JSON owned by the registered extension namespace.
    pub value: serde_json::Value,
    process_generation: Option<u64>,
}

#[cfg(feature = "agent")]
impl PersistenceMetadataProposal {
    /// Creates one native extension-owned metadata proposal.
    pub fn new(public: bool, value: serde_json::Value) -> Self {
        Self {
            public,
            value,
            process_generation: None,
        }
    }

    pub(crate) fn from_process(public: bool, value: serde_json::Value, generation: u64) -> Self {
        Self {
            public,
            value,
            process_generation: Some(generation),
        }
    }

    pub(crate) fn process_generation(&self) -> Option<u64> {
        self.process_generation
    }
}

#[cfg(feature = "agent")]
/// Typed hook that can attach one namespaced metadata value to a completed
/// assistant turn before its atomic persistence boundary.
#[async_trait::async_trait]
pub trait PersistenceMetadataHook: Send + Sync {
    /// Returns a value for this turn, or `None` when the extension has no
    /// durable annotation to attach.
    async fn before_assistant_persist(
        &self,
        context: &AssistantPersistenceContext,
    ) -> Option<PersistenceMetadataProposal>;
}

/// Maximum affected resource identities disclosed to a post-mutation hook.
pub const MAX_POST_MUTATION_AFFECTED_RESOURCES: usize = 32;
/// Maximum opaque mutation identifier bytes retained for de-duplication.
pub const MAX_POST_MUTATION_ID_BYTES: usize = 128;
/// Maximum opaque resource identity bytes in a post-mutation notification.
pub const MAX_POST_MUTATION_RESOURCE_ID_BYTES: usize = 128;
/// Maximum refused tool names echoed back by one active-tool narrowing error.
pub(crate) const MAX_REFUSED_ACTIVE_TOOL_NAMES: usize = 8;

/// Host-owned category of a completed mutation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PostMutationKind {
    /// A host configuration value was durably changed or rolled back.
    Configuration,
    /// A host resource catalog changed after discovery/commit.
    Resource,
    /// A migration ingested a supported resource into host-owned storage.
    MigrationIngestion,
}

/// Settled state supplied after a mutation's commit or rollback is complete.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PostMutationState {
    /// The mutation committed durably.
    Committed,
    /// The host completed its rollback and no partial mutation remains.
    RolledBack,
}

/// Read-only, content-free notification of one completed host mutation.
///
/// Mutation and resource identities are opaque host identifiers, never file
/// paths, raw contents, credentials, or a filesystem watch feed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PostMutationContext {
    mutation_id: String,
    kind: PostMutationKind,
    affected_resources: Vec<String>,
    generation: u64,
    state: PostMutationState,
}

impl PostMutationContext {
    /// Creates a validated post-mutation notification.
    ///
    /// `mutation_id` must remain stable if delivery is retried. Returns `None`
    /// when an identifier is not an opaque lower-ASCII host identity, the
    /// generation is zero, or the bounded resource list is invalid.
    pub fn new(
        mutation_id: impl Into<String>,
        kind: PostMutationKind,
        affected_resources: impl IntoIterator<Item = String>,
        generation: u64,
        state: PostMutationState,
    ) -> Option<Self> {
        let mutation_id = mutation_id.into();
        if generation == 0
            || !valid_post_mutation_identity(&mutation_id, MAX_POST_MUTATION_ID_BYTES)
        {
            return None;
        }
        let mut affected_resources = affected_resources.into_iter().collect::<Vec<_>>();
        if affected_resources.len() > MAX_POST_MUTATION_AFFECTED_RESOURCES
            || affected_resources.iter().any(|resource| {
                !valid_post_mutation_identity(resource, MAX_POST_MUTATION_RESOURCE_ID_BYTES)
            })
        {
            return None;
        }
        affected_resources.sort();
        affected_resources.dedup();
        Some(Self {
            mutation_id,
            kind,
            affected_resources,
            generation,
            state,
        })
    }

    /// Stable host-created de-duplication identity.
    pub fn mutation_id(&self) -> &str {
        &self.mutation_id
    }

    /// Settled host mutation category.
    pub fn kind(&self) -> PostMutationKind {
        self.kind
    }

    /// Opaque affected host resource identities.
    pub fn affected_resources(&self) -> &[String] {
        &self.affected_resources
    }

    /// Host resource-generation fence associated with this mutation.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Whether the host committed or fully rolled back the mutation.
    pub fn state(&self) -> PostMutationState {
        self.state
    }
}

fn valid_post_mutation_identity(value: &str, maximum: usize) -> bool {
    !value.is_empty()
        && value.len() <= maximum
        && value.bytes().enumerate().all(|(index, byte)| match byte {
            b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-' | b':' | b'.' => {
                index > 0 || byte.is_ascii_lowercase()
            }
            _ => false,
        })
}

/// A bounded rescan request produced by a typed post-mutation hook.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PostMutationDisposition {
    /// The extension does not need a host resource rescan.
    #[default]
    NoRescan,
    /// Request rescanning only selected opaque identities from the mutation's
    /// affected-resource list. The host validates subset and generation before
    /// acting on this disposition.
    RequestRescan {
        /// Requested affected resource identities.
        resource_ids: Vec<String>,
    },
}

impl PostMutationDisposition {
    /// Creates a shape-validated selected-resource rescan request.
    pub fn request_rescan(resource_ids: impl IntoIterator<Item = String>) -> Option<Self> {
        let mut resource_ids = resource_ids.into_iter().collect::<Vec<_>>();
        if resource_ids.is_empty()
            || resource_ids.len() > MAX_POST_MUTATION_AFFECTED_RESOURCES
            || resource_ids.iter().any(|resource| {
                !valid_post_mutation_identity(resource, MAX_POST_MUTATION_RESOURCE_ID_BYTES)
            })
        {
            return None;
        }
        resource_ids.sort();
        resource_ids.dedup();
        Some(Self::RequestRescan { resource_ids })
    }

    /// Selected resource identities when a rescan was requested.
    pub fn resource_ids(&self) -> Option<&[String]> {
        match self {
            Self::NoRescan => None,
            Self::RequestRescan { resource_ids } => Some(resource_ids),
        }
    }
}

/// A host-validated, extension-attributed rescan request ready for the
/// product's resource resolver.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PostMutationRescan {
    /// Registered extension namespace that requested the rescan.
    pub extension: String,
    /// Stable mutation identity that caused the request.
    pub mutation_id: String,
    /// Host-owned resource family that settled.
    pub kind: PostMutationKind,
    /// Process generation that requested the rescan, independent of the resource revision.
    pub process_generation: u64,
    /// Generation fence inherited from the settled host mutation.
    pub generation: u64,
    /// Selected opaque resource identities, already subset-validated by host.
    pub resource_ids: Vec<String>,
}

#[cfg(feature = "agent")]
#[derive(Clone)]
pub(crate) struct RegisteredPersistenceMetadataHook {
    pub(crate) namespace: String,
    pub(crate) hook: Arc<dyn PersistenceMetadataHook>,
}

#[derive(Default)]
pub(crate) struct DynamicToolRegistry {
    static_names: HashSet<String>,
    static_default_names: HashSet<String>,
    // Only CoreTools marks these identities. A familiar name is not authority
    // to replace another native/external tool or a reserved host name.
    builtin_names: HashSet<String>,
    overridden_tools: HashMap<String, Arc<dyn Tool>>,
    groups: Vec<DynamicToolGroup>,
    reservations: Vec<DynamicToolReservationEntry>,
    // Updated at catalog publication/removal, never by per-tool registration.
    dynamic_names: HashSet<String>,
    reserved_names: HashSet<String>,
    next_reservation: u64,
    ready: bool,
    ready_changed: Arc<Notify>,
    policy: Option<ToolPolicy>,
    revision: u64,
    // Cursor fence excludes mere projection changes, which do not mutate the
    // eligible catalog or policy and must not invalidate another page.
    catalog_policy_epoch: u64,
    /// `None` publishes the full host-policed surface; `Some` publishes only
    /// the intersection of these names with that surface.
    active_names: Option<BTreeSet<String>>,
    // One bounded projection window; never an accumulating second catalog.
    #[cfg(feature = "agent")]
    operation_selection: Option<OperationSelection>,
}

impl DynamicToolRegistry {
    fn permits(&self, name: &str) -> bool {
        self.policy.as_ref().is_none_or(|policy| policy(name))
            && self
                .active_names
                .as_ref()
                .is_none_or(|active| active.contains(name))
    }

    fn resource_sources(&self) -> Vec<ExtensionProcess> {
        self.groups
            .iter()
            .filter_map(|group| group.resource_source.clone())
            .collect()
    }

    pub(crate) fn discover(
        registry: &RwLock<Self>,
        session_id: &str,
        request: ApplicableOperationsRequest,
    ) -> Result<ApplicableOperationsPage, ToolError> {
        let (revision, sources) = {
            let mut state = registry.write().unwrap_or_else(|p| p.into_inner());
            state.retire_closed_groups();
            (state.catalog_policy_epoch, state.resource_sources())
        };
        // Never hold the catalog lock while acquiring a process connection:
        // reload publishes the catalog while holding that connection's lock.
        // Validate before consulting or disclosing any candidate metadata.
        let owner = sources
            .iter()
            .find_map(|process| process.lookup_resource(session_id, &request.resource).ok())
            .ok_or_else(|| {
                ToolError::new(if request.cursor.is_some() {
                    "catalog_changed"
                } else {
                    "resource_unavailable"
                })
            })?;
        let mut state = registry.write().unwrap_or_else(|p| p.into_inner());
        state.retire_closed_groups();
        if state.catalog_policy_epoch != revision {
            return Err(ToolError::new("catalog_changed"));
        }
        state.applicable_operations(owner, request)
    }

    fn applicable_operations(
        &mut self,
        owner: ExtensionResourceOwner,
        request: ApplicableOperationsRequest,
    ) -> Result<ApplicableOperationsPage, ToolError> {
        let limit = request.limit.unwrap_or(8);
        if !(1..=32).contains(&limit) {
            return Err(ToolError::new("operation limit must be between 1 and 32"));
        }
        let binding = cursor_binding(&owner, &request.resource, self.catalog_policy_epoch);
        let offset = cursor_offset(request.cursor.as_deref(), &binding)?;
        let mut eligible = self
            .groups
            .iter()
            .flat_map(|group| &group.tools)
            .filter_map(|tool| {
                let operation = tool.operation()?;
                let name = tool.definition().name;
                self.permits(&name)
                    .then(|| matching_slots(&operation, &name, &owner, &request.resource))
            })
            .flatten()
            .collect::<Vec<_>>();
        eligible.sort_by(|left, right| (&left.id, &left.path).cmp(&(&right.id, &right.path)));
        if offset > eligible.len() {
            return Err(ToolError::new("catalog_changed"));
        }
        let has_more = eligible.len().saturating_sub(offset) > limit;
        let operations = eligible
            .into_iter()
            .skip(offset)
            .take(limit)
            .collect::<Vec<_>>();
        #[cfg(feature = "agent")]
        {
            self.operation_selection = Some(OperationSelection {
                owner: owner.clone(),
                resource: request.resource.clone(),
                ids: operations
                    .iter()
                    .map(|operation| operation.id.clone())
                    .collect(),
            });
        }
        self.revision = self.revision.saturating_add(1);
        let next_cursor = has_more.then(|| {
            format!(
                "{}:{}",
                cursor_binding(&owner, &request.resource, self.catalog_policy_epoch),
                offset + operations.len()
            )
        });
        Ok(ApplicableOperationsPage {
            operations,
            next_cursor,
        })
    }

    /// Snapshot admission also observes transport death when a fleet manager,
    /// rather than the per-process supervisor, owns restart. A candidate's
    /// reservation survives retirement of its old generation.
    fn retire_closed_groups(&mut self) {
        let mut retired = false;
        for group in &mut self.groups {
            if group
                .closed
                .as_ref()
                .is_some_and(|closed| closed.load(Ordering::Acquire))
            {
                group.tools.clear();
                group.closed = None;
                // Preserve this instance's resource source for a later reload,
                // just as an explicit empty catalog does. Its old refs are fenced
                // independently by the process generation.
                retired = true;
            }
        }
        if retired {
            self.refresh_name_index();
            self.revision = self.revision.saturating_add(1);
            self.catalog_policy_epoch = self.catalog_policy_epoch.saturating_add(1);
        }
    }

    fn refresh_name_index(&mut self) {
        self.overridden_tools = self
            .groups
            .iter()
            .flat_map(|group| &group.tools)
            .filter_map(|tool| {
                let name = tool.definition().name;
                (self.builtin_names.contains(&name) && self.static_names.contains(&name))
                    .then(|| (name, Arc::clone(tool)))
            })
            .collect();
        self.dynamic_names = self
            .groups
            .iter()
            .flat_map(|group| &group.tools)
            .map(|tool| tool.definition().name)
            .collect();
        self.reserved_names = self
            .reservations
            .iter()
            .flat_map(|reservation| &reservation.names)
            .cloned()
            .collect();
    }
}

struct DynamicToolGroup {
    owner: String,
    tools: Vec<Arc<dyn Tool>>,
    // Exact published generation; never a live pointer to its replacement.
    closed: Option<Arc<AtomicBool>>,
    // Retained even for an empty/hidden catalog so live lookup can return no
    // matches without conflating policy invisibility with a fabricated token.
    resource_source: Option<ExtensionProcess>,
}

struct DynamicToolReservationEntry {
    id: u64,
    owner: String,
    names: BTreeSet<String>,
}

/// An extension-owned live tool registration.
///
/// Replacements are transactional: a conflicting catalog leaves the
/// previously published tools untouched, while policy-denied entries are
/// omitted from both publication and the acknowledged active catalog. Clones
/// share the same host registry, so an already-constructed
/// [`Agent`](crate::Agent) observes accepted changes at its next model-turn
/// boundary.
#[derive(Clone)]
pub(crate) struct DynamicToolRegistration {
    owner: String,
    builtin_overrides: BTreeSet<String>,
    registry: Weak<RwLock<DynamicToolRegistry>>,
}

/// An unpublished catalog replacement whose names are reserved against other
/// extension owners. This lets an async process reload finish its drain and
/// lifecycle cutover before one synchronous, infallible publication step.
pub(crate) struct DynamicToolReservation {
    id: u64,
    owner: String,
    registry: Weak<RwLock<DynamicToolRegistry>>,
    tools: Option<Vec<Arc<dyn Tool>>>,
    closed: Option<Arc<AtomicBool>>,
}

impl DynamicToolRegistration {
    pub(crate) fn resource_source(&self, process: ExtensionProcess) {
        if let Some(registry) = self.registry.upgrade() {
            let mut registry = registry.write().unwrap_or_else(|p| p.into_inner());
            if let Some(group) = registry
                .groups
                .iter_mut()
                .find(|group| group.owner == self.owner)
            {
                group.resource_source = Some(process);
            }
        }
    }

    /// Recheck visibility without resolving an old call to a new handler.
    pub(crate) fn permits_operation(&self, name: &str) -> bool {
        self.registry.upgrade().is_some_and(|registry| {
            let registry = registry.read().unwrap_or_else(|p| p.into_inner());
            registry.groups.iter().any(|group| {
                group.owner == self.owner
                    && group
                        .tools
                        .iter()
                        .any(|tool| tool.definition().name == name)
            }) && registry.permits(name)
        })
    }

    pub(crate) async fn wait_until_ready(&self, timeout: Duration) -> Result<(), String> {
        let registry = self
            .registry
            .upgrade()
            .ok_or_else(|| "dynamic tool host is no longer available".to_owned())?;
        let ready_changed = Arc::clone(
            &registry
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .ready_changed,
        );
        let notified = ready_changed.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if registry
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .ready
        {
            return Ok(());
        }
        tokio::time::timeout(timeout, notified)
            .await
            .map_err(|_| "dynamic tool host did not finish registration in time".to_owned())?;
        let ready = registry
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .ready;
        if ready {
            Ok(())
        } else {
            Err("dynamic tool host is not ready".to_owned())
        }
    }

    #[cfg(test)]
    pub(crate) fn published_names(&self) -> BTreeSet<String> {
        let Some(registry) = self.registry.upgrade() else {
            return BTreeSet::new();
        };
        let registry = registry
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        registry
            .groups
            .iter()
            .find(|group| group.owner == self.owner)
            .into_iter()
            .flat_map(|group| &group.tools)
            .map(|tool| tool.definition().name)
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn replace(
        &self,
        tools: Vec<Arc<dyn Tool>>,
    ) -> Result<(u64, BTreeSet<String>), String> {
        self.reserve(tools)?.commit()
    }

    #[cfg(test)]
    pub(crate) fn reserve(
        &self,
        tools: Vec<Arc<dyn Tool>>,
    ) -> Result<DynamicToolReservation, String> {
        self.reserve_for_generation(tools, None)
    }

    pub(crate) fn reserve_for_generation(
        &self,
        mut tools: Vec<Arc<dyn Tool>>,
        closed: Option<Arc<AtomicBool>>,
    ) -> Result<DynamicToolReservation, String> {
        let registry = self
            .registry
            .upgrade()
            .ok_or_else(|| "dynamic tool host is no longer available".to_owned())?;
        let mut state = registry
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.retire_closed_groups();
        if let Some(policy) = &state.policy {
            tools.retain(|tool| policy(&tool.definition().name));
        }
        validate_dynamic_catalog(&state, &self.owner, &tools, &self.builtin_overrides)?;
        if state
            .reservations
            .iter()
            .any(|reservation| reservation.owner == self.owner)
        {
            return Err(format!(
                "dynamic tool catalog update already in progress for `{}`",
                self.owner
            ));
        }
        state.next_reservation = state.next_reservation.saturating_add(1);
        let id = state.next_reservation;
        let names = tools.iter().map(|tool| tool.definition().name).collect();
        state.reservations.push(DynamicToolReservationEntry {
            id,
            owner: self.owner.clone(),
            names,
        });
        state.refresh_name_index();
        Ok(DynamicToolReservation {
            id,
            owner: self.owner.clone(),
            registry: Arc::downgrade(&registry),
            tools: Some(tools),
            closed,
        })
    }

    pub(crate) fn remove(&self) -> u64 {
        let Some(registry) = self.registry.upgrade() else {
            return 0;
        };
        let mut registry = registry
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous_len = registry.groups.len();
        registry.groups.retain(|group| group.owner != self.owner);
        registry
            .reservations
            .retain(|reservation| reservation.owner != self.owner);
        registry.refresh_name_index();
        if registry.groups.len() != previous_len {
            registry.revision = registry.revision.saturating_add(1);
            registry.catalog_policy_epoch = registry.catalog_policy_epoch.saturating_add(1);
        }
        registry.revision
    }
}

impl DynamicToolReservation {
    #[cfg(test)]
    pub(crate) fn commit(self) -> Result<(u64, BTreeSet<String>), String> {
        self.commit_with(|_, _| {})
    }

    pub(crate) fn commit_with(
        mut self,
        before_publish: impl FnOnce(u64, &BTreeSet<String>),
    ) -> Result<(u64, BTreeSet<String>), String> {
        let registry = self
            .registry
            .upgrade()
            .ok_or_else(|| "dynamic tool host is no longer available".to_owned())?;
        let mut registry = registry
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(index) = registry
            .reservations
            .iter()
            .position(|reservation| reservation.id == self.id && reservation.owner == self.owner)
        else {
            return Err("dynamic tool catalog reservation is no longer active".to_owned());
        };
        if self
            .closed
            .as_ref()
            .is_some_and(|closed| closed.load(Ordering::Acquire))
        {
            return Err("dynamic tool catalog generation is closed".to_owned());
        }
        let mut tools = self
            .tools
            .take()
            .ok_or_else(|| "dynamic tool catalog reservation was already committed".to_owned())?;
        if let Some(policy) = &registry.policy {
            tools.retain(|tool| policy(&tool.definition().name));
        }
        let published = tools
            .iter()
            .map(|tool| tool.definition().name)
            .collect::<BTreeSet<_>>();
        let previous = registry
            .groups
            .iter()
            .find(|group| group.owner == self.owner);
        let old_names = previous
            .map(|group| {
                group
                    .tools
                    .iter()
                    .map(|tool| tool.definition().name)
                    .collect::<BTreeSet<_>>()
            })
            .unwrap_or_default();
        let previously_default = previous
            .map(|group| {
                group
                    .tools
                    .iter()
                    .filter(|tool| {
                        tool.default_active() && tool.exposure().activated_on_registration()
                    })
                    .map(|tool| tool.definition().name)
                    .collect::<BTreeSet<_>>()
            })
            .unwrap_or_default();
        let mut active = registry.active_names.clone().unwrap_or_else(|| {
            registry
                .static_default_names
                .iter()
                .cloned()
                .chain(
                    registry
                        .groups
                        .iter()
                        .flat_map(|group| group.tools.iter())
                        .filter(|tool| {
                            tool.default_active() && tool.exposure().activated_on_registration()
                        })
                        .map(|tool| tool.definition().name),
                )
                .collect()
        });
        for removed in old_names.difference(&published) {
            // Removing an override restores the base under the same logical
            // active name. Do not accidentally deactivate that builtin.
            if !registry.builtin_names.contains(removed) {
                active.remove(removed);
            }
        }
        for tool in &tools {
            let name = tool.definition().name;
            if tool.default_active()
                && tool.exposure().activated_on_registration()
                && !registry.builtin_names.contains(&name)
                && !previously_default.contains(&name)
            {
                active.insert(name);
            }
        }
        for tool in &tools {
            if tool.exposure() == crate::tool::ToolExposure::Hidden {
                active.remove(&tool.definition().name);
            }
        }
        registry.active_names = Some(active);
        let revision = registry.revision.saturating_add(1);
        before_publish(revision, &published);
        if let Some(group) = registry
            .groups
            .iter_mut()
            .find(|group| group.owner == self.owner)
        {
            group.tools = tools;
            group.closed = self.closed.take();
        } else {
            registry.groups.push(DynamicToolGroup {
                owner: self.owner.clone(),
                tools,
                closed: self.closed.take(),
                resource_source: None,
            });
            registry
                .groups
                .sort_by(|left, right| left.owner.cmp(&right.owner));
        }
        registry.reservations.swap_remove(index);
        registry.refresh_name_index();
        registry.revision = revision;
        registry.catalog_policy_epoch = registry.catalog_policy_epoch.saturating_add(1);
        Ok((registry.revision, published))
    }
}

impl Drop for DynamicToolReservation {
    fn drop(&mut self) {
        let Some(registry) = self.registry.upgrade() else {
            return;
        };
        let mut registry = registry
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        registry
            .reservations
            .retain(|reservation| reservation.id != self.id || reservation.owner != self.owner);
        registry.refresh_name_index();
    }
}

fn validate_dynamic_catalog(
    registry: &DynamicToolRegistry,
    owner: &str,
    tools: &[Arc<dyn Tool>],
    builtin_overrides: &BTreeSet<String>,
) -> Result<(), String> {
    // Tool::definition returns an owned schema. Extract existing names once,
    // not once per candidate (which repeatedly cloned every nested schema).
    let registered_names = registry
        .groups
        .iter()
        .filter(|group| group.owner != owner)
        .flat_map(|group| &group.tools)
        .map(|tool| tool.definition().name)
        .collect::<BTreeSet<_>>();
    let reserved_names = registry
        .reservations
        .iter()
        .filter(|reservation| reservation.owner != owner)
        .flat_map(|reservation| reservation.names.iter())
        .collect::<BTreeSet<_>>();
    let mut names = BTreeSet::new();
    for tool in tools {
        let name = tool.definition().name;
        if !names.insert(name.clone()) {
            return Err(format!("dynamic tool catalog contains duplicate `{name}`"));
        }
        if registry.static_names.contains(&name)
            && !(registry.builtin_names.contains(&name) && builtin_overrides.contains(&name))
        {
            return Err(format!(
                "dynamic tool `{name}` conflicts with a host tool (no reviewed builtin override grant)"
            ));
        }
        if registered_names.contains(&name) {
            return Err(format!(
                "dynamic tool `{name}` conflicts with another extension"
            ));
        }
        if reserved_names.contains(&name) {
            return Err(format!(
                "dynamic tool `{name}` is reserved by another extension update"
            ));
        }
    }
    Ok(())
}

/// Registry of tools and event observers, filled by extensions and consumed
/// by [`Agent::new`](crate::Agent::new).
#[derive(Clone)]
pub struct ExtensionHost {
    pub(crate) tools: Vec<Arc<dyn Tool>>,
    #[cfg(feature = "agent")]
    pub(crate) observers: Vec<Arc<dyn EventObserver>>,
    pub(crate) tool_call_hooks: Vec<Arc<dyn ToolCallHook>>,
    #[cfg(feature = "agent")]
    pub(crate) provider_retry_hooks: Vec<Arc<dyn ProviderRetryHook>>,
    #[cfg(feature = "agent")]
    pub(crate) cache_warming_decision_hooks: Vec<Arc<dyn CacheWarmingDecisionHook>>,
    #[cfg(feature = "agent")]
    pub(crate) provider_context_hooks: Vec<Arc<dyn ProviderContextHook>>,
    #[cfg(feature = "agent")]
    pub(crate) session_operation_hooks: Vec<Arc<dyn crate::compaction::SessionOperationHook>>,
    pub(crate) provider_request_hooks:
        Vec<Arc<dyn crate::extension_provider::ProviderRequestHookFactory>>,
    #[cfg(feature = "agent")]
    pub(crate) compaction_strategy: Option<Arc<dyn CompactionStrategy>>,
    #[cfg(feature = "agent")]
    pub(crate) duplicate_compaction_strategy: bool,
    #[cfg(feature = "agent")]
    pub(crate) persistence_metadata_hooks: Vec<RegisteredPersistenceMetadataHook>,
    pub(crate) duplicate_tools: Vec<String>,
    #[cfg(feature = "agent")]
    pub(crate) invalid_metadata_namespaces: Vec<String>,
    dynamic_tools: Arc<RwLock<DynamicToolRegistry>>,
    pi_builtin_registrations: HashMap<String, Weak<dyn Tool>>,
}

impl Default for ExtensionHost {
    fn default() -> Self {
        Self {
            tools: Vec::new(),
            #[cfg(feature = "agent")]
            observers: Vec::new(),
            tool_call_hooks: Vec::new(),
            #[cfg(feature = "agent")]
            provider_retry_hooks: Vec::new(),
            #[cfg(feature = "agent")]
            cache_warming_decision_hooks: Vec::new(),
            #[cfg(feature = "agent")]
            provider_context_hooks: Vec::new(),
            #[cfg(feature = "agent")]
            session_operation_hooks: Vec::new(),
            provider_request_hooks: Vec::new(),
            #[cfg(feature = "agent")]
            compaction_strategy: None,
            #[cfg(feature = "agent")]
            duplicate_compaction_strategy: false,
            #[cfg(feature = "agent")]
            persistence_metadata_hooks: Vec::new(),
            duplicate_tools: Vec::new(),
            #[cfg(feature = "agent")]
            invalid_metadata_namespaces: Vec::new(),
            dynamic_tools: Arc::new(RwLock::new(DynamicToolRegistry::default())),
            pi_builtin_registrations: HashMap::new(),
        }
    }
}

impl ExtensionHost {
    /// Creates an empty host.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a native tool. Only CoreTools privately marks replaceable builtins.
    ///
    /// Duplicate tool names are rejected deterministically: the first
    /// registration wins, and [`Agent::new`](crate::Agent::new) fails with
    /// [`AgentError::DuplicateTool`](crate::AgentError::DuplicateTool) if any
    /// duplicate was registered.
    pub fn tool(&mut self, tool: impl Tool + 'static) {
        self.tool_arc(Arc::new(tool));
    }

    #[cfg(feature = "tools")]
    pub(crate) fn builtin_tool(&mut self, tool: impl Tool + 'static) {
        self.register_tool_arc(Arc::new(tool), true);
    }

    #[cfg(feature = "agent")]
    pub(crate) fn composition_builtin_tools(&self) -> Vec<Arc<dyn Tool>> {
        self.tools
            .iter()
            .filter(|tool| {
                self.pi_builtin_registrations
                    .get(&tool.definition().name)
                    .and_then(Weak::upgrade)
                    .is_some_and(|registered| Arc::ptr_eq(&registered, tool))
            })
            .cloned()
            .collect()
    }

    pub(crate) fn tool_arc(&mut self, tool: Arc<dyn Tool>) {
        self.register_tool_arc(tool, false);
    }

    #[cfg(feature = "agent")]
    /// Retarget an already installed host tool without changing its catalog or
    /// active selection. Session-scoped delegation uses the same definitions.
    pub(crate) fn replace_static_tool(&mut self, tool: Arc<dyn Tool>) {
        let name = tool.definition().name;
        match self
            .tools
            .iter_mut()
            .find(|installed| installed.definition().name == name)
        {
            Some(installed) => *installed = tool,
            // Not expected (the root surface installed it), but never panic.
            None => self.register_tool_arc(tool, false),
        }
    }

    fn register_tool_arc(&mut self, tool: Arc<dyn Tool>, builtin: bool) {
        let name = tool.definition().name;
        let mut dynamic = self
            .dynamic_tools
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // `static_names` is the shared registry's conflict set: it also holds
        // names reserved for later host tools and tools installed by other
        // hosts cloned from this one (every native delegation child), so it
        // cannot decide what this host already installed.
        if self.tools.iter().any(|t| t.definition().name == name)
            || dynamic.dynamic_names.contains(&name)
            || dynamic.reserved_names.contains(&name)
        {
            self.duplicate_tools.push(name);
        } else {
            if builtin {
                dynamic.builtin_names.insert(name.clone());
                self.pi_builtin_registrations
                    .insert(name.clone(), Arc::downgrade(&tool));
            } else {
                self.pi_builtin_registrations.remove(&name);
            }
            let default_active =
                tool.default_active() && tool.exposure().activated_on_registration();
            if default_active {
                dynamic.static_default_names.insert(name.clone());
            } else {
                dynamic.static_default_names.remove(&name);
            }
            if !dynamic.ready {
                if let Some(active) = dynamic.active_names.as_mut() {
                    if default_active {
                        active.insert(name.clone());
                    } else {
                        active.remove(&name);
                    }
                }
            }
            dynamic.static_names.insert(name);
            self.tools.push(tool);
        }
    }

    /// Reserves names for host tools installed after extension discovery.
    /// Reserved names participate in dynamic-catalog conflict checks without
    /// creating provider-visible schemas until the real tools are installed.
    pub fn reserve_tool_names<'a>(&mut self, names: impl IntoIterator<Item = &'a str>) {
        let mut dynamic = self
            .dynamic_tools
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for name in names {
            if dynamic.dynamic_names.contains(name) || dynamic.reserved_names.contains(name) {
                self.duplicate_tools.push(name.to_owned());
            } else {
                dynamic.static_names.insert(name.to_owned());
                dynamic.static_default_names.insert(name.to_owned());
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn dynamic_tools(
        &mut self,
        owner: impl Into<String>,
        tools: Vec<Arc<dyn Tool>>,
    ) -> Result<DynamicToolRegistration, String> {
        self.dynamic_tools_with_authority(owner, tools, BTreeSet::new(), None, |_, _| {})
    }

    /// Host-derived, manifest-reviewed authority belongs to this exact owner,
    /// never to a tool name or to another extension's catalog. The displaced
    /// native implementation stays in `self.tools` for transactional restoration.
    pub(crate) fn dynamic_tools_with_authority(
        &mut self,
        owner: impl Into<String>,
        tools: Vec<Arc<dyn Tool>>,
        builtin_overrides: BTreeSet<String>,
        closed: Option<Arc<AtomicBool>>,
        before_publish: impl FnOnce(u64, &BTreeSet<String>),
    ) -> Result<DynamicToolRegistration, String> {
        let registration = DynamicToolRegistration {
            owner: owner.into(),
            builtin_overrides,
            registry: Arc::downgrade(&self.dynamic_tools),
        };
        registration
            .reserve_for_generation(tools, closed)?
            .commit_with(before_publish)?;
        Ok(registration)
    }

    #[cfg(feature = "agent")]
    /// Registers an event observer.
    pub fn observe(&mut self, observer: impl EventObserver + 'static) {
        self.observers.push(Arc::new(observer));
    }

    /// Register a typed before/after tool-call hook.
    pub fn tool_call_hook(&mut self, hook: impl ToolCallHook + 'static) {
        self.tool_call_hooks.push(Arc::new(hook));
    }

    #[cfg(feature = "agent")]
    /// Register a non-authoritative provider-retry advisory hook.
    pub fn provider_retry_hook(&mut self, hook: impl ProviderRetryHook + 'static) {
        self.provider_retry_hooks.push(Arc::new(hook));
    }

    #[cfg(feature = "agent")]
    /// Register cache-refresh advice in deterministic invocation order.
    /// The last hook returning an action wins, within the host's existing limits.
    pub fn cache_warming_decision_hook(&mut self, hook: impl CacheWarmingDecisionHook + 'static) {
        self.cache_warming_decision_hooks.push(Arc::new(hook));
    }

    #[cfg(feature = "agent")]
    /// Register effective provider-context preparation in deterministic order.
    ///
    /// Registration alone does not negotiate or advertise a subprocess feature.
    pub fn provider_context_hook(&mut self, hook: impl ProviderContextHook + 'static) {
        self.provider_context_hooks.push(Arc::new(hook));
    }

    #[cfg(feature = "agent")]
    /// Register cancellable compaction and durable tree operation callbacks.
    pub fn session_operation_hook(
        &mut self,
        hook: impl crate::compaction::SessionOperationHook + 'static,
    ) {
        self.session_operation_hooks.push(Arc::new(hook));
    }

    /// Register real encoded HTTP request/response hooks, bound per run owner.
    pub fn provider_request_hook(
        &mut self,
        factory: impl crate::extension_provider::ProviderRequestHookFactory + 'static,
    ) {
        self.provider_request_hooks.push(Arc::new(factory));
    }

    #[cfg(feature = "agent")]
    /// Register the one active local-compaction strategy. Competing providers
    /// are rejected when the Agent is constructed instead of depending on load order.
    pub fn compaction_strategy(&mut self, strategy: impl CompactionStrategy + 'static) {
        if self.compaction_strategy.is_some() {
            self.duplicate_compaction_strategy = true;
        } else {
            self.compaction_strategy = Some(Arc::new(strategy));
        }
    }

    #[cfg(feature = "agent")]
    /// Register a typed pre-persistence metadata hook under one extension-owned
    /// namespace.
    ///
    /// The first valid registration for a namespace wins. Invalid or duplicate
    /// namespaces make [`Agent::new`](crate::Agent::new) fail instead of
    /// silently allowing one extension to overwrite another's durable data.
    pub fn persistence_metadata_hook(
        &mut self,
        namespace: impl Into<String>,
        hook: impl PersistenceMetadataHook + 'static,
    ) {
        let namespace = namespace.into();
        if !crate::session::is_valid_extension_metadata_namespace(&namespace)
            || self
                .persistence_metadata_hooks
                .iter()
                .any(|registered| registered.namespace == namespace)
        {
            self.invalid_metadata_namespaces.push(namespace);
            return;
        }
        self.persistence_metadata_hooks
            .push(RegisteredPersistenceMetadataHook {
                namespace,
                hook: Arc::new(hook),
            });
    }

    /// Loads an extension by letting it register against this host.
    pub fn load(&mut self, extension: &dyn Extension) {
        extension.register(self);
    }

    /// Keep only tools accepted by one authoritative product policy. Filtering
    /// the execution registry here also filters the provider schemas returned
    /// by [`tool_definitions`](Self::tool_definitions).
    pub fn retain_tools(&mut self, mut keep: impl FnMut(&str) -> bool) {
        let mut dynamic = self
            .dynamic_tools
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.tools.retain(|tool| {
            let name = tool.definition().name;
            let retained = keep(&name);
            if !retained {
                dynamic.static_names.remove(&name);
                dynamic.static_default_names.remove(&name);
                dynamic.builtin_names.remove(&name);
                self.pi_builtin_registrations.remove(&name);
            }
            retained
        });
        for group in &mut dynamic.groups {
            group.tools.retain(|tool| keep(&tool.definition().name));
        }
        dynamic.refresh_name_index();
        dynamic.revision = dynamic.revision.saturating_add(1);
        dynamic.catalog_policy_epoch = dynamic.catalog_policy_epoch.saturating_add(1);
    }

    /// Applies the authoritative product tool policy to current and future
    /// live extension catalogs.
    pub fn set_tool_policy(&mut self, keep: impl Fn(&str) -> bool + Send + Sync + 'static) {
        let keep = Arc::new(keep);
        self.tools.retain(|tool| {
            let name = tool.definition().name;
            let retained = keep(&name);
            if !retained {
                self.pi_builtin_registrations.remove(&name);
            }
            retained
        });
        let mut dynamic = self
            .dynamic_tools
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        dynamic.static_names.retain(|name| {
            self.tools
                .iter()
                .any(|tool| tool.definition().name == *name)
        });
        dynamic.builtin_names.retain(|name| keep(name));
        dynamic.static_default_names.retain(|name| keep(name));
        for group in &mut dynamic.groups {
            group.tools.retain(|tool| keep(&tool.definition().name));
        }
        dynamic.refresh_name_index();
        dynamic.policy = Some(keep);
        dynamic.revision = dynamic.revision.saturating_add(1);
        dynamic.catalog_policy_epoch = dynamic.catalog_policy_epoch.saturating_add(1);
    }

    #[cfg(feature = "agent")]
    /// Names of the parent's published tools whose declaration admits a
    /// depth-one extension child. The host's standard child tools
    /// (`read`, `edit`, `write`, `bash`) are owned by the delegation policy,
    /// not by this list.
    pub(crate) fn child_delegable_tools(&self) -> BTreeSet<String> {
        let (_, tools) = self.tool_snapshot();
        tools
            .iter()
            .filter(|tool| tool.delegation().child)
            .map(|tool| tool.definition().name)
            .collect()
    }

    /// Host-owned read-only tool names: the standard tools whose calls cannot
    /// mutate or reach outside the workspace. Fail-safe: a name outside this
    /// list — including every extension-owned tool — is not read-only, whatever
    /// an extension declares about it.
    #[cfg(feature = "agent")]
    const HOST_READ_ONLY_TOOL_NAMES: [&str; 1] = ["read"];

    #[cfg(feature = "agent")]
    /// Whether every named tool is a host read-only tool: the name is in the
    /// host's read-only set and the tool this parent publishes under it is the
    /// host's own builtin (an extension replacing a builtin is not read-only),
    /// so a child scope made only of those keeps the read-only boundary.
    pub(crate) fn tool_scope_is_read_only(&self, names: &[String]) -> bool {
        let (_, tools) = self.tool_snapshot();
        let dynamic = self
            .dynamic_tools
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        !names.is_empty()
            && names.iter().all(|name| {
                Self::HOST_READ_ONLY_TOOL_NAMES.contains(&name.as_str())
                    && dynamic.builtin_names.contains(name)
                    && !dynamic.overridden_tools.contains_key(name)
                    && tools.iter().any(|tool| &tool.definition().name == name)
            })
    }

    #[cfg(feature = "agent")]
    /// Builds a detached child host whose provider and execution surfaces are
    /// both restricted to the requested upper-bound allowlist.
    ///
    /// The dynamic registry is intentionally not shared with `self`: mutating a
    /// cloned host through `retain_tools` would otherwise prune the root agent's
    /// live registry as well. The child receives one frozen snapshot, while
    /// observers and hooks keep the parent's inherited policy behavior.
    pub(crate) fn scoped_tool_snapshot(
        &self,
        allowed: &BTreeSet<String>,
    ) -> Result<(Self, Vec<String>), String> {
        let (_, available) = self.tool_snapshot();
        let mut scoped = Self::new();
        scoped.observers = self.observers.clone();
        scoped.tool_call_hooks = self.tool_call_hooks.clone();
        scoped.provider_retry_hooks = self.provider_retry_hooks.clone();
        scoped.cache_warming_decision_hooks = self.cache_warming_decision_hooks.clone();
        scoped.provider_context_hooks = self.provider_context_hooks.clone();
        scoped.session_operation_hooks = self.session_operation_hooks.clone();
        scoped.provider_request_hooks = self.provider_request_hooks.clone();
        scoped.compaction_strategy = self.compaction_strategy.clone();
        scoped.duplicate_compaction_strategy = self.duplicate_compaction_strategy;
        scoped.persistence_metadata_hooks = self.persistence_metadata_hooks.clone();
        scoped.invalid_metadata_namespaces = self.invalid_metadata_namespaces.clone();
        // Child scopes name the standard shell `bash`. Where the parent's only
        // shell is `powershell` (the Windows default), that request resolves to
        // it rather than leaving the child without a shell.
        let shell_alias = allowed.contains("bash")
            && !available
                .iter()
                .any(|tool| tool.definition().name == "bash");
        let mut effective = Vec::new();
        for tool in available {
            let name = tool.definition().name;
            if allowed.contains(&name) || (shell_alias && name == "powershell") {
                effective.push(name);
                scoped.tool_arc(tool);
            }
        }
        effective.sort();
        effective.dedup();
        if effective.is_empty() {
            return Err(
                "requested child tool scope has no tools available after parent policy".into(),
            );
        }
        scoped.set_active_tools(Some(&effective.iter().cloned().collect()))?;
        scoped.finalize_tool_surface();
        Ok((scoped, effective))
    }

    /// Narrows the published provider and execution surface to `names`.
    ///
    /// This is strictly a narrowing operation. Requested names are
    /// intersected with the tools this host already publishes after every
    /// product policy filter, so a call can never add a tool, re-admit a name
    /// the sandbox, effect broker, or product policy excluded, or widen what
    /// an admitted tool may do. A name outside that surface refuses the whole
    /// request (at most `MAX_REFUSED_ACTIVE_TOOL_NAMES` names are echoed in
    /// the error) and leaves host state untouched.
    ///
    /// `None` restores the full host-policed surface. `Some(empty)` is valid
    /// and publishes no tools. Every accepted call bumps the tool-snapshot
    /// revision, so a run holding a clone of this host observes the new
    /// surface at its next turn boundary.
    pub fn set_active_tools(&self, names: Option<&BTreeSet<String>>) -> Result<(), String> {
        let mut dynamic = self
            .dynamic_tools
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        dynamic.retire_closed_groups();
        if let Some(names) = names {
            let policed = self.policed_tool_names_locked(&dynamic);
            let refused = names.difference(&policed).cloned().collect::<Vec<_>>();
            if !refused.is_empty() {
                let total = refused.len();
                let listed = refused
                    .iter()
                    .take(MAX_REFUSED_ACTIVE_TOOL_NAMES)
                    .cloned()
                    .collect::<Vec<_>>();
                return Err(format!(
                    "active tool set names {total} tool(s) that are not registered after host policy: {}{}",
                    listed.join(", "),
                    if total > listed.len() { ", …" } else { "" },
                ));
            }
        }
        let hidden = self
            .policed_tools(&dynamic)
            .filter(|tool| tool.exposure() == crate::tool::ToolExposure::Hidden)
            .map(|tool| tool.definition().name)
            .collect::<BTreeSet<_>>();
        dynamic.active_names = names.map(|names| names.difference(&hidden).cloned().collect());
        dynamic.revision = dynamic.revision.saturating_add(1);
        dynamic.catalog_policy_epoch = dynamic.catalog_policy_epoch.saturating_add(1);
        Ok(())
    }

    /// Every published tool in wire order, ignoring any active-set narrowing.
    fn policed_tools<'a>(
        &'a self,
        dynamic: &'a DynamicToolRegistry,
    ) -> impl Iterator<Item = &'a Arc<dyn Tool>> {
        // Replacement occupies the builtin's original slot. All provider,
        // direct, composition, Pi and child views consume this one projection.
        self.tools
            .iter()
            .map(move |tool| {
                dynamic
                    .overridden_tools
                    .get(&tool.definition().name)
                    .unwrap_or(tool)
            })
            .chain(
                dynamic
                    .groups
                    .iter()
                    .flat_map(|group| group.tools.iter())
                    .filter(move |tool| {
                        !dynamic
                            .overridden_tools
                            .contains_key(&tool.definition().name)
                    }),
            )
    }

    /// Every published tool name after product policy, ignoring any active-set
    /// narrowing. Sorted and deduplicated.
    fn policed_tool_names_locked(&self, dynamic: &DynamicToolRegistry) -> BTreeSet<String> {
        self.policed_tools(dynamic)
            .map(|tool| tool.definition().name)
            .collect()
    }

    /// Authoritative registered/active Pi tool view, excluding product-denied tools.
    pub fn pi_tool_snapshot(&self) -> serde_json::Value {
        let mut dynamic = self
            .dynamic_tools
            .write()
            .unwrap_or_else(|p| p.into_inner());
        dynamic.retire_closed_groups();
        let active = dynamic.active_names.as_ref();
        let mut names = Vec::new();
        let tools = self.policed_tools(&dynamic).map(|tool| {
            let definition = tool.definition();
            if tool.exposure() != crate::tool::ToolExposure::Hidden && active.map_or_else(|| tool.default_active() && tool.exposure().activated_on_registration(), |active| active.contains(&definition.name)) { names.push(definition.name.clone()); }
            let prompt = tool.prompt_metadata();
            let builtin = self.pi_builtin_registrations.get(&definition.name)
                .and_then(Weak::upgrade)
                .is_some_and(|registered| Arc::ptr_eq(&registered, tool))
                && !dynamic.overridden_tools.contains_key(&definition.name);
            let (source, path) = if builtin {
                ("builtin", format!("builtin:{}", definition.name))
            } else {
                ("native", format!("<native:{}>", definition.name))
            };
            serde_json::json!({"name":definition.name,"description":definition.description,"parameters":definition.parameters,
                "promptGuidelines":prompt.map(|prompt| prompt.guidelines),"exposure":tool.exposure(),
                "sourceInfo":{"path":path,"source":source,"scope":"temporary","origin":"top-level"}})
        }).collect::<Vec<_>>();
        serde_json::json!({"active_tools":names,"all_tools":tools})
    }

    #[cfg(feature = "agent")]
    /// Every host-policed registered tool name, sorted, including names that
    /// are currently deactivated by [`Self::set_active_tools`].
    ///
    /// This is the validation surface for active-tool requests: a name absent
    /// here was removed by product policy or never registered, and no
    /// activation request can reintroduce it.
    pub(crate) fn policed_tool_names(&self) -> Vec<String> {
        let mut dynamic = self
            .dynamic_tools
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        dynamic.retire_closed_groups();
        self.policed_tool_names_locked(&dynamic)
            .into_iter()
            .collect()
    }

    pub(crate) fn tool_snapshot(&self) -> (u64, Vec<Arc<dyn Tool>>) {
        let mut dynamic = self
            .dynamic_tools
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        dynamic.retire_closed_groups();
        let active = dynamic.active_names.as_ref();
        let tools = self
            .policed_tools(&dynamic)
            .filter(|tool| {
                tool.exposure() != crate::tool::ToolExposure::Hidden
                    && active.map_or_else(
                        || tool.default_active() && tool.exposure().activated_on_registration(),
                        |active| active.contains(&tool.definition().name),
                    )
            })
            .cloned()
            .collect::<Vec<_>>();
        (dynamic.revision, tools)
    }

    /// Installs one host-owned discovery tool. Only negotiated resource-aware
    /// catalogs opt into this; ordinary/Pi tools need no metadata or filtering.
    pub fn enable_operation_discovery(&mut self) {
        if !self
            .tools
            .iter()
            .any(|tool| tool.definition().name == DISCOVERY_TOOL_NAME)
        {
            self.tool(OperationDiscovery {
                registry: Arc::downgrade(&self.dynamic_tools),
            });
        }
    }

    /// Validates a live reference, returns a bounded exact-match page, and
    /// selects that page's schemas for the next model turn. Not authorization.
    pub fn applicable_operations(
        &self,
        session_id: &str,
        request: ApplicableOperationsRequest,
    ) -> Result<ApplicableOperationsPage, ToolError> {
        DynamicToolRegistry::discover(&self.dynamic_tools, session_id, request)
    }

    #[cfg(feature = "agent")]
    /// Provider-only projection. Registered/active tool APIs continue to use
    /// `tool_snapshot`, including all ordinary tools and all registered names.
    pub(crate) fn model_tool_snapshot(&self, owner: &str) -> (u64, Vec<Arc<dyn Tool>>) {
        loop {
            let (revision, selection, sources) = {
                let mut dynamic = self
                    .dynamic_tools
                    .write()
                    .unwrap_or_else(|p| p.into_inner());
                dynamic.retire_closed_groups();
                (
                    dynamic.revision,
                    dynamic.operation_selection.clone(),
                    dynamic.resource_sources(),
                )
            };
            let stale = selection.as_ref().is_some_and(|selection| {
                !sources.iter().any(|process| {
                    process
                        .lookup_resource(&selection.owner.session_id, &selection.resource)
                        .is_ok()
                })
            });
            let mut dynamic = self
                .dynamic_tools
                .write()
                .unwrap_or_else(|p| p.into_inner());
            dynamic.retire_closed_groups();
            if dynamic.revision != revision {
                continue;
            }
            if stale {
                dynamic.operation_selection = None;
                dynamic.revision = dynamic.revision.saturating_add(1);
            }
            let tools = self
                .policed_tools(&dynamic)
                .filter(|tool| {
                    let name = tool.definition().name;
                    if tool.exposure() == crate::tool::ToolExposure::Hidden
                        || !dynamic.permits(&name)
                        || dynamic.active_names.is_none()
                            && !(tool.default_active()
                                && tool.exposure().activated_on_registration())
                    {
                        return false;
                    }
                    match tool.operation() {
                        // Creation entrypoints with no resource inputs remain visible.
                        Some(operation) if !operation.descriptor.resource_inputs.is_empty() => {
                            dynamic
                                .operation_selection
                                .as_ref()
                                .is_some_and(|selection| selection.includes(&operation, owner))
                        }
                        _ => true,
                    }
                })
                .cloned()
                .collect();
            return (dynamic.revision, tools);
        }
    }

    #[cfg(feature = "agent")]
    pub(crate) fn model_and_callable_tool_snapshot(&self, owner: &str) -> ModelAndCallableTools {
        loop {
            let (revision, model) = self.model_tool_snapshot(owner);
            let mut dynamic = self
                .dynamic_tools
                .write()
                .unwrap_or_else(|p| p.into_inner());
            dynamic.retire_closed_groups();
            if revision != dynamic.revision {
                continue;
            }
            let callable = self
                .policed_tools(&dynamic)
                .filter(|tool| {
                    let name = tool.definition().name;
                    let active = dynamic.active_names.as_ref().map_or_else(
                        || tool.default_active() && tool.exposure().activated_on_registration(),
                        |names| names.contains(&name),
                    );
                    if !tool.exposure().callable(active)
                        || dynamic.policy.as_ref().is_some_and(|policy| !policy(&name))
                    {
                        return false;
                    }
                    match tool.operation() {
                        Some(operation) if !operation.descriptor.resource_inputs.is_empty() => {
                            dynamic
                                .operation_selection
                                .as_ref()
                                .is_some_and(|selection| selection.includes(&operation, owner))
                        }
                        _ => true,
                    }
                })
                .cloned()
                .collect();
            return (revision, model, callable);
        }
    }

    #[cfg(feature = "agent")]
    pub(crate) fn model_tool_definitions(&self, owner: &str) -> Vec<ToolDef> {
        crate::tool_composition::advertised_surface(&self.model_tool_snapshot(owner).1)
    }

    /// Opens live extension catalog publication after all host tool names have
    /// either been installed or reserved.
    pub fn finalize_tool_surface(&self) {
        let ready_changed = {
            let mut dynamic = self
                .dynamic_tools
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if dynamic.ready {
                return;
            }
            dynamic.ready = true;
            Arc::clone(&dynamic.ready_changed)
        };
        ready_changed.notify_waiters();
    }

    /// Returns the exact provider schemas currently registered, in wire order.
    pub fn tool_definitions(&self) -> Vec<ToolDef> {
        crate::tool_composition::advertised_surface(&self.tool_snapshot().1)
    }
}

#[cfg(test)]
#[path = "extension_builtin_override_tests.rs"]
mod builtin_overrides;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::effect::ToolEffect;
    use crate::tool::{ToolContext, ToolError, ToolOutput};
    use octet_ai::ToolDef;

    struct CacheOpinion {
        index: usize,
        action: Option<CacheWarmingAction>,
        observed: Arc<std::sync::Mutex<Vec<usize>>>,
    }

    #[async_trait::async_trait]
    impl CacheWarmingDecisionHook for CacheOpinion {
        async fn cache_warming_decision(
            &self,
            context: &CacheWarmingDecisionContext,
        ) -> Option<CacheWarmingAction> {
            assert_eq!(context.resource_owner, "cache-owner");
            assert_eq!(context.model, ModelId("cache-model".into()));
            self.observed.lock().unwrap().push(self.index);
            self.action
        }
    }

    #[tokio::test]
    async fn cache_warming_hooks_preserve_registration_order_and_child_scoping() {
        use crate::cache_warmer::CacheWarmingPhase;

        let mut host = ExtensionHost::new();
        assert!(host.cache_warming_decision_hooks.is_empty());
        host.tool(NamedTool("read"));
        let observed = Arc::new(std::sync::Mutex::new(Vec::new()));
        for (index, action) in [
            Some(CacheWarmingAction::Stop),
            None,
            Some(CacheWarmingAction::Warm),
            None,
        ]
        .into_iter()
        .enumerate()
        {
            host.cache_warming_decision_hook(CacheOpinion {
                index,
                action,
                observed: Arc::clone(&observed),
            });
        }
        let cloned = host.clone();
        let (scoped, _) = host
            .scoped_tool_snapshot(&BTreeSet::from(["read".into()]))
            .unwrap();
        for inherited in [&cloned, &scoped] {
            assert_eq!(inherited.cache_warming_decision_hooks.len(), 4);
            for (original, inherited) in host
                .cache_warming_decision_hooks
                .iter()
                .zip(&inherited.cache_warming_decision_hooks)
            {
                assert!(Arc::ptr_eq(original, inherited));
            }
        }
        let context = CacheWarmingDecisionContext {
            decision: CacheWarmingDecision {
                phase: CacheWarmingPhase::Idle,
                warm_cost_microdollars: 100,
                miss_cost_microdollars: 1_000,
                continuation_probability: 0.15,
                expected_savings_microdollars: 50,
                economics_available: true,
                action: CacheWarmingAction::Warm,
            },
            model: ModelId("cache-model".into()),
            resource_owner: "cache-owner".into(),
        };
        let mut action = context.decision.action;
        for hook in &scoped.cache_warming_decision_hooks {
            if let Some(opinion) = hook.cache_warming_decision(&context).await {
                action = opinion;
            }
        }
        assert_eq!(*observed.lock().unwrap(), [0, 1, 2, 3]);
        assert_eq!(action, CacheWarmingAction::Warm);
    }

    struct ContextHook;

    #[async_trait::async_trait]
    impl ProviderContextHook for ContextHook {
        async fn project_context(
            &self,
            _request: &octet_ai::Request,
            _context: &ProviderContextProjectionContext,
        ) -> Result<Option<ProviderContextProjection>, String> {
            Err("fixture refuses an unbound preparation".into())
        }
    }

    #[test]
    fn provider_context_hooks_preserve_registration_order_and_child_scoping() {
        let mut host = ExtensionHost::new();
        assert!(host.provider_context_hooks.is_empty());
        host.tool(NamedTool("read"));
        for _ in 0..3 {
            host.provider_context_hook(ContextHook);
        }
        let cloned = host.clone();
        let (scoped, _) = host
            .scoped_tool_snapshot(&BTreeSet::from(["read".into()]))
            .unwrap();
        for inherited in [&cloned, &scoped] {
            assert_eq!(inherited.provider_context_hooks.len(), 3);
            for (original, inherited) in host
                .provider_context_hooks
                .iter()
                .zip(&inherited.provider_context_hooks)
            {
                assert!(Arc::ptr_eq(original, inherited));
            }
        }
    }

    struct NoMetadata;

    #[async_trait::async_trait]
    impl PersistenceMetadataHook for NoMetadata {
        async fn before_assistant_persist(
            &self,
            _context: &AssistantPersistenceContext,
        ) -> Option<PersistenceMetadataProposal> {
            None
        }
    }

    #[test]
    fn persistence_metadata_registration_rejects_duplicate_and_invalid_namespaces() {
        let mut host = ExtensionHost::new();
        host.persistence_metadata_hook("owner.notes", NoMetadata);
        host.persistence_metadata_hook("owner.notes", NoMetadata);
        host.persistence_metadata_hook("owner..invalid", NoMetadata);
        assert_eq!(host.persistence_metadata_hooks.len(), 1);
        assert_eq!(host.persistence_metadata_hooks[0].namespace, "owner.notes");
        assert_eq!(
            host.invalid_metadata_namespaces,
            ["owner.notes", "owner..invalid"]
        );
    }

    struct NamedTool(&'static str);

    #[async_trait::async_trait]
    impl Tool for NamedTool {
        fn definition(&self) -> ToolDef {
            ToolDef {
                async_execution: false,
                constrained_sampling: None,
                name: self.0.to_string(),
                description: String::new(),
                parameters: serde_json::json!({"type": "object"}),
            }
        }

        fn effect(
            &self,
            _args: &serde_json::Value,
            _ctx: &ToolContext<'_>,
        ) -> Result<ToolEffect, ToolError> {
            Ok(ToolEffect::Pure)
        }

        async fn execute(
            &self,
            _args: serde_json::Value,
            _ctx: &ToolContext<'_>,
        ) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::new("ok"))
        }
    }

    #[test]
    fn filtering_removes_both_schema_and_implementation() {
        let mut host = ExtensionHost::new();
        host.tool(NamedTool("read"));
        host.tool(NamedTool("write"));
        host.retain_tools(|name| name == "read");
        assert_eq!(host.tool_definitions().len(), 1);
        assert_eq!(host.tool_definitions()[0].name, "read");
    }

    #[test]
    fn scoped_child_snapshot_is_exact_and_does_not_mutate_shared_dynamic_registry() {
        let mut host = ExtensionHost::new();
        host.tool(NamedTool("read"));
        host.tool(NamedTool("write"));
        host.dynamic_tools("search-provider", vec![named_tool("search")])
            .unwrap();
        let allowed = BTreeSet::from(["read".to_owned(), "search".to_owned()]);

        let (mut child, effective) = host.scoped_tool_snapshot(&allowed).unwrap();
        assert_eq!(effective, vec!["read", "search"]);
        assert_eq!(
            child
                .tool_definitions()
                .into_iter()
                .map(|definition| definition.name)
                .collect::<BTreeSet<_>>(),
            allowed
        );
        child.retain_tools(|name| name == "read");

        assert_eq!(
            host.tool_definitions()
                .into_iter()
                .map(|definition| definition.name)
                .collect::<BTreeSet<_>>(),
            BTreeSet::from(["read".to_owned(), "search".to_owned(), "write".to_owned()])
        );
    }

    #[test]
    fn child_scope_with_nothing_left_reports_the_zero_tool_error() {
        let mut host = ExtensionHost::new();
        host.tool(NamedTool("read"));
        let error = host
            .scoped_tool_snapshot(&BTreeSet::from(["indexed_search".to_owned()]))
            .err()
            .expect("a scope that resolves to nothing is refused");
        assert!(
            error.contains("no tools available after parent policy"),
            "{error}"
        );
    }

    #[test]
    fn read_only_scope_is_host_owned_and_fail_safe() {
        let mut host = ExtensionHost::new();
        // Merely bearing a host tool's name is not the host's read-only
        // builtin; an unknown name and an empty scope are never read-only.
        host.tool(NamedTool("read"));
        assert!(!host.tool_scope_is_read_only(&["read".to_owned()]));
        assert!(!host.tool_scope_is_read_only(&["unknown".to_owned()]));
        assert!(!host.tool_scope_is_read_only(&[]));
    }

    #[test]
    fn child_bash_scope_resolves_to_powershell_only_when_it_is_the_parent_shell() {
        let allowed = BTreeSet::from(["read".to_owned(), "bash".to_owned()]);
        let mut windows = ExtensionHost::new();
        windows.tool(NamedTool("read"));
        windows.tool(NamedTool("powershell"));
        let (_, effective) = windows.scoped_tool_snapshot(&allowed).unwrap();
        assert_eq!(effective, vec!["powershell", "read"]);
        // Once accepted, the resolved scope is stable on re-admission.
        let resolved = effective.into_iter().collect::<BTreeSet<_>>();
        let (_, again) = windows.scoped_tool_snapshot(&resolved).unwrap();
        assert_eq!(again, vec!["powershell", "read"]);

        let mut both = ExtensionHost::new();
        both.tool(NamedTool("bash"));
        both.tool(NamedTool("powershell"));
        let (_, effective) = both.scoped_tool_snapshot(&allowed).unwrap();
        assert_eq!(effective, vec!["bash"]);
    }

    #[test]
    fn static_duplicate_index_tracks_dynamic_removal_and_policy_filtering() {
        let mut host = ExtensionHost::new();
        host.tool(NamedTool("read"));
        let dynamic = host
            .dynamic_tools("extension", vec![named_tool("search")])
            .unwrap();
        host.tool(NamedTool("search"));
        assert_eq!(host.duplicate_tools, ["search"]);
        dynamic.remove();
        host.tool(NamedTool("search"));
        assert_eq!(host.tools.len(), 2);
        host.retain_tools(|name| name != "search");
        host.tool(NamedTool("search"));
        assert_eq!(host.tools.len(), 2);
        assert_eq!(host.duplicate_tools, ["search"]);
    }

    #[test]
    fn reserved_names_and_sibling_hosts_do_not_make_host_tools_duplicates() {
        let mut host = ExtensionHost::new();
        host.reserve_tool_names(["spawn_agent"]);
        host.tool(NamedTool("spawn_agent"));
        assert!(host.duplicate_tools.is_empty());

        // Native delegation children are clones of one template host and so
        // share its dynamic registry; each still installs its own tools.
        let template = ExtensionHost::new();
        let mut first = template.clone();
        first.tool(NamedTool("spawn_agent"));
        let mut second = template.clone();
        second.tool(NamedTool("spawn_agent"));
        assert!(second.duplicate_tools.is_empty());
        assert_eq!(second.tools.len(), 1);
    }

    #[test]
    fn duplicate_tool_names_are_recorded() {
        let mut host = ExtensionHost::new();
        host.tool(NamedTool("read"));
        host.tool(NamedTool("search"));
        host.tool(NamedTool("read"));
        assert_eq!(host.tools.len(), 2);
        assert_eq!(host.duplicate_tools, vec!["read".to_string()]);
    }

    fn named_tool(name: &'static str) -> Arc<dyn Tool> {
        Arc::new(NamedTool(name))
    }

    #[test]
    fn dynamic_catalog_clones_each_definition_once_per_validation() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct CountedTool {
            name: String,
            definitions: Arc<AtomicUsize>,
        }
        #[async_trait::async_trait]
        impl Tool for CountedTool {
            fn definition(&self) -> ToolDef {
                self.definitions.fetch_add(1, Ordering::Relaxed);
                ToolDef {
                    async_execution: false,
                    name: self.name.clone(),
                    description: String::new(),
                    parameters: serde_json::json!({"type": "object"}),
                    constrained_sampling: None,
                }
            }
            async fn execute(
                &self,
                _: serde_json::Value,
                _: &ToolContext<'_>,
            ) -> Result<ToolOutput, ToolError> {
                unreachable!("validation never executes tools")
            }
        }
        for count in [8, 32, 128] {
            let definitions = Arc::new(AtomicUsize::new(0));
            let tools = |prefix: &str| {
                (0..count)
                    .map(|index| {
                        Arc::new(CountedTool {
                            name: format!("{prefix}_{index}"),
                            definitions: Arc::clone(&definitions),
                        }) as Arc<dyn Tool>
                    })
                    .collect::<Vec<_>>()
            };
            let registry = DynamicToolRegistry {
                groups: vec![DynamicToolGroup {
                    owner: "other".into(),
                    tools: tools("old"),
                    closed: None,
                    resource_source: None,
                }],
                ..DynamicToolRegistry::default()
            };
            validate_dynamic_catalog(&registry, "new", &tools("new"), &BTreeSet::new()).unwrap();
            assert_eq!(definitions.load(Ordering::Relaxed), 2 * count);
            assert!(
                validate_dynamic_catalog(&registry, "new", &tools("old"), &BTreeSet::new())
                    .is_err()
            );
            // Replacing one's own group never conflicts with its previous names.
            validate_dynamic_catalog(&registry, "other", &tools("old"), &BTreeSet::new()).unwrap();
        }
    }

    #[test]
    fn dynamic_catalog_conflict_preserves_the_published_group() {
        let mut host = ExtensionHost::new();
        host.tool(NamedTool("core"));
        let registration = host
            .dynamic_tools("alpha", vec![named_tool("alpha_old")])
            .unwrap();
        let before = host.tool_snapshot().0;

        assert!(registration.replace(vec![named_tool("core")]).is_err());
        assert_eq!(host.tool_snapshot().0, before);
        assert_eq!(
            registration.published_names(),
            BTreeSet::from(["alpha_old".to_owned()])
        );
    }

    #[test]
    fn dynamic_catalog_acknowledges_only_policy_accepted_names() {
        let mut host = ExtensionHost::new();
        host.set_tool_policy(|name| name != "denied");
        let registration = host
            .dynamic_tools("alpha", vec![named_tool("allowed"), named_tool("denied")])
            .unwrap();

        assert_eq!(
            registration.published_names(),
            BTreeSet::from(["allowed".to_owned()])
        );
        assert_eq!(
            host.tool_definitions()
                .into_iter()
                .map(|definition| definition.name)
                .collect::<Vec<_>>(),
            vec!["allowed"]
        );
    }

    #[test]
    fn dynamic_groups_have_stable_owner_order_independent_of_startup_timing() {
        let mut host = ExtensionHost::new();
        host.tool(NamedTool("core"));
        host.dynamic_tools("beta", vec![named_tool("beta_tool")])
            .unwrap();
        host.dynamic_tools("alpha", vec![named_tool("alpha_tool")])
            .unwrap();

        assert_eq!(
            host.tool_definitions()
                .into_iter()
                .map(|definition| definition.name)
                .collect::<Vec<_>>(),
            vec!["core", "alpha_tool", "beta_tool"]
        );
    }

    #[test]
    fn reserved_replacement_is_invisible_and_blocks_cross_extension_claims() {
        let mut host = ExtensionHost::new();
        let alpha = host
            .dynamic_tools("alpha", vec![named_tool("alpha_old")])
            .unwrap();
        let beta = host
            .dynamic_tools("beta", vec![named_tool("beta")])
            .unwrap();
        let reservation = alpha.reserve(vec![named_tool("alpha_new")]).unwrap();

        let visible = host
            .tool_definitions()
            .into_iter()
            .map(|definition| definition.name)
            .collect::<BTreeSet<_>>();
        assert_eq!(
            visible,
            BTreeSet::from(["alpha_old".to_owned(), "beta".to_owned()])
        );
        assert!(beta.replace(vec![named_tool("alpha_new")]).is_err());

        let (_, published) = reservation.commit().unwrap();
        assert_eq!(published, BTreeSet::from(["alpha_new".to_owned()]));
        assert_eq!(
            alpha.published_names(),
            BTreeSet::from(["alpha_new".to_owned()])
        );
    }

    fn host_tool_names(host: &ExtensionHost) -> Vec<String> {
        host.tool_definitions()
            .into_iter()
            .map(|definition| definition.name)
            .collect()
    }

    #[test]
    fn active_tool_narrowing_filters_the_snapshot_and_restores() {
        let mut host = ExtensionHost::new();
        host.tool(NamedTool("read"));
        host.tool(NamedTool("write"));
        let initial_revision = host.tool_snapshot().0;

        host.set_active_tools(Some(&BTreeSet::from(["read".to_owned()])))
            .unwrap();
        assert_eq!(host_tool_names(&host), ["read"]);
        // Deactivation is not deregistration.
        assert_eq!(host.policed_tool_names(), ["read", "write"]);
        let narrowed_revision = host.tool_snapshot().0;
        assert!(narrowed_revision > initial_revision);

        // An empty set is valid and publishes no tools.
        host.set_active_tools(Some(&BTreeSet::new())).unwrap();
        assert!(host.tool_definitions().is_empty());

        host.set_active_tools(None).unwrap();
        assert_eq!(host_tool_names(&host), ["read", "write"]);
        assert!(host.tool_snapshot().0 > narrowed_revision);
    }

    #[test]
    fn active_tool_narrowing_refuses_unknown_names_without_state_change() {
        let mut host = ExtensionHost::new();
        host.tool(NamedTool("read"));
        let revision = host.tool_snapshot().0;

        let error = host
            .set_active_tools(Some(&BTreeSet::from([
                "read".to_owned(),
                "ghost".to_owned(),
            ])))
            .unwrap_err();
        assert!(
            error.contains("ghost") && !error.contains("read"),
            "the refused name is reported: {error}"
        );
        assert_eq!(host_tool_names(&host), ["read"]);
        assert_eq!(host.tool_snapshot().0, revision);
    }

    #[test]
    fn active_tool_narrowing_cannot_readmit_policy_denied_names() {
        let mut host = ExtensionHost::new();
        host.set_tool_policy(|name| name != "denied");
        host.dynamic_tools("owner", vec![named_tool("allowed"), named_tool("denied")])
            .unwrap();
        assert_eq!(host.policed_tool_names(), ["allowed"]);
        let revision = host.tool_snapshot().0;

        let error = host
            .set_active_tools(Some(&BTreeSet::from(["denied".to_owned()])))
            .unwrap_err();
        assert!(error.contains("denied"), "{error}");
        // A refused request changes nothing: the policed surface stays active.
        assert_eq!(host_tool_names(&host), ["allowed"]);
        assert_eq!(host.tool_snapshot().0, revision);

        host.set_active_tools(Some(&BTreeSet::from(["allowed".to_owned()])))
            .unwrap();
        assert_eq!(host_tool_names(&host), ["allowed"]);
    }

    #[test]
    fn active_tool_narrowing_bumps_the_revision_a_cloned_run_host_observes() {
        let mut host = ExtensionHost::new();
        host.tool(NamedTool("read"));
        host.tool(NamedTool("write"));
        // `Agent::prompt` hands a clone of the host to the streaming loop.
        let run_host = host.clone();
        let before = run_host.tool_snapshot().0;

        host.set_active_tools(Some(&BTreeSet::from(["write".to_owned()])))
            .unwrap();

        let (revision, tools) = run_host.tool_snapshot();
        assert!(revision > before);
        assert_eq!(
            tools
                .iter()
                .map(|tool| tool.definition().name.clone())
                .collect::<Vec<_>>(),
            ["write"]
        );
    }
}

#[cfg(test)]
#[path = "extension_exposure_tests.rs"]
mod exposure_tests;
