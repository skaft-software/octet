//! Native session-operation observations through the actual Pi adapter.
use super::*;
use crate::compaction::run_session_operation_hooks;
use crate::extension_process::pi_fixture;
use crate::session::EntryValue;
use octet_ai::{AssistantMessage, AssistantPart, ModelId, Protocol};

#[tokio::test]
async fn pi_turn_observers_append_durable_entries_once() {
    let temp = tempfile::tempdir().unwrap();
    let factory = temp.path().join("observers.mjs");
    std::fs::write(
        &factory,
        r#"export default pi => {
  pi.on('turn_start', event => pi.appendEntry('observed-start', { index: event.turnIndex }));
  pi.on('turn_end', event => pi.appendEntry('observed-end', { index: event.turnIndex }));
};"#,
    )
    .unwrap();
    let faulty = temp.path().join("faulty.mjs");
    std::fs::write(
        &faulty,
        r#"export default pi => {
  for (const [event, code] of [['turn_start', -32002], ['turn_end', -32800]]) {
    pi.on(event, () => {
      pi.appendEntry('before-fault', { event });
      throw Object.assign(new Error('private callback detail'), { code });
    });
  }
};"#,
    )
    .unwrap();
    let manifest_path = pi_fixture::capture(temp.path(), &[faulty, factory]).await;
    let manifest = ExtensionManifest::load(&manifest_path).unwrap();
    let mut runtime = ExtensionRuntimeConfig::new(temp.path());
    runtime.supervise = false;
    let process = ExtensionProcess::start(
        DiscoveredExtension {
            manifest,
            manifest_path,
            source: ExtensionSource::Explicit,
            activation: ExtensionActivation {
                enabled: true,
                trust: ExtensionTrust::Trusted,
            },
        },
        runtime,
    )
    .await
    .unwrap();
    let mut session = Session::create(temp.path().join("session.jsonl")).unwrap();
    session
        .append(EntryValue::Message(octet_ai::Message::User(
            octet_ai::UserMessage {
                content: vec![octet_ai::UserPart::Text("prompt".into())],
            },
        )))
        .unwrap();
    let hooks: Vec<Arc<dyn SessionOperationHook>> = vec![Arc::new(process.clone())];
    let cancellation = CancellationToken::default();
    let start = SessionOperation::ModelTurnStart {
        run_id: "run:observations".into(),
        turn_index: 0,
        timestamp_ms: 1,
    };
    let result = run_session_operation_hooks(
        &mut session,
        &hooks,
        &start,
        &cancellation,
        Duration::from_secs(10),
    )
    .await;
    assert!(
        matches!(result, Ok(SessionOperationDecision::Continue)),
        "start: {result:?}"
    );
    let assistant = session
        .append(EntryValue::Message(octet_ai::Message::Assistant(
            AssistantMessage {
                model: ModelId("gpt-4o-mini".into()),
                protocol: Protocol::OpenAiChat,
                content: vec![AssistantPart::Text("answer".into())],
            },
        )))
        .unwrap();
    let end = SessionOperation::ModelTurnEnd {
        run_id: "run:observations".into(),
        turn_index: 0,
        timestamp_ms: 2,
        assistant_entry: session.entry(&assistant).unwrap().clone(),
        assistant_metadata: None,
        tool_result_entries: vec![],
    };
    let result = run_session_operation_hooks(
        &mut session,
        &hooks,
        &end,
        &cancellation,
        Duration::from_secs(10),
    )
    .await;
    assert!(
        matches!(result, Ok(SessionOperationDecision::Continue)),
        "end: {result:?}"
    );
    // Exercise the actual model-turn warning boundary, not just its operation
    // driver. Both later factories and subsequent prompts must keep running.
    let provider = octet_ai::FauxProvider::new(octet_ai::FauxOptions::default());
    provider.set_responses(vec![
        octet_ai::FauxResponse::Message(octet_ai::FauxMessage::new("answer one")),
        octet_ai::FauxResponse::Message(octet_ai::FauxMessage::new("answer two")),
    ]);
    let client = octet_ai::AiClient::new();
    provider.register(&client);
    let mut host = crate::ExtensionHost::new();
    process.register(&mut host);
    let mut agent = crate::Agent::new(crate::AgentConfig {
        client,
        model: provider.model().clone(),
        session,
        extensions: host,
        system: "test".into(),
        sandbox: crate::SandboxConfig::new(temp.path()),
        effect_broker: crate::EffectBroker::default(),
        max_turns: Some(1),
        reasoning: octet_ai::ReasoningConfig::Off,
        reasoning_mode: octet_ai::ReasoningMode::Standard,
        cache_retention: octet_ai::CacheRetention::Short,
        session_id: None,
    })
    .unwrap();
    for _ in 0..2 {
        let mut run = agent.prompt("continue").await.unwrap();
        while let Some(event) = run.next().await {
            match event {
                crate::AgentEvent::ExtensionObservationWarning { message } => {
                    panic!("callback fault escaped factory isolation: {message}")
                }
                crate::AgentEvent::RunFinished { reason, .. } => assert!(
                    matches!(reason, crate::FinishReason::Completed),
                    "{reason:?}"
                ),
                _ => {}
            }
        }
    }
    assert_eq!(provider.state().call_count, 2);
    let reopened = Session::open_read_only(agent.session().path()).unwrap();
    let entries: Vec<_> = reopened
        .entries()
        .iter()
        .filter_map(|entry| reopened.extension_entry(&entry.id, "octet-pi-compat"))
        .collect();
    assert_eq!(
        entries.len(),
        12,
        "acknowledged effects survive callback faults without retries"
    );
    for turn in entries.chunks_exact(4) {
        assert_eq!(turn[0].entry_type, "before-fault");
        assert_eq!(turn[1].entry_type, "observed-start");
        assert_eq!(turn[2].entry_type, "before-fault");
        assert_eq!(turn[3].entry_type, "observed-end");
    }
    assert!(process.shutdown().await);
}

/// The turn needs the room that compaction makes, whatever its observers do.
#[tokio::test]
async fn a_broken_compaction_hook_is_skipped_and_named_and_every_turn_completes() {
    for fault in ["exit", "error", "invalid"] {
        let temp = tempfile::tempdir().unwrap();
        super::super::super::tests::write_executable_script(
            &temp.path().join("extension.py"),
            r#"#!/usr/bin/env python3
import json, os, sys, time
def send(value): print(json.dumps(value), flush=True)
for line in sys.stdin:
    m = json.loads(line)
    method = m.get('method')
    if method == 'initialize':
        send({'jsonrpc':'2.0','id':m['id'],'result':{'api_version':'0.4','tools':[],'commands':[],
          'protocol':{'version':'0.4','features':m['params']['protocol']['required_features']+['session_entries'],
            'limits':{'max_concurrent_requests':1}}}})
    elif method == 'hook/run':
        if sys.argv[1] == 'exit':
            os.close(1); time.sleep(0.1); os._exit(3)
        elif sys.argv[1] == 'error':
            send({'jsonrpc':'2.0','id':m['id'],'error':{'code':-32603,'message':'private detail'}})
        else:
            send({'jsonrpc':'2.0','id':m['id'],'result':{'session_operation':{'action':'nonsense'}}})
    elif 'id' in m:
        send({'jsonrpc':'2.0','id':m['id'],'result':{}})
        if method == 'shutdown': break
"#,
        );
        let manifest = ExtensionManifest::parse(&format!(
            r#"name = "broken-compactor"
version = "0.1.0"
api_version = "0.4"
[entrypoint]
command = "extension.py"
args = ["{fault}"]
[contributes]
hooks = ["session_before_compact", "session_compact"]
"#
        ))
        .unwrap();
        let mut runtime = ExtensionRuntimeConfig::new(temp.path());
        runtime.supervise = false;
        let process = ExtensionProcess::start(
            super::super::super::tests::trusted_descriptor(temp.path(), manifest),
            runtime,
        )
        .await
        .unwrap();
        let mut events = process.subscribe();
        let provider = octet_ai::FauxProvider::new(octet_ai::FauxOptions::default());
        provider.set_responses(
            (0..8)
                .map(|_| octet_ai::FauxResponse::Message(octet_ai::FauxMessage::new("done")))
                .collect::<Vec<_>>(),
        );
        let client = octet_ai::AiClient::new();
        provider.register(&client);
        let mut model = provider.model().clone();
        let limits = &mut Arc::make_mut(&mut model.spec).limits;
        limits.context_window = 20_000;
        limits.max_output_tokens = 16_384;
        let mut host = crate::ExtensionHost::new();
        process.register(&mut host);
        let mut agent = crate::Agent::new(crate::AgentConfig {
            client,
            model,
            session: Session::create(temp.path().join("session.jsonl")).unwrap(),
            extensions: host,
            system: "test".into(),
            sandbox: crate::SandboxConfig::new(temp.path()),
            effect_broker: crate::EffectBroker::default(),
            max_turns: Some(1),
            reasoning: octet_ai::ReasoningConfig::Off,
            reasoning_mode: octet_ai::ReasoningMode::Standard,
            cache_retention: octet_ai::CacheRetention::Short,
            session_id: None,
        })
        .unwrap();
        agent
            .set_compaction_token_mode(crate::AgentCompactionMode::Local, 0.8, 1)
            .unwrap();
        for text in ["older history", "recent history"] {
            agent
                .session_mut()
                .append(EntryValue::Message(octet_ai::Message::User(
                    octet_ai::UserMessage {
                        content: vec![octet_ai::UserPart::Text(text.into())],
                    },
                )))
                .unwrap();
        }
        for prompt in ["first", "second"] {
            let answer = agent.complete(prompt).await;
            assert!(answer.is_ok(), "{fault}, {prompt} prompt: {answer:?}");
        }
        assert!(
            agent
                .session()
                .entries()
                .iter()
                .any(|entry| matches!(entry.value, EntryValue::Compaction { .. })),
            "{fault}: the history was not compacted"
        );
        let mut notices = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let ExtensionEvent::Notification { notification } = event {
                assert_eq!(notification.level, ExtensionNotificationLevel::Warning);
                notices.push(notification.message);
            }
        }
        for stage in ["session_before_compact", "session_compact"] {
            assert!(
                notices
                    .iter()
                    .any(|notice| notice.starts_with(stage) && notice.contains("skipped")),
                "{fault}, {stage}: {notices:?}"
            );
        }
        assert!(!notices.iter().any(|notice| notice.contains("private")));
        process.shutdown().await;
    }
}
