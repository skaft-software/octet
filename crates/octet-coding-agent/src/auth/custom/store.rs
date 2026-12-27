#![allow(missing_docs)]

//! File-backed custom endpoint store at `~/.octet/credentials/custom.json`.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use octet_ai::discovery::DiscoveryMetadataSource;
use octet_ai::types::ReasoningOptions;
use octet_ai::CacheCompatibility;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

const MAX_CREDENTIAL_BYTES: usize = 1024 * 1024;
const MAX_MODEL_CACHE_BYTES: usize = 8 * 1024 * 1024;
const REGISTRY_VERSION: u8 = 1;
const LEGACY_PROVIDER_ID: &str = "custom-openai";

fn cache_modified_is_stale(modified: std::time::SystemTime, max_age: std::time::Duration) -> bool {
    modified.elapsed().map_or(true, |age| age >= max_age)
}

fn cache_path_component(provider_id: &str) -> String {
    // File-name sanitization is lossy (`a/b` and `a:b` would both become
    // `a_b`). Bind every non-legacy cache name to the complete source ID.
    let readable = provider_id
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_') {
                character
            } else {
                '_'
            }
        })
        .take(64)
        .collect::<String>();
    let readable = if readable.is_empty() {
        "provider"
    } else {
        &readable
    };
    let digest = Sha256::digest(provider_id.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!("{readable}-{digest}")
}

/// Configuration for one custom OpenAI-compatible endpoint.
#[derive(Clone, Serialize, Deserialize)]
pub struct CustomCredential {
    /// Base URL of the endpoint (must end with `/`).
    pub base_url: String,
    /// Bearer token or API key, if any. Empty string means no auth.
    #[serde(default)]
    pub api_key: String,
    /// The on-wire model name to use (single-model legacy format).
    /// When `models` is present, this is ignored.
    #[serde(default)]
    pub api_name: String,
    /// Extra static headers to send with every request.
    #[serde(default)]
    pub headers: Vec<HeaderEntry>,
    /// Multi-model configuration. When present, supersedes `api_name`.
    #[serde(default)]
    pub models: Vec<CustomModel>,
    /// When true (the default), octet calls GET /v1/models on the endpoint at
    /// startup to discover models. Set to false only when an endpoint cannot
    /// provide a usable `/v1/models`.
    #[serde(default = "default_auto_discover")]
    pub auto_discover: bool,
}

/// Authentication configuration for a registry provider.
///
/// Static API keys remain accepted in [`CustomCredential`] for compatibility,
/// but new configurations should reference an environment variable instead.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CustomAuthConfig {
    /// Do not send an Authorization header.
    None,
    /// Read a bearer token from an environment variable at runtime.
    BearerEnv {
        /// Environment variable containing the bearer token.
        var: String,
    },
}

/// Wire protocol a registry provider speaks at its `base_url`.
///
/// Chat Completions remains the default, so existing registries are unchanged.
/// The other two let an Anthropic- or Responses-compatible gateway (or a local
/// benchmark mock) be addressed without redirecting a built-in provider.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CustomProviderApi {
    /// OpenAI Chat Completions (`POST <base>/chat/completions`).
    #[default]
    #[serde(rename = "openai-completions", alias = "openai-chat")]
    OpenAiCompletions,
    /// OpenAI Responses (`POST <base>/responses`).
    #[serde(rename = "openai-responses")]
    OpenAiResponses,
    /// Anthropic Messages (`POST <base>/messages`); a key is sent as `x-api-key`.
    #[serde(rename = "anthropic-messages")]
    AnthropicMessages,
}

impl CustomProviderApi {
    /// Whether this is the default Chat Completions protocol.
    pub fn is_default(&self) -> bool {
        *self == Self::OpenAiCompletions
    }

    /// The model protocol requests to this provider use.
    pub fn protocol(self) -> octet_ai::Protocol {
        match self {
            Self::OpenAiCompletions => octet_ai::Protocol::OpenAiChat,
            Self::OpenAiResponses => octet_ai::Protocol::OpenAiResponses,
            Self::AnthropicMessages => octet_ai::Protocol::AnthropicMessages,
        }
    }
}

/// A gateway whose own metadata route octet knows how to read.
///
/// Setup records this so later refreshes keep reading that route. Without it,
/// a gateway whose `GET /models` publishes bare ids would lose every limit the
/// first setup discovered, and its models would drop out of the catalog.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CustomProviderKind {
    /// A LiteLLM proxy, which reports limits and prices at `model/info`.
    #[serde(rename = "litellm")]
    LiteLlm,
}

/// One named provider in the custom endpoint registry.
#[derive(Clone, Serialize, Deserialize)]
pub struct CustomProvider {
    /// Human-facing provider name used in the model picker and status output.
    #[serde(default)]
    pub label: String,
    /// Core OpenAI-compatible endpoint configuration.
    #[serde(flatten)]
    pub credential: CustomCredential,
    /// Wire protocol spoken at `base_url`; Chat Completions when omitted.
    #[serde(default, skip_serializing_if = "CustomProviderApi::is_default")]
    pub api: CustomProviderApi,
    /// Gateway whose own metadata route discovery should read, when octet
    /// knows one. Omitted for a plain OpenAI-compatible endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<CustomProviderKind>,
    /// Optional authentication strategy. When omitted, the compatibility
    /// `api_key` field is used if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<CustomAuthConfig>,
    /// Optional provider-specific environment variable for a bearer token.
    /// This is a compact alternative to the `auth` object.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// Optional prompt-cache compatibility controls for this provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache: Option<CacheCompatibility>,
    /// Maximum time to wait for initial response headers from a cold endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup_timeout_secs: Option<u64>,
    /// Opt into the bounded HTTP/SSE lifecycle feedback extension for this
    /// OpenAI-compatible endpoint. Ordinary endpoint behavior is unchanged
    /// unless this is explicitly enabled.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lifecycle_feedback: bool,
}

impl CustomProvider {
    /// Wrap a compatibility credential as a named provider configuration.
    #[cfg(test)]
    pub fn from_credential(credential: CustomCredential) -> Self {
        Self {
            label: String::new(),
            credential,
            api: CustomProviderApi::default(),
            kind: None,
            auth: None,
            api_key_env: None,
            cache: None,
            startup_timeout_secs: None,
            lifecycle_feedback: false,
        }
    }
}

impl fmt::Debug for CustomProvider {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CustomProvider")
            .field("label", &self.label)
            .field("credential", &self.credential)
            .field("api", &self.api)
            .field("kind", &self.kind)
            .field("auth", &self.auth)
            .field("api_key_env", &self.api_key_env)
            .field("cache", &self.cache)
            .field("startup_timeout_secs", &self.startup_timeout_secs)
            .field("lifecycle_feedback", &self.lifecycle_feedback)
            .finish()
    }
}

/// Unified multi-provider custom endpoint configuration.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CustomRegistry {
    /// Schema version of this registry.
    #[serde(default = "default_registry_version")]
    pub version: u8,
    /// Providers keyed by stable machine-readable IDs.
    pub providers: BTreeMap<String, CustomProvider>,
    /// True only when this registry was normalized from the original
    /// single-object credential shape. It is never serialized.
    #[serde(skip)]
    pub legacy_single_endpoint: bool,
}

impl CustomRegistry {
    /// Construct a registry containing one provider.
    pub fn single(provider_id: impl Into<String>, provider: CustomProvider) -> Self {
        let mut providers = BTreeMap::new();
        providers.insert(provider_id.into(), provider);
        Self {
            version: REGISTRY_VERSION,
            providers,
            legacy_single_endpoint: false,
        }
    }
}

const fn default_registry_version() -> u8 {
    REGISTRY_VERSION
}

/// Keep absent derived provenance out of a hand-written registry file: a model
/// the user configured is never a discovery assertion.
fn is_false(value: &bool) -> bool {
    !*value
}

/// A single model served by the custom endpoint.
#[derive(Clone, Serialize)]
pub struct CustomModel {
    /// The on-wire model name (sent as `model` in API requests).
    pub api_name: String,
    /// Optional display name in octet's model picker. Defaults to api_name.
    pub display_name: String,
    /// Context window size in tokens.
    pub context_window: u64,
    /// Maximum output tokens.
    pub max_output_tokens: u64,
    /// Whether discovery supplied a positive effective context assertion.
    /// This is independent of the operational context value and any saved pin.
    #[serde(skip_serializing_if = "is_false")]
    pub context_window_asserted: bool,
    /// Whether the operational context value was explicitly saved/configured.
    /// False is not inferred from the historical deserialization fallback.
    #[serde(skip_serializing_if = "is_false")]
    pub context_window_configured: bool,
    /// Last validated discovery value, kept separate from configured operation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub discovered_context_window: Option<u64>,
    /// Whether discovery supplied an output limit rather than the fallback.
    /// Persisted for the same reason as `context_window_asserted`.
    #[serde(skip_serializing_if = "is_false")]
    pub max_output_tokens_asserted: bool,
    /// Whether the model supports tools/function calling.
    pub tools: bool,
    /// Whether the model supports parallel tool calls.
    pub parallel_tool_calls: bool,
    /// Whether the model supports vision/image inputs.
    pub vision: bool,
    /// Whether the model supports structured output (JSON schema/mode).
    pub structured_output: bool,
    /// Whether the model supports reasoning/thinking.
    pub reasoning: bool,
    /// Optional typed endpoint wire profile; never inferred from model names.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_profile: Option<octet_ai::OpenAiChatReasoningMode>,
    /// Provenance recorded by future setup/discovery. Missing on old/manual entries.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_source: Option<octet_ai::types::ReasoningMetadataSource>,
    /// Whether octet can configure reasoning. A model may still reason by
    /// default when this is false.
    pub reasoning_configurable: bool,
    /// Exact reasoning selector values advertised by the endpoint. Empty
    /// preserves the legacy effort-range behavior for manual configurations.
    pub reasoning_values: Vec<String>,
    /// Endpoint-advertised default reasoning selector value.
    pub reasoning_default: String,
    /// Whether reasoning-capable requests must keep the system prompt as a
    /// `system` message instead of using OpenAI's `developer` role.
    pub reasoning_uses_system_message: bool,
    /// Optional user-declared pricing. When absent, octet treats the model as
    /// free (zero rates), which still satisfies guardrails that require
    /// trusted pricing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pricing: Option<CustomPricing>,
    /// Whether `pricing` came from the endpoint rather than from the user.
    /// A discovered price is refreshed by the next discovery; one the user
    /// wrote here is never overwritten.
    #[serde(skip_serializing_if = "is_false")]
    pub pricing_asserted: bool,
    /// Explicit user-configured request defaults. Header values remain private
    /// credential data; inventory caches and public model views must omit them.
    pub preset: octet_ai::ModelPreset,
    /// Facts from an explicitly selected provider-native metadata route. These
    /// never imply support on the provider's separate OpenAI-compatible routes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_metadata: Option<CustomNativeMetadata>,
}

struct Present<T>(Option<T>);

impl<T> Default for Present<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<'de, T> Deserialize<'de> for Present<T>
where
    T: Deserialize<'de>,
{
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        T::deserialize(deserializer).map(|value| Self(Some(value)))
    }
}

#[derive(Deserialize)]
struct CustomModelWire {
    api_name: String,
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    context_window: Present<u64>,
    #[serde(default = "default_max_output_tokens")]
    max_output_tokens: u64,
    #[serde(default)]
    context_window_asserted: bool,
    #[serde(default)]
    context_window_configured: Option<bool>,
    #[serde(default)]
    discovered_context_window: Option<u64>,
    #[serde(default)]
    max_output_tokens_asserted: bool,
    #[serde(default = "default_true")]
    tools: bool,
    #[serde(default)]
    parallel_tool_calls: bool,
    #[serde(default)]
    vision: bool,
    #[serde(default)]
    structured_output: bool,
    #[serde(default)]
    reasoning: bool,
    #[serde(default)]
    reasoning_profile: Option<octet_ai::OpenAiChatReasoningMode>,
    #[serde(default)]
    reasoning_source: Option<octet_ai::types::ReasoningMetadataSource>,
    #[serde(default = "default_true")]
    reasoning_configurable: bool,
    #[serde(default)]
    reasoning_values: Vec<String>,
    #[serde(default)]
    reasoning_default: String,
    #[serde(default)]
    reasoning_uses_system_message: bool,
    #[serde(default)]
    pricing: Option<CustomPricing>,
    #[serde(default)]
    pricing_asserted: bool,
    #[serde(default, deserialize_with = "deserialize_model_preset")]
    preset: octet_ai::ModelPreset,
    #[serde(default)]
    native_metadata: Option<CustomNativeMetadata>,
}

impl<'de> Deserialize<'de> for CustomModel {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let wire = CustomModelWire::deserialize(deserializer)?;
        let context_window_was_present = wire.context_window.0.is_some();
        let context_window = wire.context_window.0.unwrap_or_else(default_context_window);
        // Older schema entries always serialized the default context fallback.
        // Conservatively treat that ambiguous historical value as unknown; a
        // non-default legacy value remains a user pin, while new explicit pins
        // carry the provenance boolean.
        let context_window_configured = wire.context_window_configured.unwrap_or(
            context_window_was_present
                && !wire.context_window_asserted
                && context_window != default_context_window(),
        );
        let discovered_context_window = wire
            .discovered_context_window
            .or_else(|| wire.context_window_asserted.then_some(context_window));
        Ok(Self {
            api_name: wire.api_name,
            display_name: wire.display_name,
            context_window,
            max_output_tokens: wire.max_output_tokens,
            context_window_asserted: wire.context_window_asserted,
            context_window_configured,
            discovered_context_window,
            max_output_tokens_asserted: wire.max_output_tokens_asserted,
            tools: wire.tools,
            parallel_tool_calls: wire.parallel_tool_calls,
            vision: wire.vision,
            structured_output: wire.structured_output,
            reasoning: wire.reasoning,
            reasoning_profile: wire.reasoning_profile,
            reasoning_source: wire.reasoning_source,
            reasoning_configurable: wire.reasoning_configurable,
            reasoning_values: wire.reasoning_values,
            reasoning_default: wire.reasoning_default,
            reasoning_uses_system_message: wire.reasoning_uses_system_message,
            pricing: wire.pricing,
            pricing_asserted: wire.pricing_asserted,
            preset: wire.preset,
            native_metadata: wire.native_metadata,
        })
    }
}

/// Validated, provenance-bearing metadata from a provider-native model API.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomNativeMetadata {
    /// Whether a model entry was uniquely matched in the native inventory.
    #[serde(default)]
    pub source: DiscoveryMetadataSource,
    /// Provider maximum supported context, not necessarily the loaded instance's
    /// effective context and never substituted for an unknown request limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_context_window: Option<u64>,
    /// Provenance of the maximum-context field, including explicit null/unusable.
    #[serde(default)]
    pub max_context_source: DiscoveryMetadataSource,
    /// Effective context configured on the matching loaded instance, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loaded_context_window: Option<u64>,
    /// Provenance of the loaded-instance effective context.
    #[serde(default)]
    pub loaded_context_source: DiscoveryMetadataSource,
    /// Provider-native capability assertions; no OpenAI-route inference follows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vision: Option<bool>,
    #[serde(default)]
    pub vision_source: DiscoveryMetadataSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_use: Option<bool>,
    #[serde(default)]
    pub tool_use_source: DiscoveryMetadataSource,
    /// Reasoning facts as represented by the native API, not Chat wire support.
    #[serde(default)]
    pub reasoning: CustomNativeReasoning,
}

/// Reasoning details and provenance from a native inventory.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomNativeReasoning {
    /// Whether the native inventory supplied a usable reasoning assertion.
    #[serde(default)]
    pub source: DiscoveryMetadataSource,
    /// Native reasoning availability, when explicitly represented.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supported: Option<bool>,
    /// Exact native selector choices and default, when validated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<ReasoningOptions>,
}

fn deserialize_model_preset<'de, D>(
    deserializer: D,
) -> std::result::Result<octet_ai::ModelPreset, D::Error>
where
    D: serde::Deserializer<'de>,
{
    // Neither schema errors nor declaration errors may echo secret-bearing
    // header keys/values or arbitrary configured template/sampling values.
    let invalid = || <D::Error as serde::de::Error>::custom("invalid custom model preset");
    let preset = octet_ai::ModelPreset::deserialize(deserializer).map_err(|_| invalid())?;
    preset.validate().map_err(|_| invalid())?;
    Ok(preset)
}

fn validate_registry_model_presets(registry: &CustomRegistry) -> Result<()> {
    for model in registry
        .providers
        .values()
        .flat_map(|provider| &provider.credential.models)
    {
        model
            .preset
            .validate()
            .map_err(|_| anyhow::anyhow!("invalid custom model preset"))?;
    }
    Ok(())
}

/// Explicit per-token pricing for one custom model.
///
/// Rates are microdollars per million tokens. Omitted fields default to zero,
/// so `"pricing": {}` declares the model free. Custom endpoints are
/// user-configured and therefore user-trusted: declaring any pricing
/// (including the zero default octet applies) enables cost guardrails such as
/// subagent cost ceilings that require trusted model pricing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomPricing {
    /// Rate for prompt input tokens.
    #[serde(default)]
    pub input: u64,
    /// Rate for generated output tokens.
    #[serde(default)]
    pub output: u64,
    /// Rate for cached input tokens that were read.
    #[serde(default)]
    pub cache_read: u64,
    /// Rate for input tokens that caused a prompt-cache write.
    #[serde(default)]
    pub cache_write_5m: u64,
}

const fn default_auto_discover() -> bool {
    true
}

const fn default_context_window() -> u64 {
    131_072
}

const fn default_max_output_tokens() -> u64 {
    16_384
}

const fn default_true() -> bool {
    true
}

impl Default for CustomModel {
    fn default() -> Self {
        Self {
            api_name: String::new(),
            display_name: String::new(),
            context_window: default_context_window(),
            max_output_tokens: default_max_output_tokens(),
            context_window_asserted: false,
            context_window_configured: false,
            discovered_context_window: None,
            max_output_tokens_asserted: false,
            tools: true,
            parallel_tool_calls: false,
            vision: false,
            structured_output: false,
            reasoning: false,
            reasoning_profile: None,
            reasoning_source: None,
            reasoning_configurable: true,
            reasoning_values: Vec::new(),
            reasoning_default: String::new(),
            reasoning_uses_system_message: false,
            pricing: None,
            pricing_asserted: false,
            preset: Default::default(),
            native_metadata: None,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct HeaderEntry {
    pub name: String,
    pub value: String,
}

impl fmt::Debug for CustomCredential {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CustomCredential")
            .field("base_url", &self.base_url)
            .field("api_key", &"[REDACTED]")
            .field("api_name", &self.api_name)
            .field(
                "headers",
                &self.headers.iter().map(|h| &h.name).collect::<Vec<_>>(),
            )
            .field("models", &self.models.len())
            .field("auto_discover", &self.auto_discover)
            .finish()
    }
}

/// Default store path: `~/.octet/credentials/custom.json`.
pub fn default_path() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".octet")
        .join("credentials")
        .join("custom.json")
}

/// A single JSON credential file.
#[derive(Clone, Debug)]
pub struct CredentialStore {
    path: PathBuf,
}

/// One registry read bound to the exact private bytes that produced it.
///
/// The raw snapshot never crosses the custom credential boundary: setup uses it
/// only as an optimistic-concurrency token for a final private atomic write.
pub(crate) struct RegistrySnapshot {
    registry: Option<CustomRegistry>,
    bytes: Option<Vec<u8>>,
}

impl fmt::Debug for RegistrySnapshot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RegistrySnapshot")
            .field("configured", &self.registry.is_some())
            .field("bytes", &"[REDACTED]")
            .finish()
    }
}

impl RegistrySnapshot {
    pub(crate) fn registry(&self) -> Option<&CustomRegistry> {
        self.registry.as_ref()
    }

    fn expected_bytes(&self) -> Option<&[u8]> {
        self.bytes.as_deref()
    }
}

/// Result of a compare-and-swap registry publication.
#[derive(Debug, thiserror::Error)]
pub(crate) enum RegistryCommitError {
    /// Another writer changed the registry after setup read its snapshot.
    #[error("custom provider registry changed while setup was in progress")]
    Changed,
    /// The owner-private registry could not be published.
    #[error("could not save custom provider registry")]
    Storage,
}

impl CredentialStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    fn model_cache_path_for(&self, provider_id: &str) -> PathBuf {
        let stem = self
            .path
            .file_stem()
            .and_then(|value| value.to_str())
            .unwrap_or("custom");
        if provider_id == LEGACY_PROVIDER_ID {
            self.path.with_file_name(format!("{stem}-models.json"))
        } else {
            let component = cache_path_component(provider_id);
            self.path
                .with_file_name(format!("{stem}-models-{component}.json"))
        }
    }

    fn model_cache_path(&self) -> PathBuf {
        self.model_cache_path_for(LEGACY_PROVIDER_ID)
    }

    /// Load the unified provider registry, or `None` if the file does not exist.
    ///
    /// The original single-provider object is normalized in memory as the
    /// `custom-openai` provider. It is never treated as a separate runtime
    /// abstraction.
    pub fn load_registry(&self) -> Result<Option<CustomRegistry>> {
        Ok(self.load_registry_snapshot()?.registry)
    }

    /// Load a registry with the private byte snapshot needed for an atomic
    /// read/validate/merge/publish setup transaction.
    pub(crate) fn load_registry_snapshot(&self) -> Result<RegistrySnapshot> {
        let bytes = crate::auth::read_bounded_private(&self.path, MAX_CREDENTIAL_BYTES)
            .with_context(|| format!("reading {}", self.path.display()))?;
        let registry = bytes
            .as_deref()
            .map(|bytes| parse_registry(bytes, &self.path))
            .transpose()?;
        Ok(RegistrySnapshot { registry, bytes })
    }

    /// Publish a complete registry only if it still matches a previously read
    /// snapshot. Callers use `Changed` to offer an explicit reload/merge path;
    /// they must never silently overwrite another setup operation.
    pub(crate) fn save_registry_if_unchanged(
        &self,
        snapshot: &RegistrySnapshot,
        registry: &CustomRegistry,
    ) -> std::result::Result<(), RegistryCommitError> {
        if registry.version != REGISTRY_VERSION {
            return Err(RegistryCommitError::Storage);
        }
        validate_registry_model_presets(registry).map_err(|_| RegistryCommitError::Storage)?;
        let bytes =
            serde_json::to_vec_pretty(registry).map_err(|_| RegistryCommitError::Storage)?;
        match octet_agent::secure_fs::write_private_atomic_if_unchanged(
            &self.path,
            snapshot.expected_bytes(),
            &bytes,
            MAX_CREDENTIAL_BYTES,
        ) {
            Ok(()) => Ok(()),
            Err(octet_agent::secure_fs::SecureFileError::Changed) => {
                Err(RegistryCommitError::Changed)
            }
            Err(_) => Err(RegistryCommitError::Storage),
        }
    }

    /// Private path used only in receipts and catalog rebuilding. No caller can
    /// use it to bypass the store's owner-only persistence operations.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Compatibility accessor for callers that only support one provider.
    #[cfg(test)]
    pub fn load(&self) -> Result<Option<CustomCredential>> {
        let Some(registry) = self.load_registry()? else {
            return Ok(None);
        };
        if registry.providers.len() > 1 {
            anyhow::bail!(
                "{} contains multiple custom providers; use load_registry",
                self.path.display()
            );
        }
        Ok(registry
            .providers
            .into_values()
            .next()
            .map(|provider| provider.credential))
    }

    /// Load cached model metadata produced by a successful custom-endpoint
    /// discovery for one provider. The cache is deliberately separate from the
    /// credential so startup never rewrites or exposes the secret-bearing file.
    pub(crate) fn load_model_cache_for(&self, provider_id: &str) -> Result<Option<Vec<u8>>> {
        let path = self.model_cache_path_for(provider_id);
        crate::auth::read_bounded_private(&path, MAX_MODEL_CACHE_BYTES)
            .with_context(|| format!("reading {}", path.display()))
    }

    /// Compatibility cache accessor for the original single endpoint.
    #[cfg(test)]
    pub(crate) fn load_model_cache(&self) -> Result<Option<Vec<u8>>> {
        self.load_model_cache_for(LEGACY_PROVIDER_ID)
    }

    /// Persist discovered model metadata with the same owner-only guarantees as
    /// the credential itself.
    pub(crate) fn save_model_cache_for(&self, provider_id: &str, bytes: &[u8]) -> Result<()> {
        let path = self.model_cache_path_for(provider_id);
        crate::auth::write_private_model_cache(&path, bytes, MAX_MODEL_CACHE_BYTES)
            .with_context(|| format!("writing {}", path.display()))
    }

    /// A background refresh may publish only over the exact cache it observed
    /// before discovery. A newer setup or refresh must never be rolled back.
    pub(crate) fn save_model_cache_if_unchanged_for(
        &self,
        provider_id: &str,
        expected: &[u8],
        bytes: &[u8],
    ) -> Result<bool> {
        let path = self.model_cache_path_for(provider_id);
        match octet_agent::secure_fs::write_private_atomic_if_unchanged(
            &path,
            Some(expected),
            bytes,
            MAX_MODEL_CACHE_BYTES,
        ) {
            Ok(()) => Ok(true),
            Err(octet_agent::secure_fs::SecureFileError::Changed) => Ok(false),
            Err(error) => Err(error).with_context(|| format!("writing {}", path.display())),
        }
    }

    /// Compatibility cache accessor for the original single endpoint.
    #[cfg(test)]
    pub(crate) fn save_model_cache(&self, bytes: &[u8]) -> Result<()> {
        self.save_model_cache_for(LEGACY_PROVIDER_ID, bytes)
    }

    pub(crate) fn model_cache_is_stale_for(
        &self,
        provider_id: &str,
        max_age: std::time::Duration,
    ) -> Result<bool> {
        let path = self.model_cache_path_for(provider_id);
        let modified = match std::fs::metadata(&path) {
            Ok(metadata) => metadata.modified()?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
            Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
        };
        Ok(cache_modified_is_stale(modified, max_age))
    }

    /// Load prompt-cache compatibility controls for the sole configured
    /// provider. This compatibility accessor is retained for existing callers;
    /// registry-aware code reads the provider's `cache` field directly.
    #[cfg(test)]
    pub fn load_cache_compatibility(&self) -> Result<Option<CacheCompatibility>> {
        let Some(registry) = self.load_registry()? else {
            return Ok(None);
        };
        if registry.providers.len() != 1 {
            return Ok(None);
        }
        Ok(registry
            .providers
            .values()
            .next()
            .and_then(|provider| provider.cache.clone()))
    }

    /// Load the response-header allowance for the sole configured provider.
    #[cfg(test)]
    pub fn load_startup_timeout_secs(&self) -> Result<Option<u64>> {
        let Some(registry) = self.load_registry()? else {
            return Ok(None);
        };
        if registry.providers.len() != 1 {
            return Ok(None);
        }
        Ok(registry
            .providers
            .values()
            .next()
            .and_then(|provider| provider.startup_timeout_secs))
    }

    /// Persist a compatibility credential as a one-provider registry.
    #[cfg(test)]
    pub fn save(&self, cred: &CustomCredential) -> Result<()> {
        let mut provider = CustomProvider::from_credential(cred.clone());
        if let Ok(Some(existing)) = self.load_registry() {
            if existing.providers.len() > 1 {
                anyhow::bail!(
                    "{} contains multiple custom providers; use save_registry",
                    self.path.display()
                );
            }
            if let Some(previous) = existing.providers.values().next() {
                provider.label = previous.label.clone();
                provider.auth = previous.auth.clone();
                provider.api_key_env = previous.api_key_env.clone();
                provider.cache = previous.cache.clone();
                provider.startup_timeout_secs = previous.startup_timeout_secs;
                provider.lifecycle_feedback = previous.lifecycle_feedback;
            }
        }
        self.save_registry(&CustomRegistry::single(LEGACY_PROVIDER_ID, provider))
    }

    /// Persist the complete provider registry with owner-only permissions.
    pub fn save_registry(&self, registry: &CustomRegistry) -> Result<()> {
        if registry.version != REGISTRY_VERSION {
            anyhow::bail!(
                "unsupported custom provider registry version {}",
                registry.version
            );
        }
        validate_registry_model_presets(registry)?;
        let bytes = serde_json::to_vec_pretty(registry)?;
        write_private(&self.path, &bytes)
            .with_context(|| format!("writing {}", self.path.display()))
    }

    /// Remove one provider from the registry and its cached model inventory,
    /// leaving every other provider untouched. The registry is rewritten, or
    /// deleted when this was its last provider, only if it is unchanged since it
    /// was read, so a concurrent writer's registry and caches are never
    /// discarded. Returns whether the provider existed.
    pub(crate) fn remove_provider(&self, provider_id: &str) -> Result<bool> {
        let snapshot = self.load_registry_snapshot()?;
        self.remove_provider_from_snapshot(&snapshot, provider_id)
    }

    fn remove_provider_from_snapshot(
        &self,
        snapshot: &RegistrySnapshot,
        provider_id: &str,
    ) -> Result<bool> {
        let Some(mut registry) = snapshot.registry.clone() else {
            return Ok(false);
        };
        if registry.providers.remove(provider_id).is_none() {
            return Ok(false);
        }
        if registry.providers.is_empty() {
            let expected = snapshot
                .expected_bytes()
                .ok_or(RegistryCommitError::Storage)?;
            match octet_agent::secure_fs::remove_private_file_if_unchanged(
                &self.path,
                expected,
                MAX_CREDENTIAL_BYTES,
            ) {
                Ok(()) => {}
                Err(octet_agent::secure_fs::SecureFileError::Changed) => {
                    return Err(anyhow::anyhow!("{}", RegistryCommitError::Changed));
                }
                Err(_) => return Err(anyhow::anyhow!("{}", RegistryCommitError::Storage)),
            }
        } else {
            self.save_registry_if_unchanged(snapshot, &registry)
                .map_err(|error| anyhow::anyhow!("{error}"))?;
        }
        remove_if_present(&self.model_cache_path_for(provider_id))?;
        Ok(true)
    }

    pub fn delete(&self) -> Result<()> {
        remove_if_present(&self.path)?;
        remove_if_present(&self.model_cache_path())?;
        let Some(parent) = self.path.parent() else {
            return Ok(());
        };
        let stem = self
            .path
            .file_stem()
            .and_then(|value| value.to_str())
            .unwrap_or("custom");
        let prefix = format!("{stem}-models-");
        let entries = match std::fs::read_dir(parent) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(error).with_context(|| format!("reading {}", parent.display()))
            }
        };
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            if name
                .to_str()
                .is_some_and(|name| name.starts_with(&prefix) && name.ends_with(".json"))
            {
                remove_if_present(&entry.path())?;
            }
        }
        Ok(())
    }
}

fn parse_registry(bytes: &[u8], path: &Path) -> Result<CustomRegistry> {
    let value: serde_json::Value = serde_json::from_slice(bytes)
        .with_context(|| format!("corrupt credential file {}", path.display()))?;

    if value.get("providers").is_some() {
        let registry: CustomRegistry = serde_json::from_value(value)
            .with_context(|| format!("invalid custom provider registry {}", path.display()))?;
        if registry.version != REGISTRY_VERSION {
            anyhow::bail!(
                "unsupported custom provider registry version {} in {}",
                registry.version,
                path.display()
            );
        }
        Ok(registry)
    } else {
        let credential: CustomCredential = serde_json::from_value(value.clone())
            .with_context(|| format!("invalid legacy custom credential {}", path.display()))?;
        let cache = value
            .get("cache")
            .map(|cache| {
                serde_json::from_value(cache.clone())
                    .with_context(|| format!("invalid cache compatibility in {}", path.display()))
            })
            .transpose()?;
        let startup_timeout_secs = value
            .get("startup_timeout_secs")
            .map(|timeout| {
                serde_json::from_value(timeout.clone())
                    .with_context(|| format!("invalid startup timeout in {}", path.display()))
            })
            .transpose()?;
        let lifecycle_feedback = value
            .get("lifecycle_feedback")
            .map(|enabled| {
                serde_json::from_value(enabled.clone()).with_context(|| {
                    format!("invalid lifecycle feedback setting in {}", path.display())
                })
            })
            .transpose()?
            .unwrap_or(false);
        let mut registry = CustomRegistry::single(
            LEGACY_PROVIDER_ID,
            CustomProvider {
                api: Default::default(),
                // The legacy single-endpoint shape has no gateway marker.
                kind: None,
                label: String::new(),
                credential,
                auth: None,
                api_key_env: None,
                cache,
                startup_timeout_secs,
                lifecycle_feedback,
            },
        );
        registry.legacy_single_endpoint = true;
        Ok(registry)
    }
}

fn remove_if_present(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("deleting {}", path.display())),
    }
}

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    octet_agent::secure_fs::write_private_atomic(path, bytes, MAX_MODEL_CACHE_BYTES)
        .map_err(std::io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_private_fixture(path: &Path, bytes: impl AsRef<[u8]>) {
        octet_agent::secure_fs::write_private_atomic(path, bytes.as_ref(), 64 * 1024).unwrap();
    }

    #[test]
    fn provider_cache_components_do_not_collide_and_future_entries_are_stale() {
        assert_ne!(
            cache_path_component("provider/a"),
            cache_path_component("provider:a")
        );
        assert!(cache_modified_is_stale(
            std::time::SystemTime::now() + std::time::Duration::from_secs(60),
            std::time::Duration::from_secs(1),
        ));
    }

    #[test]
    fn round_trips_and_is_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials/custom.json");
        let store = CredentialStore::new(&path);
        assert!(store.load().unwrap().is_none());

        let cred = CustomCredential {
            base_url: "http://localhost:1234/v1/".into(),
            api_key: "sk-test".into(),
            api_name: "llama-3.1-8b".into(),
            headers: vec![HeaderEntry {
                name: "CF-Access-Client-Id".into(),
                value: "xxx".into(),
            }],
            models: Vec::new(),
            auto_discover: true,
        };
        store.save(&cred).unwrap();
        assert!(path.exists());

        let loaded = store.load().unwrap().unwrap();
        assert_eq!(loaded.base_url, "http://localhost:1234/v1/");
        assert_eq!(loaded.api_key, "sk-test");
        assert_eq!(loaded.api_name, "llama-3.1-8b");
        assert_eq!(loaded.headers.len(), 1);
        assert_eq!(loaded.headers[0].name, "CF-Access-Client-Id");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        store.delete().unwrap();
        assert!(!path.exists());
        store.delete().unwrap(); // idempotent
    }

    #[test]
    fn model_cache_is_private_bounded_and_deleted_with_credential() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials/custom.json");
        let store = CredentialStore::new(&path);
        let cred = CustomCredential {
            base_url: "http://localhost:1234/v1/".into(),
            api_key: String::new(),
            api_name: "model".into(),
            headers: Vec::new(),
            models: Vec::new(),
            auto_discover: true,
        };
        store.save(&cred).unwrap();
        store.save_model_cache(br#"{"version":1}"#).unwrap();
        assert_eq!(
            store.load_model_cache().unwrap().unwrap(),
            br#"{"version":1}"#
        );
        let cache_path = store.model_cache_path();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&cache_path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        store.delete().unwrap();
        assert!(!path.exists());
        assert!(!cache_path.exists());
    }

    #[test]
    fn custom_model_preset_round_trips_privately_and_defaults_for_legacy_models() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("credentials/custom.json");
        let store = CredentialStore::new(&path);
        let secret = "preset-header-private-canary";
        let provider: CustomProvider = serde_json::from_value(serde_json::json!({
            "base_url": "http://127.0.0.1:8000/v1/", "auto_discover": false,
            "models": [{"api_name": "configured", "preset": {
                "headers": {"x-model-secret": secret},
                "sampling_params": {"temperature": 0.25}, "vllm_priority": -3
            }}]
        }))
        .unwrap();
        let preset = provider.credential.models[0].preset.clone();
        let registry = CustomRegistry::single("local", provider);
        assert!(!format!("{registry:?}").contains(secret));
        assert!(!format!("{preset:?}").contains(secret));
        store.save_registry(&registry).unwrap();
        assert!(
            std::fs::read_to_string(&path).unwrap().contains(secret),
            "the owner-private credential registry must retain configured headers"
        );
        let loaded = store.load_registry().unwrap().unwrap();
        assert_eq!(
            loaded.providers["local"].credential.models[0].preset,
            preset
        );
        assert!(!format!("{loaded:?}").contains(secret));
        let legacy: CustomModel =
            serde_json::from_value(serde_json::json!({"api_name": "legacy"})).unwrap();
        assert_eq!(legacy.preset, octet_ai::ModelPreset::default());
        assert_eq!(
            CustomModel::default().preset,
            octet_ai::ModelPreset::default()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn custom_model_preset_validation_redacts_failures_and_preserves_registry_on_rejection() {
        let secret = "preset-validation-secret-canary";
        for preset in [
            serde_json::json!({"headers": secret}),
            serde_json::json!({"headers": {"invalid header": secret}}),
            serde_json::json!({"headers": {"x-secret": format!("{secret}\r\ninjected: value")}}),
            serde_json::json!({"sampling_params": {"model": secret}}),
            serde_json::json!({"sampling_params": {"temperature": 3}}),
            serde_json::json!({"headers": {"x-secret": "x".repeat(octet_ai::declarations::MAX_DECLARATION_BYTES + 1)}}),
        ] {
            let error = serde_json::from_value::<CustomModel>(serde_json::json!({
                "api_name": "invalid", "preset": preset,
            }))
            .err()
            .expect("invalid preset must not deserialize");
            assert!(error.to_string().contains("invalid custom model preset"));
            assert!(!format!("{error:?}").contains(secret));
        }
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("credentials/custom.json");
        let store = CredentialStore::new(&path);
        let provider: CustomProvider = serde_json::from_value(serde_json::json!({
            "base_url": "http://127.0.0.1:8000/v1/", "auto_discover": false,
            "models": [{"api_name": "configured"}]
        }))
        .unwrap();
        let mut registry = CustomRegistry::single("local", provider);
        store.save_registry(&registry).unwrap();
        let before = std::fs::read(&path).unwrap();
        let snapshot = store.load_registry_snapshot().unwrap();
        registry
            .providers
            .get_mut("local")
            .unwrap()
            .credential
            .models[0]
            .preset
            .headers
            .insert("x-secret".into(), format!("{secret}\r\n"));
        let error = store.save_registry(&registry).unwrap_err();
        assert_eq!(error.to_string(), "invalid custom model preset");
        assert!(!format!("{error:?}").contains(secret));
        assert!(matches!(
            store.save_registry_if_unchanged(&snapshot, &registry),
            Err(RegistryCommitError::Storage)
        ));
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn model_pricing_round_trips_and_defaults_to_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials/custom.json");
        let store = CredentialStore::new(&path);
        let mut provider = CustomProvider::from_credential(CustomCredential {
            base_url: "http://localhost:1234/v1/".into(),
            api_key: String::new(),
            api_name: String::new(),
            headers: Vec::new(),
            models: vec![CustomModel {
                api_name: "free-model".into(),
                ..Default::default()
            }],
            auto_discover: false,
        });
        // Declared pricing serializes and deserializes verbatim.
        provider.credential.models[0].pricing = Some(CustomPricing {
            input: 10,
            output: 20,
            cache_read: 1,
            cache_write_5m: 2,
        });
        store
            .save_registry(&CustomRegistry::single("local", provider.clone()))
            .unwrap();
        let loaded = store.load_registry().unwrap().unwrap();
        assert_eq!(
            loaded.providers["local"].credential.models[0].pricing,
            Some(CustomPricing {
                input: 10,
                output: 20,
                cache_read: 1,
                cache_write_5m: 2,
            })
        );

        // Undeclared pricing stays absent in the file and after a reload.
        provider.credential.models[0].pricing = None;
        store
            .save_registry(&CustomRegistry::single("local", provider))
            .unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(
            !raw.contains("pricing"),
            "undeclared pricing must not be serialized: {raw}"
        );

        // A pre-existing file without the pricing field loads as `None`.
        let legacy = r#"{
            "version": 1,
            "providers": {
                "legacy": {
                    "label": "Legacy",
                    "base_url": "http://localhost:1234/v1/",
                    "auth": { "kind": "none" },
                    "auto_discover": false,
                    "models": [
                        { "api_name": "old-model", "context_window": 8192 }
                    ]
                }
            }
        }"#;
        write_private_fixture(&path, legacy);
        let loaded = store.load_registry().unwrap().unwrap();
        assert_eq!(
            loaded.providers["legacy"].credential.models[0].pricing,
            None
        );
    }

    fn provider_at(label: &str, base_url: &str) -> CustomProvider {
        CustomProvider {
            api: Default::default(),
            kind: None,
            label: label.into(),
            credential: CustomCredential {
                base_url: base_url.into(),
                api_key: "sk-secret-value".into(),
                api_name: String::new(),
                headers: Vec::new(),
                models: vec![CustomModel {
                    api_name: "m".into(),
                    ..Default::default()
                }],
                auto_discover: false,
            },
            auth: None,
            api_key_env: None,
            cache: None,
            startup_timeout_secs: None,
            lifecycle_feedback: false,
        }
    }

    #[test]
    fn removing_one_provider_keeps_the_others_and_drops_only_its_cache() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials/custom.json");
        let store = CredentialStore::new(&path);
        let mut registry = CustomRegistry::single("alpha", provider_at("Alpha", "http://a/v1/"));
        registry
            .providers
            .insert("beta".into(), provider_at("Beta", "http://b/v1/"));
        store.save_registry(&registry).unwrap();
        store.save_model_cache_for("alpha", b"alpha-cache").unwrap();
        store.save_model_cache_for("beta", b"beta-cache").unwrap();

        assert!(store.remove_provider("alpha").unwrap());
        let loaded = store.load_registry().unwrap().unwrap();
        assert_eq!(
            loaded.providers.keys().collect::<Vec<_>>(),
            vec!["beta"],
            "only the removed provider disappears"
        );
        assert!(store.load_model_cache_for("alpha").unwrap().is_none());
        assert_eq!(
            store.load_model_cache_for("beta").unwrap().as_deref(),
            Some(b"beta-cache".as_slice())
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "the rewritten registry stays owner-only");
        }
    }

    #[test]
    fn removing_the_last_provider_deletes_the_registry_and_its_cache() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials/custom.json");
        let store = CredentialStore::new(&path);
        store
            .save_registry(&CustomRegistry::single(
                "only",
                provider_at("Only", "http://o/v1/"),
            ))
            .unwrap();
        store.save_model_cache_for("only", b"cache").unwrap();

        assert!(store.remove_provider("only").unwrap());
        assert!(!path.exists());
        assert!(store.load_registry().unwrap().is_none());
        assert!(store.load_model_cache_for("only").unwrap().is_none());
    }

    #[test]
    fn removing_the_last_provider_preserves_a_concurrently_replaced_registry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials/custom.json");
        let store = CredentialStore::new(&path);
        store
            .save_registry(&CustomRegistry::single(
                "only",
                provider_at("Only", "http://o/v1/"),
            ))
            .unwrap();
        let snapshot = store.load_registry_snapshot().unwrap();

        // Another process publishes a newer registry and cache after the read.
        store
            .save_registry(&CustomRegistry::single(
                "newer",
                provider_at("Newer", "http://n/v1/"),
            ))
            .unwrap();
        store.save_model_cache_for("newer", b"newer-cache").unwrap();
        let newer = std::fs::read(&path).unwrap();

        let error = store
            .remove_provider_from_snapshot(&snapshot, "only")
            .unwrap_err();
        assert!(error.to_string().contains("changed"), "{error}");
        assert_eq!(std::fs::read(&path).unwrap(), newer);
        assert_eq!(
            store.load_model_cache_for("newer").unwrap().as_deref(),
            Some(b"newer-cache".as_slice())
        );
    }

    #[test]
    fn removing_an_unknown_provider_or_from_an_empty_store_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials/custom.json");
        let store = CredentialStore::new(&path);
        assert!(!store.remove_provider("ghost").unwrap());
        store
            .save_registry(&CustomRegistry::single(
                "alpha",
                provider_at("Alpha", "http://a/v1/"),
            ))
            .unwrap();
        let before = std::fs::read(&path).unwrap();
        assert!(!store.remove_provider("ghost").unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn unified_registry_round_trips_labels_and_auth_without_secret_debug_output() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials/custom.json");
        let store = CredentialStore::new(&path);
        let provider =
            |label: &str, base_url: &str, auth: Option<CustomAuthConfig>| CustomProvider {
                api: Default::default(),
                kind: None,
                label: label.into(),
                credential: CustomCredential {
                    base_url: base_url.into(),
                    api_key: String::new(),
                    api_name: String::new(),
                    headers: Vec::new(),
                    models: vec![CustomModel {
                        api_name: "shared-model".into(),
                        ..Default::default()
                    }],
                    auto_discover: false,
                },
                auth,
                api_key_env: None,
                cache: None,
                startup_timeout_secs: Some(420),
                lifecycle_feedback: false,
            };
        let mut registry = CustomRegistry::single(
            "apple-fm",
            provider(
                "Apple Foundation Models",
                "http://127.0.0.1:1976/v1/",
                Some(CustomAuthConfig::None),
            ),
        );
        registry.providers.insert(
            "home-server".into(),
            provider(
                "Home Server",
                "http://127.0.0.1:8000/v1/",
                Some(CustomAuthConfig::BearerEnv {
                    var: "HOME_SERVER_API_KEY".into(),
                }),
            ),
        );
        registry
            .providers
            .get_mut("apple-fm")
            .unwrap()
            .credential
            .api_key = "sk-apple-secret".into();
        store.save_registry(&registry).unwrap();

        let loaded = store.load_registry().unwrap().unwrap();
        assert_eq!(loaded.providers.len(), 2);
        assert_eq!(
            loaded.providers["apple-fm"].label,
            "Apple Foundation Models"
        );
        assert!(matches!(
            loaded.providers["home-server"].auth,
            Some(CustomAuthConfig::BearerEnv { ref var }) if var == "HOME_SERVER_API_KEY"
        ));
        assert!(!format!("{loaded:?}").contains("sk-apple-secret"));
        assert!(
            store.load().is_err(),
            "single-credential access must reject a registry"
        );
    }

    #[test]
    fn custom_model_context_provenance_distinguishes_pins_assertions_and_legacy_fallbacks() {
        let fallback: CustomModel = serde_json::from_value(serde_json::json!({
            "api_name": "fallback"
        }))
        .unwrap();
        assert_eq!(fallback.context_window, default_context_window());
        assert!(!fallback.context_window_configured);
        assert!(!fallback.context_window_asserted);
        assert_eq!(fallback.discovered_context_window, None);

        let historical_default: CustomModel = serde_json::from_value(serde_json::json!({
            "api_name": "historical-default",
            "context_window": 131_072
        }))
        .unwrap();
        assert!(!historical_default.context_window_configured);

        let legacy_pin: CustomModel = serde_json::from_value(serde_json::json!({
            "api_name": "legacy-pin",
            "context_window": 8_192
        }))
        .unwrap();
        assert!(legacy_pin.context_window_configured);

        let discovered: CustomModel = serde_json::from_value(serde_json::json!({
            "api_name": "discovered",
            "context_window": 16_384,
            "context_window_asserted": true
        }))
        .unwrap();
        assert!(!discovered.context_window_configured);
        assert!(discovered.context_window_asserted);
        assert_eq!(discovered.discovered_context_window, Some(16_384));

        let explicit_default: CustomModel = serde_json::from_value(serde_json::json!({
            "api_name": "explicit-default",
            "context_window": 131_072,
            "context_window_configured": true
        }))
        .unwrap();
        assert!(explicit_default.context_window_configured);
        let wire = serde_json::to_value(&explicit_default).unwrap();
        assert_eq!(wire["context_window_configured"], true);
    }

    #[test]
    fn legacy_file_normalizes_to_one_provider_and_preserves_legacy_identity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials/custom.json");
        write_private_fixture(
            &path,
            r#"{
                "base_url": "http://localhost:1234/v1/",
                "api_name": "legacy-model",
                "cache": { "supports_long_retention": false }
            }"#,
        );

        let registry = CredentialStore::new(&path)
            .load_registry()
            .unwrap()
            .unwrap();
        assert!(registry.legacy_single_endpoint);
        assert_eq!(registry.providers.len(), 1);
        assert!(registry.providers.contains_key(LEGACY_PROVIDER_ID));
        assert_eq!(
            registry.providers[LEGACY_PROVIDER_ID].credential.api_name,
            "legacy-model"
        );
        assert!(
            !registry.providers[LEGACY_PROVIDER_ID]
                .cache
                .as_ref()
                .unwrap()
                .supports_long_retention
        );
    }

    #[test]
    fn provider_model_caches_are_isolated_and_deleted_together() {
        let dir = tempfile::tempdir().unwrap();
        let store = CredentialStore::new(dir.path().join("credentials/custom.json"));
        store
            .save_model_cache_for("apple-fm", br#"{"provider":"apple"}"#)
            .unwrap();
        store
            .save_model_cache_for("home-server", br#"{"provider":"home"}"#)
            .unwrap();
        assert_eq!(
            store.load_model_cache_for("apple-fm").unwrap().unwrap(),
            br#"{"provider":"apple"}"#
        );
        assert_eq!(
            store.load_model_cache_for("home-server").unwrap().unwrap(),
            br#"{"provider":"home"}"#
        );
        assert_ne!(
            store.model_cache_path_for("apple-fm"),
            store.model_cache_path_for("home-server")
        );
        store.delete().unwrap();
        assert!(store.load_model_cache_for("apple-fm").unwrap().is_none());
        assert!(store.load_model_cache_for("home-server").unwrap().is_none());
    }

    #[test]
    fn background_model_cache_refresh_cannot_overwrite_a_newer_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let store = CredentialStore::new(dir.path().join("credentials/custom.json"));
        store.save_model_cache_for("fixture", b"old").unwrap();
        let old = store.load_model_cache_for("fixture").unwrap().unwrap();
        assert!(store
            .save_model_cache_if_unchanged_for("fixture", &old, b"refreshed")
            .unwrap());
        store.save_model_cache_for("fixture", b"newer").unwrap();
        assert!(!store
            .save_model_cache_if_unchanged_for("fixture", &old, b"late")
            .unwrap());
        assert_eq!(
            store.load_model_cache_for("fixture").unwrap().unwrap(),
            b"newer"
        );
    }

    #[test]
    fn legacy_single_model_format_still_parses() {
        let json = r#"{
            "base_url": "http://localhost:1234/v1/",
            "api_key": "sk-legacy",
            "api_name": "llama-3.1-8b",
            "headers": [{"name": "X-Test", "value": "1"}]
        }"#;
        let cred: CustomCredential = serde_json::from_str(json).unwrap();
        assert_eq!(cred.api_name, "llama-3.1-8b");
        assert!(cred.models.is_empty());
    }

    #[test]
    fn multi_model_format_parses() {
        let json = r#"{
            "base_url": "http://localhost:1234/v1/",
            "api_key": "",
            "api_name": "",
            "headers": [],
            "models": [
                {
                    "api_name": "model-a",
                    "display_name": "Model A",
                    "context_window": 262144,
                    "max_output_tokens": 16384,
                    "tools": true,
                    "parallel_tool_calls": false,
                    "vision": true,
                    "structured_output": false,
                    "reasoning": true
                },
                {
                    "api_name": "model-b",
                    "display_name": "",
                    "context_window": 131072,
                    "max_output_tokens": 8192,
                    "tools": false,
                    "parallel_tool_calls": false,
                    "vision": false,
                    "structured_output": false,
                    "reasoning": false
                }
            ]
        }"#;
        let cred: CustomCredential = serde_json::from_str(json).unwrap();
        assert_eq!(cred.models.len(), 2);
        assert_eq!(cred.models[0].api_name, "model-a");
        assert_eq!(cred.models[0].display_name, "Model A");
        assert!(cred.models[0].vision);
        assert!(cred.models[0].reasoning);
        assert_eq!(cred.models[1].api_name, "model-b");
        assert_eq!(cred.models[1].display_name, ""); // defaults to api_name in registration
        assert!(!cred.models[1].tools);
    }

    #[test]
    fn custom_cache_compatibility_is_loaded_without_changing_legacy_shape() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials/custom.json");
        write_private_fixture(
            &path,
            r#"{
                "base_url": "http://localhost:1234/v1/",
                "cache": {
                    "cache_control_format": "anthropic",
                    "send_session_affinity_headers": true,
                    "supports_long_retention": false
                }
            }"#,
        );

        let cache = CredentialStore::new(&path)
            .load_cache_compatibility()
            .unwrap()
            .unwrap();
        assert_eq!(
            cache.cache_control_format,
            Some(octet_ai::CacheControlFormat::Anthropic)
        );
        assert!(cache.send_session_affinity_headers);
        assert!(!cache.supports_long_retention);

        let credential = CustomCredential {
            base_url: "http://localhost:5678/v1/".to_string(),
            api_key: String::new(),
            api_name: "local".to_string(),
            headers: vec![],
            models: vec![],
            auto_discover: false,
        };
        let store = CredentialStore::new(path);
        store.save(&credential).unwrap();
        assert_eq!(
            store
                .load_cache_compatibility()
                .unwrap()
                .unwrap()
                .cache_control_format,
            Some(octet_ai::CacheControlFormat::Anthropic)
        );
    }

    #[test]
    fn custom_startup_timeout_is_loaded_and_preserved_on_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials/custom.json");
        write_private_fixture(
            &path,
            r#"{
                "base_url": "http://localhost:1234/v1/",
                "startup_timeout_secs": 420
            }"#,
        );

        let store = CredentialStore::new(&path);
        assert_eq!(store.load_startup_timeout_secs().unwrap(), Some(420));

        let credential = CustomCredential {
            base_url: "http://localhost:5678/v1/".to_string(),
            api_key: String::new(),
            api_name: "local".to_string(),
            headers: vec![],
            models: vec![],
            auto_discover: false,
        };
        store.save(&credential).unwrap();
        assert_eq!(store.load_startup_timeout_secs().unwrap(), Some(420));
    }

    #[test]
    fn lifecycle_feedback_defaults_false_and_is_preserved_for_legacy_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials/custom.json");
        write_private_fixture(
            &path,
            r#"{
                "base_url": "http://localhost:1234/v1/",
                "lifecycle_feedback": true
            }"#,
        );

        let store = CredentialStore::new(&path);
        let registry = store.load_registry().unwrap().unwrap();
        assert!(registry.providers[LEGACY_PROVIDER_ID].lifecycle_feedback);

        let credential = CustomCredential {
            base_url: "http://localhost:5678/v1/".to_string(),
            api_key: String::new(),
            api_name: "local".to_string(),
            headers: vec![],
            models: vec![],
            auto_discover: false,
        };
        store.save(&credential).unwrap();
        let persisted = std::fs::read_to_string(&path).unwrap();
        assert!(persisted.contains("\"lifecycle_feedback\": true"));

        let defaulted: CustomProvider =
            serde_json::from_str(r#"{"base_url":"http://localhost:1234/v1/"}"#).unwrap();
        assert!(!defaulted.lifecycle_feedback);
    }

    #[test]
    fn multi_model_backward_compat_empty_models_uses_api_name() {
        let json = r#"{
            "base_url": "http://localhost:1234/v1/",
            "api_key": "",
            "api_name": "single-model",
            "headers": []
        }"#;
        let cred: CustomCredential = serde_json::from_str(json).unwrap();
        assert_eq!(cred.api_name, "single-model");
        assert!(cred.models.is_empty());
        // The registration code will see empty models + non-empty api_name
        // and wrap it in a single-element CustomModel vec (legacy path).
    }
}
