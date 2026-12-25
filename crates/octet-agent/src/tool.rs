//! The semantic tool boundary: [`Tool`], [`ToolContext`], [`ToolOutput`],
//! [`ToolError`], live [`ToolProgress`] streaming, and the content hash
//! used for optimistic edit checks.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
#[cfg(feature = "agent")]
use std::sync::Mutex;

use bytes::Bytes;
use octet_ai::{Media, ToolDef, Usage};
use tokio::sync::mpsc;

use crate::effect::{ToolEffect, ToolPolicyDenialCode};
use crate::sandbox::{self, SandboxConfig};
/// Whether an unresolved call may be executed automatically after reopening a
/// session whose previous process stopped before persisting its result.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReplaySafety {
    /// Never replay automatically. This is the safe default for mutations,
    /// process execution, extensions, and tools with unknown effects.
    #[default]
    Unsafe,
    /// The tool is read-only or otherwise idempotent and safe to repeat.
    Safe,
}

/// Whether calls to a tool may overlap other calls from the same model turn.
///
/// Parallel execution is deliberately opt-in and stricter than crash replay:
/// an implementation must be read-only, independent of call order, and must
/// not require interactive progress handling while it runs. Mutations,
/// process execution, and extension tools remain sequential by default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ToolConcurrency {
    /// Preserve the model's emitted order and execute one call at a time.
    #[default]
    Sequential,
    /// Calls may execute concurrently with other parallel-safe calls.
    Parallel,
    /// A self-contained native process (one shell command) that
    /// may overlap the other overlappable calls of the same model response, as
    /// Pi runs them, but only while the effect policy admits host processes
    /// without approval. Unlike [`Parallel`](Self::Parallel) it is never
    /// advertised as an asynchronous tool, and it never overlaps a mutation:
    /// edits and writes stay ordered barriers.
    ParallelProcess,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
#[allow(missing_docs)]
pub enum ToolExposure {
    #[default]
    Direct,
    Codemode,
    Deferred,
    ModelOnly,
    Hidden,
}

#[allow(missing_docs)]
impl ToolExposure {
    pub fn activated_on_registration(self) -> bool {
        matches!(self, Self::Direct | Self::ModelOnly)
    }

    pub fn callable(self, active: bool) -> bool {
        matches!(self, Self::Codemode | Self::Deferred) || self == Self::Direct && active
    }
}

/// Delegation metadata an extension declares on one of its tools.
///
/// A declaration carries no authority: a child inherits the parent's sandbox,
/// effect broker and approval policy, so naming a tool here only lets the host
/// admit that already-published parent tool into a depth-one child's scope.
/// Ordinary host tools carry the default (not delegable, not read-only).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolDelegation {
    /// Whether a depth-one extension child may hold this tool.
    #[serde(default)]
    pub child: bool,
    /// Whether a call has no mutating or external effect, so a child whose
    /// whole scope is read-only keeps the read-only boundary.
    #[serde(default)]
    pub read_only: bool,
}

/// A tool the model can call.
///
/// Core tools (`read`, `edit`, `write`, `bash`) and third-party tools
/// implement the same trait and register through the same
/// [`ExtensionHost::tool`](crate::ExtensionHost::tool) method — nothing is
/// hardcoded into the agent loop.
///
/// Success versus failure is carried by the `Result`, never by inspecting
/// output text: an `Err` becomes an error tool result for the model, an `Ok`
/// a normal one. Either way the run continues; tools cannot terminate a run.
#[async_trait::async_trait]
pub trait Tool: Send + Sync {
    #[allow(missing_docs)]
    fn exposure(&self) -> ToolExposure {
        ToolExposure::Direct
    }

    /// Returns the tool definition used for provider function-calling.
    /// The definition's `name` must be unique across all registered tools.
    fn definition(&self) -> ToolDef;

    /// Whether this registered tool initially belongs to the active loadout.
    /// This controls presentation, never effect authority or tool policy.
    fn default_active(&self) -> bool {
        true
    }

    /// Delegation metadata declared by the extension that owns this tool.
    ///
    /// It never carries authority: a child inherits the parent's sandbox,
    /// effect broker and approval policy, so a declaration only lets the host
    /// admit the parent's already-published tool into a depth-one child's
    /// scope. Ordinary host tools return the default (not delegable).
    fn delegation(&self) -> ToolDelegation {
        ToolDelegation::default()
    }

    /// Negotiated resource-operation metadata from this exact catalog entry.
    /// Ordinary tools return `None` and retain their existing projection rules.
    fn operation(&self) -> Option<crate::extension_operations::OperationSnapshot> {
        None
    }

    /// Optional host-negotiated single-shot composition presentation.
    /// This is not an authority grant; nested effects require fresh admission.
    fn composition_config(&self) -> Option<crate::tool_composition::ToolCompositionConfig> {
        None
    }

    /// Whether this tool receives a request-scoped nested dispatch capability.
    /// This does not change its declaration or authorize any nested effects.
    fn nested_execution(&self) -> bool {
        self.composition_config().is_some()
    }

    /// Whether raw provider arguments need preparation before schema validation.
    fn prepares_arguments(&self) -> bool {
        false
    }

    /// Prepare raw arguments without effect authority. Validation follows this call.
    async fn prepare_arguments(
        &self,
        arguments: serde_json::Value,
        _owner: &str,
        _cancellation: CancellationToken,
    ) -> Result<serde_json::Value, ToolError> {
        Ok(arguments)
    }

    /// Machine-readable schema of the programmatic result, when available.
    /// Without a schema, a nested call resolves to the tool's text output.
    fn output_schema(&self) -> Option<serde_json::Value> {
        None
    }

    /// Whether nested execution is guaranteed not to incur metered model usage.
    /// This is a host-code contract, never extension/model-provided metadata.
    /// Unknown tools cannot run in composition under a hard token/cost ceiling
    /// without authoritative pre-execution usage and pricing bounds.
    fn composition_is_unmetered(&self) -> bool {
        false
    }

    /// Whether to omit this tool from inline composition declarations.
    /// It remains discoverable and callable after host policy filtering.
    fn deferred_composition(&self) -> bool {
        false
    }

    /// Deterministically classifies the authority required by one parsed call.
    /// The default is deliberately unknown and is denied by every broker
    /// policy. Implementations are trusted host code; model-provided metadata
    /// must never select or lower this classification.
    fn effect(
        &self,
        _args: &serde_json::Value,
        _ctx: &ToolContext<'_>,
    ) -> Result<ToolEffect, ToolError> {
        Ok(ToolEffect::Unknown)
    }

    /// Declares whether crash recovery may repeat an unresolved call.
    /// Mutating and extension tools remain unsafe unless they explicitly prove
    /// idempotent behavior.
    fn replay_safety(&self) -> ReplaySafety {
        ReplaySafety::Unsafe
    }

    /// Declares whether independent calls emitted in one model turn may
    /// overlap. This is separate from [`ReplaySafety`]: an idempotent mutation
    /// may be safe to retry after a crash while still depending on call order.
    fn concurrency(&self) -> ToolConcurrency {
        ToolConcurrency::Sequential
    }

    /// One-line description of this tool for the model-visible tool prompt.
    ///
    /// This is the Pi `promptSnippet` contribution: a short phrase used when a
    /// host lists the available tools outside the provider's function schema
    /// (for example a "You can use these tools" section in a system prompt).
    /// `None`, the default, contributes nothing, so a host that has no prompt
    /// section is unaffected. Returning `Some` must never change tool
    /// resolution or authority: it is presentation text only, never
    /// authorization input, and it is not a substitute for
    /// [`Tool::definition`]'s description.
    fn prompt_snippet(&self) -> Option<&str> {
        None
    }

    /// Short behavioral guidelines for this tool, appended after the prompt
    /// snippet when the tool is active.
    ///
    /// This is the Pi `promptGuidelines` contribution. The default is empty,
    /// which contributes nothing. Guidelines are presentation text; a host
    /// must not derive capability, effect classification, or allowlist
    /// decisions from them. Order is meaningful only for readability.
    fn prompt_guidelines(&self) -> &[&str] {
        &[]
    }

    /// Explicit, owned prompt metadata from a negotiated extension catalog.
    ///
    /// Unlike the opt-in legacy built-in section, this contribution accompanies
    /// this tool whenever it is model-visible. An empty snippet may carry only
    /// guidelines. It is presentation, never authority. The default preserves
    /// the existing behavior of native tools and hosts' legacy prompt sections.
    fn prompt_metadata(&self) -> Option<ToolPromptContribution> {
        None
    }

    /// Executes the tool with the model-provided arguments (a JSON object
    /// matching the definition's schema).
    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: &ToolContext<'_>,
    ) -> Result<ToolOutput, ToolError>;
}

/// One tool's model-visible prompt contribution.
///
/// Produced by [`collect_tool_prompt_contributions`] from the registered tools
/// so a host can render a bounded "available tools" section without
/// duplicating the snippet text of every built-in tool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolPromptContribution {
    /// Tool name, matching [`Tool::definition`]'s `name`.
    pub name: String,
    /// The tool's [`Tool::prompt_snippet`].
    pub snippet: String,
    /// The tool's [`Tool::prompt_guidelines`], in declared order.
    pub guidelines: Vec<String>,
}

/// Collects prompt contributions from `tools`, in iteration order.
///
/// Explicit [`Tool::prompt_metadata`] takes precedence. Otherwise tools without
/// a [`Tool::prompt_snippet`] are skipped, so this list cannot enumerate tools: it
/// reflects presentation intent only. Callers pass the same `&dyn Tool` values
/// they registered, so the contribution always matches the code that will run.
pub fn collect_tool_prompt_contributions<'a>(
    tools: impl IntoIterator<Item = &'a dyn Tool>,
) -> Vec<ToolPromptContribution> {
    tools
        .into_iter()
        .filter_map(|tool| {
            if let Some(metadata) = tool.prompt_metadata() {
                return Some(metadata);
            }
            let snippet = tool.prompt_snippet()?;
            Some(ToolPromptContribution {
                name: tool.definition().name,
                snippet: snippet.to_string(),
                guidelines: tool
                    .prompt_guidelines()
                    .iter()
                    .map(|guideline| (*guideline).to_string())
                    .collect(),
            })
        })
        .collect()
}

/// A descriptor containing basic tool metadata.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ToolDescriptor {
    /// The unique name of the tool.
    pub name: String,
    /// The description of what the tool does.
    pub description: String,
}

/// A complete definition of a tool, mapping its descriptor to its schema.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ToolDefinition {
    /// The tool metadata descriptor.
    pub descriptor: ToolDescriptor,
    /// The JSON schema for the tool inputs.
    pub input_schema: serde_json::Value,
}

/// An object-safe tool definition for dynamic dispatch in the registry.
#[async_trait::async_trait]
pub trait ErasedTool: Send + Sync {
    /// Returns a reference to the cached ToolDefinition.
    fn definition(&self) -> &ToolDefinition;

    /// Declares the host-owned authority class for this erased tool.
    fn effect(&self) -> ToolEffect {
        ToolEffect::Unknown
    }

    /// Executes the tool with erased JSON values.
    async fn execute_erased(
        &self,
        args: serde_json::Value,
        context: &ToolContext<'_>,
    ) -> Result<serde_json::Value, ToolError>;
}

/// Generic adapter that wraps an `ErasedTool` and exposes it via the standard `Tool` trait.
pub struct ErasedToolAdapter<E> {
    inner: E,
}

impl<E: ErasedTool> ErasedToolAdapter<E> {
    /// Creates a new adapter wrapping the erased tool.
    pub fn new(inner: E) -> Self {
        Self { inner }
    }
}

#[async_trait::async_trait]
impl<E: ErasedTool> Tool for ErasedToolAdapter<E> {
    fn definition(&self) -> ToolDef {
        let def = self.inner.definition();
        ToolDef {
            async_execution: false,
            constrained_sampling: None,
            name: def.descriptor.name.clone(),
            description: def.descriptor.description.clone(),
            parameters: def.input_schema.clone(),
        }
    }

    fn effect(
        &self,
        _args: &serde_json::Value,
        _ctx: &ToolContext<'_>,
    ) -> Result<ToolEffect, ToolError> {
        Ok(self.inner.effect())
    }

    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: &ToolContext<'_>,
    ) -> Result<ToolOutput, ToolError> {
        let val = self.inner.execute_erased(args, ctx).await?;
        let text = if let serde_json::Value::String(s) = val {
            s
        } else {
            serde_json::to_string_pretty(&val).unwrap_or_default()
        };
        Ok(ToolOutput::new(text))
    }
}

/// Maximum bytes carried in a single [`ToolProgress::Output`] message.
/// Oversized payloads sent through [`ToolProgressSink::output`] are
/// automatically split into chunks at or below this bound, so the bounded
/// channel memory guarantee holds for built-in and extension tools alike.
pub const MAX_PROGRESS_CHUNK_BYTES: usize = 8 * 1024;

/// Capacity of the bounded progress channel, in messages.
/// At `MAX_PROGRESS_CHUNK_BYTES` per message the maximum buffered live
/// progress is ~512 KB.
pub(crate) const PROGRESS_CHANNEL_CAPACITY: usize = 64;
/// Maximum bytes in an ephemeral tool-progress decoration label.
pub const MAX_PROGRESS_DECORATION_LABEL_BYTES: usize = 256;
/// Maximum bytes in an ephemeral tool-progress decoration detail.
pub const MAX_PROGRESS_DECORATION_DETAIL_BYTES: usize = 4 * 1024;

/// A bounded semantic annotation for the currently running tool panel.
///
/// Decorations are intentionally one replaceable slot rather than arbitrary
/// UI payloads. They are never persisted or sent to the model; the immutable
/// final [`ToolOutput`] remains the durable evidence of a tool call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolProgressDecoration {
    label: String,
    detail: Option<String>,
}

impl ToolProgressDecoration {
    /// Builds a bounded, terminal-safe decoration.
    ///
    /// Returns `None` for empty labels, oversized fields, or control
    /// characters. Frontends still sanitize text defensively, but rejecting
    /// these values at the tool boundary prevents progress from becoming an
    /// unbounded or arbitrary rendering surface.
    pub fn new(label: impl Into<String>, detail: Option<String>) -> Option<Self> {
        let label = label.into();
        let detail = detail.filter(|detail| !detail.is_empty());
        let valid = |text: &str, maximum: usize| {
            !text.is_empty() && text.len() <= maximum && !text.chars().any(char::is_control)
        };
        if !valid(&label, MAX_PROGRESS_DECORATION_LABEL_BYTES)
            || detail
                .as_deref()
                .is_some_and(|detail| !valid(detail, MAX_PROGRESS_DECORATION_DETAIL_BYTES))
        {
            return None;
        }
        Some(Self { label, detail })
    }

    /// Short current-state label.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Optional bounded detail shown under the label.
    pub fn detail(&self) -> Option<&str> {
        self.detail.as_deref()
    }

    fn byte_len(&self) -> usize {
        self.label
            .len()
            .saturating_add(self.detail.as_ref().map_or(0, String::len))
    }
}

#[cfg(feature = "agent")]
/// Reply channel for session-entry append operations.
type SessionReplyTx = Arc<
    std::sync::Mutex<Option<tokio::sync::oneshot::Sender<Result<crate::session::EntryId, String>>>>,
>;

/// One ephemeral confirmation requested by a running tool or executable
/// extension. The frontend answers exactly once; dropping the request is an
/// explicit denial.
#[derive(Clone)]
pub struct ToolConfirmation {
    /// Short action-oriented question.
    pub prompt: String,
    /// Optional consequence or scope detail.
    pub detail: Option<String>,
    /// Optional broker diagnostics for an explicit technical-details view.
    /// Ephemeral presentation only; not a serialized tool or extension field.
    pub technical_detail: Option<String>,
    /// Stronger UI treatment for potentially destructive actions.
    pub destructive: bool,
    /// Suggested choice when a frontend can represent a default.
    pub default: bool,
    reply: Arc<std::sync::Mutex<Option<tokio::sync::oneshot::Sender<bool>>>>,
}

/// One ephemeral text request owned by a running tool. Secret answers are
/// never included in progress events, debug output, or session state.
#[derive(Clone)]
pub struct ToolInputRequest {
    /// Short prompt shown by an interactive frontend.
    pub prompt: String,
    /// Whether the frontend must suppress echo and ordinary editor handling.
    pub secret: bool,
    reply: Arc<std::sync::Mutex<Option<tokio::sync::oneshot::Sender<Option<ToolInputResponse>>>>>,
}

impl ToolInputRequest {
    /// Deliver one answer. Repeated answers are ignored.
    pub fn respond(&self, bytes: Vec<u8>) {
        if let Ok(mut reply) = self.reply.lock() {
            if let Some(reply) = reply.take() {
                let _ = reply.send(Some(ToolInputResponse(bytes)));
            }
        }
    }

    /// Cancel the request without sending input to the child.
    pub fn cancel(&self) {
        if let Ok(mut reply) = self.reply.lock() {
            if let Some(reply) = reply.take() {
                let _ = reply.send(None);
            }
        }
    }
}

impl std::fmt::Debug for ToolInputRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ToolInputRequest")
            .field("prompt", &self.prompt)
            .field("secret", &self.secret)
            .finish_non_exhaustive()
    }
}

/// A tool input answer whose backing allocation is erased on drop.
pub struct ToolInputResponse(Vec<u8>);

impl ToolInputResponse {
    /// Borrow the answer bytes without creating an additional secret copy.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for ToolInputResponse {
    fn drop(&mut self) {
        self.0.fill(0);
    }
}

impl ToolConfirmation {
    /// Answer the request. Repeated answers are ignored.
    pub fn respond(&self, confirmed: bool) {
        if let Ok(mut reply) = self.reply.lock() {
            if let Some(reply) = reply.take() {
                let _ = reply.send(confirmed);
            }
        }
    }
}

impl std::fmt::Debug for ToolConfirmation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ToolConfirmation")
            .field("prompt", &self.prompt)
            .field("detail", &self.detail.as_ref().map(|_| "[REDACTED]"))
            .field(
                "technical_detail",
                &self.technical_detail.as_ref().map(|_| "[REDACTED]"),
            )
            .field("destructive", &self.destructive)
            .field("default", &self.default)
            .finish_non_exhaustive()
    }
}

/// Ephemeral progress update emitted by a running tool.
///
/// Never persisted in the session. The final [`ToolOutput`] remains the
/// only model-visible and durable result.
#[derive(Clone)]
pub enum ToolProgress {
    /// A chunk of live stdout or stderr bytes. Not guaranteed to be valid
    /// UTF‑8 — consumers decode with [`String::from_utf8_lossy`].
    Output {
        /// Which output stream produced these bytes.
        stream: OutputStream,
        /// The bytes. Cloning is cheap (reference-counted).
        bytes: Bytes,
    },
    /// A human-readable status message (e.g. `"Running tests… 3/15"`).
    Status(String),
    /// A bounded replaceable annotation for the currently running tool panel.
    /// This is frontend-only and is never persisted or placed in model context.
    Decoration(ToolProgressDecoration),
    /// Verified, bounded partial tool result. Ephemeral only; never persisted or
    /// added to provider context. Media follows the same authority as final output.
    PartialResult(Arc<ToolOutput>),
    /// A typed yes/no request. Frontends that do not handle it deny by
    /// dropping the event; tools never receive implicit approval.
    Confirmation(ToolConfirmation),
    /// A typed input request. Interactive frontends temporarily own input;
    /// headless consumers cancel by dropping the request.
    Input(ToolInputRequest),
    /// Consolidated report of progress discarded because the bounded channel
    /// was full. Emitted at most once per tool execution, immediately before
    /// `ToolFinished`.
    Dropped {
        /// Total bytes of live output dropped during this tool execution.
        bytes: u64,
        /// Number of semantic session-entry events that were dropped.
        events: u64,
    },
    #[cfg(feature = "agent")]
    /// Internal channel event to append a session entry from a tool.
    #[doc(hidden)]
    SessionEvent(Box<crate::session::EntryValue>, SessionReplyTx),
    #[cfg(feature = "agent")]
    /// Host-only synced metadata sidecar; never forwarded to a frontend.
    #[doc(hidden)]
    SessionMetadataEvent(Box<crate::session::EntryMetadata>, SessionReplyTx),
}

impl std::fmt::Debug for ToolProgress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Output { stream, bytes } => f
                .debug_struct("Output")
                .field("stream", stream)
                .field("bytes", bytes)
                .finish(),
            Self::Status(s) => f.debug_tuple("Status").field(s).finish(),
            Self::Decoration(decoration) => f.debug_tuple("Decoration").field(decoration).finish(),
            Self::PartialResult(result) => f.debug_tuple("PartialResult").field(result).finish(),
            Self::Confirmation(request) => f.debug_tuple("Confirmation").field(request).finish(),
            Self::Input(request) => f.debug_tuple("Input").field(request).finish(),
            Self::Dropped { bytes, events } => f
                .debug_struct("Dropped")
                .field("bytes", bytes)
                .field("events", events)
                .finish(),
            #[cfg(feature = "agent")]
            Self::SessionEvent(ev, _) => f.debug_tuple("SessionEvent").field(ev).finish(),
            #[cfg(feature = "agent")]
            Self::SessionMetadataEvent(_, _) => f.write_str("SessionMetadataEvent"),
        }
    }
}

/// Identifies an output stream in [`ToolProgress::Output`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputStream {
    /// Standard output.
    Stdout,
    /// Standard error.
    Stderr,
}

/// Sink through which a tool emits live progress during execution.
///
/// Cheaply cloneable (wraps an `mpsc::Sender` and an `Arc<AtomicU64>`).
/// Output and status sends are infallible and non-blocking: they use
/// [`try_send`] against a bounded channel and are discarded when full or
/// disconnected. Typed confirmation/input methods wait only for the explicit
/// reply; a missing or disconnected consumer resolves them as denied/cancelled.
///
/// Dropped output bytes and semantic session-entry events are counted
/// internally and can be retrieved after tool completion via `take_dropped`.
///
/// [`try_send`]: mpsc::Sender::try_send
#[derive(Clone)]
pub struct ToolProgressSink {
    tx: mpsc::Sender<ToolProgress>,
    dropped_bytes: Arc<AtomicU64>,
    dropped_events: Arc<AtomicU64>,
    invocation: Option<crate::tools::durability::InvocationHandle>,
    composition: Option<Arc<dyn crate::tool_composition::ToolCompositionService>>,
    inference: Option<Arc<dyn crate::tool_inference::ToolInferenceService>>,
    tool_call_id: Option<String>,
    parent_tool_call_id: Option<String>,
    programmatic: bool,
    #[cfg(feature = "agent")]
    session_driver: Option<crate::extension_process::session_leaf::driver::SessionDriverRoute>,
}

impl ToolProgressSink {
    /// Creates a sink that discards all progress. Use in tests or when
    /// no consumer is attached (print mode, headless operation).
    pub fn null() -> Self {
        let (tx, _) = mpsc::channel(1);
        Self {
            tx,
            dropped_bytes: Arc::new(AtomicU64::new(0)),
            dropped_events: Arc::new(AtomicU64::new(0)),
            invocation: None,
            composition: None,
            inference: None,
            tool_call_id: None,
            parent_tool_call_id: None,
            programmatic: false,
            #[cfg(feature = "agent")]
            session_driver: None,
        }
    }

    /// Creates a bounded live-progress channel.
    ///
    /// This is intended for host-owned request adapters, such as executable
    /// extension commands, that need the same bounded ephemeral channel as
    /// model tools without manufacturing a durable tool result.
    pub fn bounded_channel() -> (Self, mpsc::Receiver<ToolProgress>) {
        let (tx, receiver) = mpsc::channel(PROGRESS_CHANNEL_CAPACITY);
        (Self::live(tx), receiver)
    }

    /// Creates a live sink backed by the given bounded sender.
    /// `pub(crate)` — only the agent loop constructs a live sink.
    pub(crate) fn live(tx: mpsc::Sender<ToolProgress>) -> Self {
        Self {
            tx,
            dropped_bytes: Arc::new(AtomicU64::new(0)),
            dropped_events: Arc::new(AtomicU64::new(0)),
            invocation: None,
            composition: None,
            inference: None,
            tool_call_id: None,
            parent_tool_call_id: None,
            programmatic: false,
            #[cfg(feature = "agent")]
            session_driver: None,
        }
    }

    #[cfg(feature = "agent")]
    pub(crate) fn with_tool_call_identity(mut self, id: String, parent: Option<String>) -> Self {
        self.tool_call_id = Some(id);
        self.parent_tool_call_id = parent;
        self
    }

    pub(crate) fn tool_call_identity(&self) -> (Option<&str>, Option<&str>) {
        (
            self.tool_call_id.as_deref(),
            self.parent_tool_call_id.as_deref(),
        )
    }

    #[cfg(feature = "agent")]
    pub(crate) fn with_invocation(
        mut self,
        invocation: crate::tools::durability::InvocationHandle,
    ) -> Self {
        self.invocation = Some(invocation);
        self
    }

    #[cfg(feature = "agent")]
    pub(crate) fn with_composition(
        mut self,
        service: Arc<dyn crate::tool_composition::ToolCompositionService>,
    ) -> Self {
        self.composition = Some(service);
        self
    }

    pub(crate) fn composition_service(
        &self,
    ) -> Option<Arc<dyn crate::tool_composition::ToolCompositionService>> {
        self.composition.clone()
    }

    #[cfg(feature = "agent")]
    pub(crate) fn with_inference(
        mut self,
        service: Arc<dyn crate::tool_inference::ToolInferenceService>,
    ) -> Self {
        self.inference = Some(service);
        self
    }

    pub(crate) fn inference_service(
        &self,
    ) -> Option<Arc<dyn crate::tool_inference::ToolInferenceService>> {
        self.inference.clone()
    }

    #[cfg(feature = "agent")]
    pub(crate) fn with_session_driver(
        mut self,
        route: crate::extension_process::session_leaf::driver::SessionDriverRoute,
    ) -> Self {
        self.session_driver = Some(route);
        self
    }

    #[cfg(feature = "agent")]
    pub(crate) fn session_driver(
        &self,
    ) -> Option<crate::extension_process::session_leaf::driver::SessionDriverRoute> {
        self.session_driver.clone()
    }

    #[cfg(feature = "agent")]
    pub(crate) fn for_nested_call(&self) -> Self {
        let mut sink = self.clone();
        // Nested calls must not inherit replay memos or recursive authority.
        sink.invocation = None;
        sink.composition = None;
        sink.inference = None;
        sink.programmatic = true;
        sink
    }

    /// Whether this is a host-dispatched programmatic call, not a model result.
    pub fn is_programmatic(&self) -> bool {
        self.programmatic
    }

    #[cfg(feature = "agent")]
    pub(crate) async fn forward_semantic(&self, progress: ToolProgress) {
        let _ = self.tx.send(progress).await;
    }

    #[cfg(feature = "agent")]
    pub(crate) async fn append_metadata(
        &self,
        metadata: crate::session::EntryMetadata,
    ) -> Result<crate::session::EntryId, ToolError> {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        // Unlike lossy progress, journaling waits for a synced acknowledgement.
        self.tx
            .send(ToolProgress::SessionMetadataEvent(
                Box::new(metadata),
                Arc::new(Mutex::new(Some(reply_tx))),
            ))
            .await
            .map_err(|_| ToolError::new("composition session channel is closed"))?;
        reply_rx
            .await
            .map_err(|_| ToolError::new("composition session acknowledgement is unavailable"))?
            .map_err(ToolError::new)
    }

    /// Emit a stdout or stderr chunk. Non‑blocking; drops silently when
    /// the channel is full. Oversized payloads are split into bounded
    /// chunks at [`MAX_PROGRESS_CHUNK_BYTES`].
    pub fn output(&self, stream: OutputStream, bytes: impl Into<Bytes>) {
        let bytes: Bytes = bytes.into();
        if bytes.len() <= MAX_PROGRESS_CHUNK_BYTES {
            self.send_one(ToolProgress::Output { stream, bytes });
        } else {
            for chunk in bytes.chunks(MAX_PROGRESS_CHUNK_BYTES) {
                self.send_one(ToolProgress::Output {
                    stream,
                    bytes: Bytes::copy_from_slice(chunk),
                });
            }
        }
    }

    /// Emit a human-readable status message. Non‑blocking.
    /// Oversized messages are split into bounded chunks at
    /// [`MAX_PROGRESS_CHUNK_BYTES`], respecting UTF‑8 character
    /// boundaries so every chunk is valid Unicode.
    pub fn status(&self, message: impl Into<String>) {
        let msg: String = message.into();
        if msg.len() <= MAX_PROGRESS_CHUNK_BYTES {
            self.send_one(ToolProgress::Status(msg));
        } else {
            let mut remaining: &str = &msg;
            while !remaining.is_empty() {
                // Walk forwards from the byte-boundary candidate to the
                // nearest char boundary so splits never break a multibyte
                // sequence.
                let mut end = remaining.len().min(MAX_PROGRESS_CHUNK_BYTES);
                while end < remaining.len() && !remaining.is_char_boundary(end) {
                    end += 1;
                }
                let (chunk, rest) = remaining.split_at(end);
                let s = chunk.to_string();
                let len = s.len() as u64;
                match self.tx.try_send(ToolProgress::Status(s)) {
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        self.dropped_bytes.fetch_add(len, Ordering::Relaxed);
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => {}
                    Ok(()) => {}
                }
                remaining = rest;
            }
        }
    }

    /// Replace the current ephemeral tool-panel annotation.
    ///
    /// Returns `false` when the supplied fields violate the bounded decoration
    /// contract. Channel saturation remains non-blocking and is reported with
    /// the ordinary dropped-progress accounting.
    pub fn decoration(&self, label: impl Into<String>, detail: Option<String>) -> bool {
        let Some(decoration) = ToolProgressDecoration::new(label, detail) else {
            return false;
        };
        self.send_one(ToolProgress::Decoration(decoration));
        true
    }

    /// Request explicit user confirmation and wait for the frontend answer.
    /// A missing, lagged, or non-interactive consumer deterministically denies.
    pub async fn confirmation(
        &self,
        prompt: String,
        detail: Option<String>,
        destructive: bool,
        default: bool,
    ) -> bool {
        self.confirmation_with_technical_detail(prompt, detail, None, destructive, default)
            .await
    }

    /// Broker-owned separation of human scope from technical diagnostics. Refuse
    /// oversized requests rather than clipping any approval evidence silently.
    pub(crate) async fn confirmation_with_technical_detail(
        &self,
        prompt: String,
        detail: Option<String>,
        technical_detail: Option<String>,
        destructive: bool,
        default: bool,
    ) -> bool {
        let bytes = prompt
            .len()
            .saturating_add(detail.as_ref().map_or(0, String::len))
            .saturating_add(technical_detail.as_ref().map_or(0, String::len));
        if bytes > MAX_PROGRESS_CHUNK_BYTES {
            return false;
        }
        let (reply, answer) = tokio::sync::oneshot::channel();
        self.send_one(ToolProgress::Confirmation(ToolConfirmation {
            prompt,
            detail,
            technical_detail,
            destructive,
            default,
            reply: Arc::new(std::sync::Mutex::new(Some(reply))),
        }));
        answer.await.unwrap_or(false)
    }

    /// Request ephemeral input from an interactive frontend. Secret responses
    /// are carried only through the reply channel and wiped after use.
    pub async fn input(&self, prompt: String, secret: bool) -> Option<ToolInputResponse> {
        let (reply, answer) = tokio::sync::oneshot::channel();
        self.send_one(ToolProgress::Input(ToolInputRequest {
            prompt,
            secret,
            reply: Arc::new(std::sync::Mutex::new(Some(reply))),
        }));
        answer.await.ok().flatten()
    }

    #[cfg(feature = "agent")]
    /// Returns dropped output bytes and session-entry events since the last
    /// call, resetting both counters. `pub(crate)` — only the agent loop calls
    /// this.
    pub(crate) fn take_dropped(&self) -> (u64, u64) {
        (
            self.dropped_bytes.swap(0, Ordering::Relaxed),
            self.dropped_events.swap(0, Ordering::Relaxed),
        )
    }

    pub(crate) fn send_one(&self, msg: ToolProgress) {
        let (bytes, events) = match &msg {
            ToolProgress::Output { bytes, .. } => (bytes.len() as u64, 0),
            ToolProgress::Status(s) => (s.len() as u64, 0),
            ToolProgress::Decoration(decoration) => (decoration.byte_len() as u64, 0),
            ToolProgress::PartialResult(_) => (0, 1),
            ToolProgress::Confirmation(_) => (0, 1),
            ToolProgress::Input(_) => (0, 1),
            ToolProgress::Dropped { .. } => (0, 0),
            #[cfg(feature = "agent")]
            ToolProgress::SessionEvent { .. } | ToolProgress::SessionMetadataEvent { .. } => (0, 1),
        };
        match self.tx.try_send(msg) {
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.dropped_bytes.fetch_add(bytes, Ordering::Relaxed);
                self.dropped_events.fetch_add(events, Ordering::Relaxed);
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                // No consumer (null sink, aborted run). Silently discard.
            }
            Ok(()) => {}
        }
    }
}

/// Cooperative cancellation state shared with bounded blocking tool work.
#[derive(Clone, Default)]
pub struct CancellationToken(Arc<CancellationState>);

#[derive(Default)]
struct CancellationState {
    cancelled: AtomicBool,
    notify: tokio::sync::Notify,
}

impl CancellationToken {
    /// Signal cooperative cancellation to all holders of this token.
    pub fn cancel(&self) {
        if !self.0.cancelled.swap(true, Ordering::AcqRel) {
            self.0.notify.notify_waiters();
        }
    }

    /// Whether the owning run has been aborted.
    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::Acquire)
    }

    /// Wait until the owning run is aborted.
    pub async fn cancelled(&self) {
        if self.is_cancelled() {
            return;
        }
        let notified = self.0.notify.notified();
        tokio::pin!(notified);
        // Register before the second atomic check so cancellation cannot fall
        // between the check and waiter registration.
        notified.as_mut().enable();
        if self.is_cancelled() {
            return;
        }
        notified.await;
    }
}

/// Ambient state passed to every tool execution.
pub struct ToolContext<'a> {
    /// Canonicalized workspace root.
    pub workspace: &'a Path,
    /// The sandbox configuration (capability gates and limits).
    pub sandbox: &'a SandboxConfig,
    /// Unique owner for process-local resources created by this Agent. Core
    /// tools use this to isolate persistent PTYs even when multiple agents
    /// share the same workspace.
    pub execution_scope: &'a str,
    /// Durable session-derived owner for extension resources. Unlike
    /// `execution_scope`, this survives Agent rebuilds and process reloads.
    pub resource_owner: &'a str,
    #[cfg(feature = "agent")]
    /// Active skills resolved from the session immediately before this tool
    /// call. Tools may use it to authorize skill-scoped operations.
    pub active_skills: &'a [crate::session::SkillActivatedSnapshot],
    /// Exact tool names registered for this Agent after product allowlists,
    /// capability gates, and extension discovery have all been applied.
    /// Tools that activate higher-level capabilities use this rather than a
    /// static product list so their requirements match executable reality.
    pub registered_tools: &'a [String],
    /// Live progress sink. Owned (cheaply cloneable). Tools that produce
    /// streaming output call [`ToolProgressSink::output`] or
    /// [`ToolProgressSink::status`] during execution. Ignored by tools
    /// that execute quickly or have no streaming output.
    pub progress: ToolProgressSink,
    /// Cooperative cancellation observed by bounded blocking filesystem work.
    pub cancellation: CancellationToken,
}

impl ToolContext<'_> {
    /// Session-backed, invocation-scoped replay memos and partial output.
    /// Absent outside agent-dispatched calls (for example standalone tool tests).
    /// Successful writes are synced before returning; partial output is never
    /// evidence that an effect completed.
    pub fn invocation(&self) -> Option<&crate::tools::durability::InvocationHandle> {
        self.progress.invocation.as_ref()
    }

    /// Resolves an existing local path. Relative paths use the workspace as
    /// their base; hosts that enable trusted-local access may also use absolute
    /// paths, `~/…`, parent components, and external symlinks.
    pub fn resolve_existing(&self, path: &str) -> Result<PathBuf, ToolError> {
        sandbox::resolve_existing(self.workspace, path, self.sandbox.allow_external_paths)
            .map_err(path_resolution_tool_error)
    }

    /// Resolves a local path for creation. Relative paths use the workspace as
    /// their base; external path access follows the host's sandbox policy.
    pub fn resolve_create(&self, path: &str) -> Result<PathBuf, ToolError> {
        sandbox::resolve_create(self.workspace, path, self.sandbox.allow_external_paths)
            .map_err(path_resolution_tool_error)
    }

    /// Returns a stable display spelling without changing the path used for
    /// execution. Workspace paths become relative; external paths retain their
    /// original spelling.
    pub fn display_path(&self, path: &str) -> String {
        sandbox::display_path(self.workspace, path, self.sandbox.allow_external_paths)
    }

    #[cfg(feature = "agent")]
    /// Appends a custom entry value to the active session.
    /// Returns the resulting EntryId.
    pub async fn append_session_entry(
        &self,
        value: crate::session::EntryValue,
    ) -> Result<crate::session::EntryId, ToolError> {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let event = ToolProgress::SessionEvent(
            Box::new(value),
            Arc::new(std::sync::Mutex::new(Some(reply_tx))),
        );
        self.progress.send_one(event);
        reply_rx
            .await
            .map_err(|_| ToolError::new("Session channel closed without response"))?
            .map_err(ToolError::new)
    }
}

fn path_resolution_tool_error(error: sandbox::SandboxPathError) -> ToolError {
    if error.is_workspace_confinement() {
        ToolError::policy_denied(
            ToolPolicyDenialCode::WorkspaceConfinement,
            error.to_string(),
        )
    } else {
        ToolError::new(error.to_string())
    }
}

/// Media kind attached to a successful tool output.
///
/// This small metadata enum is safe to pass to presentation layers without
/// copying or exposing the underlying binary payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolOutputMediaKind {
    /// An image that the model can inspect with vision.
    Image,
    /// Audio that the model can hear or transcribe.
    Audio,
    /// A PDF document.
    Document,
    /// Recorded video (native or sampled images).
    Video,
}

impl ToolOutputMediaKind {
    fn from_media(media: &Media) -> Self {
        match media {
            Media::Image(_) => Self::Image,
            Media::Audio(_) => Self::Audio,
            Media::Document(_) => Self::Document,
            Media::Video(_) => Self::Video,
        }
    }
}

/// One ordered model-visible part of a successful tool output.
///
/// Text remains the compact fallback for every provider. Image and audio
/// parts reuse octet's canonical media types so built-in and executable tools
/// cross the same persistence and provider-lowering boundary.
#[derive(Clone, serde::Serialize)]
pub enum ToolOutputContentPart {
    /// Plain model-visible text.
    Text(String),
    /// An image or audio payload already vetted by the host.
    Media(Media),
}

impl std::fmt::Debug for ToolOutputContentPart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Text(text) => f.debug_tuple("Text").field(text).finish(),
            // Canonical Media's Debug includes bytes and source URLs.
            Self::Media(media) => f
                .debug_tuple("Media")
                .field(&ToolOutputMediaKind::from_media(media))
                .finish(),
        }
    }
}

/// Maximum serialized bytes retained as structured tool output.
pub const MAX_TOOL_STRUCTURED_CONTENT_BYTES: usize = 256 * 1024;
/// Maximum serialized bytes retained as non-model-visible tool metadata.
pub const MAX_TOOL_METADATA_BYTES: usize = 64 * 1024;
const MAX_TOOL_DETAIL_DEPTH: usize = 32;
const MAX_TOOL_DETAIL_NODES: usize = 16 * 1024;
const MAX_TOOL_METADATA_KEY_BYTES: usize = 256;

/// Validated, durable data retained beside a canonical tool result.
///
/// Neither field is implicitly sent to a model. Product surfaces may inspect
/// these values after reopening a session without reparsing compact text.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ToolOutputDetails {
    /// Optional machine-readable result produced by the tool.
    #[serde(
        default,
        deserialize_with = "deserialize_present_json",
        skip_serializing_if = "Option::is_none"
    )]
    structured_content: Option<serde_json::Value>,
    /// Optional inert host-vetted presentation/provenance metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    metadata: Option<serde_json::Value>,
}

impl ToolOutputDetails {
    /// Validates and constructs durable tool-output details.
    pub fn try_new(
        structured_content: Option<serde_json::Value>,
        metadata: Option<serde_json::Value>,
    ) -> Result<Self, ToolOutputValidationError> {
        let metadata = normalize_optional_json(metadata);
        if let Some(value) = structured_content.as_ref() {
            validate_tool_detail(
                "structured_content",
                value,
                MAX_TOOL_STRUCTURED_CONTENT_BYTES,
                false,
            )?;
        }
        if let Some(value) = metadata.as_ref() {
            validate_tool_detail("metadata", value, MAX_TOOL_METADATA_BYTES, true)?;
        }
        Ok(Self {
            structured_content,
            metadata,
        })
    }

    /// Returns the retained machine-readable result.
    pub fn structured_content(&self) -> Option<&serde_json::Value> {
        self.structured_content.as_ref()
    }

    /// Returns the retained non-model-visible metadata object.
    pub fn metadata(&self) -> Option<&serde_json::Value> {
        self.metadata.as_ref()
    }

    /// Returns whether neither optional detail is present.
    pub fn is_empty(&self) -> bool {
        self.structured_content.is_none() && self.metadata.is_none()
    }

    #[cfg(feature = "agent")]
    pub(crate) fn into_validated(self) -> Result<Self, ToolOutputValidationError> {
        Self::try_new(self.structured_content, self.metadata)
    }
}

fn deserialize_present_json<'de, D>(deserializer: D) -> Result<Option<serde_json::Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    <serde_json::Value as serde::Deserialize>::deserialize(deserializer).map(Some)
}

/// Rejection raised while admitting structured content or metadata.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ToolOutputValidationError {
    /// The serialized JSON value crossed its field-specific hard limit.
    #[error("{field} exceeds {limit} serialized bytes (got {actual})")]
    TooLarge {
        /// Field being validated.
        field: &'static str,
        /// Actual serialized byte count.
        actual: usize,
        /// Maximum serialized byte count.
        limit: usize,
    },
    /// The JSON tree is too deeply nested for safe downstream inspection.
    #[error("{field} exceeds the maximum JSON depth of {limit}")]
    TooDeep {
        /// Field being validated.
        field: &'static str,
        /// Maximum accepted nesting depth.
        limit: usize,
    },
    /// The JSON tree has too many aggregate values.
    #[error("{field} exceeds the maximum JSON node count of {limit}")]
    TooManyNodes {
        /// Field being validated.
        field: &'static str,
        /// Maximum accepted aggregate value count.
        limit: usize,
    },
    /// Metadata must be an object so consumers never have to guess its shape.
    #[error("metadata must be a JSON object")]
    MetadataNotObject,
    /// One metadata key is unsuitable for durable host-side inspection.
    #[error("metadata contains an invalid key")]
    InvalidMetadataKey,
}

fn normalize_optional_json(value: Option<serde_json::Value>) -> Option<serde_json::Value> {
    value.filter(|value| !value.is_null())
}

pub(crate) fn validate_tool_detail(
    field: &'static str,
    value: &serde_json::Value,
    byte_limit: usize,
    require_object: bool,
) -> Result<(), ToolOutputValidationError> {
    if require_object && !value.is_object() {
        return Err(ToolOutputValidationError::MetadataNotObject);
    }
    let mut nodes = 0usize;
    let mut pending = vec![(value, 1usize)];
    while let Some((current, depth)) = pending.pop() {
        nodes = nodes.saturating_add(1);
        if nodes > MAX_TOOL_DETAIL_NODES {
            return Err(ToolOutputValidationError::TooManyNodes {
                field,
                limit: MAX_TOOL_DETAIL_NODES,
            });
        }
        if depth > MAX_TOOL_DETAIL_DEPTH {
            return Err(ToolOutputValidationError::TooDeep {
                field,
                limit: MAX_TOOL_DETAIL_DEPTH,
            });
        }
        match current {
            serde_json::Value::Array(values) => {
                pending.extend(values.iter().map(|value| (value, depth + 1)));
            }
            serde_json::Value::Object(values) => {
                for (key, value) in values {
                    if require_object
                        && (key.is_empty()
                            || key.len() > MAX_TOOL_METADATA_KEY_BYTES
                            || key.chars().any(char::is_control))
                    {
                        return Err(ToolOutputValidationError::InvalidMetadataKey);
                    }
                    pending.push((value, depth + 1));
                }
            }
            serde_json::Value::Null
            | serde_json::Value::Bool(_)
            | serde_json::Value::Number(_)
            | serde_json::Value::String(_) => {}
        }
    }
    let mut counter = JsonByteCounter::default();
    serde_json::to_writer(&mut counter, value).expect("serde_json::Value must serialize");
    let actual = counter.bytes;
    if actual > byte_limit {
        return Err(ToolOutputValidationError::TooLarge {
            field,
            actual,
            limit: byte_limit,
        });
    }
    Ok(())
}

#[derive(Default)]
struct JsonByteCounter {
    bytes: usize,
}

impl std::io::Write for JsonByteCounter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.bytes = self.bytes.saturating_add(buffer.len());
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(feature = "agent")]
type ToolOutputResolution = Box<dyn FnOnce() + Send + 'static>;

#[cfg(feature = "agent")]
struct ToolOutputCommitState {
    hooks: Option<(ToolOutputResolution, ToolOutputResolution)>,
}

#[cfg(feature = "agent")]
struct ToolOutputCommitInner {
    state: Mutex<ToolOutputCommitState>,
}

#[cfg(feature = "agent")]
impl Drop for ToolOutputCommitInner {
    fn drop(&mut self) {
        let state = self
            .state
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((_, rollback)) = state.hooks.take() {
            rollback();
        }
    }
}

#[cfg(feature = "agent")]
#[derive(Clone)]
struct ToolOutputCommit {
    inner: Arc<ToolOutputCommitInner>,
}

#[cfg(feature = "agent")]
impl std::fmt::Debug for ToolOutputCommit {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let pending = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .hooks
            .is_some();
        formatter
            .debug_struct("ToolOutputCommit")
            .field("pending", &pending)
            .finish()
    }
}

#[cfg(feature = "agent")]
impl ToolOutputCommit {
    fn new(
        commit: impl FnOnce() + Send + 'static,
        rollback: impl FnOnce() + Send + 'static,
    ) -> Self {
        Self {
            inner: Arc::new(ToolOutputCommitInner {
                state: Mutex::new(ToolOutputCommitState {
                    hooks: Some((Box::new(commit), Box::new(rollback))),
                }),
            }),
        }
    }

    fn resolve(&self, delivered: bool) {
        let action = {
            let mut state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state
                .hooks
                .take()
                .map(|(commit, rollback)| if delivered { commit } else { rollback })
        };
        if let Some(action) = action {
            action();
        }
    }
}

/// Default minimum interval between adaptive preview publications.
///
/// Matches Pi's harness-global publisher policy (`minEmitInterval = 100 ms`).
pub const DEFAULT_PREVIEW_MIN_EMIT_INTERVAL: std::time::Duration =
    std::time::Duration::from_millis(100);

/// Default sustained encode budget for adaptive preview publication, in bytes
/// per second. Matches Pi's harness-global `targetBytesPerSecond = 100 KB/s`.
pub const DEFAULT_PREVIEW_TARGET_BYTES_PER_SECOND: u64 = 100 * 1000;

/// The publication decision for one recorded preview update.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreviewPublication {
    /// Publish the latest state now: this is the first update after idle, or a
    /// write that arrived after the previous deadline had already passed.
    Immediate,
    /// Hold the update behind the single trailing timer that fires after this
    /// delay. Later writes before that deadline collapse into the latest state.
    Scheduled(std::time::Duration),
}

/// Bounded adaptive coalescer for *replaceable* preview snapshots.
///
/// A fixed interval alone bounds event rate but not bytes, and a byte budget
/// alone permits unbounded event counts; Pi therefore paces both. This type
/// implements the landed adaptive algorithm
/// `nextDelay = max(minEmitInterval, encodedBytes * 1000 / targetBytesPerSecond)`
/// with the three behavioral guarantees that matter:
///
/// 1. the first dirty state after idle publishes immediately;
/// 2. writes before the next deadline collapse into the latest state and never
///    queue, so retained progress state stays bounded by one snapshot;
/// 3. at most one trailing timer exists, and completion, error, or a durable
///    checkpoint forces one publication that cancels it.
///
/// Only replaceable state may be coalesced. Append-only byte streams (live
/// `stdout`/`stderr` chunks) must still be forwarded verbatim, because dropping
/// or merging them would break the `complete_<stream>=true` contract.
#[derive(Debug, Clone)]
pub struct AdaptivePreviewCoalescer {
    min_emit_interval: std::time::Duration,
    target_bytes_per_second: u64,
    deadline: Option<std::time::Instant>,
    pending: Option<usize>,
}

impl Default for AdaptivePreviewCoalescer {
    fn default() -> Self {
        Self::new()
    }
}

impl AdaptivePreviewCoalescer {
    /// Creates a coalescer with Pi's harness-global policy.
    pub fn new() -> Self {
        Self::with_policy(
            DEFAULT_PREVIEW_MIN_EMIT_INTERVAL,
            DEFAULT_PREVIEW_TARGET_BYTES_PER_SECOND,
        )
    }

    /// Creates a coalescer with an explicit policy. A zero
    /// `target_bytes_per_second` removes the rate term, leaving the minimum
    /// interval as the only floor.
    pub fn with_policy(
        min_emit_interval: std::time::Duration,
        target_bytes_per_second: u64,
    ) -> Self {
        Self {
            min_emit_interval,
            target_bytes_per_second,
            deadline: None,
            pending: None,
        }
    }

    /// Delay owed for publishing a snapshot of `encoded_bytes` at this instant.
    ///
    /// Always at least the minimum interval, so sustained publication can never
    /// exceed the interval floor in event count, and always at least
    /// `encoded_bytes / target_bytes_per_second` in wall-clock time, so
    /// sustained encoded throughput converges to the target.
    pub fn delay_for(&self, encoded_bytes: usize) -> std::time::Duration {
        let by_rate = (encoded_bytes as u64)
            .saturating_mul(1000)
            .checked_div(self.target_bytes_per_second)
            .unwrap_or(0);
        std::time::Duration::from_millis(by_rate).max(self.min_emit_interval)
    }

    /// Records the latest complete snapshot size and decides what to do now.
    ///
    /// Passing the size of the *latest bounded state* rather than an increment
    /// is what makes collapse lossless for a replaceable snapshot.
    pub fn record(&mut self, encoded_bytes: usize, now: std::time::Instant) -> PreviewPublication {
        match self.deadline {
            Some(deadline) if now < deadline => {
                self.pending = Some(encoded_bytes);
                PreviewPublication::Scheduled(deadline - now)
            }
            _ => {
                self.publish(now, encoded_bytes);
                PreviewPublication::Immediate
            }
        }
    }

    /// Time remaining until the single trailing timer fires, or `None` when no
    /// update is held. `Some(ZERO)` means the deadline has already passed and
    /// [`Self::take_due`] will publish.
    pub fn deadline_in(&self, now: std::time::Instant) -> Option<std::time::Duration> {
        self.deadline
            .map(|deadline| deadline.saturating_duration_since(now))
    }

    /// The size of the held snapshot, if any update is waiting.
    pub fn pending_bytes(&self) -> Option<usize> {
        self.pending
    }

    /// Publishes held state once its deadline has passed, returning the
    /// published snapshot size. Collapsed writes are lost only as intermediate
    /// snapshots: the latest state is what is published.
    pub fn take_due(&mut self, now: std::time::Instant) -> Option<usize> {
        let pending = self.pending?;
        if self.deadline.is_some_and(|deadline| now < deadline) {
            return None;
        }
        self.publish(now, pending);
        Some(pending)
    }

    /// Forces one bounded publication and cancels the trailing timer.
    ///
    /// Used at correctness boundaries — command completion, error or abort, a
    /// memo or output checkpoint — where the consumer must see terminal state
    /// even if the pacing deadline has not arrived. A later [`Self::take_due`]
    /// cannot fire for the settled invocation because the timer was cancelled.
    pub fn force(&mut self, now: std::time::Instant, encoded_bytes: usize) {
        self.publish(now, encoded_bytes);
    }

    fn publish(&mut self, now: std::time::Instant, encoded_bytes: usize) {
        self.pending = None;
        self.deadline = Some(now + self.delay_for(encoded_bytes));
    }
}

/// Host-owned sink for durable partial-output checkpoints of a running tool.
///
/// Pi's `tool-durability.md` gives a tool an opt-in `checkpoint: true` request on
/// its update callback: every update stays a live publication, and the request
/// additionally asks the harness to durably *replace* this invocation's bounded
/// progress snapshot at `pendingToolOutput(operationId, invocationId)`. octet
/// delivers the same request through an explicit handle, because a tool cannot
/// reach the session log through [`ToolContext`].
///
/// Contract:
///
/// * the tool owns snapshot bounding, checkpoint cadence, and duplicate
///   suppression; it hands the sink a bounded *complete* snapshot, never a
///   growing value and never an append-only chunk;
/// * `Ok(())` means the replacement was accepted, not that it is already durable
///   — the sink owns enqueueing and promise tracking;
/// * `Err(..)` is a storage fault. It never means the command failed, never
///   proves the effect settled, and never becomes the tool's result;
/// * a checkpoint is auxiliary observation data. Recovery may preserve it, but
///   may never infer success or failure from it, and it is deleted when the
///   invocation's outcome becomes known.
///
/// An implementation is provided by
/// [`InvocationHandle`](crate::tools::durability::InvocationHandle), and tests or
/// hosts may implement it directly.
pub trait PartialOutputCheckpointSink: Send + Sync {
    /// Replaces this invocation's durable partial-output snapshot.
    fn checkpoint_partial_output(&self, snapshot: &str) -> Result<(), ToolError>;
}

/// Canonical tool output: compact text plus optional structured media and a
/// semantic error marker. Transport-level failures still use [`ToolError`]; a
/// completed tool may return a rich error envelope without losing its media or
/// durable details.
#[derive(Clone)]
pub struct ToolOutput {
    /// Compact, line-oriented text optimized for LLM consumption.
    pub text: String,
    media: Vec<Media>,
    media_kinds: Vec<ToolOutputMediaKind>,
    content_parts: Vec<ToolOutputContentPart>,
    details: ToolOutputDetails,
    programmatic_content: Option<serde_json::Value>,
    is_error: bool,
    #[cfg(feature = "agent")]
    delivery_commit: Option<ToolOutputCommit>,
    presentation_images_omitted: bool,
    terminate: bool,
    usage: Option<Usage>,
}

/// Decides whether a completed tool batch may end the run.
///
/// Pi's rule is unanimity: a batch finishes with `may_finish` only when *every*
/// finalized result in it requested termination. One tool asking to stop must
/// not discard the results of its siblings, and an empty batch never
/// terminates, so callers pass the finalized results of exactly one assistant
/// batch in assistant source order.
pub fn batch_requests_termination(finalized: impl IntoIterator<Item = bool>) -> bool {
    let mut any = false;
    for terminate in finalized {
        any = true;
        if !terminate {
            return false;
        }
    }
    any
}

impl std::fmt::Debug for ToolOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolOutput")
            .field("text", &self.text)
            .field("media_kinds", &self.media_kinds)
            .field("content_parts", &self.content_parts)
            .field("details", &self.details)
            .field("is_error", &self.is_error)
            .field(
                "presentation_images_omitted",
                &self.presentation_images_omitted,
            )
            .field("usage", &self.usage)
            .finish_non_exhaustive()
    }
}

impl ToolOutput {
    /// Creates a tool output from text.
    pub fn new(text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            content_parts: vec![ToolOutputContentPart::Text(text.clone())],
            text,
            media: Vec::new(),
            media_kinds: Vec::new(),
            details: ToolOutputDetails::default(),
            programmatic_content: None,
            is_error: false,
            #[cfg(feature = "agent")]
            delivery_commit: None,
            presentation_images_omitted: false,
            terminate: false,
            usage: None,
        }
    }

    /// Creates an output from ordered text and media parts.
    ///
    /// Multiple text parts are joined with newlines for the backward-
    /// compatible compact [`ToolOutput::text`] representation while their
    /// original boundaries remain available through [`ToolOutput::content_parts`].
    pub fn from_content_parts(
        content_parts: impl IntoIterator<Item = ToolOutputContentPart>,
    ) -> Self {
        let content_parts = content_parts.into_iter().collect::<Vec<_>>();
        let text = content_parts
            .iter()
            .filter_map(|part| match part {
                ToolOutputContentPart::Text(text) => Some(text.as_str()),
                ToolOutputContentPart::Media(_) => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        let media = content_parts
            .iter()
            .filter_map(|part| match part {
                ToolOutputContentPart::Text(_) => None,
                ToolOutputContentPart::Media(media) => Some(media.clone()),
            })
            .collect::<Vec<_>>();
        let media_kinds = media.iter().map(ToolOutputMediaKind::from_media).collect();
        Self {
            text,
            media,
            media_kinds,
            content_parts,
            details: ToolOutputDetails::default(),
            programmatic_content: None,
            is_error: false,
            #[cfg(feature = "agent")]
            delivery_commit: None,
            presentation_images_omitted: false,
            terminate: false,
            usage: None,
        }
    }

    /// Replaces the model-visible content, as a `tool_result` hook does. The
    /// transient programmatic projection of the old content is dropped; error
    /// state, details, usage and termination are kept.
    pub fn with_content_parts(
        self,
        content_parts: impl IntoIterator<Item = ToolOutputContentPart>,
    ) -> Self {
        let replaced = Self::from_content_parts(content_parts);
        Self {
            text: replaced.text,
            media: replaced.media,
            media_kinds: replaced.media_kinds,
            content_parts: replaced.content_parts,
            programmatic_content: None,
            presentation_images_omitted: false,
            ..self
        }
    }

    /// Attaches provider-reported usage produced by this tool execution.
    ///
    /// Pi's `ToolResultMessage.usage` is explicitly *not* part of main LLM
    /// context accounting: the agent adds it to the run's billed turn totals and
    /// never to the assistant turn's context estimate. A tool that calls a
    /// provider on the host's behalf (search, retrieval, sandbox inference)
    /// reports the exact counters here; unpriced or absent usage stays absent
    /// rather than becoming a fabricated zero.
    pub fn with_usage(mut self, usage: Usage) -> Self {
        self.usage = Some(usage);
        self
    }

    /// Provider-reported usage produced by this tool execution, if any.
    pub fn usage(&self) -> Option<&Usage> {
        self.usage.as_ref()
    }

    /// Marks whether this completed output represents a semantic tool error.
    /// Rich content and durable details remain available when this is true.
    pub fn with_is_error(mut self, is_error: bool) -> Self {
        self.is_error = is_error;
        self
    }

    /// Returns whether the completed output represents a semantic tool error.
    pub fn is_error(&self) -> bool {
        self.is_error
    }

    /// Attaches one structured image or audio payload to this output.
    ///
    /// Agent hosts persist supported media as canonical tool-result parts (or
    /// as an adjacent user-media part when the target protocol cannot carry
    /// media inside a tool result).
    pub fn with_media(mut self, media: Media) -> Self {
        self.media_kinds
            .push(ToolOutputMediaKind::from_media(&media));
        self.media.push(media.clone());
        self.content_parts.push(ToolOutputContentPart::Media(media));
        self
    }

    /// Attaches a bounded transient programmatic projection. It is not part
    /// of model-visible text, durable details, progress or Debug output.
    pub fn try_with_programmatic_content(
        mut self,
        value: serde_json::Value,
    ) -> Result<Self, ToolOutputValidationError> {
        validate_tool_detail("programmatic_content", &value, 8 * 1024 * 1024, false)?;
        self.programmatic_content = Some(value);
        Ok(self)
    }

    /// Returns the transient programmatic projection, if produced by this tool.
    pub fn programmatic_content(&self) -> Option<&serde_json::Value> {
        self.programmatic_content.as_ref()
    }

    /// Validates and attaches optional structured content and metadata.
    pub fn try_with_details(
        mut self,
        structured_content: Option<serde_json::Value>,
        metadata: Option<serde_json::Value>,
    ) -> Result<Self, ToolOutputValidationError> {
        self.details = ToolOutputDetails::try_new(structured_content, metadata)?;
        Ok(self)
    }

    /// Validates and attaches machine-readable structured content.
    pub fn try_with_structured_content(
        self,
        structured_content: serde_json::Value,
    ) -> Result<Self, ToolOutputValidationError> {
        let metadata = self.details.metadata.clone();
        self.try_with_details(Some(structured_content), metadata)
    }

    /// Validates and attaches an inert non-model-visible metadata object.
    pub fn try_with_metadata(
        self,
        metadata: serde_json::Value,
    ) -> Result<Self, ToolOutputValidationError> {
        let structured_content = self.details.structured_content.clone();
        self.try_with_details(structured_content, Some(metadata))
    }

    /// Returns the ordered text and media parts.
    pub fn content_parts(&self) -> &[ToolOutputContentPart] {
        &self.content_parts
    }

    /// Whether accepted images were omitted at the bounded owner-only
    /// presentation boundary. This flag carries no payload or source location.
    /// It is intentionally coarse: live presentation cannot recover the exact
    /// per-image reason available when hydrating the complete durable result.
    pub fn presentation_images_omitted(&self) -> bool {
        self.presentation_images_omitted
    }

    /// Marks this finalized result as requesting that the run stop after this
    /// assistant batch is placed.
    ///
    /// The request is only ever honored through
    /// [`batch_requests_termination`]: every finalized result of the batch must
    /// request termination, so a tool can express "the work is complete" but
    /// never unilaterally discard a sibling call's result. Tools that are not
    /// designed to end a run leave this unset.
    pub fn requesting_termination(mut self) -> Self {
        self.terminate = true;
        self
    }

    /// Whether this finalized result requests run termination. Defaults to
    /// `false` for every constructor, so existing tools remain unaffected.
    pub fn terminates_run(&self) -> bool {
        self.terminate
    }

    #[cfg(feature = "agent")]
    /// Enrich only the owning frontend's stripped output, never observer copies.
    /// Candidates must come from the authoritative lowered durable message.
    pub(crate) fn with_owner_presentation_images<'a>(
        mut self,
        media: impl IntoIterator<Item = &'a Media>,
    ) -> Self {
        const MAX_IMAGES: usize = 4;
        const MAX_IMAGE_BYTES: usize = 2 * 1024 * 1024;
        const MAX_TOTAL_BYTES: usize = 4 * 1024 * 1024;
        let mut count = 0;
        let mut total_bytes = 0usize;
        for media in media {
            let Media::Image(image) = media else { continue };
            if count >= MAX_IMAGES {
                self.presentation_images_omitted = true;
                break;
            }
            count += 1;
            let octet_ai::ImageSource::Inline(bytes) = &image.source else {
                self.presentation_images_omitted = true;
                continue;
            };
            if bytes.len() > MAX_IMAGE_BYTES
                || total_bytes.saturating_add(bytes.len()) > MAX_TOTAL_BYTES
            {
                self.presentation_images_omitted = true;
                continue;
            }
            total_bytes += bytes.len();
            // Detach accepted slices: cloning Bytes could retain an arbitrarily
            // larger transport allocation despite the visible-length budgets.
            let owned = Media::Image(octet_ai::ImageMedia {
                preparation: Default::default(),
                source: octet_ai::ImageSource::Inline(bytes::Bytes::copy_from_slice(bytes)),
                media_type: image.media_type.clone(),
                detail: image.detail,
            });
            // Both projections share only the newly bounded allocation. Keep
            // the authoritative accepted-kind metadata unchanged.
            self.media.push(owned.clone());
            self.content_parts.push(ToolOutputContentPart::Media(owned));
        }
        self
    }

    #[cfg(feature = "agent")]
    pub(crate) fn attach_owner_presentation_images(&mut self, images: Self) {
        self.presentation_images_omitted = images.presentation_images_omitted;
        self.content_parts.extend(
            images
                .content_parts
                .into_iter()
                .filter(|part| matches!(part, ToolOutputContentPart::Media(_))),
        );
        self.media = images.media;
    }

    /// Returns the retained machine-readable structured result.
    pub fn structured_content(&self) -> Option<&serde_json::Value> {
        self.details.structured_content()
    }

    /// Returns the retained non-model-visible metadata object.
    pub fn metadata(&self) -> Option<&serde_json::Value> {
        self.details.metadata()
    }

    /// Returns validated details suitable for durable session metadata.
    pub fn details(&self) -> Option<&ToolOutputDetails> {
        (!self.details.is_empty()).then_some(&self.details)
    }

    /// Returns the structured media payloads for canonical persistence.
    pub fn media(&self) -> &[Media] {
        &self.media
    }

    /// Returns presentation-safe media metadata without exposing payloads.
    pub fn media_kinds(&self) -> &[ToolOutputMediaKind] {
        &self.media_kinds
    }

    #[cfg(feature = "agent")]
    /// Appends a bounded host diagnostic to the model-visible text while
    /// keeping structured parts and their compact text representation aligned.
    /// This is used for generic execution diagnostics, never for user content.
    pub(crate) fn with_model_annotation(mut self, annotation: &str) -> Self {
        self.text.push_str(annotation);
        if let Some(text) = self
            .content_parts
            .iter_mut()
            .rev()
            .find_map(|part| match part {
                ToolOutputContentPart::Text(text) => Some(text),
                ToolOutputContentPart::Media(_) => None,
            })
        {
            text.push_str(annotation);
        } else {
            self.content_parts
                .push(ToolOutputContentPart::Text(annotation.to_owned()));
        }
        self
    }

    #[cfg(feature = "agent")]
    /// Installs internal resolution hooks for work that is acknowledged only
    /// after this output is durably appended to the session. Dropping every
    /// copy without resolution rolls the provisional delivery back.
    pub(crate) fn with_delivery_commit(
        mut self,
        commit: impl FnOnce() + Send + 'static,
        rollback: impl FnOnce() + Send + 'static,
    ) -> Self {
        self.delivery_commit = Some(ToolOutputCommit::new(commit, rollback));
        self
    }

    #[cfg(feature = "agent")]
    pub(crate) fn has_delivery_commit(&self) -> bool {
        self.delivery_commit.is_some()
    }

    #[cfg(feature = "agent")]
    /// Resolve provisional work after the agent's durable tool-result boundary.
    /// `delivered` must be false when generic output limiting changed the text.
    pub(crate) fn resolve_delivery(&self, delivered: bool) {
        if let Some(commit) = &self.delivery_commit {
            commit.resolve(delivered);
        }
    }

    /// Returns a copy suitable for observers and presentation layers.
    ///
    /// Text and media-kind metadata remain available, while binary payloads
    /// stay inside the agent's persistence boundary.
    pub fn without_media_payloads(&self) -> Self {
        self.without_media_payloads_for(self.media_kinds.iter().copied())
    }

    /// Returns a presentation copy containing only successfully ingested
    /// media kinds.
    ///
    /// Hosts use this after protocol/capability lowering so an unsupported
    /// payload cannot produce a misleading vision or audio indicator.
    pub fn without_media_payloads_for(
        &self,
        media_kinds: impl IntoIterator<Item = ToolOutputMediaKind>,
    ) -> Self {
        Self {
            text: self.text.clone(),
            media: Vec::new(),
            media_kinds: media_kinds.into_iter().collect(),
            content_parts: self
                .content_parts
                .iter()
                .filter_map(|part| match part {
                    ToolOutputContentPart::Text(text) => {
                        Some(ToolOutputContentPart::Text(text.clone()))
                    }
                    ToolOutputContentPart::Media(_) => None,
                })
                .collect(),
            details: self.details.clone(),
            programmatic_content: None,
            is_error: self.is_error,
            #[cfg(feature = "agent")]
            delivery_commit: None,
            presentation_images_omitted: false,
            terminate: self.terminate,
            // Provider usage is billing evidence for the completed call, not
            // presentation content: lowering media must never drop it.
            usage: self.usage,
        }
    }
}

/// A failed tool execution. Its typed policy fact survives rich replacement
/// content; an error may request unanimous batch termination.
#[derive(Clone, Debug, thiserror::Error)]
#[error("{message}")]
pub struct ToolError {
    /// Compact description of the failure, written for the model.
    pub message: String,
    /// Stable machine-readable policy reason, kept separate from model-facing
    /// error wording and never serialized into a tool result.
    policy_denial_code: Option<ToolPolicyDenialCode>,
    output: Option<Box<ToolOutput>>,
}

impl ToolError {
    /// Creates a tool error from a message.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            policy_denial_code: None,
            output: None,
        }
    }

    /// Creates a model-facing error that also carries a stable policy code for
    /// secret-safe diagnostics.
    pub fn policy_denied(code: ToolPolicyDenialCode, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            policy_denial_code: Some(code),
            output: None,
        }
    }

    /// Attaches a rich error result without weakening the host's error fact.
    pub fn with_output(mut self, output: ToolOutput) -> Self {
        self.message = output.text.clone();
        self.output = Some(Box::new(output.with_is_error(true)));
        self
    }

    /// Rich replacement content of this error, if a hook supplied it.
    pub fn output(&self) -> Option<&ToolOutput> {
        self.output.as_deref()
    }

    /// Stable policy code associated with this error, if it was denied at a
    /// tool capability boundary.
    pub(crate) fn policy_denial_code(&self) -> Option<ToolPolicyDenialCode> {
        self.policy_denial_code
    }
}

/// SHA-256 content digest used by `read` and checked by mutation tools'
/// optional `expected_hash` optimistic-concurrency guard.
pub fn content_hash(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};

    let digest = Sha256::digest(bytes);
    let mut encoded = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        write!(&mut encoded, "{byte:02x}").expect("writing to String cannot fail");
    }
    encoded
}

#[cfg(test)]
mod tests;
