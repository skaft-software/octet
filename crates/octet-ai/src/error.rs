//! Error taxonomy and diagnostic types.

use serde::{Deserialize, Serialize};

/// Provider-observed progress at the moment a provider stream fails.
///
/// These are the raw wire counts the client actually observed: provider
/// frames before protocol decoding, canonical events after decoding, and the
/// retained content bytes. They are diagnostic only and never affect retry
/// policy; they exist so that a mid-stream failure ("the response died after
/// 90 seconds") can be distinguished from a request that never produced
/// anything.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamProgress {
    /// Raw provider frames observed before protocol decoding.
    pub provider_events: usize,
    /// Canonical stream events decoded before the failure.
    pub decoded_events: usize,
    /// Content bytes retained in canonical parts at the time of failure.
    pub content_bytes: usize,
    /// Bytes held in compatibility buffers at the time of failure.
    pub buffered_bytes: usize,
    /// Whether at least one response-body byte was observed.
    pub first_body_seen: bool,
    /// Elapsed milliseconds from stream start until the failure.
    pub elapsed_ms: u64,
    /// Elapsed milliseconds from stream start until the last provider event.
    /// `None` means the stream failed before any provider event arrived.
    pub last_event_ms: Option<u64>,
}

/// Main error type for all octet-ai operations.
#[derive(Debug, thiserror::Error)]
pub enum AiError {
    /// Configuration error.
    #[error("Config error: {0}")]
    Config(#[from] ConfigError),
    /// Authentication or credential resolution error.
    #[error("Auth error: {0}")]
    Auth(#[from] AuthError),
    /// OpenRouter Batch API request or query validation error.
    #[error("Batch error: {0}")]
    Batch(#[from] crate::batch::BatchError),
    /// Input validation error.
    #[error("Validation error: {0}")]
    Validation(#[from] ValidationError),
    /// Request uses a capability unsupported by the model/protocol.
    #[error("Unsupported error: {0}")]
    Unsupported(#[from] UnsupportedError),
    /// A deferred poll was refused before any provider work.
    #[error("Deferred poll: {0}")]
    Deferred(#[from] crate::deferred::DeferredPollRefusalKind),
    /// Non-2xx HTTP response from provider.
    #[error("HTTP error: {0}")]
    Http(#[from] HttpError),
    /// Transport/connection/network error.
    #[error("{0}")]
    Transport(#[from] TransportError),
    /// Positively classified transient connection failure before request send.
    /// Unlike generic Connect errors, this excludes unclassified DNS, TLS,
    /// certificate and configuration failures. It never describes an accepted
    /// request and does not authorize replay of post-send work.
    #[error("{0}")]
    NetworkUnavailable(TransportError),
    /// The TLS handshake refused the server's certificate. This is neither a
    /// connection problem nor transient: no retry changes which certificate
    /// authorities this machine trusts. The message says what to do.
    #[error("{0}")]
    CertificateRejected(TransportError),
    /// Provider error frame inside a 2xx stream.
    #[error("Provider error: {0}")]
    Provider(#[from] ProviderError),
    /// Native Responses `response.failed` terminal, not an arbitrary error frame.
    /// This provenance alone does not authorize retry or establish zero usage.
    #[error("Provider error: {0}")]
    ResponsesFailed(ProviderError),
    /// JSON/UTF-8 decoding error.
    #[error("Decode error: {0}")]
    Decode(#[from] DecodeError),
    /// Pricing calculation error.
    #[error("Pricing error: {0}")]
    Pricing(#[from] PricingError),
    /// Stream protocol state machine violation.
    #[error("Stream protocol error: {0}")]
    StreamProtocol(#[from] StreamProtocolError),
    /// A failure mid-provider-stream, annotated with how far the response
    /// had progressed before it died.
    #[error("{inner}")]
    StreamFailure {
        /// The underlying failure that ended the stream.
        inner: Box<AiError>,
        /// Provider-observed progress at the time of the failure.
        progress: StreamProgress,
    },
    /// The request was canceled by dropping the stream.
    #[error("Request canceled")]
    Canceled,
}

/// HTTP non-2xx error.
#[derive(Debug, thiserror::Error)]
#[error("HTTP {status} (request_id: {request_id:?}): {body_snippet:?}")]
pub struct HttpError {
    /// HTTP status code.
    pub status: http::StatusCode,
    /// Provider-supplied request identifier.
    pub request_id: Option<String>,
    /// Retry-after duration if supplied by the provider.
    pub retry_after: Option<std::time::Duration>,
    /// Provider-specific error code.
    pub provider_code: Option<String>,
    /// Host-authored diagnostic for the response, not remote body contents.
    pub body_snippet: Option<String>,
    /// Hint indicating if the request is safe to retry (pre-first-byte).
    pub retryable: bool,
    /// Host classification: the response body words a lasting quota denial
    /// ("quota exceeded", "insufficient_quota") rather than a windowed
    /// throttle. Carries no provider text. The HTTP client sets it before it
    /// replaces the provider's message, so retry policy reads the
    /// classification and never the message.
    pub quota_denied: bool,
}

impl HttpError {
    /// All HTTP 5xx statuses, with permanent provider codes vetoed.
    /// Only host-qualified finite replacement policy may use this broader hint;
    /// it is not evidence of nonacceptance and ignores the legacy retryable flag.
    pub fn is_transient_server_error(&self) -> bool {
        self.status.is_server_error()
            && !self
                .provider_code
                .as_deref()
                .is_some_and(permanent_provider_code)
    }

    /// Checks if the error is safe to retry.
    pub fn is_safe_to_retry(&self) -> bool {
        self.retryable
            && !self
                .provider_code
                .as_deref()
                .is_some_and(permanent_provider_code)
            && !self.quota_denied
            && Self::transient_generation_status(self.status)
    }

    // Pi compatibility: packages/ai/src/utils/retry.ts:47 (fb62c069b).
    // Status eligibility does not establish nonacceptance or zero usage.
    pub(crate) fn transient_generation_status(status: http::StatusCode) -> bool {
        matches!(
            status.as_u16(),
            408 | 429 | 500 | 502 | 503 | 504 | 520 | 524 | 525
        )
    }
}

/// Why a provider refused the audio in a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioRejection {
    /// One recording is too short to use.
    TooShort,
    /// One recording is too long or too large.
    TooLarge,
    /// The recordings are too large together; each may be usable alone.
    CombinedTooLarge,
    /// One recording could not be decoded.
    Unreadable,
}

/// Host-authored stand-in for `audio_too_large` with the combined-limit message,
/// because redaction drops the message that tells the two limits apart.
pub(crate) const COMBINED_AUDIO_TOO_LARGE: &str = "combined_audio_too_large";

impl AudioRejection {
    /// OpenAI Responses refuses audio with these codes, as a 400 or inside the
    /// stream. Both size limits share one code; only this exact message is the
    /// combined limit.
    pub(crate) fn from_code(code: &str, message: Option<&str>) -> Option<Self> {
        Some(match code {
            COMBINED_AUDIO_TOO_LARGE => Self::CombinedTooLarge,
            "audio_too_large"
                if message.map(str::trim) == Some("The combined audio input is too large.") =>
            {
                Self::CombinedTooLarge
            }
            "audio_too_large" => Self::TooLarge,
            "audio_too_short" => Self::TooShort,
            "invalid_audio"
            | "invalid_audio_data"
            | "invalid_audio_format"
            | "missing_audio_sample_rate" => Self::Unreadable,
            _ => return None,
        })
    }

    /// Classifies a request failure. `None` when audio was not the reason.
    pub fn from_error(error: &AiError) -> Option<Self> {
        match error {
            AiError::StreamFailure { inner, .. } => Self::from_error(inner),
            AiError::Http(error) if error.status == http::StatusCode::BAD_REQUEST => {
                Self::from_code(error.provider_code.as_deref()?, None)
            }
            AiError::Provider(error) | AiError::ResponsesFailed(error) => {
                Self::from_code(error.code.as_deref()?, Some(&error.message))
            }
            _ => None,
        }
    }
}

pub(crate) fn permanent_provider_code(code: &str) -> bool {
    matches!(
        code,
        "server_is_overloaded"
            | "slow_down"
            | "invalid_prompt"
            | "bio_policy"
            | "cyber_policy"
            | "misalignment_policy_violation"
            | "invalid_request_error"
            | "invalid_api_key"
            | "authentication_error"
            | "unauthorized"
            | "permission_denied"
            | "forbidden"
            | "not_found"
            | "model_not_found"
            | "insufficient_quota"
            | "usage_not_included"
            | "billing_not_active"
            | "account_deactivated"
            | "organization_deactivated"
            | "billing_hard_limit_reached"
            | "quota_exceeded"
            | "context_length_exceeded"
    ) || code
        .parse::<u16>()
        .ok()
        .is_some_and(|status| (400..500).contains(&status) && status != 408 && status != 429)
}

/// Recognizes token/context exhaustion without retaining provider prose.
#[doc(hidden)]
pub fn mentions_context_limit(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    [
        "context window exceeded",
        "context window exceeds",
        "context length exceeded",
        "context_length_exceeded",
        "model_context_window_exceeded",
        "maximum context length",
        "exceeds the context window",
        "exceeds model's maximum context length",
        "too many tokens",
        "token limit",
        "prompt is too long",
        "input is too long",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

/// Recognizes a lasting quota denial by wording without retaining provider prose.
// Pi compatibility: packages/ai/src/utils/retry.ts:20,22 (a00a5048d).
pub(crate) fn mentions_quota_denial(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    text.contains("quota exceeded") || text.contains("insufficient_quota")
}

/// Network/connection error.
#[derive(Debug, thiserror::Error)]
#[error("Transport error in {phase:?} (timeout: {timeout}): {message}")]
pub struct TransportError {
    /// The phase during which the failure occurred.
    pub phase: TransportPhase,
    /// Whether the error was a timeout.
    pub timeout: bool,
    /// Sanitized error message. Never contains credentials/URL userinfo.
    pub message: String,
}

/// What to tell the user when `error` is a TLS handshake that refused the
/// server's certificate, and `None` for every other failure.
///
/// octet trusts the operating system's certificate store and its bundled
/// public roots. A certificate signed by anything else, such as by a
/// TLS-inspecting proxy or a gateway with a private certificate authority,
/// fails here before any request is sent, so "could not connect" would send the
/// user looking at their network instead of their trust store. The match is on
/// the typed rustls error, never on error text.
pub fn certificate_rejection(error: &(dyn std::error::Error + 'static)) -> Option<&'static str> {
    let mut cause = Some(error);
    // Error chains are short; the bounds only guard against a cyclic one.
    for _ in 0..8 {
        let current = cause?;
        if let Some(rustls::Error::InvalidCertificate(reason)) = handshake_error(current) {
            return Some(match reason {
                rustls::CertificateError::UnknownIssuer => {
                    "the server's certificate is not signed by a certificate authority this \
                     machine trusts; add that authority to the operating system's trust \
                     store, or set SSL_CERT_FILE to a PEM bundle that contains it"
                }
                _ => "the server's certificate failed verification",
            });
        }
        cause = current.source();
    }
    None
}

/// The rustls error `error` is or wraps. A handshake failure arrives inside an
/// `io::Error`, and reqwest's connector wraps that in a second one; neither
/// exposes what it wraps through `source()`, only through `get_ref()`.
fn handshake_error<'a>(error: &'a (dyn std::error::Error + 'static)) -> Option<&'a rustls::Error> {
    if let Some(tls) = error.downcast_ref::<rustls::Error>() {
        return Some(tls);
    }
    let mut wrapped = error.downcast_ref::<std::io::Error>()?.get_ref()?;
    for _ in 0..8 {
        if let Some(tls) = wrapped.downcast_ref::<rustls::Error>() {
            return Some(tls);
        }
        wrapped = wrapped.downcast_ref::<std::io::Error>()?.get_ref()?;
    }
    None
}

/// Only OS-typed transient failures qualify; error text is never a classifier.
pub(crate) fn transient_connection_io(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::NetworkDown
            | std::io::ErrorKind::NetworkUnreachable
            | std::io::ErrorKind::HostUnreachable
            | std::io::ErrorKind::TimedOut
    )
}

/// Phases of request execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransportPhase {
    /// DNS, TCP, or TLS connection establishment before a request is accepted.
    Connect,
    /// Sending the request or waiting for response headers. The provider may
    /// already have accepted the request, so replay is not inherently safe.
    ResponseHeaders,
    /// Streaming/reading the response body.
    Body,
}

/// Provider-native error payload from a successful stream/response body.
#[derive(Debug, thiserror::Error)]
#[error("Provider error (code: {code:?}, kind: {kind:?}): {message}")]
pub struct ProviderError {
    /// Provider error code.
    pub code: Option<String>,
    /// Provider error category/type.
    pub kind: Option<String>,
    /// Error message.
    pub message: String,
    /// Request identifier.
    pub request_id: Option<String>,
}

// Pi compatibility: packages/ai/src/utils/retry.ts:49-50 (0888fd79a).
#[doc(hidden)]
pub fn mentions_rate_ramp(message: &str) -> bool {
    message
        .to_ascii_lowercase()
        .contains("rate increased too quickly")
}

impl ProviderError {
    /// Typed code/kind retry veto, except a slow_down explicitly describing a rate ramp.
    /// Includes pinned Responses overload denials (`server_is_overloaded`,
    /// `slow_down`), not ordinary transient `overloaded_error`.
    pub fn is_permanent(&self) -> bool {
        self.code
            .as_deref()
            .into_iter()
            .chain(self.kind.as_deref())
            .any(|code| {
                permanent_provider_code(code)
                    && !(code == "slow_down" && mentions_rate_ramp(&self.message))
            })
    }
}

/// Stream protocol state machine violations.
#[non_exhaustive]
#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StreamProtocolError {
    /// Missing `Started` event.
    #[error("Missing Started event")]
    MissingStart,
    /// Duplicate `Started` event.
    #[error("Duplicate Started event")]
    DuplicateStart,
    /// Missing `Finished` event at stream end.
    #[error("Missing Finished event")]
    MissingFinish,
    /// Event received after the `Finished` event.
    #[error("Event received after Finished event")]
    EventAfterFinish,
    /// Stream part was not balanced (e.g. missing end event).
    #[error("Unbalanced part at index {index}")]
    UnbalancedPart {
        /// Canonical part index.
        index: usize,
    },
    /// Stream closed prematurely.
    #[error("Premature end-of-file")]
    PrematureEof,
    /// The provider stream died and the route offers no primitive to resume
    /// that exact generation, or the bounded reconnect budget was spent. The
    /// assistant turn is incomplete: the partial output must not be treated as
    /// a finished response. The transport never replays the request: a host
    /// may separately admit a qualified fresh inference under its replacement
    /// budget and unknown-usage accounting policy.
    #[error(
        "Provider stream was interrupted and could not be resumed (reconnect attempts: {attempts}, visible output: {visible_output}): {detail}; the turn is incomplete"
    )]
    ResponseNotResumable {
        /// Bounded reconnect attempts spent before giving up.
        attempts: u32,
        /// Whether consumer-visible output had already been forwarded.
        visible_output: bool,
        /// Bounded, credential-redacted cause of the interruption.
        detail: String,
    },
    /// Unexpected event type received.
    #[error("Unexpected event: {0}")]
    UnexpectedEvent(String),
}

/// Description of unsupported capabilities.
#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnsupportedError {
    /// Video requires native support or image input for frame sampling.
    #[error("Video input requires native video or image input support")]
    Video,
    /// A media refusal annotated by the selected host-owned route.
    #[error(
        "provider {provider} model {model}: {capability}; select a compatible model or format"
    )]
    MediaRoute {
        /// Selected endpoint identifier.
        provider: String,
        /// Selected wire model identifier.
        model: String,
        /// Unsupported media capability.
        capability: Box<UnsupportedError>,
    },
    /// The model's stream is produced by its own extension process; the host
    /// has no wire request or response codec for it.
    #[error("The model's stream is owned by its extension process")]
    ExtensionStream,
    /// Images are not supported by the model or protocol.
    #[error("Image input is unsupported")]
    Image,
    /// Audio input is not supported.
    #[error("Audio input is unsupported")]
    Audio,
    /// PDF document input is not supported by the model or protocol.
    #[error("PDF input is unsupported")]
    Document,
    /// Audio output is not supported.
    #[error("Audio output is unsupported")]
    AudioOutput,
    /// Tools are not supported.
    #[error("Tools are unsupported")]
    Tools,
    /// Specific tool choice configuration is not supported.
    #[error("Tool choice configuration is unsupported")]
    ToolChoice,
    /// Reasoning is not supported.
    #[error("Reasoning is unsupported")]
    Reasoning,
    /// The requested reasoning execution mode is not available on this route.
    #[error("Reasoning mode is unsupported")]
    ReasoningMode,
    /// Reasoning continuation state is incompatible with the target protocol or model.
    #[error(
        "Reasoning state mismatch: have {have:?} model {have_model:?}, want {want:?} model {want_model:?}"
    )]
    ReasoningStateMismatch {
        /// The protocol of the reasoning state.
        have: crate::types::Protocol,
        /// The source model of the reasoning state.
        have_model: crate::types::ModelId,
        /// The target protocol.
        want: crate::types::Protocol,
        /// The target model.
        want_model: crate::types::ModelId,
    },
    /// Provider media references are not supported.
    #[error("Provider media references are unsupported")]
    ProviderMediaRef,
    /// Media within tool results is not supported.
    #[error("Media in tool results is unsupported")]
    ToolResultMedia,
    /// Structured output formats are not supported.
    #[error("Structured output format is unsupported")]
    StructuredOutput,
    /// A required constrained-sampling request cannot be honored.
    #[error("Constrained sampling: {0}")]
    ConstrainedSampling(String),
    /// Custom stop sequences are not supported by the target protocol.
    #[error("Stop sequences are unsupported")]
    StopSequences,
    /// The provider switched to a fallback model after content had already
    /// streamed, so the response cannot be represented as one assistant turn.
    #[error("Provider performed an unsupported mid-output model fallback")]
    MidOutputModelFallback,
    /// Responses continuation/replay options are not supported by other
    /// protocols.
    #[error("Responses request options are unsupported")]
    ResponsesOptions,
    /// The selected route does not declare the Responses `service_tier`
    /// request field.
    #[error("Responses service tier is unsupported on this route")]
    ServiceTier,
    /// The selected route does not declare the Responses computer-use tool.
    ///
    /// The codec carries the protocol only; declaring the tool is an endpoint
    /// declaration and a route without it fails closed rather than silently
    /// dropping the caller's declaration.
    #[error("Responses computer use is unsupported on this route")]
    ComputerUse,
    /// The selected transport cannot park or poll deferred provider responses.
    ///
    /// Failing closed is deliberate: a transport that cannot resume a
    /// provider-parked turn must never fabricate a completed response or
    /// silently re-send the generation request.
    #[error("Deferred provider responses are unsupported on this transport")]
    Deferred,
}

/// Configuration loading or resolution error.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// Configuration parsing failure.
    #[error("Parse error: {0}")]
    Parse(String),
    /// Local video frame preparation failed before request encoding.
    #[error("{0}")]
    VideoPreparation(#[from] crate::video::VideoPreparationError),
    /// An extension provider hook refused or could not complete a request.
    /// The text is host-authored and already names the hook and extension.
    #[error("{0}")]
    ExtensionHook(String),
    /// Duplicate endpoint registration.
    #[error("Duplicate endpoint registered: {0:?}")]
    DuplicateEndpoint(crate::types::EndpointId),
    /// Duplicate model registration.
    #[error("Duplicate model registered: {0:?}")]
    DuplicateModel(crate::types::ModelId),
    /// Model references an unknown endpoint.
    #[error("Unknown endpoint referenced: {0:?}")]
    UnknownEndpoint(crate::types::EndpointId),
    /// Model resolution failure.
    #[error("Unknown model: {}", .0.0)]
    UnknownModel(crate::types::ModelId),
    /// Image-generation model resolution failure.
    #[error("Unknown image model: {provider}/{model}")]
    UnknownImageModel {
        /// Provider id the caller selected.
        provider: String,
        /// Image model id the caller selected.
        model: String,
    },
    /// Environment variable not set.
    #[error("Missing environment variable: {0}")]
    MissingEnv(String),
    /// Environment variable contained a value that is not valid Unicode.
    #[error("Invalid environment variable: {0}")]
    InvalidEnv(String),
    /// Environment variable value exceeded the accepted byte limit.
    #[error("Environment variable {var} exceeds the {max_bytes}-byte limit")]
    EnvironmentValueTooLarge {
        /// Name of the environment variable.
        var: String,
        /// Maximum accepted value size in bytes.
        max_bytes: usize,
    },
    /// Credential resolver is missing for dynamic auth.
    #[error("Missing credential resolver: {0}")]
    MissingCredentialResolver(String),
    /// Ordinary header collides with the auth header name.
    #[error("Authentication header collision: {0}")]
    AuthHeaderCollision(http::HeaderName),
    /// Invalid header name or value.
    #[error("Invalid header format: {0}")]
    InvalidHeader(String),
    /// A runtime hook tried to touch a reserved authentication/framing header.
    #[error("Reserved header cannot be transformed by a runtime hook: {0}")]
    ReservedHeader(http::HeaderName),
    /// Base URL violates the absolute trailing-slash constraint.
    #[error("Invalid base URL: {0}")]
    InvalidBaseUrl(String),
    /// Reasoning configuration is invalid for this model.
    #[error("Invalid reasoning configuration for model {0:?}")]
    InvalidReasoningConfig(crate::types::ModelId),
    /// Pricing configuration is invalid.
    #[error("Invalid pricing configuration for model {0:?}")]
    InvalidPricing(crate::types::ModelId),
    /// Model limits or names are invalid.
    #[error("Invalid model configuration for model {0:?}")]
    InvalidModel(crate::types::ModelId),
    /// Endpoint timeout is zero.
    #[error("Invalid timeout for endpoint {0:?}")]
    InvalidTimeout(crate::types::EndpointId),
}

impl ConfigError {
    /// Helper constructor to create a Parse config error.
    pub fn parse(msg: impl Into<String>) -> Self {
        Self::Parse(msg.into())
    }
}

/// Authentication and credential resolution failures.
#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    /// A dynamic resolver failed. Details are intentionally not retained because
    /// third-party resolver errors may contain credentials.
    #[error("Credential resolution failed")]
    Resolve,
    /// Credential-service connection failed before transmitting a refresh request.
    /// This does not authorize replay of an accepted token-rotation request.
    #[error("Credential service unavailable before request transmission")]
    Unavailable,
    /// An environment-backed credential was not available.
    #[error("Credential environment variable is missing: {0}")]
    MissingEnvironment(String),
    /// An environment-backed credential exceeded the accepted byte limit.
    #[error("Credential environment variable {var} exceeds the {max_bytes}-byte limit")]
    EnvironmentValueTooLarge {
        /// Name of the environment variable.
        var: String,
        /// Maximum accepted value size in bytes.
        max_bytes: usize,
    },
    /// A credential could not be represented as an HTTP header value.
    #[error("Credential contains invalid HTTP header bytes")]
    InvalidHeaderValue,
    /// Handshake rejected credentials.
    #[error("Invalid credentials supplied")]
    InvalidCredential,
}

/// Request/conversation semantic validation failures.
#[derive(Debug, thiserror::Error)]
pub enum ValidationError {
    /// A bounded request cannot contain the accumulated encoded media/text.
    #[error("provider {provider} model {model}: encoded request exceeds {limit} bytes; start a fresh session with fewer or smaller attachments, or use a provider file reference")]
    RequestBytes {
        /// Selected endpoint.
        provider: String,
        /// Wire model.
        model: String,
        /// Encoded request ceiling.
        limit: usize,
    },
    /// Tool result was sent with no matching tool call.
    #[error("Orphan tool result for call ID {0:?}")]
    OrphanToolResult(crate::types::ToolCallId),
    /// Required tool call has no matching result.
    #[error("Missing tool result for call ID {0:?}")]
    MissingToolResult(crate::types::ToolCallId),
    /// Tool arguments do not parse as a JSON object.
    #[error("Tool arguments are not a JSON object for call ID {0:?}")]
    ToolArgumentsNotObject(crate::types::ToolCallId),
    /// Tool schema definition is malformed.
    #[error("Invalid tool schema: {0}")]
    InvalidToolSchema(String),
    /// Output schema definition is malformed.
    #[error("Invalid output schema: {0}")]
    InvalidOutputSchema(String),
    /// Structured output format name is malformed.
    #[error("Invalid output format name: {0}")]
    InvalidOutputFormatName(String),
    /// Audio output voice name/reference is empty.
    #[error("Audio output voice must not be empty")]
    InvalidAudioVoice,
    /// Requested output token limit exceeds model capability.
    #[error("Invalid max output tokens requested: {requested}, model max: {model_max}")]
    InvalidMaxOutputTokens {
        /// Requested token budget.
        requested: u64,
        /// Model spec limit.
        model_max: u64,
    },
    /// Requested temperature is invalid.
    #[error("Temperature must be finite and between 0.0 and 2.0")]
    InvalidTemperature,
    /// Requested reasoning budget is out of range.
    #[error("Reasoning budget is out of range")]
    ReasoningBudgetOutOfRange,
}

/// JSON/UTF-8 decoding errors.
#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    /// JSON parsing failure.
    #[error("JSON decode error: {0}")]
    Json(String),
    /// String is not valid UTF-8.
    #[error("Invalid UTF-8 sequence")]
    InvalidUtf8,
    /// Base64 decoding failure.
    #[error("Invalid Base64 sequence")]
    InvalidBase64,
    /// Tool arguments exceeded MAX_TOOL_ARGUMENT_BYTES.
    #[error("Tool arguments too large")]
    ToolArgumentsTooLarge,
    /// Aggregate streamed assistant content exceeded its hard byte limit.
    #[error("Streamed response content is too large")]
    ResponseTooLarge,
    /// One response emitted too many stream events.
    #[error("Streamed response emitted too many events")]
    TooManyStreamEvents,
    /// One response emitted too many independently indexed content parts.
    #[error("Streamed response emitted too many content parts")]
    TooManyResponseParts,
    /// Body exceeded MAX_COMPLETED_BODY_BYTES.
    #[error("Body too large")]
    BodyTooLarge,
    /// Counter subtraction underflowed during token normalisation.
    #[error("Usage underflow in token counting")]
    UsageUnderflow,
    /// Mandatory provider field is invalid or missing.
    #[error("Invalid provider field: {0}")]
    InvalidProviderField(String),
}

/// Pricing/cost calculation errors.
#[derive(Debug, thiserror::Error)]
pub enum PricingError {
    /// Overflow during cost summation/multiplication.
    #[error("Pricing arithmetic overflow")]
    ArithmeticOverflow,
    /// Contradictory token buckets.
    #[error("Invalid usage buckets for pricing")]
    InvalidUsageBuckets,
}

/// Lossy-mode diagnostic info.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Diagnostic {
    /// Diagnostic code.
    pub code: String,
    /// Detailed diagnostic message.
    pub message: String,
}

impl Diagnostic {
    pub(crate) fn dropped_reasoning_state() -> Self {
        Self {
            code: "dropped_reasoning_state".into(),
            message: "Reasoning cannot be replayed on the target model".into(),
        }
    }
}

#[cfg(test)]
mod tests;
