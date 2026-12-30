#![allow(missing_docs)]

//! A clip the provider refuses must not fail the turn or poison the session.
//! Scripted loopback endpoint and synthetic bytes; no audio understanding.

use std::sync::Arc;

use base64::Engine;
use octet_agent::{
    Agent, AgentCompactionMode, AgentConfig, AgentEvent, CoreTools, EffectBroker, EffectPolicy,
    ExtensionHost, InputPart, SandboxConfig, Session, UserInput,
};
use octet_ai::{
    AiClient, AudioFormat, AudioMedia, AudioPayload, Media, Modality, Model, ModelCatalog, ModelId,
};
use serde_json::{json, Value};
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const GOOD: &[u8] = b"good clip";
const BAD: &[u8] = b"bad clip";

fn encoded(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn holds(body: &[u8], clip: &[u8]) -> bool {
    String::from_utf8_lossy(body).contains(&encoded(clip))
}

fn answer() -> ResponseTemplate {
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(concat!(
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"r\"}}\n\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"m\",\"role\":\"assistant\",\"content\":[]}}\n\n",
            "data: {\"type\":\"response.content_part.added\",\"output_index\":0,\"content_index\":0,\"part\":{\"type\":\"output_text\"}}\n\n",
            "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"delta\":\"ok\"}\n\n",
            "data: {\"type\":\"response.output_text.done\",\"output_index\":0,\"content_index\":0}\n\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"m\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\",\"annotations\":[]}]}}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"id\":\"m\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\",\"annotations\":[]}]}],\"usage\":{\"input_tokens\":1,\"output_tokens\":1,\"total_tokens\":2}}}\n\n",
        ))
}

fn refusal(code: &str, message: &str, in_stream: bool) -> ResponseTemplate {
    let error = json!({"code": code, "message": message, "type": "invalid_request_error"});
    if in_stream {
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(format!(
                "data: {}\n\n",
                json!({"type": "response.failed", "response": {"id": "r", "status": "failed", "error": error}})
            ))
    } else {
        ResponseTemplate::new(400).set_body_json(json!({ "error": error }))
    }
}

async fn server(
    refuse: impl Fn(&[u8]) -> Option<ResponseTemplate> + Send + Sync + 'static,
) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(move |request: &Request| refuse(&request.body).unwrap_or_else(answer))
        .mount(&server)
        .await;
    server
}

fn model(uri: &str) -> Model {
    let mut model = ModelCatalog::builtin()
        .unwrap()
        .resolve(&ModelId("gpt-5.4-mini-responses".into()))
        .unwrap();
    let endpoint = Arc::make_mut(&mut model.endpoint);
    endpoint.base_url = url::Url::parse(&format!("{uri}/")).unwrap();
    endpoint.auth = octet_ai::Auth::None;
    endpoint.transport = octet_ai::EndpointTransport::Http;
    let spec = Arc::make_mut(&mut model.spec);
    spec.api_name = "gpt-6.3-astra".into();
    spec.capabilities.input_modalities = spec.capabilities.input_modalities.with(Modality::Audio);
    model
}

fn agent(uri: &str, session: Session, workspace: &std::path::Path) -> Agent {
    let mut extensions = ExtensionHost::new();
    extensions.load(&CoreTools);
    let mut agent = Agent::new(AgentConfig {
        client: AiClient::new(),
        model: model(uri),
        session,
        system: "Listen.".into(),
        sandbox: SandboxConfig::new(workspace),
        effect_broker: EffectBroker::new(EffectPolicy::UnsafeHost),
        extensions,
        max_turns: Some(4),
        reasoning: octet_ai::ReasoningConfig::Off,
        reasoning_mode: Default::default(),
        cache_retention: Default::default(),
        session_id: None,
    })
    .unwrap();
    agent
        .set_compaction_token_mode(AgentCompactionMode::Disabled, 0.9, 2)
        .unwrap();
    agent
}

fn clips(text: &str, clips: &[&[u8]]) -> UserInput {
    let mut parts = vec![InputPart::Text(text.into())];
    parts.extend(clips.iter().map(|clip| {
        InputPart::Media(Media::Audio(AudioMedia {
            payload: AudioPayload::Inline(bytes::Bytes::copy_from_slice(clip)),
            format: AudioFormat::Wav,
            transcript: None,
            preparation: Default::default(),
        }))
    }));
    parts.into()
}

async fn run(agent: &mut Agent, input: UserInput) -> (String, Vec<String>) {
    let (mut text, mut notices) = (String::new(), Vec::new());
    let mut run = agent.prompt(input).await.unwrap();
    while let Some(event) = run.next().await {
        match event {
            AgentEvent::OutputDelta { text: delta, .. } => text.push_str(&delta),
            AgentEvent::AudioLeftOut { message, clips } => {
                assert_eq!(clips, 1);
                notices.push(message);
            }
            _ => {}
        }
    }
    (text, notices)
}

async fn bodies(server: &MockServer) -> Vec<Vec<u8>> {
    let requests = server.received_requests().await.unwrap();
    requests.into_iter().map(|request| request.body).collect()
}

#[tokio::test]
async fn a_refused_clip_is_left_out_and_never_sent_again() {
    for in_stream in [false, true] {
        for code in ["invalid_audio_data", "audio_too_short", "audio_too_large"] {
            let server = server(move |body| {
                holds(body, BAD).then(|| refusal(code, "Not usable.", in_stream))
            })
            .await;
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("s.jsonl");
            let mut first = agent(&server.uri(), Session::create(&path).unwrap(), dir.path());
            first.complete(clips("first", &[GOOD])).await.unwrap();
            let (text, notices) = run(&mut first, clips("second", &[BAD])).await;
            assert_eq!(text, "ok", "{code} in_stream={in_stream}");
            let [notice] = notices.as_slice() else {
                panic!("one notice: {notices:?}");
            };
            assert!(notice.contains("left out 1 clip"), "{notice}");
            assert!(!notice.contains("Not usable"), "remote text: {notice}");
            first.complete("third").await.unwrap();
            drop(first);
            let mut resumed = agent(&server.uri(), Session::open(&path).unwrap(), dir.path());
            resumed.complete("fourth").await.unwrap();

            let sent = bodies(&server).await;
            let refused = sent.iter().map(|body| holds(body, BAD)).collect::<Vec<_>>();
            assert_eq!(refused, [false, true, false, false, false]);
            assert!(sent.iter().all(|body| holds(body, GOOD)));
            let retried = String::from_utf8_lossy(&sent[2]);
            assert!(retried.contains("second"), "{retried}");
            assert!(retried.contains("audio left out"), "{retried}");
            // The session keeps the user's original clip.
            assert!(holds(&std::fs::read(&path).unwrap(), BAD));
        }
    }
}

#[tokio::test]
async fn a_combined_limit_leaves_out_older_clips_first() {
    let server = server(|body| {
        (holds(body, GOOD) && holds(body, BAD)).then(|| {
            refusal(
                "audio_too_large",
                "The combined audio input is too large.",
                false,
            )
        })
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let session = Session::create(dir.path().join("s.jsonl")).unwrap();
    let mut agent = agent(&server.uri(), session, dir.path());
    agent.complete(clips("first", &[GOOD])).await.unwrap();
    agent.complete(clips("second", &[BAD])).await.unwrap();
    let sent = bodies(&server).await;
    assert_eq!(sent.len(), 3);
    assert!(holds(&sent[2], BAD) && !holds(&sent[2], GOOD));
}

#[tokio::test]
async fn other_refusals_and_requests_without_audio_are_not_retried() {
    for (code, input) in [
        ("invalid_prompt", clips("only", &[BAD])),
        ("invalid_audio_data", "no audio here".into()),
    ] {
        let server = server(move |_| Some(refusal(code, "Not usable.", false))).await;
        let dir = tempfile::tempdir().unwrap();
        let session = Session::create(dir.path().join("s.jsonl")).unwrap();
        let mut agent = agent(&server.uri(), session, dir.path());
        agent.complete(input).await.unwrap_err();
        assert_eq!(bodies(&server).await.len(), 1, "{code}");
    }
}

#[tokio::test]
async fn a_provider_that_refuses_everything_stops_the_turn() {
    let server = server(|_| Some(refusal("invalid_audio", "Not usable.", false))).await;
    let dir = tempfile::tempdir().unwrap();
    let session = Session::create(dir.path().join("s.jsonl")).unwrap();
    let mut agent = agent(&server.uri(), session, dir.path());
    agent
        .complete(clips("only", &[GOOD, BAD]))
        .await
        .unwrap_err();
    let sent = bodies(&server).await;
    assert_eq!(sent.len(), 2, "one attempt with the clips, one without");
    let last: Value = serde_json::from_slice(&sent[1]).unwrap();
    assert!(!last.to_string().contains("input_audio"));
}

#[tokio::test]
async fn a_refused_clip_read_by_a_tool_is_left_out_in_the_same_turn() {
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let server = server(move |body| {
        if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            let call = json!({"type": "function_call", "id": "f", "call_id": "read-audio", "name": "read", "arguments": "{\"path\":\"clip.wav\"}", "status": "completed"});
            let frames = [
                json!({"type": "response.created", "response": {"id": "r"}}),
                json!({"type": "response.output_item.added", "output_index": 0, "item": call}),
                json!({"type": "response.function_call_arguments.done", "output_index": 0, "item_id": "f", "arguments": call["arguments"]}),
                json!({"type": "response.output_item.done", "output_index": 0, "item": call}),
                json!({"type": "response.completed", "response": {"id": "r", "status": "completed", "output": [call], "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}}}),
            ];
            let stream = frames.iter().map(|frame| format!("data: {frame}\n\n"));
            return Some(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(stream.collect::<String>()),
            );
        }
        String::from_utf8_lossy(body)
            .contains("input_audio")
            .then(|| refusal("invalid_audio_data", "Not usable.", false))
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("clip.wav"), b"RIFF$\0\0\0WAVEfmt garbage").unwrap();
    let session = Session::create(dir.path().join("s.jsonl")).unwrap();
    let mut agent = agent(&server.uri(), session, dir.path());
    let (text, notices) = run(&mut agent, "Listen to clip.wav".into()).await;
    assert_eq!((text.as_str(), notices.len()), ("ok", 1));
    agent.complete("Next question.").await.unwrap();
    let sent = bodies(&server).await;
    let audio = sent
        .iter()
        .map(|body| String::from_utf8_lossy(body).contains("input_audio"));
    assert_eq!(audio.collect::<Vec<_>>(), [false, true, false, false]);
    assert!(String::from_utf8_lossy(&sent[3]).contains("read-audio"));
}

#[tokio::test]
async fn the_model_is_told_about_a_recording_octet_cannot_send() {
    let server = server(|_| None).await;
    let dir = tempfile::tempdir().unwrap();
    let session = Session::create(dir.path().join("s.jsonl")).unwrap();
    let mut agent = agent(&server.uri(), session, dir.path());
    let mut input = clips("first", &[GOOD]);
    // AAC without the MP4 container that Responses needs.
    let raw_aac = bytes::Bytes::from_static(&[0xff, 0xf1, 0x50, 0x80, 0x01, 0x7f, 0xfc]);
    let media = Media::audio_bytes(raw_aac, AudioFormat::Aac);
    input.parts.push(InputPart::Media(media));
    agent.complete(input).await.unwrap();
    agent.complete("second").await.unwrap();
    for body in bodies(&server).await {
        let text = String::from_utf8_lossy(&body);
        assert!(holds(&body, GOOD));
        assert!(text.contains("audio omitted"), "{text}");
    }
}
