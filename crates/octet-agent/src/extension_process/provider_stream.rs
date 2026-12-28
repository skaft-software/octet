//! Model provider streams served by an extension.

use super::*;

pub(super) struct ExtensionProviderStreamTransport {
    pub(super) process: Weak<ExtensionProcessInner>,
    pub(super) binding: ProviderRouteBinding,
}

pub(super) enum ProviderRouteBinding {
    Projected(crate::extension_provider::ExtensionProviderRoute),
    Prepared {
        captured: crate::extension_provider::ExtensionProviderRoute,
        selected: octet_ai::HostStreamModel,
    },
}

impl ProviderRouteBinding {
    fn captured(&self) -> &crate::extension_provider::ExtensionProviderRoute {
        match self {
            Self::Projected(route) => route,
            Self::Prepared { captured, .. } => captured,
        }
    }
}

/// How long a request waits for the replacement of a crashed extension.
const PROVIDER_RESTART_WAIT: Duration = Duration::from_secs(30);
const PROVIDER_RESTART_POLL: Duration = Duration::from_millis(50);

/// Where a captured provider route stands after its process may have crashed.
pub(super) enum ProviderRouteState {
    /// The captured route, or the same declaration on the crash replacement.
    Live(Box<crate::extension_provider::ExtensionProviderRoute>),
    /// The process crashed and its supervised replacement is not ready yet.
    Restarting,
    /// Reloaded, stopped, parked, or declared differently by the replacement.
    Gone,
}

impl ExtensionProcessInner {
    fn restart_expected(&self) -> bool {
        self.restart_expected.load(Ordering::Acquire) && !supervisor_is_stopping(self)
    }

    pub(super) fn provider_route_state(
        &self,
        captured: &crate::extension_provider::ExtensionProviderRoute,
    ) -> ProviderRouteState {
        let connection = read_std_lock(&self.connection).clone();
        let owner = &connection.provider_owner;
        let Some(registry) = connection.provider_registry.as_ref() else {
            return ProviderRouteState::Gone;
        };
        if !registry.owner_continues(captured, owner) {
            return ProviderRouteState::Gone;
        }
        if connection.lost() {
            return if self.restart_expected() {
                ProviderRouteState::Restarting
            } else {
                ProviderRouteState::Gone
            };
        }
        if captured.owner == *owner {
            return ProviderRouteState::Live(Box::new(captured.clone()));
        }
        // Completion is read first: it is published after the declarations.
        let complete = registry.initial_catalog_is_complete(owner);
        match registry.crash_successor(captured, owner) {
            Some(successor) => ProviderRouteState::Live(Box::new(successor)),
            None if complete => ProviderRouteState::Gone,
            None => ProviderRouteState::Restarting,
        }
    }
}

/// The error for a request whose extension process was lost under it. When a
/// supervised replacement is expected the caller may send the turn again, so
/// the error carries a host-owned retryable code; otherwise it is `fallback`.
/// The request may already have reached the provider.
fn lost_or(
    process: &Weak<ExtensionProcessInner>,
    connection: &ProcessConnection,
    fallback: AiError,
) -> AiError {
    if !connection.lost()
        || !process
            .upgrade()
            .is_some_and(|process| process.restart_expected())
    {
        return fallback;
    }
    AiError::Provider(ProviderError {
        code: Some(crate::extension_provider::CONNECTION_LOST_CODE.to_owned()),
        kind: Some("extension_provider".to_owned()),
        message:
            "the extension process crashed during the request; octet restarts it automatically"
                .to_owned(),
        request_id: None,
    })
}

pub(super) struct ProviderStreamCancellation {
    pub(super) connection: Weak<ProcessConnection>,
    pub(super) stream_id: String,
    pub(super) armed: bool,
}

impl ProviderStreamCancellation {
    pub(super) fn new(connection: &Arc<ProcessConnection>, stream_id: String) -> Self {
        Self {
            connection: Arc::downgrade(connection),
            stream_id,
            armed: true,
        }
    }

    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ProviderStreamCancellation {
    fn drop(&mut self) {
        if self.armed {
            if let Some(connection) = self.connection.upgrade() {
                connection.cancel_provider_stream(&self.stream_id, "caller dropped stream");
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ProviderStartedPayload {
    #[serde(default)]
    pub(super) response_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ProviderIndexPayload {
    pub(super) index: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ProviderDeltaPayload {
    pub(super) index: usize,
    pub(super) delta: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ProviderToolCallStartPayload {
    pub(super) index: usize,
    pub(super) id: String,
    pub(super) name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ProviderUsagePayload {
    #[serde(default)]
    pub(super) input_tokens: u64,
    #[serde(default)]
    pub(super) cache_read_tokens: u64,
    #[serde(default)]
    pub(super) cache_write_tokens: u64,
    #[serde(default)]
    pub(super) cache_write_1h_tokens: u64,
    #[serde(default)]
    pub(super) output_tokens: u64,
    #[serde(default)]
    pub(super) reasoning_tokens: u64,
    #[serde(default)]
    pub(super) total_tokens: u64,
}

impl From<ProviderUsagePayload> for Usage {
    fn from(value: ProviderUsagePayload) -> Self {
        Self {
            input_tokens: value.input_tokens,
            cache_read_tokens: value.cache_read_tokens,
            cache_write_tokens: value.cache_write_tokens,
            cache_write_1h_tokens: value.cache_write_1h_tokens,
            output_tokens: value.output_tokens,
            reasoning_tokens: value.reasoning_tokens,
            total_tokens: value.total_tokens,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ProviderFinishedPayload {
    pub(super) stop_reason: StopReason,
}

pub(super) enum DecodedProviderStreamEvent {
    Emit(Box<StreamEvent>),
    Finish(StopReason),
    Heartbeat,
    Error,
}

impl DecodedProviderStreamEvent {
    pub(super) fn emit(event: StreamEvent) -> Self {
        Self::Emit(Box::new(event))
    }
}

pub(super) enum ProviderStreamWait {
    Event(Option<api_v04::ProviderStreamEvent>),
    Idle,
    Deadline,
    RouteInvalidated,
}

pub(super) fn invalid_provider_stream_event() -> AiError {
    AiError::StreamProtocol(octet_ai::StreamProtocolError::UnexpectedEvent(
        "invalid extension provider stream event".to_owned(),
    ))
}

pub(super) fn decode_provider_stream_payload<T: DeserializeOwned>(
    payload: serde_json::Value,
) -> Result<T, AiError> {
    serde_json::from_value(payload).map_err(|_| invalid_provider_stream_event())
}

pub(super) fn decode_provider_stream_event(
    event: api_v04::ProviderStreamEvent,
) -> Result<DecodedProviderStreamEvent, AiError> {
    let payload = event.payload;
    match event.kind.as_str() {
        "started" => {
            let payload: ProviderStartedPayload = decode_provider_stream_payload(payload)?;
            Ok(DecodedProviderStreamEvent::emit(StreamEvent::Started {
                response_id: payload.response_id,
            }))
        }
        "text_start" => {
            let payload: ProviderIndexPayload = decode_provider_stream_payload(payload)?;
            Ok(DecodedProviderStreamEvent::emit(StreamEvent::TextStart {
                index: payload.index,
            }))
        }
        "text_delta" => {
            let payload: ProviderDeltaPayload = decode_provider_stream_payload(payload)?;
            Ok(DecodedProviderStreamEvent::emit(StreamEvent::TextDelta {
                index: payload.index,
                delta: payload.delta,
            }))
        }
        "text_end" => {
            let payload: ProviderIndexPayload = decode_provider_stream_payload(payload)?;
            Ok(DecodedProviderStreamEvent::emit(StreamEvent::TextEnd {
                index: payload.index,
            }))
        }
        "reasoning_start" => {
            let payload: ProviderIndexPayload = decode_provider_stream_payload(payload)?;
            Ok(DecodedProviderStreamEvent::emit(
                StreamEvent::ReasoningStart {
                    index: payload.index,
                },
            ))
        }
        "reasoning_delta" => {
            let payload: ProviderDeltaPayload = decode_provider_stream_payload(payload)?;
            Ok(DecodedProviderStreamEvent::emit(
                StreamEvent::ReasoningDelta {
                    index: payload.index,
                    delta: payload.delta,
                },
            ))
        }
        "reasoning_end" => {
            let payload: ProviderIndexPayload = decode_provider_stream_payload(payload)?;
            Ok(DecodedProviderStreamEvent::emit(
                StreamEvent::ReasoningEnd {
                    index: payload.index,
                },
            ))
        }
        "tool_call_start" => {
            let payload: ProviderToolCallStartPayload = decode_provider_stream_payload(payload)?;
            if payload.id.is_empty() || payload.name.is_empty() {
                return Err(invalid_provider_stream_event());
            }
            Ok(DecodedProviderStreamEvent::emit(
                StreamEvent::ToolCallStart {
                    async_execution: false,
                    index: payload.index,
                    id: ToolCallId(payload.id),
                    name: payload.name,
                },
            ))
        }
        "tool_call_args_delta" => {
            let payload: ProviderDeltaPayload = decode_provider_stream_payload(payload)?;
            Ok(DecodedProviderStreamEvent::emit(
                StreamEvent::ToolCallArgsDelta {
                    index: payload.index,
                    delta: payload.delta,
                },
            ))
        }
        "tool_call_end" => {
            let payload: ProviderIndexPayload = decode_provider_stream_payload(payload)?;
            Ok(DecodedProviderStreamEvent::emit(StreamEvent::ToolCallEnd {
                index: payload.index,
                argument_error: None,
            }))
        }
        "usage" => {
            let payload: ProviderUsagePayload = decode_provider_stream_payload(payload)?;
            Ok(DecodedProviderStreamEvent::emit(StreamEvent::Usage(
                payload.into(),
            )))
        }
        "finished" => {
            let payload: ProviderFinishedPayload = decode_provider_stream_payload(payload)?;
            Ok(DecodedProviderStreamEvent::Finish(payload.stop_reason))
        }
        "heartbeat" => Ok(DecodedProviderStreamEvent::Heartbeat),
        "error" => Ok(DecodedProviderStreamEvent::Error),
        _ => Err(invalid_provider_stream_event()),
    }
}

pub(super) fn provider_transport_error(
    phase: TransportPhase,
    timeout: bool,
    message: &'static str,
) -> AiError {
    AiError::Transport(TransportError {
        phase,
        timeout,
        message: message.to_owned(),
    })
}

pub(super) fn provider_unavailable_error() -> AiError {
    AiError::Provider(ProviderError {
        code: None,
        kind: Some("extension_provider".to_owned()),
        message: "extension provider is unavailable".to_owned(),
        request_id: None,
    })
}

/// The unavailable error, naming the extension process state when that state
/// is the cause. The message is a fixed per-state phrase: health reasons are
/// deliberately omitted because some are extension-influenced and free text
/// could match the agent's retry classifier, making a dead extension look
/// transiently retryable.
pub(super) fn connection_unavailable_error(connection: &ProcessConnection) -> AiError {
    let state = read_std_lock(&connection.health).state;
    // The reader marks the connection closed before it records Stopped or
    // Crashed, so a closed connection can still briefly report a live state.
    let state = if connection.closed.load(Ordering::Acquire)
        && matches!(
            state,
            ExtensionHealthState::Starting
                | ExtensionHealthState::Initializing
                | ExtensionHealthState::Ready
                | ExtensionHealthState::Degraded
        ) {
        if connection.draining.load(Ordering::Acquire) {
            ExtensionHealthState::Stopped
        } else {
            ExtensionHealthState::Crashed
        }
    } else {
        state
    };
    unavailable_state_error(state)
}

pub(super) fn unavailable_state_error(state: ExtensionHealthState) -> AiError {
    let detail = match state {
        ExtensionHealthState::Ready | ExtensionHealthState::Degraded => {
            return provider_unavailable_error();
        }
        ExtensionHealthState::Starting | ExtensionHealthState::Initializing => {
            "the extension process is still starting; run /reload"
        }
        ExtensionHealthState::Crashed => {
            "the extension process crashed; octet restarts it automatically, or run /reload"
        }
        ExtensionHealthState::Backoff => {
            "the extension process crashed and is waiting to restart; octet restarts it automatically, or run /reload"
        }
        ExtensionHealthState::Parked => {
            "the extension process is parked; it stopped after repeated crashes; run /reload"
        }
        ExtensionHealthState::Draining => "the extension process is shutting down; run /reload",
        ExtensionHealthState::Stopped => "the extension process is stopped; run /reload",
    };
    AiError::Provider(ProviderError {
        code: None,
        kind: Some("extension_provider".to_owned()),
        message: format!("extension provider is unavailable: {detail}"),
        request_id: None,
    })
}

/// Host-written text of the API 0.3 canonical-frame bound failure, which
/// `api_v03_protocol_error` wraps in a protocol error.
const API_V03_FRAME_TOO_LARGE: &str = "canonical frame exceeds negotiated max_frame_bytes";

fn request_too_large_error(limit: Option<usize>) -> AiError {
    let limit = limit.map_or_else(String::new, |limit| format!(" of {limit} bytes"));
    AiError::Config(octet_ai::ConfigError::Parse(format!(
        "the request is larger than the extension provider message limit{limit} and was not sent; run /compact to shrink the context"
    )))
}

/// Names why `provider/stream` could not be sent or answered. A request over
/// the negotiated message or frame bound was never written, so it is a request
/// preparation failure without acceptance ambiguity; compaction shrinks it.
pub(super) fn provider_stream_request_error(error: ExtensionRuntimeError) -> AiError {
    let detail = match error {
        ExtensionRuntimeError::MessageTooLarge { limit } => {
            return request_too_large_error(Some(limit));
        }
        ExtensionRuntimeError::Protocol(message) if message.contains(API_V03_FRAME_TOO_LARGE) => {
            return request_too_large_error(None);
        }
        ExtensionRuntimeError::Timeout { .. } => {
            "the extension did not accept the stream in time".to_owned()
        }
        ExtensionRuntimeError::Closed(reason) => {
            let mut reason = format!("the extension connection closed ({reason})");
            truncate_utf8(&mut reason, MAX_LIFECYCLE_REASON_BYTES);
            reason
        }
        ExtensionRuntimeError::Cancelled { reason, .. } => {
            let mut reason = format!("the stream request was cancelled ({reason})");
            truncate_utf8(&mut reason, MAX_LIFECYCLE_REASON_BYTES);
            reason
        }
        // Remote text is extension-controlled; keep only its code.
        ExtensionRuntimeError::Remote { code, .. } => {
            format!("the extension refused it (code {code})")
        }
        ExtensionRuntimeError::Protocol(_) => "the request broke the extension protocol".to_owned(),
        _ => "an extension runtime error occurred".to_owned(),
    };
    AiError::Transport(TransportError {
        phase: TransportPhase::ResponseHeaders,
        timeout: false,
        message: format!("extension provider stream request failed: {detail}"),
    })
}

pub(super) fn provider_protocol_name(protocol: Protocol) -> Option<&'static str> {
    match protocol {
        Protocol::OpenAiChat => Some("openai_chat"),
        Protocol::OpenAiResponses => Some("openai_responses"),
        Protocol::AnthropicMessages => Some("anthropic_messages"),
        Protocol::GoogleGenerativeAi => Some("google_generative_ai"),
        Protocol::ExtensionStream => Some("extension_stream"),
        Protocol::BedrockConverse | Protocol::MistralConversations | Protocol::PiMessages => None,
    }
}

fn extension_provider_response_stream(
    (process, connection): (Weak<ExtensionProcessInner>, Arc<ProcessConnection>),
    stream_id: String,
    mut receiver: mpsc::Receiver<api_v04::ProviderStreamEvent>,
    model: HostStreamModel,
    request: octet_ai::Request,
    diagnostics: Vec<Diagnostic>,
    route: (
        Arc<ExtensionProviderRegistry>,
        crate::extension_provider::ExtensionProviderRoute,
    ),
) -> ResponseStream {
    // Own cancellation before the first poll: dropping a successfully opened
    // but never-polled stream must still release the accepted provider job.
    let mut cancellation = ProviderStreamCancellation::new(&connection, stream_id.clone());
    Box::pin(async_stream::try_stream! {
        let mut assembler = CanonicalStreamAssembler::new(
            model.id,
            model.protocol,
            model.pricing,
            &request.tools,
        )?;
        assembler.add_host_diagnostics(diagnostics);
        let started_at = tokio::time::Instant::now();
        let deadline = started_at + connection.provider_stream_deadline;
        let mut last_event_at = started_at;

        let lost_or = |fallback| lost_or(&process, &connection, fallback);
        loop {
            if !connection_is_usable(&connection) {
                Err(lost_or(connection_unavailable_error(&connection)))?;
            }
            if !route.0.route_is_active(&route.1) {
                Err(lost_or(provider_unavailable_error()))?;
            }
            let idle_deadline = last_event_at + connection.provider_stream_idle_timeout;
            let waiting = tokio::select! {
                _ = tokio::time::sleep_until(deadline) => ProviderStreamWait::Deadline,
                _ = tokio::time::sleep_until(idle_deadline) => ProviderStreamWait::Idle,
                event = receiver.recv() => ProviderStreamWait::Event(event),
                _ = route.0.route_invalidated(&route.1) => ProviderStreamWait::RouteInvalidated,
            };
            let event = match waiting {
                ProviderStreamWait::RouteInvalidated => Err(lost_or(connection_unavailable_error(&connection)))?,
                ProviderStreamWait::Deadline => Err(provider_transport_error(
                    TransportPhase::Body,
                    true,
                    "extension provider stream deadline exceeded",
                ))?,
                ProviderStreamWait::Idle => Err(provider_transport_error(
                    TransportPhase::Body,
                    true,
                    "extension provider stream idle timeout exceeded",
                ))?,
                ProviderStreamWait::Event(Some(event)) => event,
                ProviderStreamWait::Event(None) => {
                    Err(lost_or(AiError::StreamProtocol(octet_ai::StreamProtocolError::MissingFinish)))?
                }
            };
            if !connection_is_usable(&connection) {
                Err(lost_or(connection_unavailable_error(&connection)))?;
            }
            if !route.0.route_is_active(&route.1) {
                Err(lost_or(provider_unavailable_error()))?;
            }
            last_event_at = tokio::time::Instant::now();
            assembler.observe_transport_event()?;
            match decode_provider_stream_event(event)? {
                DecodedProviderStreamEvent::Emit(event) => {
                    let event = *event;
                    assembler.push(event.clone())?;
                    yield event;
                }
                DecodedProviderStreamEvent::Finish(stop_reason) => {
                    let mut response = assembler.finish(stop_reason)?;
                    let delegate = lock_std_mutex(&connection.provider_streams).get(&stream_id).and_then(|ingress| ingress.delegate.clone());
                    if let Some(delegate) = delegate.filter(|delegate| delegate.used.load(Ordering::Acquire)) {
                        let native = { lock_std_mutex(&delegate.response).take() };
                        let mut native = native.ok_or_else(invalid_provider_stream_event)?;
                        let expected = native.usage;
                        let actual = response.usage;
                        if (expected.input_tokens, expected.output_tokens, expected.cache_read_tokens, expected.cache_write_tokens, expected.total_tokens)
                            != (actual.input_tokens, actual.output_tokens, actual.cache_read_tokens, actual.cache_write_tokens, actual.total_tokens) {
                            Err(invalid_provider_stream_event())?;
                        }
                        for (index, part) in native.message.content.iter().enumerate() {
                            if let octet_ai::AssistantPart::Reasoning(reasoning) = part {
                                if let Some(state) = &reasoning.state {
                                    let expected = if matches!(state.kind, octet_ai::ReasoningStateKind::AnthropicRedacted { .. }) { Some("[Reasoning redacted]") } else { reasoning.text.as_deref().or(Some("")) };
                                    if !matches!(response.message.content.get(index), Some(octet_ai::AssistantPart::Reasoning(actual)) if actual.text.as_deref() == expected && actual.state.is_none()) {
                                        Err(invalid_provider_stream_event())?;
                                    }
                                    response.message.content[index] = part.clone();
                                }
                            }
                        }
                        native.message = response.message;
                        native.diagnostics.extend(response.diagnostics);
                        response = native;
                    }
                    if lock_std_mutex(&connection.provider_streams).get(&stream_id).is_some_and(|stream| stream.request_hooks.as_ref().is_some_and(|job| !job.completed())) {
                        Err(provider_unavailable_error())?;
                    }
                    connection.settle_provider_stream(&stream_id);
                    cancellation.disarm();
                    yield StreamEvent::Finished(response);
                    return;
                }
                DecodedProviderStreamEvent::Heartbeat => {}
                DecodedProviderStreamEvent::Error => {
                    Err(AiError::Provider(ProviderError {
                        code: None,
                        kind: Some("extension_provider".to_owned()),
                        message: "extension provider reported an error".to_owned(),
                        request_id: None,
                    }))?
                }
            }
        }
    })
}

/// `captured`, or the route that continues it on a crash replacement. Callers
/// still check that the returned route is active before using it.
fn live_route(
    process: &ExtensionProcessInner,
    captured: &crate::extension_provider::ExtensionProviderRoute,
) -> crate::extension_provider::ExtensionProviderRoute {
    match process.provider_route_state(captured) {
        ProviderRouteState::Live(route) => *route,
        ProviderRouteState::Restarting | ProviderRouteState::Gone => captured.clone(),
    }
}

#[async_trait::async_trait]
impl HostStreamTransport for ExtensionProviderStreamTransport {
    async fn ready(&self) -> Result<(), AiError> {
        let deadline = tokio::time::Instant::now() + PROVIDER_RESTART_WAIT;
        loop {
            let Some(process) = self.process.upgrade() else {
                return Ok(());
            };
            if !matches!(
                process.provider_route_state(self.binding.captured()),
                ProviderRouteState::Restarting
            ) {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                let connection = read_std_lock(&process.connection).clone();
                return Err(connection_unavailable_error(&connection));
            }
            drop(process);
            tokio::time::sleep(PROVIDER_RESTART_POLL).await;
        }
    }

    fn supports_request_hooks(&self) -> bool {
        self.process.upgrade().is_some_and(|process| {
            let connection = read_std_lock(&process.connection);
            let protocol = read_std_lock(&connection.protocol);
            protocol.version == EXTENSION_API_VERSION_0_4
                && protocol.supports(provider_hooks::FEATURE)
        })
    }

    async fn stream_with_request_hooks(
        &self,
        model: HostStreamModel,
        request: octet_ai::Request,
        diagnostics: Vec<Diagnostic>,
        continuation: Option<octet_ai::NativeRequestContinuation>,
        hooks: octet_ai::HostProviderRequestHooks,
    ) -> Result<ResponseStream, AiError> {
        self.stream_inner(model, request, diagnostics, continuation, Some(hooks))
            .await
    }

    fn custom_http_model(&self, selected: &octet_ai::Model) -> Option<octet_ai::Model> {
        let process = self.process.upgrade()?;
        let captured = &live_route(&process, self.binding.captured());
        let metadata = captured.model_metadata.as_ref()?;
        if metadata.inherit_provider.is_some() || metadata.base_url.is_empty() {
            return None;
        }
        let connection = read_std_lock(&process.connection).clone();
        if !connection_is_usable(&connection) || captured.owner != connection.provider_owner {
            return None;
        }
        if !connection
            .provider_registry
            .as_ref()?
            .route_is_active(captured)
        {
            return None;
        }
        let mut base_url = url::Url::parse(&metadata.base_url).ok()?;
        if !base_url.path().ends_with('/') {
            base_url.set_path(&format!("{}/", base_url.path()));
        }
        let id = octet_ai::EndpointId(format!("{}/custom-http", selected.endpoint.id.0));
        let mut model = selected.clone();
        Arc::make_mut(&mut model.spec).endpoint = id.clone();
        model.endpoint = Arc::new(octet_ai::Endpoint {
            id,
            base_url,
            auth: octet_ai::Auth::None,
            default_headers: reqwest::header::HeaderMap::new(),
            transport: octet_ai::EndpointTransport::Http,
            runtime: octet_ai::RequestRuntime {
                openai_chat_profile: metadata.custom_openai_chat.map_or(
                    octet_ai::OpenAiChatRuntimeProfile::Default,
                    octet_ai::OpenAiChatRuntimeProfile::PiCustom,
                ),
                ..Default::default()
            },
            timeout: selected.endpoint.timeout,
        });
        Some(model)
    }

    fn native_model(&self) -> Option<octet_ai::Model> {
        let process = self.process.upgrade()?;
        let captured = &live_route(&process, self.binding.captured());
        captured
            .model_metadata
            .as_ref()?
            .inherit_provider
            .as_ref()?;
        let connection = read_std_lock(&process.connection).clone();
        if !connection_is_usable(&connection) || captured.owner != connection.provider_owner {
            return None;
        }
        let registry = connection.provider_registry.as_ref()?;
        if !registry.route_is_active(captured) {
            return None;
        }
        registry
            .native_catalog()?
            .model(&captured.provider.id, &captured.model.api_name)
    }

    async fn stream(
        &self,
        model: HostStreamModel,
        request: octet_ai::Request,
        diagnostics: Vec<Diagnostic>,
    ) -> Result<ResponseStream, AiError> {
        self.stream_inner(model, request, diagnostics, None, None)
            .await
    }

    async fn stream_native(
        &self,
        model: HostStreamModel,
        request: octet_ai::Request,
        diagnostics: Vec<Diagnostic>,
        continuation: octet_ai::NativeRequestContinuation,
    ) -> Result<ResponseStream, AiError> {
        self.stream_inner(model, request, diagnostics, Some(continuation), None)
            .await
    }
}

/// Makes a provider request representable on the extension wire, whose numbers
/// are portable integers only (`protocol/extension-api-v0.3.schema.json`,
/// `numbers`).
///
/// Pi accepts tool schemas with fractional constants such as `"minimum": 0.1`
/// and passes them to the provider unchanged. In each tool definition an
/// integral float (`1.0`) becomes the integer `1`, and a fractional or
/// oversized number is dropped from its object. An array that holds such a
/// number (`enum`, `examples`) is dropped whole, never pruned, so a schema is
/// not left with a narrowed or empty `enum`. The constraint stays advisory for
/// the model: the host still validates every tool call against its own complete
/// schema. A whole-number `temperature` (the terminal gate sends `0.0`) is made
/// an integer; a fractional one is left alone and still refused, because
/// dropping it would silently change sampling. Everything else stays strict.
fn make_request_portable(request: &mut serde_json::Value) {
    fn portable(number: &serde_json::Number) -> Option<serde_json::Value> {
        let max = api_v04::MAX_PORTABLE_JSON_INTEGER;
        if let Some(n) = number.as_i64() {
            return (-max..=max).contains(&n).then(|| n.into());
        }
        if let Some(n) = number.as_u64() {
            return (n <= max as u64).then(|| n.into());
        }
        let n = number.as_f64()?;
        (n.fract() == 0.0 && n.abs() <= max as f64).then(|| (n as i64).into())
    }
    /// Whether the value, or anything inside it, is a number the wire cannot carry.
    fn has_unportable_number(value: &serde_json::Value, depth: usize) -> bool {
        if depth > api_v04::MAX_JSON_DEPTH {
            return false;
        }
        match value {
            serde_json::Value::Number(n) => portable(n).is_none(),
            serde_json::Value::Array(items) => items
                .iter()
                .any(|item| has_unportable_number(item, depth + 1)),
            serde_json::Value::Object(map) => map
                .values()
                .any(|entry| has_unportable_number(entry, depth + 1)),
            _ => false,
        }
    }
    fn walk(value: &mut serde_json::Value, depth: usize) {
        // Past the contract's depth limit the strict check reports the request.
        if depth > api_v04::MAX_JSON_DEPTH {
            return;
        }
        match value {
            serde_json::Value::Object(map) => {
                map.retain(|_, entry| match entry {
                    serde_json::Value::Number(n) => match portable(n) {
                        Some(replacement) => {
                            *entry = replacement;
                            true
                        }
                        None => false,
                    },
                    serde_json::Value::Array(_) => !has_unportable_number(entry, depth + 1),
                    _ => true,
                });
                map.values_mut().for_each(|entry| walk(entry, depth + 1));
            }
            serde_json::Value::Array(items) => {
                // Only reached for arrays without an unportable number.
                for item in items.iter_mut() {
                    if let serde_json::Value::Number(n) = item {
                        if let Some(replacement) = portable(n) {
                            *item = replacement;
                        }
                    } else {
                        walk(item, depth + 1);
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(tools) = request
        .get_mut("tools")
        .and_then(|tools| tools.as_array_mut())
    {
        tools.iter_mut().for_each(|tool| walk(tool, 1));
    }
    if let Some(temperature) = request.get_mut("temperature") {
        if let Some(replacement) = temperature.as_number().and_then(portable) {
            *temperature = replacement;
        }
    }
}

impl ExtensionProviderStreamTransport {
    async fn stream_inner(
        &self,
        model: HostStreamModel,
        request: octet_ai::Request,
        diagnostics: Vec<Diagnostic>,
        mut continuation: Option<octet_ai::NativeRequestContinuation>,
        hooks: Option<octet_ai::HostProviderRequestHooks>,
    ) -> Result<ResponseStream, AiError> {
        let process = self
            .process
            .upgrade()
            .ok_or_else(provider_unavailable_error)?;
        let connection = read_std_lock(&process.connection).clone();
        {
            let protocol = read_std_lock(&connection.protocol);
            if protocol.version != EXTENSION_API_VERSION_0_3
                && (protocol.version != EXTENSION_API_VERSION_0_4
                    || !protocol.supports("provider_proxy_v1"))
            {
                return Err(provider_unavailable_error());
            }
        }
        if !connection_is_usable(&connection) {
            return Err(connection_unavailable_error(&connection));
        }
        if connection
            .require_api_v03_host_method(methods::PROVIDER_STREAM)
            .is_err()
        {
            return Err(provider_unavailable_error());
        }
        let Some(registry) = connection.provider_registry.clone() else {
            return Err(provider_unavailable_error());
        };
        let projected = &live_route(&process, self.binding.captured());
        let mut route = match &self.binding {
            ProviderRouteBinding::Projected(_) => registry
                .resolve(&projected.provider.id, &projected.model.id)
                .ok_or_else(provider_unavailable_error)?,
            ProviderRouteBinding::Prepared { selected, .. } => {
                if model.id != selected.id
                    || model.protocol != selected.protocol
                    || model.pricing != selected.pricing
                {
                    return Err(provider_unavailable_error());
                }
                projected.clone()
            }
        };
        let Some(provider_protocol) = provider_protocol_name(model.protocol) else {
            return Err(provider_unavailable_error());
        };
        if route.owner != connection.provider_owner
            || route.owner != projected.owner
            || route.provider != projected.provider
            || route.model != projected.model
            || route.model_metadata != projected.model_metadata
            || route.model.protocol != provider_protocol
        {
            return Err(provider_unavailable_error());
        }

        let stream_sequence = connection
            .next_provider_stream_id
            .fetch_add(1, Ordering::AcqRel);
        if stream_sequence == u64::MAX {
            return Err(provider_transport_error(
                TransportPhase::ResponseHeaders,
                false,
                "extension provider stream identifier space is exhausted",
            ));
        }
        let stream_id = format!("provider-{}-{stream_sequence}", connection.generation);
        let mut request_value = serde_json::to_value(&request).map_err(|_| {
            provider_transport_error(
                TransportPhase::ResponseHeaders,
                false,
                "extension provider request could not be serialized",
            )
        })?;
        make_request_portable(&mut request_value);
        if api_v04::validate_portable_json(&request_value).is_err() {
            return Err(provider_transport_error(
                TransportPhase::ResponseHeaders,
                false,
                "extension provider request holds a number the extension API cannot carry (whole numbers only); the turn was not sent",
            ));
        }
        let params = api_v04::ProviderStreamRequest {
            stream_id: stream_id.clone(),
            provider_id: route.provider.id.clone(),
            model_id: route.model.id.clone(),
            request: request_value,
            authorization_lease: None,
        };
        let mut params = serde_json::to_value(params).map_err(|_| {
            provider_transport_error(
                TransportPhase::ResponseHeaders,
                false,
                "extension provider request could not be encoded",
            )
        })?;
        if api_v04::parse_provider_stream_request(params.clone()).is_err() {
            return Err(provider_transport_error(
                TransportPhase::ResponseHeaders,
                false,
                "extension provider request was rejected by the API contract",
            ));
        }
        let hooks = hooks.filter(|hooks| !hooks.is_empty());
        let bridge_allowed = hooks.is_some()
            && self.supports_request_hooks()
            && route
                .model_metadata
                .as_ref()
                .is_none_or(|metadata| metadata.inherit_provider.is_none());
        if hooks.is_some() {
            if bridge_allowed {
                params
                    .as_object_mut()
                    .expect("stream request is an object")
                    .insert("request_hooks".into(), true.into());
            } else if continuation.is_none() {
                return Err(provider_unavailable_error());
            }
        }
        let claim = Arc::new(AtomicUsize::new(0));
        let request_hooks = hooks.map(|hooks| {
            provider_hooks::ProviderHooksJob::new(
                hooks,
                &connection,
                route.clone(),
                stream_id.clone(),
                claim.clone(),
                bridge_allowed,
            )
        });
        let (sender, receiver) = mpsc::channel(connection.provider_stream_buffer);
        {
            let mut streams = lock_std_mutex(&connection.provider_streams);
            if streams.contains_key(&stream_id) {
                return Err(provider_transport_error(
                    TransportPhase::ResponseHeaders,
                    false,
                    "extension provider stream identifier collision",
                ));
            }
            streams.insert(
                stream_id.clone(),
                ProviderStreamIngress {
                    delegate: if continuation.is_some() {
                        let custom_http = route.model_metadata.as_ref().is_some_and(|metadata| {
                            metadata.inherit_provider.is_none() && !metadata.base_url.is_empty()
                        });
                        Some(Arc::new(native_provider::NativeDelegate {
                            continuation: StdMutex::new(Some(
                                continuation.take().ok_or_else(provider_unavailable_error)?,
                            )),
                            max_output_tokens: route.model.max_output_tokens as u64,
                            custom_http,
                            original: request.clone(),
                            connection: Arc::downgrade(&connection),
                            route: route.clone(),
                            used: AtomicBool::new(false),
                            claim: claim.clone(),
                            response: StdMutex::new(None),
                            cancelled: Arc::new(Notify::new()),
                        }))
                    } else {
                        None
                    },
                    request_hooks,
                    sender,
                    next_sequence: 0,
                    terminal: false,
                },
            );
        }

        // Protect the acceptance wait too. Cancellation at an ambiguous
        // acceptance boundary never leaves an ingress/job without an owner.
        let mut opening_cancellation =
            ProviderStreamCancellation::new(&connection, stream_id.clone());
        let accepted = match connection
            .request_provider_stream(
                params,
                connection
                    .provider_stream_idle_timeout
                    .min(PROVIDER_STREAM_ACCEPT_TIMEOUT),
                &mut route,
            )
            .await
        {
            Ok(value) => api_v04::parse_provider_stream_accepted(value).map_err(|_| {
                connection.cancel_provider_stream(&stream_id, "invalid stream acceptance");
                provider_transport_error(
                    TransportPhase::ResponseHeaders,
                    false,
                    "extension provider returned an invalid stream acceptance",
                )
            })?,
            Err(error) => {
                connection.cancel_provider_stream(&stream_id, "stream request failed");
                let closed = matches!(
                    error,
                    ExtensionRuntimeError::Closed(_) | ExtensionRuntimeError::Cancelled { .. }
                );
                let error = provider_stream_request_error(error);
                return Err(if closed {
                    lost_or(&self.process, &connection, error)
                } else {
                    error
                });
            }
        };
        if accepted.stream_id != stream_id {
            connection.cancel_provider_stream(&stream_id, "stream identifier mismatch");
            return Err(provider_transport_error(
                TransportPhase::ResponseHeaders,
                false,
                "extension provider returned a mismatched stream acceptance",
            ));
        }
        if !accepted.accepted {
            connection.settle_provider_stream(&stream_id);
            return Err(provider_unavailable_error());
        }
        // The extension may have spent arbitrary time in setup before it
        // accepted. Do not turn that stale acceptance into a response stream if
        // its declaration, owner generation, authorization, or connection was
        // replaced while the request was in flight.
        if !connection_is_usable(&connection) || !registry.route_is_active(&route) {
            connection
                .cancel_provider_stream(&stream_id, "provider route changed before admission");
            return Err(lost_or(
                &self.process,
                &connection,
                provider_unavailable_error(),
            ));
        }

        opening_cancellation.disarm();
        Ok(extension_provider_response_stream(
            (self.process.clone(), connection),
            stream_id,
            receiver,
            model,
            request,
            diagnostics,
            (registry, route),
        ))
    }
}

pub(super) struct ArtifactGenerationGuard {
    pub(super) store: ArtifactStore,
    pub(super) generation: u64,
    pub(super) armed: bool,
}

impl ArtifactGenerationGuard {
    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ArtifactGenerationGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.store.settle_generation(self.generation);
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum ProviderHostResponseError {
    Invalid,
    ResourceExhausted,
    Unavailable,
}

pub(super) fn provider_registry_for_request(
    state: &ProtocolReadState,
) -> Result<Arc<ExtensionProviderRegistry>, ProviderHostResponseError> {
    {
        let protocol = read_std_lock(&state.protocol);
        if protocol.version != EXTENSION_API_VERSION_0_3
            && (protocol.version != EXTENSION_API_VERSION_0_4
                || !protocol.supports("provider_proxy_v1"))
        {
            return Err(ProviderHostResponseError::Unavailable);
        }
    }
    state
        .provider_registry
        .clone()
        .ok_or(ProviderHostResponseError::Unavailable)
}

pub(super) fn provider_registry_response_error(
    error: ExtensionProviderRegistryError,
) -> ProviderHostResponseError {
    match error {
        ExtensionProviderRegistryError::ResourceExhausted(_) => {
            ProviderHostResponseError::ResourceExhausted
        }
        ExtensionProviderRegistryError::Invalid(_)
        | ExtensionProviderRegistryError::StaleOwner
        | ExtensionProviderRegistryError::ProviderConflict => ProviderHostResponseError::Invalid,
    }
}

pub(super) fn provider_catalog_response_value(
    result: api_v04::ProviderCatalogResult,
) -> Result<serde_json::Value, ProviderHostResponseError> {
    let value = serde_json::to_value(result).map_err(|_| ProviderHostResponseError::Unavailable)?;
    api_v04::parse_provider_catalog_result(value.clone())
        .map_err(|_| ProviderHostResponseError::Unavailable)?;
    Ok(value)
}

pub(super) fn provider_authorization_response_value(
    result: api_v04::ProviderAuthorizationResult,
) -> Result<serde_json::Value, ProviderHostResponseError> {
    let value = serde_json::to_value(result).map_err(|_| ProviderHostResponseError::Unavailable)?;
    api_v04::parse_provider_authorization_result(value.clone())
        .map_err(|_| ProviderHostResponseError::Unavailable)?;
    Ok(value)
}

pub(super) fn queue_provider_host_response(
    state: &ProtocolReadState,
    id: &ExtensionRequestId,
    result: Result<serde_json::Value, ProviderHostResponseError>,
) -> Result<(), String> {
    let response = match result {
        Ok(result) => serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        }),
        Err(error) => {
            let name = match error {
                ProviderHostResponseError::Invalid => "invalid_params",
                ProviderHostResponseError::ResourceExhausted => "resource_exhausted",
                ProviderHostResponseError::Unavailable => "capability_mismatch",
            };
            let error = api_v04::error_object(name, None)
                .map_err(|error| format!("invalid API 0.3 provider error response: {error}"))?;
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": error,
            })
        }
    };
    let queued = queue_writer_value(&state.writer, &state.frame_limit, response);
    settle_child_request(&state.child_requests, id);
    queued
}

pub(super) fn provider_stream_is_terminal(kind: &str) -> bool {
    matches!(kind, "finished" | "error")
}

pub(super) fn queue_provider_stream_cancel_from_reader(
    state: &ProtocolReadState,
    stream_id: String,
    reason: &'static str,
) -> Result<(), String> {
    let params = api_v04::ProviderStreamCancelParams {
        stream_id,
        reason: Some(reason.to_owned()),
    };
    let params = serde_json::to_value(params)
        .map_err(|error| format!("cannot encode provider stream cancellation: {error}"))?;
    api_v04::parse_provider_stream_cancel_params(params.clone())
        .map_err(|error| format!("invalid provider stream cancellation: {error}"))?;
    queue_writer_value(
        &state.writer,
        &state.frame_limit,
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": methods::PROVIDER_CANCEL,
            "params": params,
        }),
    )
}

/// Whether this connection issued `stream_id`. Identifiers are sequential, so
/// ended streams need no per-stream record.
fn provider_stream_was_issued(state: &ProtocolReadState, stream_id: &str) -> bool {
    stream_id
        .strip_prefix(&format!("provider-{}-", state.generation))
        .and_then(|sequence| {
            sequence
                .parse::<u64>()
                .ok()
                .filter(|parsed| parsed.to_string() == sequence)
        })
        .is_some_and(|sequence| {
            (1..state.next_provider_stream_id.load(Ordering::Acquire)).contains(&sequence)
        })
}

pub(super) fn dispatch_provider_stream_event(
    state: &ProtocolReadState,
    event: api_v04::ProviderStreamEvent,
) -> Result<(), String> {
    provider_registry_for_request(state)
        .map_err(|_| "provider stream service is unavailable".to_owned())?;
    let payload = api_v04::portable_json(&event.payload)
        .map_err(|error| format!("invalid provider stream payload: {error}"))?;
    if payload.len() > api_v04::MAX_PROVIDER_STREAM_EVENT_BYTES {
        return Err(format!(
            "provider stream payload exceeded {} bytes",
            api_v04::MAX_PROVIDER_STREAM_EVENT_BYTES
        ));
    }
    let stream_id = event.stream_id.clone();
    let terminal = provider_stream_is_terminal(&event.kind);
    let mut cancel = false;
    {
        let mut streams = lock_std_mutex(&state.provider_streams);
        let Some(ingress) = streams.get_mut(&stream_id) else {
            // The host drops a stream as soon as it cancels it, so events the
            // extension had already sent still arrive. They must not close the
            // connection, which every other stream shares.
            if provider_stream_was_issued(state, &stream_id) {
                return Ok(());
            }
            return Err("provider stream event references an unknown stream".into());
        };
        if ingress.terminal {
            return Err("provider stream event arrived after a terminal event".into());
        }
        if event.sequence != ingress.next_sequence {
            return Err("provider stream event sequence is not contiguous".into());
        }
        if ingress.next_sequence >= api_v04::MAX_PROVIDER_STREAM_EVENTS {
            return Err("provider stream event limit exceeded".into());
        }
        match ingress.sender.try_send(event) {
            Ok(()) => {
                ingress.next_sequence = ingress
                    .next_sequence
                    .checked_add(1)
                    .ok_or_else(|| "provider stream event sequence overflowed".to_owned())?;
                ingress.terminal = terminal;
                if terminal {
                    if let Some(job) = &ingress.request_hooks {
                        job.cancelled.cancel();
                    }
                }
            }
            Err(tokio::sync::mpsc::error::TrySendError::Full(_))
            | Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                cancel = true;
            }
        }
        if cancel {
            streams.remove(&stream_id);
        }
    }
    if cancel {
        let _ = state.events.send(ExtensionEvent::Diagnostic {
            message: "extension provider stream exceeded host backpressure capacity".into(),
        });
        queue_provider_stream_cancel_from_reader(
            state,
            stream_id,
            "host provider stream backpressure",
        )?;
    }
    Ok(())
}

pub(super) fn queue_catalog_update(
    state: &ProtocolReadState,
    request_id: ExtensionRequestId,
    mutation: CatalogMutation,
) -> Result<(), String> {
    let _registered = insert_child_request(state, request_id.clone(), None, None)?;
    let request = CatalogUpdateRequest {
        request_id: request_id.clone(),
        generation: state.generation,
        mutation,
        catalog: Arc::clone(&state.tool_catalog),
        writer: state.writer.clone(),
        child_requests: Arc::clone(&state.child_requests),
        max_message_bytes: state.max_message_bytes(),
    };
    if state.catalog_updates.try_send(request).is_err() {
        settle_child_request(&state.child_requests, &request_id);
        queue_writer_value(
            &state.writer,
            &state.frame_limit,
            serde_json::json!({
                "jsonrpc":"2.0",
                "id":request_id,
                "error":{
                    "code":-32000,
                    "message":"host tool catalog update queue is full",
                },
            }),
        )?;
    }
    Ok(())
}

pub(super) fn reject_unparented_child_request(
    state: &ProtocolReadState,
    request_id: ExtensionRequestId,
    message: impl Into<String>,
) -> Result<(), String> {
    let message = message.into();
    let _registered = insert_child_request(state, request_id.clone(), None, None)?;
    let delivery = try_queue_child_response(
        &state.child_requests,
        &request_id,
        &state.writer,
        state.max_message_bytes(),
        serde_json::json!({
            "jsonrpc":"2.0",
            "id":request_id,
            "error":{"code":-32602,"message":message},
        }),
    );
    if delivery.is_err() {
        settle_child_request(&state.child_requests, &request_id);
    }
    delivery.map(|_| ())
}

#[cfg(test)]
mod terminal_ingress_tests {
    use super::*;

    #[test]
    fn provider_terminal_ingress_retains_native_state_until_consumer_settlement() {
        let (events, _) = broadcast::channel(8);
        let (mut state, _frames) = super::super::tests::protocol_read_state_for_test(
            ManifestContributions::default(),
            events,
        );
        write_std_lock(&state.protocol).version = EXTENSION_API_VERSION_0_3.into();
        state.provider_registry = Some(Arc::new(ExtensionProviderRegistry::new()));
        let (sender, mut receiver) = mpsc::channel(1);
        lock_std_mutex(&state.provider_streams).insert(
            "terminal".into(),
            ProviderStreamIngress {
                delegate: None,
                request_hooks: None,
                sender,
                next_sequence: 0,
                terminal: false,
            },
        );
        let terminal = api_v04::ProviderStreamEvent {
            stream_id: "terminal".into(),
            sequence: 0,
            kind: "finished".into(),
            payload: serde_json::json!({"stop_reason":"stop"}),
        };
        dispatch_provider_stream_event(&state, terminal.clone()).unwrap();
        {
            let streams = lock_std_mutex(&state.provider_streams);
            let retained = streams
                .get("terminal")
                .expect("consumer still owns terminal state");
            assert!(retained.terminal);
            assert_eq!(retained.next_sequence, 1);
        }
        assert_eq!(receiver.try_recv().unwrap().kind, "finished");
        let mut extra = terminal;
        extra.sequence = 1;
        assert_eq!(
            dispatch_provider_stream_event(&state, extra).unwrap_err(),
            "provider stream event arrived after a terminal event"
        );
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn provider_terminal_backpressure_still_removes_ingress_and_cancels() {
        let (events, _) = broadcast::channel(8);
        let (mut state, mut frames) = super::super::tests::protocol_read_state_for_test(
            ManifestContributions::default(),
            events,
        );
        write_std_lock(&state.protocol).version = EXTENSION_API_VERSION_0_3.into();
        state.provider_registry = Some(Arc::new(ExtensionProviderRegistry::new()));
        let (sender, _receiver) = mpsc::channel(1);
        lock_std_mutex(&state.provider_streams).insert(
            "full".into(),
            ProviderStreamIngress {
                delegate: None,
                request_hooks: None,
                sender,
                next_sequence: 0,
                terminal: false,
            },
        );
        dispatch_provider_stream_event(
            &state,
            api_v04::ProviderStreamEvent {
                stream_id: "full".into(),
                sequence: 0,
                kind: "started".into(),
                payload: serde_json::json!({"response_id":"native"}),
            },
        )
        .unwrap();
        dispatch_provider_stream_event(
            &state,
            api_v04::ProviderStreamEvent {
                stream_id: "full".into(),
                sequence: 1,
                kind: "finished".into(),
                payload: serde_json::json!({"stop_reason":"stop"}),
            },
        )
        .unwrap();
        assert!(!lock_std_mutex(&state.provider_streams).contains_key("full"));
        let frame = frames.try_recv().unwrap();
        let cancellation: serde_json::Value = serde_json::from_slice(&frame.line).unwrap();
        assert_eq!(cancellation["method"], methods::PROVIDER_CANCEL);
        assert_eq!(cancellation["params"]["stream_id"], "full");
    }

    #[test]
    fn late_events_for_an_ended_stream_do_not_close_the_connection() {
        let (events, _) = broadcast::channel(8);
        let (mut state, _frames) = super::super::tests::protocol_read_state_for_test(
            ManifestContributions::default(),
            events,
        );
        write_std_lock(&state.protocol).version = EXTENSION_API_VERSION_0_3.into();
        state.provider_registry = Some(Arc::new(ExtensionProviderRegistry::new()));
        // Streams 1 and 2 were issued; 1 has since been cancelled by the host.
        state.next_provider_stream_id.store(3, Ordering::Release);
        let (sender, mut receiver) = mpsc::channel(1);
        lock_std_mutex(&state.provider_streams).insert(
            "provider-1-2".into(),
            ProviderStreamIngress {
                delegate: None,
                request_hooks: None,
                sender,
                next_sequence: 0,
                terminal: false,
            },
        );
        let event = |stream_id: &str, sequence| api_v04::ProviderStreamEvent {
            stream_id: stream_id.into(),
            sequence,
            kind: "started".into(),
            payload: serde_json::json!({"response_id":"native"}),
        };
        dispatch_provider_stream_event(&state, event("provider-1-1", 7)).unwrap();
        // The other stream on the connection keeps working.
        dispatch_provider_stream_event(&state, event("provider-1-2", 0)).unwrap();
        assert_eq!(receiver.try_recv().unwrap().stream_id, "provider-1-2");
        // Identifiers this connection never issued are still a protocol error.
        for stream_id in [
            "provider-1-0",
            "provider-1-3",
            "provider-1-01",
            "provider-1-+1",
            "provider-2-1",
            "other",
        ] {
            assert_eq!(
                dispatch_provider_stream_event(&state, event(stream_id, 0)).unwrap_err(),
                "provider stream event references an unknown stream",
                "{stream_id}"
            );
        }
    }
}

#[cfg(test)]
mod portable_tool_schema_tests {
    use super::make_request_portable;
    use crate::extension_api_v04 as api_v04;
    use serde_json::json;

    #[test]
    fn fractional_tool_schema_constants_no_longer_fail_the_request() {
        let mut request = json!({
            "system": "keep",
            "tools": [{
                "name": "web_search",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "timeout_seconds": {"type": "number", "minimum": 0.1, "maximum": 20},
                        "step": {"type": "number", "multipleOf": 0.5, "default": 2.0},
                        "mode": {"enum": [1, 2.0]}
                    },
                    "required": ["timeout_seconds"]
                }
            }]
        });
        assert!(
            api_v04::portable_json(&request).is_err(),
            "fixture must start non-portable"
        );
        make_request_portable(&mut request);
        api_v04::portable_json(&request).unwrap();
        let properties = &request["tools"][0]["parameters"]["properties"];
        assert_eq!(
            properties["timeout_seconds"],
            json!({"type": "number", "maximum": 20})
        );
        assert_eq!(properties["step"], json!({"type": "number", "default": 2}));
        assert_eq!(properties["mode"], json!({"enum": [1, 2]}));
        assert_eq!(
            request["tools"][0]["parameters"]["required"],
            json!(["timeout_seconds"])
        );
        assert_eq!(request["system"], "keep");
    }

    #[test]
    fn an_array_with_an_unportable_number_is_dropped_whole_never_pruned() {
        let mut request = json!({"tools": [{"parameters": {"properties": {
            "only_fractions": {"enum": [0.25, 0.5]},
            "mixed": {"enum": [1, 1.5, 2]},
            "nested": {"enum": [[1, 0.5]]},
            "examples_ok": {"examples": [1, 2.0]}
        }}}]});
        make_request_portable(&mut request);
        api_v04::portable_json(&request).unwrap();
        let properties = &request["tools"][0]["parameters"]["properties"];
        assert_eq!(properties["only_fractions"], json!({}));
        assert_eq!(properties["mixed"], json!({}));
        assert_eq!(properties["nested"], json!({}));
        assert_eq!(properties["examples_ok"], json!({"examples": [1, 2]}));
    }

    #[test]
    fn a_whole_number_temperature_is_sent_and_a_fractional_one_stays_refused() {
        let mut gate = json!({"temperature": 0.0, "tools": []});
        make_request_portable(&mut gate);
        assert_eq!(gate["temperature"], json!(0));
        api_v04::portable_json(&gate).unwrap();
        let mut fractional = json!({"temperature": 0.5, "tools": []});
        make_request_portable(&mut fractional);
        assert_eq!(fractional["temperature"], json!(0.5));
        assert!(api_v04::portable_json(&fractional).is_err());
    }

    #[test]
    fn numbers_elsewhere_stay_strict() {
        let mut request = json!({"max_output_tokens": 0.5, "messages": [{"x": 1.5}], "tools": []});
        make_request_portable(&mut request);
        assert!(api_v04::portable_json(&request).is_err());
        assert_eq!(request["messages"][0]["x"], json!(1.5));
    }

    #[test]
    fn oversized_integers_and_deep_nesting_are_not_hidden() {
        let mut request = json!({"tools": [{"parameters": {"maximum": 9007199254740993_i64}}]});
        make_request_portable(&mut request);
        assert_eq!(request["tools"][0]["parameters"], json!({}));
        let mut deep = json!(1);
        for _ in 0..40 {
            deep = json!({ "x": deep });
        }
        let mut request = json!({"tools": [{"parameters": deep}]});
        make_request_portable(&mut request);
        assert!(api_v04::portable_json(&request).is_err());
    }
}
