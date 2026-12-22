//! Google Generative AI and Vertex `generateContent` wire protocol codec.
//!
//! Both public Gemini and Vertex AI expose the same content, function-calling,
//! and SSE response shapes. Endpoint construction and authentication remain in
//! provider registration; this module only maps the bounded canonical request.

pub(crate) mod cache;

use std::collections::HashMap;

use serde::Deserialize;
use serde_json::{Map, Value};

use crate::error::{AiError, ConfigError, DecodeError, ProviderError};
use crate::protocol::sse::SseEvent;
use crate::protocol::{emit_event, HttpRequestParts};
use crate::stream::{ResponseBuilder, StreamEvent, MAX_TOOL_ARGUMENT_BYTES};
use crate::types::{
    AssistantPart, ImageSource, Media, Message, OutputFormat, Protocol, ProviderPartMetadata,
    ReasoningConfig, Request, StopReason, ToolCallId, ToolChoice, ToolResultPart, Usage, UserPart,
};
use crate::validate::{normalize_request_reasoning, validate_request};

/// A thought signature is opaque continuation data, not visible content. Keep
/// it well below the aggregate response cap so a malicious provider cannot use
/// a single metadata field to retain an excessive allocation.
const MAX_THOUGHT_SIGNATURE_BYTES: usize = 64 * 1024;

/// Builds a Google Generative AI / Vertex streaming request.
pub(crate) fn build_request(
    model: &crate::catalog::Model,
    req: &Request,
) -> Result<HttpRequestParts, AiError> {
    crate::recorded_audio::check_media_budget(model, req)?;
    build_request_with_audio(model, req, |audio| Ok(google_inline_audio_part(audio)))
}

pub(crate) fn build_request_with_audio(
    model: &crate::catalog::Model,
    req: &Request,
    mut audio_part: impl FnMut(&crate::AudioMedia) -> Result<Option<Value>, AiError>,
) -> Result<HttpRequestParts, AiError> {
    let req = normalize_request_reasoning(req, &model.spec.capabilities);
    let (diagnostics, tools, use_strict_mode) = validate_for_dispatch(model, &req)?;

    let mut root = Map::new();
    if let Some(system) = &req.system {
        root.insert(
            "systemInstruction".to_owned(),
            system_instruction_value(vec![text_part(system.clone(), None, false)]),
        );
    }

    let contents = google_contents(model, &req, &mut audio_part)?;
    root.insert("contents".to_owned(), Value::Array(contents));

    if let Some(tools) = tools {
        root.insert("tools".to_owned(), tools);
        if let Some(tool_config) = google_tool_config(&req.tool_choice, use_strict_mode) {
            root.insert("toolConfig".to_owned(), tool_config);
        }
    }

    let generation_config = google_generation_config(model, &req);
    if !generation_config.is_empty() {
        root.insert(
            "generationConfig".to_owned(),
            Value::Object(generation_config),
        );
    }

    let body = crate::recorded_audio::encode(model, &Value::Object(root))?;
    // `api_name` is validated as a single safe path segment when the model is
    // registered. It cannot alter the configured endpoint authority or path.
    let url = model
        .endpoint
        .base_url
        .join(&format!(
            "models/{}:streamGenerateContent?alt=sse",
            model.spec.api_name
        ))
        .map_err(|error| AiError::Config(ConfigError::Parse(error.to_string())))?;
    let mut headers = http::HeaderMap::new();
    headers.insert(
        http::header::ACCEPT,
        http::HeaderValue::from_static("text/event-stream"),
    );
    crate::protocol::add_opencode_session_header(model, &req, &mut headers)?;

    Ok(HttpRequestParts {
        url,
        headers,
        body: bytes::Bytes::from(body),
        streaming: true,
        diagnostics,
    })
}

/// Side-effect-free request and tool-codec preflight, shared with Files admission.
/// Pi compatibility: packages/ai/src/api/google-generative-ai.ts:95-100 and
/// google-shared.ts:448-449 resolve strict sampling while building params,
/// before dispatch (constrained-sampling.ts:271-278).
fn validate_for_dispatch(
    model: &crate::catalog::Model,
    req: &Request,
) -> Result<(Vec<crate::error::Diagnostic>, Option<Value>, bool), AiError> {
    crate::json_repair::validate_tool_definitions(&req.tools).map_err(AiError::Decode)?;
    let req = normalize_request_reasoning(req, &model.spec.capabilities);
    let diagnostics = crate::protocol::route_validation(
        model,
        validate_request(
            &req,
            &model.spec.capabilities,
            &model.spec.limits,
            Protocol::GoogleGenerativeAi,
            &model.spec.id,
            req.compatibility,
        ),
    )?;
    let (tools, strict) = google_tools(model, &req)?;
    Ok((diagnostics, tools, strict))
}

fn google_contents(
    model: &crate::catalog::Model,
    req: &Request,
    audio_part: &mut impl FnMut(&crate::AudioMedia) -> Result<Option<Value>, AiError>,
) -> Result<Vec<Value>, AiError> {
    let mut contents = Vec::new();
    let mut tool_names = HashMap::<String, String>::new();
    let mut pending_calls = Vec::new();
    let include_tool_call_id = google_requires_tool_call_id(&model.spec.api_name);

    let nest_result_images = gemini_3_or_later(&model.spec.api_name);

    for message in &req.messages {
        match message {
            Message::User(user) => {
                let user = crate::video::prepare_user_message(model, user)?;
                let mut parts = Vec::new();
                let mut tool_result_media = Vec::new();
                for part in &user.content {
                    match part {
                        UserPart::Text(text) => parts.push(text_part(text.clone(), None, false)),
                        UserPart::Media(Media::Image(image)) => {
                            if model
                                .spec
                                .capabilities
                                .input_modalities
                                .contains(crate::types::Modality::Image)
                            {
                                if let Some(part) = google_inline_image_part(image) {
                                    parts.push(part);
                                }
                            }
                        }
                        UserPart::Media(Media::Audio(audio)) => {
                            if model.spec.supports_audio_input(audio.format) {
                                if let Some(part) = audio_part(audio)? {
                                    parts.push(part);
                                }
                            }
                        }
                        UserPart::Media(Media::Video(video)) => {
                            parts.push(serde_json::json!({"inlineData": {
                                "mimeType": video.media_type.as_ref(),
                                "data": base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &video.data),
                            }}));
                        }
                        UserPart::Media(Media::Document(document)) => {
                            if model
                                .spec
                                .capabilities
                                .input_modalities
                                .contains(crate::types::Modality::Pdf)
                            {
                                parts.push(serde_json::json!({
                                    "inlineData": {
                                        "mimeType": document.media_type.as_ref(),
                                        "data": document.preparation.encode(&document.data).as_ref(),
                                    }
                                }));
                            }
                        }
                        UserPart::ToolResult(result) => {
                            let id =
                                crate::protocol::normalize_tool_call_id(&result.tool_call_id.0);
                            let Some(name) = tool_names.get(&id) else {
                                // Pairing has already been validated. This is a
                                // defensive fallback for a direct codec caller in
                                // Lossy mode, where a malformed historical turn is
                                // deliberately omitted rather than guessed.
                                continue;
                            };
                            let mut images = Vec::new();
                            pending_calls.retain(|pending| pending != &id);
                            for part in &result.content {
                                let media = match part {
                                    ToolResultPart::Media(Media::Image(image))
                                        if model
                                            .spec
                                            .capabilities
                                            .input_modalities
                                            .contains(crate::types::Modality::Image) =>
                                    {
                                        let image = google_inline_image_part(image);
                                        if nest_result_images {
                                            images.extend(image);
                                            continue;
                                        }
                                        image
                                    }
                                    ToolResultPart::Media(Media::Audio(audio))
                                        if model.spec.supports_audio_input(audio.format) =>
                                    {
                                        audio_part(audio)?
                                    }
                                    _ => None,
                                };
                                tool_result_media.extend(media);
                            }
                            parts.push(function_response_part(
                                name,
                                &id,
                                result,
                                include_tool_call_id,
                                images,
                            ));
                        }
                    }
                }
                parts.extend(tool_result_media);
                push_content(&mut contents, "user", parts);
            }
            Message::Assistant(assistant) => {
                flush_missing_function_responses(
                    &mut contents,
                    &mut pending_calls,
                    &tool_names,
                    include_tool_call_id,
                );
                let same_google_model = assistant.protocol == Protocol::GoogleGenerativeAi
                    && assistant.model == model.spec.id;
                let mut pending_signature = None;
                let mut parts = Vec::new();
                for part in assistant.replay_parts(model) {
                    match part {
                        AssistantPart::ProviderMetadata(
                            ProviderPartMetadata::GoogleThoughtSignature { signature },
                        ) if same_google_model && signature_is_bounded(signature) => {
                            pending_signature = Some(signature.clone());
                        }
                        AssistantPart::ProviderMetadata(_) => {
                            pending_signature = None;
                        }
                        AssistantPart::Text(text) => {
                            let signature = pending_signature.take();
                            parts.push(text_part(text.clone(), signature, false));
                        }
                        AssistantPart::Reasoning(reasoning) => {
                            let signature = pending_signature.take();
                            // Google identifies reasoning by `thought: true`; the
                            // signature, when any, stays an independent marker.
                            // A signed thought with no text is still sent
                            // back, so its signature stays in position.
                            match (&reasoning.text, signature) {
                                (Some(text), signature) => {
                                    parts.push(text_part(text.clone(), signature, true))
                                }
                                (None, Some(signature)) => {
                                    parts.push(text_part(String::new(), Some(signature), true))
                                }
                                (None, None) => {}
                            }
                        }
                        AssistantPart::ToolCall(call) => {
                            let signature = pending_signature.take();
                            let args = serde_json::from_str::<Value>(&call.arguments_json)
                                .map_err(|error| {
                                    AiError::Decode(DecodeError::Json(error.to_string()))
                                })?;
                            if !args.is_object() {
                                return Err(AiError::Decode(DecodeError::Json(
                                    "Google function-call arguments must be an object".to_owned(),
                                )));
                            }
                            let id = crate::protocol::normalize_tool_call_id(&call.id.0);
                            tool_names.insert(id.clone(), call.name.clone());
                            pending_calls.push(id.clone());
                            parts.push(function_call_part(
                                call.name.clone(),
                                id,
                                args,
                                signature,
                                include_tool_call_id,
                            ));
                        }
                        AssistantPart::Media(_) => {
                            // A signature is position-bound. Never move one from
                            // an unsupported media part onto later text/calls.
                            pending_signature = None;
                        }
                    }
                }
                push_content(&mut contents, "model", parts);
            }
        }
    }

    flush_missing_function_responses(
        &mut contents,
        &mut pending_calls,
        &tool_names,
        include_tool_call_id,
    );
    // Google routes reject trailing model turns as unsupported prefill. Check
    // the encoded tail because an empty or lossy-dropped user turn may leave
    // model output last. Preserve that output and add only a wire-level cue.
    if contents
        .last()
        .is_some_and(|content| content["role"] == "model")
    {
        push_content(
            &mut contents,
            "user",
            vec![text_part("Continue.".to_owned(), None, false)],
        );
    }
    Ok(contents)
}

// Strict validation rejects missing results before encoding. Lossy historical
// replay must still pair every call, in original call order, before continuing.
fn flush_missing_function_responses(
    contents: &mut Vec<Value>,
    pending: &mut Vec<String>,
    names: &HashMap<String, String>,
    include_tool_call_id: bool,
) {
    let parts = pending
        .drain(..)
        .map(|id| {
            let result = crate::types::ToolResult {
                tool_call_id: ToolCallId(id.clone()),
                content: vec![ToolResultPart::Text(
                    "Tool execution result was not supplied by the caller.".to_owned(),
                )],
                is_error: true,
                added_tool_names: None,
                tool_name: None,
            };
            function_response_part(&names[&id], &id, &result, include_tool_call_id, Vec::new())
        })
        .collect();
    push_content(contents, "user", parts);
}

fn google_inline_image_part(image: &crate::types::ImageMedia) -> Option<Value> {
    let ImageSource::Inline(data) = &image.source else {
        return None;
    };
    let mime_type = image.media_type.as_ref()?.to_string();
    let encoded = image.preparation.encode(data).to_string();
    let mut inline_data = Map::new();
    inline_data.insert("mimeType".to_owned(), Value::String(mime_type));
    inline_data.insert("data".to_owned(), Value::String(encoded));
    let mut part = Map::new();
    part.insert("inlineData".to_owned(), Value::Object(inline_data));
    Some(Value::Object(part))
}

pub(crate) fn google_inline_audio_part(audio: &crate::types::AudioMedia) -> Option<Value> {
    use crate::types::{AudioFormat, AudioPayload};
    if let AudioPayload::ProviderRef(reference) = &audio.payload {
        return crate::google_files::usable(reference).then(|| {
            serde_json::json!({
                "fileData": {"mimeType": audio.mime_type(), "fileUri": reference.id}
            })
        });
    }
    let AudioPayload::Inline(_) = &audio.payload else {
        return None;
    };
    let mime_type = match audio.format {
        AudioFormat::Wav => "audio/wav",
        AudioFormat::Mp3 => "audio/mp3",
        AudioFormat::Aac => "audio/aac",
        AudioFormat::Flac => "audio/flac",
        AudioFormat::Opus => "audio/ogg",
        // Raw PCM needs sample-rate metadata absent from the canonical format.
        AudioFormat::Pcm16 => return None,
    };
    Some(serde_json::json!({
        "inlineData": {
            "mimeType": mime_type,
            "data": audio.encoded()?.as_ref(),
        }
    }))
}

fn text_part(text: String, signature: Option<String>, thought: bool) -> Value {
    let mut part = Map::new();
    part.insert("text".to_owned(), Value::String(text));
    if thought {
        part.insert("thought".to_owned(), Value::Bool(true));
    }
    if let Some(signature) = signature {
        part.insert("thoughtSignature".to_owned(), Value::String(signature));
    }
    Value::Object(part)
}

fn function_call_part(
    name: String,
    id: String,
    args: Value,
    signature: Option<String>,
    include_tool_call_id: bool,
) -> Value {
    let mut function_call = Map::new();
    function_call.insert("name".to_owned(), Value::String(name));
    if include_tool_call_id {
        function_call.insert("id".to_owned(), Value::String(id));
    }
    function_call.insert("args".to_owned(), args);
    let mut part = Map::new();
    part.insert("functionCall".to_owned(), Value::Object(function_call));
    if let Some(signature) = signature {
        part.insert("thoughtSignature".to_owned(), Value::String(signature));
    }
    Value::Object(part)
}

fn function_response_part(
    name: &str,
    id: &str,
    result: &crate::types::ToolResult,
    include_tool_call_id: bool,
    images: Vec<Value>,
) -> Value {
    let text = result
        .content
        .iter()
        .filter_map(|part| match part {
            ToolResultPart::Text(text) => Some(text.as_str()),
            ToolResultPart::Media(_) => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    let mut response = Map::new();
    response.insert(
        if result.is_error { "error" } else { "output" }.to_owned(),
        Value::String(text),
    );
    let mut function_response = Map::new();
    function_response.insert("name".to_owned(), Value::String(name.to_owned()));
    if include_tool_call_id {
        function_response.insert("id".to_owned(), Value::String(id.to_owned()));
    }
    if !images.is_empty() {
        function_response.insert("parts".into(), Value::Array(images));
    }
    function_response.insert("response".to_owned(), Value::Object(response));
    let mut part = Map::new();
    part.insert(
        "functionResponse".to_owned(),
        Value::Object(function_response),
    );
    Value::Object(part)
}

/// Google 2.x and older Cloud Code Assist routes reject function-call IDs;
/// Gemini 3+, Claude, and gpt-oss require them. Keep this model-family gate
/// aligned with the pinned Pi Google adapter rather than sending IDs universally.
fn google_requires_tool_call_id(model_id: &str) -> bool {
    let id = model_id.to_ascii_lowercase();
    id.starts_with("claude-") || id.starts_with("gpt-oss-") || gemini_3_or_later(&id)
}

// Pi compatibility: packages/ai/src/api/google-shared.ts:176-181 (fe8a6f5dc).
// Match the first versioned Gemini token, even behind a vendor prefix.
pub(super) fn gemini_3_or_later(id: &str) -> bool {
    let id = id.to_ascii_lowercase();
    id.match_indices("gemini-")
        .find_map(|(offset, prefix)| {
            let suffix = &id[offset + prefix.len()..];
            let version = suffix.strip_prefix("live-").unwrap_or(suffix);
            let end = version.bytes().take_while(u8::is_ascii_digit).count();
            version[..end].parse::<u32>().ok()
        })
        .is_some_and(|major| major >= 3)
}

fn content_value(role: &str, parts: Vec<Value>) -> Value {
    let mut content = Map::new();
    content.insert("role".to_owned(), Value::String(role.to_owned()));
    content.insert("parts".to_owned(), Value::Array(parts));
    Value::Object(content)
}

fn system_instruction_value(parts: Vec<Value>) -> Value {
    let mut instruction = Map::new();
    instruction.insert("parts".to_owned(), Value::Array(parts));
    Value::Object(instruction)
}

/// Gemini accepts adjacent same-role content, but combining it avoids invalid
/// alternation around a function-response turn without altering part order.
fn push_content(contents: &mut Vec<Value>, role: &str, parts: Vec<Value>) {
    if parts.is_empty() {
        return;
    }
    if let Some(Value::Object(last)) = contents.last_mut() {
        if last.get("role") == Some(&Value::String(role.to_owned())) {
            if let Some(Value::Array(existing)) = last.get_mut("parts") {
                existing.extend(parts);
                return;
            }
        }
    }
    contents.push(content_value(role, parts));
}

fn google_tools(
    model: &crate::catalog::Model,
    req: &Request,
) -> Result<(Option<Value>, bool), AiError> {
    if req.tools.is_empty()
        || !model.spec.capabilities.tools
        || matches!(req.tool_choice, ToolChoice::None)
    {
        return Ok((None, false));
    }
    let mut use_strict_mode = false;
    let mut declarations = Vec::with_capacity(req.tools.len());
    for tool in &req.tools {
        // Strict JSON-schema constrained sampling rewrites the tool schema into
        // Google's validated subset; otherwise the canonical JSON Schema is sent
        // unchanged.
        let (parameters, strict) = crate::constrained_sampling::function_tool_parameters(
            tool,
            super::strict_mode_for(model),
        )?;
        use_strict_mode |= strict;
        let mut declaration = Map::new();
        declaration.insert("name".to_owned(), Value::String(tool.name.clone()));
        if !tool.description.is_empty() {
            declaration.insert(
                "description".to_owned(),
                Value::String(tool.description.clone()),
            );
        }
        declaration.insert("parametersJsonSchema".to_owned(), parameters);
        declarations.push(Value::Object(declaration));
    }
    let mut tool = Map::new();
    tool.insert(
        "functionDeclarations".to_owned(),
        Value::Array(declarations),
    );
    Ok((
        Some(Value::Array(vec![Value::Object(tool)])),
        use_strict_mode,
    ))
}

fn google_tool_config(choice: &ToolChoice, use_strict_mode: bool) -> Option<Value> {
    let mut function_calling = Map::new();
    match choice {
        ToolChoice::Auto => {
            // Validated tool-calling mode enforces the declared parameter
            // schemas; a strict tool request selects it.
            let mode = if use_strict_mode { "VALIDATED" } else { "AUTO" };
            function_calling.insert("mode".to_owned(), Value::String(mode.to_owned()));
        }
        ToolChoice::Required => {
            function_calling.insert("mode".to_owned(), Value::String("ANY".to_owned()));
        }
        ToolChoice::Named(name) => {
            function_calling.insert("mode".to_owned(), Value::String("ANY".to_owned()));
            function_calling.insert(
                "allowedFunctionNames".to_owned(),
                Value::Array(vec![Value::String(name.clone())]),
            );
        }
        ToolChoice::None => return None,
    }
    let mut config = Map::new();
    config.insert(
        "functionCallingConfig".to_owned(),
        Value::Object(function_calling),
    );
    Some(Value::Object(config))
}

fn google_generation_config(model: &crate::catalog::Model, req: &Request) -> Map<String, Value> {
    let mut config = Map::new();
    if let Some(max_tokens) = crate::effective_output_token_cap(model, req.max_output_tokens) {
        config.insert("maxOutputTokens".to_owned(), Value::from(max_tokens));
    }
    if let Some(temperature) = req.temperature {
        config.insert("temperature".to_owned(), Value::from(temperature));
    }
    if !req.stop.is_empty() {
        config.insert(
            "stopSequences".to_owned(),
            Value::Array(req.stop.iter().cloned().map(Value::String).collect()),
        );
    }
    match &req.output_format {
        OutputFormat::JsonObject if model.spec.capabilities.structured_output => {
            config.insert(
                "responseMimeType".to_owned(),
                Value::String("application/json".to_owned()),
            );
        }
        OutputFormat::JsonSchema(schema) if model.spec.capabilities.structured_output => {
            config.insert(
                "responseMimeType".to_owned(),
                Value::String("application/json".to_owned()),
            );
            config.insert("responseJsonSchema".to_owned(), schema.schema.clone());
        }
        _ => {}
    }

    if model.spec.capabilities.reasoning.is_some() {
        if let Some(thinking) = google_thinking_config(model, &req.reasoning, req.max_output_tokens)
        {
            config.insert("thinkingConfig".to_owned(), thinking);
        }
    }
    config
}

// Pi compatibility: packages/ai/src/api/google-shared.ts:105-113 (001ffff32).
pub(crate) fn effort_budget(
    cap: &crate::ReasoningCapability,
    effort: crate::ReasoningEffort,
) -> Option<u64> {
    cap.budget(if effort == crate::ReasoningEffort::Xhigh {
        crate::ReasoningEffort::High
    } else {
        effort
    })
}

fn google_thinking_config(
    model: &crate::catalog::Model,
    reasoning: &ReasoningConfig,
    requested_output_limit: Option<u64>,
) -> Option<Value> {
    let cap = model.spec.capabilities.reasoning.as_ref()?;
    let mut config = Map::new();
    let budget = match reasoning {
        ReasoningConfig::Off if cap.control == crate::types::ReasoningControl::TokenBudget => {
            Some(0)
        }
        ReasoningConfig::Budget(budget) => Some(*budget),
        ReasoningConfig::Effort(effort) => effort_budget(cap, *effort),
        _ => None,
    };
    let _ = requested_output_limit; // shared validation reserves answer space
    if let Some(budget) = budget {
        config.insert("thinkingBudget".to_owned(), Value::from(budget));
    } else {
        let value = cap.wire_value(reasoning)?;
        config.insert(
            "thinkingLevel".to_owned(),
            Value::String(value.to_ascii_uppercase()),
        );
    }
    if *reasoning != ReasoningConfig::Off {
        config.insert("includeThoughts".to_owned(), Value::Bool(true));
    }
    Some(Value::Object(config))
}

#[derive(Deserialize)]
struct GoogleStreamResponse {
    #[serde(default, rename = "responseId")]
    response_id: Option<String>,
    #[serde(default)]
    candidates: Vec<GoogleCandidate>,
    #[serde(default, rename = "usageMetadata")]
    usage_metadata: Option<GoogleUsageMetadata>,
    #[serde(default, rename = "promptFeedback")]
    prompt_feedback: Option<GooglePromptFeedback>,
    #[serde(default)]
    error: Option<GoogleProviderError>,
}

#[derive(Deserialize)]
struct GoogleCandidate {
    #[serde(default)]
    index: Option<u64>,
    #[serde(default)]
    content: Option<GoogleContent>,
    #[serde(default, rename = "finishReason")]
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct GoogleContent {
    #[serde(default)]
    parts: Vec<GooglePart>,
}

#[derive(Deserialize)]
struct GooglePart {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    thought: bool,
    #[serde(default, rename = "thoughtSignature")]
    thought_signature: Option<String>,
    #[serde(default, rename = "functionCall")]
    function_call: Option<GoogleFunctionCall>,
}

#[derive(Deserialize)]
struct GoogleFunctionCall {
    #[serde(default)]
    name: String,
    #[serde(default)]
    id: Option<String>,
    #[serde(default = "empty_object")]
    args: Value,
}

fn empty_object() -> Value {
    Value::Object(Map::new())
}

#[derive(Deserialize)]
struct GoogleUsageMetadata {
    #[serde(default, rename = "promptTokenCount")]
    prompt_tokens: u64,
    #[serde(default, rename = "cachedContentTokenCount")]
    cached_content_tokens: u64,
    #[serde(default, rename = "candidatesTokenCount")]
    candidate_tokens: u64,
    #[serde(default, rename = "thoughtsTokenCount")]
    thoughts_tokens: u64,
    #[serde(default, rename = "totalTokenCount")]
    total_tokens: u64,
}

#[derive(Deserialize)]
struct GooglePromptFeedback {
    #[serde(default, rename = "blockReason")]
    block_reason: Option<String>,
}

#[derive(Deserialize)]
struct GoogleProviderError {
    #[serde(default)]
    code: Option<Value>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    message: String,
}

/// Decodes one Google SSE frame into canonical stream events.
pub(crate) fn decode_stream_event(
    _model: &crate::catalog::Model,
    sse_event: &SseEvent,
    builder: &mut ResponseBuilder,
) -> Result<Vec<StreamEvent>, AiError> {
    builder.observe_provider_stream_event()?;
    let raw_data = sse_event.data.trim();
    if raw_data.is_empty() {
        return Ok(Vec::new());
    }
    if raw_data == "[DONE]" {
        return Err(AiError::StreamProtocol(
            crate::StreamProtocolError::MissingFinish,
        ));
    }

    let data: GoogleStreamResponse = serde_json::from_str(raw_data)
        .map_err(|error| AiError::Decode(DecodeError::Json(error.to_string())))?;
    if let Some(error) = data.error {
        return Err(AiError::Provider(ProviderError {
            code: error.code.map(|value| match value {
                Value::String(value) => value,
                other => other.to_string(),
            }),
            kind: error.status,
            message: error.message,
            request_id: data.response_id,
        }));
    }

    // Pi compatibility: packages/ai/src/api/google-generative-ai.ts:101-113
    // (117eac3a0). Only report known enum values, never free-form feedback.
    if let Some(reason) = data
        .prompt_feedback
        .and_then(|feedback| feedback.block_reason)
        .filter(|s| !s.is_empty())
    {
        let label = match reason.as_str() {
            "BLOCK_REASON_UNSPECIFIED"
            | "BLOCKED_REASON_UNSPECIFIED"
            | "SAFETY"
            | "OTHER"
            | "BLOCKLIST"
            | "PROHIBITED_CONTENT"
            | "IMAGE_SAFETY"
            | "MODEL_ARMOR"
            | "JAILBREAK" => reason.as_str(),
            _ => "unknown",
        };
        return Err(AiError::Provider(ProviderError {
            code: Some("invalid_prompt".into()),
            kind: None,
            message: format!("Google prompt blocked: {label}"),
            request_id: None,
        }));
    }

    if let Some(response_id) = data.response_id.filter(|id| !id.is_empty()) {
        if builder.response_id.is_none() {
            builder.response_id = Some(response_id);
        }
    }

    let mut events = Vec::new();
    ensure_started(&mut events, builder)?;

    if let Some(usage) = data.usage_metadata {
        builder.usage = Some(map_usage(usage)?);
    }

    let candidate = data
        .candidates
        .into_iter()
        .find(|candidate| candidate.index.unwrap_or(0) == 0);
    if let Some(candidate) = candidate {
        if let Some(content) = candidate.content {
            for (part_index, part) in content.parts.into_iter().enumerate() {
                if let Some(text) = part.text {
                    decode_google_text_part(
                        &mut events,
                        builder,
                        part_index,
                        text,
                        part.thought,
                        part.thought_signature.as_deref(),
                    )?;
                }
                if let Some(function_call) = part.function_call {
                    decode_google_function_call(
                        &mut events,
                        builder,
                        function_call,
                        part.thought_signature.as_deref(),
                    )?;
                }
            }
        }
        if let Some(reason) = candidate.finish_reason {
            let has_tool_calls = !builder.tool_call_builders.is_empty();
            finish_google(
                &mut events,
                builder,
                map_stop_reason(&reason, has_tool_calls),
            )?;
        }
    }

    Ok(events)
}

fn ensure_started(
    events: &mut Vec<StreamEvent>,
    builder: &mut ResponseBuilder,
) -> Result<(), AiError> {
    if !builder.started {
        emit_event(
            events,
            builder,
            StreamEvent::Started {
                response_id: builder.response_id.clone(),
            },
        )?;
    }
    Ok(())
}

fn decode_google_text_part(
    events: &mut Vec<StreamEvent>,
    builder: &mut ResponseBuilder,
    provider_part_index: usize,
    text: String,
    thought: bool,
    signature: Option<&str>,
) -> Result<(), AiError> {
    let kind = if thought { "reasoning" } else { "text" };
    let key = format!("google_candidate_0_{kind}");
    // SSE part positions restart in every chunk, not in every logical part.
    // Only the first part of a chunk can continue the last allocated part;
    // a tool call, another text kind, or another part in this chunk is a boundary.
    // A different signature also starts a new part: metadata is position-bound
    // and the builder must never silently retain the earlier signature instead.
    let continues = provider_part_index == 0
        && builder
            .provider_to_canonical_indices
            .get(&key)
            .is_some_and(|index| {
                *index + 1 == builder.next_canonical_index
                    && !matches!(
                        builder.part_metadata.get(index),
                        Some(ProviderPartMetadata::GoogleThoughtSignature { signature: prior })
                            if signature.is_some_and(|next| !next.is_empty() && next != prior)
                    )
            });
    if !continues {
        builder.provider_to_canonical_indices.remove(&key);
    }
    let index = google_canonical_index(builder, &key);
    if thought {
        if !builder.reasoning_text_buffers.contains_key(&index) {
            emit_event(events, builder, StreamEvent::ReasoningStart { index })?;
        }
    } else if !builder.text_buffers.contains_key(&index) {
        emit_event(events, builder, StreamEvent::TextStart { index })?;
    }
    attach_thought_signature(builder, index, signature)?;

    // generateContent streams text deltas, not cumulative text snapshots. A
    // repeated or prefix-related chunk is still new content. Deduplicating it
    // corrupts both visible output and the signed part replayed on the next
    // request. Function-call argument snapshots have separate merge handling.
    if text.is_empty() {
        return Ok(());
    }
    let delta = text;
    if thought {
        emit_event(
            events,
            builder,
            StreamEvent::ReasoningDelta { index, delta },
        )?;
    } else {
        emit_event(events, builder, StreamEvent::TextDelta { index, delta })?;
    }
    Ok(())
}

fn decode_google_function_call(
    events: &mut Vec<StreamEvent>,
    builder: &mut ResponseBuilder,
    call: GoogleFunctionCall,
    signature: Option<&str>,
) -> Result<(), AiError> {
    if !call.args.is_object() {
        return Err(AiError::Decode(DecodeError::Json(
            "Google function-call args must be an object".to_owned(),
        )));
    }
    if call.name.is_empty() {
        return Err(AiError::Decode(DecodeError::Json(
            "Google function-call name is empty".to_owned(),
        )));
    }
    // Part positions are local to each SSE chunk: two independent calls may
    // both be parts[0]. Only a provider call ID can identify a cumulative update.
    // Older Google routes omit IDs and send complete calls, so each occurrence
    // needs its own canonical index, even for identical names and arguments.
    let id = call
        .id
        .filter(|id| !id.is_empty())
        .map(|id| crate::protocol::normalize_tool_call_id(&id));
    let index = if let Some(id) = &id {
        google_canonical_index(builder, &format!("google_candidate_0_function_id_{id}"))
    } else {
        let index = builder.next_canonical_index;
        builder.next_canonical_index += 1;
        index
    };
    if let Some(existing) = builder.tool_call_builders.get(&index) {
        if existing.name != call.name {
            return Err(DecodeError::InvalidProviderField(
                "Google function-call name changed for the same ID".to_owned(),
            )
            .into());
        }
    } else {
        let id = id.unwrap_or_else(|| format!("google_call_{index}"));
        emit_event(
            events,
            builder,
            StreamEvent::ToolCallStart {
                async_execution: false,
                index,
                id: ToolCallId(id),
                name: call.name,
            },
        )?;
    }
    attach_thought_signature(builder, index, signature)?;

    // Gemini may send cumulative function-call snapshots. Keep a merged object
    // privately until terminal rather than appending multiple complete JSON
    // objects into canonical tool arguments.
    let (old_size, new_size) = match builder.google_function_args.get(&index) {
        Some((prior, size)) => (
            *size,
            size.checked_add_signed(merged_size_change(prior, &call.args)?)
                .ok_or(DecodeError::ToolArgumentsTooLarge)?,
        ),
        None => (0, argument_json_size(&call.args)?),
    };
    if new_size > MAX_TOOL_ARGUMENT_BYTES {
        return Err(DecodeError::ToolArgumentsTooLarge.into());
    }
    // Reserve the prospective size before mutating retained state. Only changed
    // subtrees are measured; untouched argument prefixes are neither reparsed
    // nor serialized on each delta.
    builder.resize_buffered_content(old_size, new_size)?;
    match builder.google_function_args.get_mut(&index) {
        Some((prior, size)) => {
            merge_json_object(prior, call.args);
            *size = new_size;
        }
        None => {
            builder
                .google_function_args
                .insert(index, (call.args, new_size));
        }
    }
    Ok(())
}

fn attach_thought_signature(
    builder: &mut ResponseBuilder,
    index: usize,
    signature: Option<&str>,
) -> Result<(), AiError> {
    let Some(signature) = signature.filter(|signature| !signature.is_empty()) else {
        return Ok(());
    };
    if !signature_is_bounded(signature) {
        return Err(AiError::Decode(DecodeError::ResponseTooLarge));
    }
    builder.set_provider_metadata(
        index,
        ProviderPartMetadata::GoogleThoughtSignature {
            signature: signature.to_owned(),
        },
    )
}

fn signature_is_bounded(signature: &str) -> bool {
    !signature.is_empty() && signature.len() <= MAX_THOUGHT_SIGNATURE_BYTES
}

fn google_canonical_index(builder: &mut ResponseBuilder, key: &str) -> usize {
    if let Some(index) = builder.provider_to_canonical_indices.get(key) {
        return *index;
    }
    let index = builder.next_canonical_index;
    builder.next_canonical_index += 1;
    builder
        .provider_to_canonical_indices
        .insert(key.to_owned(), index);
    index
}

// Count escaped JSON bytes without materializing a serialized copy. Every
// subtree of a valid tool argument must itself fit the argument ceiling.
fn argument_json_size(value: &impl serde::Serialize) -> Result<usize, AiError> {
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self
                .0
                .checked_add(bytes.len())
                .filter(|size| *size <= MAX_TOOL_ARGUMENT_BYTES)
                .ok_or_else(|| std::io::Error::other("tool arguments exceed byte limit"))?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter(0);
    serde_json::to_writer(&mut counter, value)
        .map_err(|_| AiError::Decode(DecodeError::ToolArgumentsTooLarge))?;
    Ok(counter.0)
}

fn merged_size_change(target: &Value, source: &Value) -> Result<isize, AiError> {
    match (target, source) {
        (Value::Object(target), Value::Object(source)) => {
            let mut change = 0;
            let mut members = target.len();
            for (key, value) in source {
                if let Some(existing) = target.get(key) {
                    change += merged_size_change(existing, value)?;
                } else {
                    // A new member contributes its quoted key, colon, value,
                    // and a comma unless it is the object's first member.
                    change += (argument_json_size(key)?
                        + 1
                        + argument_json_size(value)?
                        + usize::from(members > 0)) as isize;
                    members += 1;
                }
            }
            Ok(change)
        }
        _ => Ok(argument_json_size(source)? as isize - argument_json_size(target)? as isize),
    }
}

fn merge_json_object(target: &mut Value, source: Value) {
    match (target, source) {
        (Value::Object(target), Value::Object(source)) => {
            for (key, value) in source {
                match target.get_mut(&key) {
                    Some(existing) => merge_json_object(existing, value),
                    None => {
                        target.insert(key, value);
                    }
                }
            }
        }
        (target, source) => *target = source,
    }
}

fn finish_google(
    events: &mut Vec<StreamEvent>,
    builder: &mut ResponseBuilder,
    stop_reason: StopReason,
) -> Result<(), AiError> {
    close_google_text_parts(events, builder)?;
    close_google_tool_calls(events, builder)?;
    builder.set_stop_reason(stop_reason);
    if let Some(usage) = builder.usage {
        emit_event(events, builder, StreamEvent::Usage(usage))?;
    }
    let response = builder.finish_mut()?;
    emit_event(events, builder, StreamEvent::Finished(response))
}

fn close_google_text_parts(
    events: &mut Vec<StreamEvent>,
    builder: &mut ResponseBuilder,
) -> Result<(), AiError> {
    let mut text_indices = builder
        .text_buffers
        .keys()
        .copied()
        .filter(|index| !builder.ended_indices.contains(index))
        .collect::<Vec<_>>();
    text_indices.sort_unstable();
    for index in text_indices {
        emit_event(events, builder, StreamEvent::TextEnd { index })?;
    }
    let mut reasoning_indices = builder
        .reasoning_text_buffers
        .keys()
        .copied()
        .filter(|index| !builder.ended_indices.contains(index))
        .collect::<Vec<_>>();
    reasoning_indices.sort_unstable();
    for index in reasoning_indices {
        emit_event(events, builder, StreamEvent::ReasoningEnd { index })?;
    }
    Ok(())
}

fn close_google_tool_calls(
    events: &mut Vec<StreamEvent>,
    builder: &mut ResponseBuilder,
) -> Result<(), AiError> {
    let mut indices = builder
        .tool_call_builders
        .keys()
        .copied()
        .filter(|index| !builder.ended_indices.contains(index))
        .collect::<Vec<_>>();
    indices.sort_unstable();
    for index in indices {
        if let Some((args, size)) = builder.google_function_args.remove(&index) {
            builder.release_buffered_content(size);
            let args = serde_json::to_string(&args)
                .map_err(|error| AiError::Decode(DecodeError::Json(error.to_string())))?;
            emit_event(
                events,
                builder,
                StreamEvent::ToolCallArgsDelta { index, delta: args },
            )?;
        }
        emit_event(
            events,
            builder,
            StreamEvent::ToolCallEnd {
                index,
                argument_error: None,
            },
        )?;
    }
    Ok(())
}

fn map_stop_reason(reason: &str, has_tool_calls: bool) -> StopReason {
    match reason {
        "STOP" if has_tool_calls => StopReason::ToolUse,
        "STOP" => StopReason::EndTurn,
        "MAX_TOKENS" => StopReason::MaxTokens,
        "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" | "IMAGE_SAFETY" => {
            StopReason::Refusal
        }
        // Pi maps these finishes to "error" (packages/ai/src/api/google-shared.ts:593-601 at 001ffff32); they end the turn as Other here.
        other => StopReason::Other(other.to_owned()),
    }
}

fn map_usage(usage: GoogleUsageMetadata) -> Result<Usage, AiError> {
    if usage.cached_content_tokens > usage.prompt_tokens {
        return Err(AiError::Decode(DecodeError::UsageUnderflow));
    }
    let input_tokens = usage.prompt_tokens - usage.cached_content_tokens;
    // Google reports thought tokens separately from candidate tokens; both
    // contribute to canonical output while thoughts remain the reasoning subset.
    let output_tokens = usage
        .candidate_tokens
        .checked_add(usage.thoughts_tokens)
        .ok_or(AiError::Decode(DecodeError::UsageUnderflow))?;
    let calculated_total = usage
        .prompt_tokens
        .checked_add(output_tokens)
        .ok_or(AiError::Decode(DecodeError::UsageUnderflow))?;
    let total_tokens = if usage.total_tokens == 0 {
        calculated_total
    } else {
        usage.total_tokens
    };
    Ok(Usage {
        input_tokens,
        cache_read_tokens: usage.cached_content_tokens,
        cache_write_tokens: 0,
        cache_write_1h_tokens: 0,
        output_tokens,
        reasoning_tokens: usage.thoughts_tokens,
        total_tokens,
    })
}

#[cfg(test)]
mod tests;
