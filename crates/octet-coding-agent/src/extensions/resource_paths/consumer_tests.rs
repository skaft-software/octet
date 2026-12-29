//! Native process + real App/Agent consumer tests, including configured startup.
//! Isolated HOME, local transport only; not CLI/PTY or adapter qualification.
use super::*;
use crate::app::{
    bootstrap::{bootstrap, build_app, resolve_launch_print},
    resource_paths::ResourcePathConsumer,
    App,
};
use octet_agent::extension_process::ExtensionActivation;
use octet_agent::{Agent, AgentConfig, EffectBroker, SandboxConfig, Session};
use octet_ai::{
    AiError, AssistantMessage, AssistantPart, Cost, Diagnostic, HostStreamModel,
    HostStreamTransport, Request, Response, ResponseStream, StopReason, StreamEvent, Usage,
};
use std::sync::Mutex;

struct Capture(Arc<Mutex<Vec<Request>>>);
#[async_trait::async_trait]
impl HostStreamTransport for Capture {
    async fn stream(
        &self,
        model: HostStreamModel,
        request: Request,
        _: Vec<Diagnostic>,
    ) -> Result<ResponseStream, AiError> {
        self.0.lock().unwrap().push(request);
        Ok(Box::pin(futures_util::stream::iter([
            Ok(StreamEvent::Started { response_id: None }),
            Ok(StreamEvent::TextStart { index: 0 }),
            Ok(StreamEvent::TextDelta {
                index: 0,
                delta: "answer".into(),
            }),
            Ok(StreamEvent::TextEnd { index: 0 }),
            Ok(StreamEvent::Finished(Response {
                message: AssistantMessage {
                    model: model.id,
                    protocol: model.protocol,
                    content: vec![AssistantPart::Text("answer".into())],
                },
                stop_reason: StopReason::EndTurn,
                usage: Usage::default(),
                cost: Some(Cost::default()),
                response_id: None,
                responses_output: None,
                deferred: None,
                inference: None,
                diagnostics: Vec::new(),
            })),
        ])))
    }
}

pub(crate) async fn fixture(root: &Path) -> (App, ExtensionProcess, Arc<Mutex<Vec<Request>>>) {
    fixture_with_start(root, false).await
}

async fn fixture_with_start(
    root: &Path,
    hold: bool,
) -> (App, ExtensionProcess, Arc<Mutex<Vec<Request>>>) {
    fixture_with_peer(root, hold, None).await
}

/// The same configured resource consumer, served by a remote UI peer: the
/// generation that contributes the palette also mounts persistent chrome.
pub(crate) async fn remote_ui_fixture(root: &Path, script: &str) -> (App, ExtensionProcess) {
    let (app, process, _) = fixture_with_peer(root, false, Some(script)).await;
    (app, process)
}

async fn fixture_with_peer(
    root: &Path,
    hold: bool,
    remote_ui_peer: Option<&str>,
) -> (App, ExtensionProcess, Arc<Mutex<Vec<Request>>>) {
    if hold {
        std::fs::write(root.join("hold-start"), "").unwrap();
    }
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let mut config =
        super::super::tests::executable_extension_config(&workspace, root, "consumer-peer");
    config.start_extension_processes = false; // Production offer remains off.
    config.enabled_extensions.clear();
    config.extension_paths.clear();
    config.mode = crate::config::Mode::Print {
        prompt: "test".into(),
    };
    config.theme = Some("consumer-proof".into());
    let explicit = root.join("explicit-prompts");
    std::fs::create_dir_all(&explicit).unwrap();
    std::fs::write(explicit.join("user-proof.md"), "USER PROMPT").unwrap();
    config.prompt_paths.push(explicit);
    let boot = bootstrap(config).unwrap();
    let launch = resolve_launch_print(&boot, "consumer-test").unwrap();
    let mut app = build_app(boot, launch, "BASE INSTRUCTIONS".into()).unwrap();
    assert!(!app.resource_paths_pending());
    for dir in ["skills/consumer-proof", "prompts", "themes"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    std::fs::write(
        root.join("skills/consumer-proof/SKILL.md"),
        "---\nname: consumer-proof\ndescription: CATALOG-SENTINEL\n---\nSKILL-BODY-SENTINEL\n",
    )
    .unwrap();
    std::fs::write(
        root.join("prompts/consumer-proof.md"),
        "PROMPT-SENTINEL $1\n",
    )
    .unwrap();
    std::fs::write(
        root.join("themes/consumer-proof.toml"),
        "[metadata]\nname = \"Consumer Proof\"\n[glyphs]\nprompt = \":\"\n[glyphs_ascii]\nprompt = \":\"\n",
    )
    .unwrap();
    std::fs::write(root.join("reply.json"), serde_json::to_vec(&serde_json::json!({
        "skill_paths": [root.join("skills")], "prompt_paths": [root.join("prompts")], "theme_paths": [root.join("themes")],
    })).unwrap()).unwrap();
    let script = match remote_ui_peer {
        Some(source) => {
            let script = root.join("remote-ui-peer.py");
            std::fs::write(&script, source).unwrap();
            script
        }
        None => Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/extensions/resource_paths/consumer_fixture.py"),
    };
    let manifest = ExtensionManifest::parse(&format!(
        r#"
name = "consumer-peer"
version = "0.1.0"
api_version = "0.4"
[entrypoint]
command = "python3"
args = [{script:?}, {root:?}]
[contributes]
hooks = ["session_start", "resources_discover"]
commands = ["release-start"]
"#
    ))
    .unwrap();
    let mut runtime = ExtensionRuntimeConfig::new(&workspace);
    runtime.resource_paths = true; // Handwritten test peer, not a production offer.
    runtime.supervise = false;
    let remote_ui_wake = remote_ui_peer.map(|_| Arc::new(tokio::sync::Notify::new()));
    runtime.remote_ui = remote_ui_wake.clone();
    if hold {
        // This deadline also covers Python startup and initialize. A 250ms
        // fixture budget failed there under CI load, before the held hook was
        // exercised. Keep a bounded setup budget and assert the actual hook
        // timeout below rather than relying on any timeout being the failure.
        runtime.request_timeout = Duration::from_secs(5);
    }
    let process = ExtensionProcess::start(
        DiscoveredExtension {
            manifest,
            manifest_path: root.join("extension.toml"),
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
    let session = Session::create(root.join("consumer-session.jsonl")).unwrap();
    let owner = session.resource_owner_key();
    let mut extensions = ExecutableExtensions::default();
    if remote_ui_wake.is_some() {
        extensions.receivers.push(process.subscribe());
        extensions.remote_ui_wake = remote_ui_wake;
    }
    extensions.resource_owner = Some(owner.clone());
    extensions.session_lifecycle_started = true;
    // Exercise the actual deferred hook task and its awaited terminal response.
    extensions
        .pending_session_hook_starts
        .push((process.clone(), owner));
    extensions.processes.push(process.clone());
    let mut host = octet_agent::ExtensionHost::new();
    app.resource_paths = ResourcePathConsumer::new(
        &app.config,
        &app.skills,
        &app.prompts,
        &mut extensions,
        &mut host,
        crate::app::resource_paths::ResourceConsumerCapability::AppFrontend,
    );
    let captures = Arc::new(Mutex::new(Vec::new()));
    app.client.register_host_stream_transport(
        app.model.endpoint.id.clone(),
        Arc::new(Capture(captures.clone())),
    );
    app.agent = Agent::new(AgentConfig {
        client: app.client.clone(),
        model: app.model.clone(),
        session,
        extensions: host,
        system: app.system.clone(),
        sandbox: SandboxConfig::new(&workspace),
        effect_broker: EffectBroker::default(),
        max_turns: Some(2),
        reasoning: app.reasoning.clone(),
        reasoning_mode: app.reasoning_mode,
        cache_retention: app.config.cache_retention,
        session_id: None,
    })
    .unwrap();
    app.executable_extensions = extensions;
    (app, process, captures)
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actual_app_publishes_pi_json_theme_and_withdraws_after_empty_reply() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let (mut app, process, _) = fixture(&root).await;
    let original = app.original_resource_config();
    let theme_path = root.join("pi-themes/consumer-proof.json");
    std::fs::create_dir_all(theme_path.parent().unwrap()).unwrap();
    std::fs::write(
        &theme_path,
        pi_theme::fixture("Published Pi", "#2468ac").to_string(),
    )
    .unwrap();
    std::fs::write(
        root.join("reply.json"),
        serde_json::json!({
            "skill_paths": [root.join("skills")],
            "prompt_paths": [root.join("prompts")],
            "theme_paths": [theme_path],
        })
        .to_string(),
    )
    .unwrap();
    let lease = app
        .executable_extensions
        .resource_session_starts()
        .unwrap()
        .await
        .unwrap();
    let (loaded, lease) = app
        .prepare_resource_paths(crate::tui::theme::TerminalBackground::Dark, lease)
        .unwrap()
        .await
        .unwrap();
    let (theme, diagnostics) = app.apply_extension_resource_paths(loaded, lease).unwrap();
    assert_eq!(theme.source_path(), Some(theme_path.as_path()));
    assert_eq!(theme.metadata().name, "Published Pi");
    assert_eq!(
        theme.resolve::<String>("accent").as_deref(),
        Some("#2468ac")
    );
    assert!(!diagnostics
        .iter()
        .any(|message| message.contains("theme failed")));
    assert!(app.prompts.contains("consumer-proof"));
    assert!(app.system.contains("CATALOG-SENTINEL"));
    assert_eq!(
        crate::tui::theme::load_theme(&app.config).source_path(),
        Some(theme_path.as_path())
    );
    let old_prompts = app.prompts.clone();
    let old_skills = app.skills.clone();
    std::fs::write(root.join("reply.json"), "{}").unwrap();
    app.mark_resource_paths_reload();
    let lease = app
        .executable_extensions
        .resource_session_starts()
        .unwrap()
        .await
        .unwrap();
    let (loaded, lease) = app
        .prepare_resource_paths(crate::tui::theme::TerminalBackground::Dark, lease)
        .unwrap()
        .await
        .unwrap();
    let (theme, _) = app.apply_extension_resource_paths(loaded, lease).unwrap();
    assert!(theme.source_path().is_none());
    assert_eq!(app.config.theme_paths, original.theme_paths);
    assert_eq!(app.config.skill_paths, original.skill_paths);
    assert_eq!(app.config.prompt_paths, original.prompt_paths);
    assert!(old_prompts.descriptors().is_empty());
    assert!(old_skills.descriptors().is_empty());
    assert!(!app.system.contains("CATALOG-SENTINEL"));
    assert!(crate::tui::theme::load_theme(&app.config)
        .source_path()
        .is_none());
    assert!(!app.resource_paths_pending());
    process.shutdown().await;
    // An empty responder is still leased: retirement invalidates the baseline.
    assert!(app.resource_paths_pending());
}

async fn complete(app: &mut App) -> Result<octet_agent::RunOutput, Box<octet_agent::AgentError>> {
    tokio::time::timeout(Duration::from_secs(10), app.agent.complete("hello"))
        .await
        .unwrap()
        .map_err(Box::new)
}
fn render(
    app: &App,
    name: &str,
) -> Result<crate::prompts::RenderedPrompt, crate::prompts::PromptError> {
    app.prompts.render(
        name,
        "argument",
        &crate::prompts::PromptRenderContext {
            workspace: &app.config.workspace,
            selection: None,
            active_skills: &[],
        },
    )
}

struct RecoverableContextFailure(Arc<std::sync::atomic::AtomicUsize>);
#[async_trait::async_trait]
impl octet_agent::ProviderContextHook for RecoverableContextFailure {
    fn continues_on_failure(&self) -> bool {
        true
    }
    async fn project_context(
        &self,
        _: &Request,
        _: &octet_agent::ProviderContextProjectionContext,
    ) -> Result<Option<octet_agent::ProviderContextProjection>, String> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err("recoverable extension callback".into())
    }
}

#[tokio::test]
async fn real_unpublished_resource_guard_still_blocks_after_extension_failure() {
    let temp = tempfile::tempdir().unwrap();
    let model = octet_ai::ModelCatalog::builtin()
        .unwrap()
        .resolve(&octet_ai::ModelId("gpt-4o-mini".into()))
        .unwrap();
    let client = octet_ai::AiClient::new();
    let captures = Arc::new(Mutex::new(Vec::new()));
    client.register_host_stream_transport(
        model.endpoint.id.clone(),
        Arc::new(Capture(captures.clone())),
    );
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut host = octet_agent::ExtensionHost::new();
    host.provider_context_hook(RecoverableContextFailure(calls.clone()));
    host.provider_context_hook(ResourceProviderGuard::default());
    let mut agent = Agent::new(AgentConfig {
        client,
        model,
        session: Session::create(temp.path().join("guard.jsonl")).unwrap(),
        extensions: host,
        system: "system".into(),
        sandbox: SandboxConfig::new(temp.path()),
        effect_broker: EffectBroker::default(),
        max_turns: Some(1),
        reasoning: octet_ai::ReasoningConfig::Off,
        reasoning_mode: octet_ai::ReasoningMode::Standard,
        cache_retention: octet_ai::CacheRetention::Short,
        session_id: None,
    })
    .unwrap();
    assert!(matches!(
        agent.complete("hello").await,
        Err(octet_agent::AgentError::ProviderContextPreparation(_))
    ));
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(captures.lock().unwrap().is_empty());
}

struct RecoverableContextStall(Arc<std::sync::atomic::AtomicUsize>);
#[async_trait::async_trait]
impl octet_agent::ProviderContextHook for RecoverableContextStall {
    fn continues_on_failure(&self) -> bool {
        true
    }
    async fn project_context(
        &self,
        _: &Request,
        _: &octet_agent::ProviderContextProjectionContext,
    ) -> Result<Option<octet_agent::ProviderContextProjection>, String> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        std::future::pending().await
    }
}

#[tokio::test(start_paused = true)]
async fn published_resource_guard_allows_provider_after_extension_timeout() {
    let temp = tempfile::tempdir().unwrap();
    let model = octet_ai::ModelCatalog::builtin()
        .unwrap()
        .resolve(&octet_ai::ModelId("gpt-4o-mini".into()))
        .unwrap();
    let client = octet_ai::AiClient::new();
    let captures = Arc::new(Mutex::new(Vec::new()));
    client.register_host_stream_transport(
        model.endpoint.id.clone(),
        Arc::new(Capture(captures.clone())),
    );
    let session = Session::create(temp.path().join("published-guard.jsonl")).unwrap();
    let mut resources = ExecutableExtensions::default();
    resources.resource_owner = Some(session.resource_owner_key());
    let guard = ResourceProviderGuard::default();
    guard.publish(resources.resource_lease().unwrap());
    assert!(guard.current());
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut host = octet_agent::ExtensionHost::new();
    host.provider_context_hook(RecoverableContextStall(calls.clone()));
    host.provider_context_hook(guard);
    let mut agent = Agent::new(AgentConfig {
        client,
        model,
        session,
        extensions: host,
        system: "system".into(),
        sandbox: SandboxConfig::new(temp.path()),
        effect_broker: EffectBroker::default(),
        max_turns: Some(1),
        reasoning: octet_ai::ReasoningConfig::Off,
        reasoning_mode: octet_ai::ReasoningMode::Standard,
        cache_retention: octet_ai::CacheRetention::Short,
        session_id: None,
    })
    .unwrap();
    assert_eq!(agent.complete("hello").await.unwrap().text, "answer");
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(captures.lock().unwrap().len(), 1);
}

async fn delegate(
    process: &ExtensionProcess,
    owner: &str,
    operation: &str,
    arguments: Value,
) -> Value {
    let context = super::super::extension_execution_context(process, Some(owner));
    let reply = process
        .execute_command(
            "delegate",
            vec![operation.into(), arguments.to_string()],
            context,
        )
        .await
        .unwrap();
    let reply: Value = serde_json::from_str(&reply.text).unwrap();
    assert!(reply.get("error").is_none(), "{reply}");
    reply["result"].clone()
}

struct OfflineParentModel;
impl octet_agent::delegation::AgentModelResolver for OfflineParentModel {
    fn resolve(
        &self,
        _: &octet_agent::delegation::AgentModelSelection,
        model: &octet_ai::Model,
        reasoning: &octet_ai::ReasoningConfig,
    ) -> Result<octet_agent::delegation::ResolvedAgentModel, String> {
        Ok(octet_agent::delegation::ResolvedAgentModel {
            model: model.clone(),
            reasoning: reasoning.clone(),
            metadata: octet_agent::delegation::AgentModelSelection {
                provider: model.endpoint.id.0.clone(),
                model: model.spec.id.0.clone(),
                reasoning: "off".into(),
            },
        })
    }
    fn models(
        &self,
        _: Option<&str>,
        _: usize,
    ) -> Result<Vec<octet_agent::delegation::AgentModelDescriptor>, String> {
        Ok(Vec::new())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn staggered_resource_owners_bind_each_child_service_before_first_spawn() {
    // Both attachment orders and frontend entry points matter: an existing
    // negotiated service does not mean a later process has its own binding.
    for first in ["octet-subagents", "octet-pi-compat"] {
        for await_hooks in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let (mut app, resource_process, captures) = fixture(&root).await;
            resource_process.shutdown().await;
            let names = [
                first,
                if first == "octet-subagents" {
                    "octet-pi-compat"
                } else {
                    "octet-subagents"
                },
            ];
            let extension_root = root.join("fleet");
            let script = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("src/extensions/resource_paths/fleet_fixture.py");
            for name in names {
                let directory = extension_root.join(name);
                std::fs::create_dir_all(&directory).unwrap();
                std::fs::write(
                    directory.join("extension.toml"),
                    format!(
                        r#"
name = "{name}"
version = "0.1.0"
api_version = "0.4"
[entrypoint]
command = "python3"
args = [{script:?}, {root:?}, {name:?}]
[contributes]
commands = ["{name}"]
hooks = ["session_start", "resources_discover"]
"#
                    ),
                )
                .unwrap();
            }
            let mut config = app.config.clone();
            config.start_extension_processes = true;
            config.extension_paths = vec![extension_root];
            config.enabled_extensions = names.map(str::to_owned).to_vec();
            config.invocation_trusted_extensions = config.enabled_extensions.clone();
            let mut host = octet_agent::ExtensionHost::new();
            host.load(&octet_agent::CoreTools);
            app.executable_extensions =
                ExecutableExtensions::discover_and_start_with_provider_runtime_and_reason(
                    &config,
                    app.agent.session(),
                    &app.model,
                    &app.reasoning,
                    &app.sessions,
                    &mut host,
                    None,
                    super::super::ExtensionProviderRuntime::default(),
                    crate::app::resource_paths::ResourceConsumerCapability::AppFrontend,
                    None,
                    "startup",
                    super::super::ExtensionStartupTiming::AfterFirstFrame,
                );
            *app.agent.extension_host_mut() = host;
            app.resource_paths = ResourcePathConsumer::new(
                &config,
                &app.skills,
                &app.prompts,
                &mut app.executable_extensions,
                app.agent.extension_host_mut(),
                crate::app::resource_paths::ResourceConsumerCapability::AppFrontend,
            );
            app.agent
                .enable_v2_delegation_extension_only(octet_agent::DelegationConfig::new(
                    root.join("children"),
                ))
                .unwrap();
            for name in names {
                std::fs::write(root.join(format!("release-{name}")), "").unwrap();
                tokio::time::timeout(Duration::from_secs(10), async {
                    while !app
                        .executable_extensions
                        .processes
                        .iter()
                        .any(|p| p.descriptor().manifest.name == name)
                    {
                        if await_hooks {
                            app.await_extension_prompt_hooks().await.unwrap();
                        } else {
                            app.pump_extension_startup().await.unwrap();
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap();
                app.refresh_resource_paths_headless().await.unwrap();
                app.agent
                    .set_delegation_model_resolver(Arc::new(OfflineParentModel));
                let process = app
                    .executable_extensions
                    .processes
                    .iter()
                    .find(|p| p.descriptor().manifest.name == name)
                    .unwrap();
                let owner = app.agent.session().resource_owner_key();
                let call = |operation: &str, args: Value| {
                    let process = process.clone();
                    let context = process.current_context_for_resource_owner(owner.clone());
                    let operation = operation.to_owned();
                    async move {
                        let reply = process
                            .execute_command(name, vec![operation, args.to_string()], context)
                            .await
                            .unwrap();
                        let reply: Value = serde_json::from_str(&reply.text).unwrap();
                        assert!(reply.get("error").is_none(), "{name}: {reply}");
                        reply["result"].clone()
                    }
                };
                call("agent/models", serde_json::json!({})).await;
                call("agent/spawn", serde_json::json!({
                    "task_name": name, "message": "offline child", "idempotency_key": name,
                    "policy": {"tools": ["read"], "max_depth": 1, "max_concurrent_children": 16, "max_output_bytes": 4096}
                })).await;
                let waited = call("agent/wait", serde_json::json!({"timeout_ms": 5000})).await;
                assert_eq!(waited["timed_out"], false, "{waited}");
                assert_eq!(
                    waited["snapshot"]["agents"][0]["status"]["state"], "completed",
                    "{waited}"
                );
            }
            assert_eq!(captures.lock().unwrap().len(), 2);
            for process in &app.executable_extensions.processes {
                process.shutdown().await;
            }
        }
    }
}

struct ChildContextProbe(Arc<Mutex<Vec<String>>>);
#[async_trait::async_trait]
impl octet_agent::ProviderContextHook for ChildContextProbe {
    async fn project_context(
        &self,
        _: &Request,
        context: &octet_agent::ProviderContextProjectionContext,
    ) -> Result<Option<octet_agent::ProviderContextProjection>, String> {
        self.0.lock().unwrap().push(context.resource_owner.clone());
        Ok(None)
    }
}

struct ChildWaveCapture {
    permits: Arc<tokio::sync::Semaphore>,
    requests: Arc<Mutex<Vec<Request>>>,
}
#[async_trait::async_trait]
impl HostStreamTransport for ChildWaveCapture {
    async fn stream(
        &self,
        model: HostStreamModel,
        request: Request,
        diagnostics: Vec<Diagnostic>,
    ) -> Result<ResponseStream, AiError> {
        self.permits.acquire().await.unwrap().forget();
        Capture(self.requests.clone())
            .stream(model, request, diagnostics)
            .await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn published_parent_resource_guard_allows_child_wave_and_continuation() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let (mut app, resource_process, captures) = fixture(&root).await;
    app.refresh_resource_paths_headless().await.unwrap();
    complete(&mut app).await.unwrap();
    let owners = Arc::new(Mutex::new(Vec::new()));
    app.agent
        .extension_host_mut()
        .provider_context_hook(ChildContextProbe(owners.clone()));
    app.agent.extension_host_mut().load(&octet_agent::CoreTools);
    let permits = Arc::new(tokio::sync::Semaphore::new(0));
    app.client.register_host_stream_transport(
        app.model.endpoint.id.clone(),
        Arc::new(ChildWaveCapture {
            permits: permits.clone(),
            requests: captures.clone(),
        }),
    );
    app.agent
        .enable_v2_delegation_extension_only(octet_agent::DelegationConfig::new(
            root.join("children"),
        ))
        .unwrap();
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/extensions/resource_paths/delegation_fixture.py");
    let manifest = ExtensionManifest::parse(&format!(
        r#"
name = "child-peer"
version = "0.1.0"
api_version = "0.4"
[entrypoint]
command = "python3"
args = [{script:?}]
[contributes]
commands = ["delegate"]
"#
    ))
    .unwrap();
    let mut runtime = ExtensionRuntimeConfig::new(root.join("workspace"));
    runtime.agent_sessions = true;
    runtime.supervise = false;
    let process = ExtensionProcess::start(
        DiscoveredExtension {
            manifest,
            manifest_path: root.join("child-peer/extension.toml"),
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
    assert!(app.agent.bind_extension_agent_sessions(&process).unwrap());
    let owner = app.executable_extensions.resource_owner.clone().unwrap();
    let mut ids = Vec::new();
    for index in 0..16 {
        let spawned = delegate(
            &process,
            &owner,
            "agent/spawn",
            serde_json::json!({
                "task_name": format!("reader-{index}"),
                "message": format!("Read-only task {index}"),
                "idempotency_key": format!("reader-{index}"),
                "policy": {
                    "tools": ["read"], "max_depth": 1, "max_concurrent_children": 16,
                    "max_turns": 2, "max_output_bytes": 4096,
                }
            }),
        )
        .await;
        ids.push(spawned["agent_id"].as_str().unwrap().to_owned());
    }
    permits.add_permits(16);
    let settled = delegate(
        &process,
        &owner,
        "agent/wait",
        serde_json::json!({"timeout_ms": 10_000}),
    )
    .await;
    assert_eq!(settled["timed_out"], false, "{settled}");
    let agents = settled["snapshot"]["agents"].as_array().unwrap();
    assert_eq!(agents.len(), 16);
    for child in agents {
        assert_eq!(child["status"]["state"], "completed", "{child}");
    }
    assert_eq!(captures.lock().unwrap().len(), 17);
    // The child's authorized frozen snapshot is independent of parent discovery.
    resource_process.shutdown().await;
    permits.add_permits(1);
    delegate(
        &process,
        &owner,
        "agent/follow_up",
        serde_json::json!({
            "target": ids[0], "message": "Continue the same read-only task"
        }),
    )
    .await;
    let settled = delegate(
        &process,
        &owner,
        "agent/wait",
        serde_json::json!({"timeout_ms": 10_000}),
    )
    .await;
    assert_eq!(settled["timed_out"], false, "{settled}");
    for child in settled["snapshot"]["agents"].as_array().unwrap() {
        assert_eq!(child["status"]["state"], "completed", "{child}");
    }
    {
        let requests = captures.lock().unwrap();
        assert_eq!(requests.len(), 18);
        for request in &requests[1..] {
            assert!(request
                .system
                .as_ref()
                .unwrap()
                .contains("CATALOG-SENTINEL"));
            assert_eq!(request.tools.len(), 1);
            assert_eq!(request.tools[0].name, "read");
        }
        let continued = serde_json::to_string(&requests.last().unwrap().messages).unwrap();
        assert!(continued.contains("Read-only task 0"));
        assert!(continued.contains("Continue the same read-only task"));
    }
    let child_owners = owners.lock().unwrap().clone();
    assert_eq!(child_owners.len(), 17);
    assert!(child_owners.iter().all(|child_owner| child_owner != &owner));
    assert_eq!(
        child_owners
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        16
    );
    // A stopped contributor must not fail the parent's turn: it keeps using the
    // resources already published, and discovery runs again at the next idle
    // boundary.
    assert!(!resource_process.is_running());
    permits.add_permits(1);
    complete(&mut app).await.unwrap();
    assert!(captures
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .system
        .as_ref()
        .unwrap()
        .contains("CATALOG-SENTINEL"));
    assert!(app.resource_paths_pending());
    // The guard stays authoritative once the frontend itself invalidates them.
    app.executable_extensions
        .resource_paths_epoch
        .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    let before = captures.lock().unwrap().len();
    let refusal = complete(&mut app).await.unwrap_err().to_string();
    assert!(
        refusal.contains("context hook #1 \"frontend-resource-guard\""),
        "{refusal}"
    );
    assert!(!refusal.contains(root.to_str().unwrap()));
    assert_eq!(captures.lock().unwrap().len(), before);
    process.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manually_admitted_process_app_first_request_reload_and_empty_replace_resources() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let (mut app, process, captures) = fixture(&root).await;
    // The real ResourceProviderGuard has no published lease yet. This is a
    // host-owned refusal, not a recoverable extension callback failure.
    assert!(matches!(
        *complete(&mut app).await.unwrap_err(),
        octet_agent::AgentError::ProviderContextPreparation(_)
    ));
    assert!(captures.lock().unwrap().is_empty());
    let original = app.original_resource_config();
    app.refresh_resource_paths_headless().await.unwrap();
    assert!(render(&app, "consumer-proof")
        .unwrap()
        .text
        .contains("PROMPT-SENTINEL argument"));
    assert!(render(&app, "user-proof")
        .unwrap()
        .text
        .contains("USER PROMPT"));
    assert!(app
        .skills
        .load(&"consumer-proof".into())
        .unwrap()
        .instructions
        .contains("SKILL-BODY-SENTINEL"));
    assert_eq!(
        crate::tui::theme::load_theme(&app.config).glyph("prompt"),
        ":"
    );
    complete(&mut app).await.unwrap();
    let first = captures.lock().unwrap()[0].system.clone().unwrap();
    assert!(first.contains("BASE INSTRUCTIONS"));
    assert_eq!(first.matches("CATALOG-SENTINEL").count(), 1);
    assert!(!first.contains("SKILL-BODY-SENTINEL"));
    let old_prompts = app.prompts.clone();
    let old_skills = app.skills.clone();
    // Turn-local composition must not become the idle resource baseline.
    app.agent.set_system_prompt("TURN LOCAL");
    app.agent.set_system_prompt(app.system.clone());
    std::fs::write(root.join("reply.json"), "{}").unwrap();
    app.mark_resource_paths_reload();
    app.refresh_resource_paths_headless().await.unwrap();
    assert!(old_prompts.descriptors().is_empty());
    assert!(old_skills.descriptors().is_empty());
    assert!(!app.prompts.contains("consumer-proof"));
    assert!(!app.system.contains("CATALOG-SENTINEL"));
    assert_eq!(app.config.prompt_paths, original.prompt_paths);
    assert_eq!(app.config.skill_paths, original.skill_paths);
    assert_eq!(app.config.theme_paths, original.theme_paths);
    assert!(crate::tui::theme::load_theme(&app.config)
        .source_path()
        .is_none());
    complete(&mut app).await.unwrap();
    assert!(!captures
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .system
        .as_ref()
        .unwrap()
        .contains("CATALOG-SENTINEL"));
    let calls = std::fs::read_to_string(root.join("consumer-calls.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        calls
            .iter()
            .map(|v| v["hook"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["session_start", "resources_discover", "resources_discover"]
    );
    assert_eq!(calls[1]["payload"]["reason"], "startup");
    assert_eq!(calls[2]["payload"]["reason"], "reload");
    process.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retirement_keeps_the_published_snapshot_until_the_idle_boundary_withdraws_it() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let (mut app, process, captures) = fixture(&root).await;
    app.refresh_resource_paths_headless().await.unwrap();
    complete(&mut app).await.unwrap();
    let count = captures.lock().unwrap().len();
    let old = app.prompts.clone();
    process.shutdown().await;
    assert!(app.resource_paths_pending());
    assert!(app.skills.descriptors().is_empty());
    assert!(old.descriptors().is_empty());
    complete(&mut app).await.unwrap();
    assert_eq!(captures.lock().unwrap().len(), count + 1);
    app.refresh_resource_paths_headless().await.unwrap();
    assert!(render(&app, "user-proof").is_ok());
    assert!(!app.system.contains("CATALOG-SENTINEL"));
    complete(&mut app).await.unwrap();
    let requests = captures.lock().unwrap();
    assert_eq!(requests.len(), count + 2);
    let sent_catalog = |request: &Request| {
        request
            .system
            .as_ref()
            .is_some_and(|system| system.contains("CATALOG-SENTINEL"))
    };
    assert!(sent_catalog(&requests[count]));
    assert!(!sent_catalog(&requests[count + 1]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actual_app_rejects_generation_and_owner_retirement_after_loader_completion() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let (mut app, process, _) = fixture(&root).await;
    let lease = app
        .executable_extensions
        .resource_session_starts()
        .unwrap()
        .await
        .unwrap();
    let (loaded, lease) = app
        .prepare_resource_paths(crate::tui::theme::TerminalBackground::Dark, lease)
        .unwrap()
        .await
        .unwrap();
    let system = app.system.clone();
    let paths = app.config.prompt_paths.clone();
    process.reload().await.unwrap();
    assert!(app.apply_extension_resource_paths(loaded, lease).is_err());
    assert_eq!(app.system, system);
    assert_eq!(app.config.prompt_paths, paths);
    app.refresh_resource_paths_headless().await.unwrap();
    app.executable_extensions.retire_active_resources();
    assert!(app.resource_paths_pending());
    assert!(app.prompts.descriptors().is_empty());
    process.shutdown().await;
}

/// An extension-initiated session replacement swaps the resource binding while the resource phase
/// is still running. The withdrawal baseline then loads against a binding that is gone; that must
/// withdraw nothing and leave discovery pending for the settled binding, never end the application
/// ("Error: stale resource candidate" used to terminate octet and with it every extension command).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn withdrawal_baseline_for_a_replaced_binding_is_dropped_and_discovery_stays_pending() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let (mut app, process, _) = fixture(&root).await;
    let work = app
        .prepare_resource_withdrawal(
            crate::tui::theme::TerminalBackground::Dark,
            anyhow::anyhow!("resource generation changed while session_start settled"),
        )
        .unwrap();
    let (baseline, lease) = work.await.unwrap();
    let system = app.system.clone();
    let paths = app.config.prompt_paths.clone();
    // The binding moves while the baseline loads, as a session replacement does.
    process.reload().await.unwrap();
    assert!(
        app.publish_withdrawal(baseline, lease).unwrap().is_none(),
        "a stale baseline publishes nothing and is not an error"
    );
    assert_eq!(app.system, system);
    assert_eq!(app.config.prompt_paths, paths);
    assert!(
        app.resource_paths_pending(),
        "the next idle pass must still discover for the new binding"
    );
    process.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_catalog_suffix_refuses_actual_app_publication_without_partial_mutation() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let (mut app, process, _) = fixture(&root).await;
    app.refresh_resource_paths_headless().await.unwrap();
    app.mark_resource_paths_reload();
    let lease = app
        .executable_extensions
        .resource_session_starts()
        .unwrap()
        .await
        .unwrap();
    let (loaded, lease) = app
        .prepare_resource_paths(crate::tui::theme::TerminalBackground::Dark, lease)
        .unwrap()
        .await
        .unwrap();
    app.system = "CORRUPTED BASE".into();
    let paths = app.config.prompt_paths.clone();
    let prompts = app.prompts.clone();
    assert!(app.apply_extension_resource_paths(loaded, lease).is_err());
    assert_eq!(app.system, "CORRUPTED BASE");
    assert_eq!(app.config.prompt_paths, paths);
    assert!(Arc::ptr_eq(&app.prompts, &prompts));
    process.shutdown().await;
}

pub(crate) fn hold_session_start(app: &mut App, wait: tokio::sync::oneshot::Receiver<()>) {
    let (process, owner) = app
        .executable_extensions
        .pending_session_hook_starts
        .pop()
        .unwrap();
    app.executable_extensions
        .session_hook_start_tasks
        .push(tokio::spawn(async move {
            wait.await.unwrap();
            process.start_session_hook_binding(owner).await.unwrap();
        }));
}

struct HeldCapture {
    requests: Arc<Mutex<Vec<Request>>>,
    barrier: Mutex<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            tokio::sync::oneshot::Receiver<()>,
        )>,
    >,
}
#[async_trait::async_trait]
impl HostStreamTransport for HeldCapture {
    async fn stream(
        &self,
        model: HostStreamModel,
        request: Request,
        diagnostics: Vec<Diagnostic>,
    ) -> Result<ResponseStream, AiError> {
        let barrier = self.barrier.lock().unwrap().take();
        if let Some((entered, release)) = barrier {
            entered.send(()).unwrap();
            release.await.unwrap();
        }
        Capture(self.requests.clone())
            .stream(model, request, diagnostics)
            .await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retirement_during_actual_run_still_sends_the_queued_next_turn() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let (mut app, process, captures) = fixture(&root).await;
    app.refresh_resource_paths_headless().await.unwrap();
    let (entered, arrived) = tokio::sync::oneshot::channel();
    let (release, wait) = tokio::sync::oneshot::channel();
    app.client.register_host_stream_transport(
        app.model.endpoint.id.clone(),
        Arc::new(HeldCapture {
            requests: captures.clone(),
            barrier: Mutex::new(Some((entered, wait))),
        }),
    );
    let mut run = app.agent.prompt("first request").await.unwrap();
    let control = run.control();
    let driver = async {
        arrived.await.unwrap();
        control.follow_up("second request").await.unwrap();
        process.shutdown().await;
        release.send(()).unwrap();
    };
    let consume = async {
        let mut reason = None;
        while let Some(event) = run.next().await {
            if let octet_agent::AgentEvent::RunFinished {
                reason: finished, ..
            } = event
            {
                reason = Some(finished);
            }
        }
        assert!(matches!(reason, Some(octet_agent::FinishReason::Completed)));
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(driver, consume);
    })
    .await
    .unwrap();
    assert_eq!(
        captures.lock().unwrap().len(),
        2,
        "a stopped contributor must not fail the run"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_or_cancelled_start_never_discovers_even_after_late_terminal_reply() {
    for cancel in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let (mut app, process, captures) = fixture_with_start(&root, true).await;
        let (p, owner) = app
            .executable_extensions
            .pending_session_hook_starts
            .pop()
            .unwrap();
        if cancel {
            let task = tokio::spawn(async move { p.start_session_hook_binding(owner).await });
            // An explicit subprocess log receipt, not a fixed timer grace.
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if std::fs::read_to_string(root.join("consumer-calls.jsonl"))
                        .unwrap_or_default()
                        .contains("session_start")
                    {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
        } else {
            assert!(
                matches!(
                    p.start_session_hook_binding(owner).await,
                    Err(octet_agent::extension_process::ExtensionRuntimeError::Timeout { method })
                        if method == "hook/run"
                ),
                "the held session_start must time out after initialization succeeds"
            );
        }
        app.refresh_resource_paths_headless().await.unwrap();
        assert!(
            !app.resource_paths_pending(),
            "failed contributor must not spin the barrier"
        );
        assert!(!app.prompts.contains("consumer-proof"));
        assert!(render(&app, "user-proof").is_ok());
        complete(&mut app).await.unwrap();
        assert_eq!(captures.lock().unwrap().len(), 1);
        let owner = app.executable_extensions.resource_owner.as_deref();
        let context = super::super::extension_execution_context(&process, owner);
        assert_eq!(
            process
                .execute_command("release-start", vec![], context)
                .await
                .unwrap()
                .text,
            "late-start-sent"
        );
        app.mark_resource_paths_reload();
        app.refresh_resource_paths_headless().await.unwrap();
        let calls = std::fs::read_to_string(root.join("consumer-calls.jsonl")).unwrap();
        assert_eq!(calls.matches("session_start").count(), 1, "no start replay");
        assert!(
            !calls.contains("resources_discover"),
            "failed binding remains excluded after its late terminal"
        );
        process.shutdown().await;
    }
}

/// Normal discovery/trust/activation and App construction. No Agent replacement
/// and no low-level process/runtime flag injection in this fixture.
pub(crate) fn configured_app(root: &Path, authorized: bool, start_processes: bool) -> App {
    configured_app_with_timing(root, authorized, start_processes, false)
}

fn configured_app_with_timing(
    root: &Path,
    authorized: bool,
    start_processes: bool,
    deferred: bool,
) -> App {
    let workspace = root.join("workspace");
    let extensions = root.join("extensions");
    let bundle = extensions.join("consumer-peer");
    for dir in [
        &workspace,
        &bundle,
        &root.join("skills/consumer-proof"),
        &root.join("prompts"),
        &root.join("themes"),
    ] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(
        root.join("skills/consumer-proof/SKILL.md"),
        "---\nname: consumer-proof\ndescription: CATALOG-SENTINEL\n---\nSKILL-BODY-SENTINEL\n",
    )
    .unwrap();
    std::fs::write(
        root.join("prompts/consumer-proof.md"),
        "PROMPT-SENTINEL $1\n",
    )
    .unwrap();
    std::fs::write(
        root.join("themes/consumer-proof.toml"),
        "[metadata]\nname = \"Consumer Proof\"\n[glyphs]\nprompt = \":\"\n[glyphs_ascii]\nprompt = \":\"\n",
    )
    .unwrap();
    std::fs::write(root.join("reply.json"), serde_json::to_vec(&serde_json::json!({
        "skill_paths": [root.join("skills")], "prompt_paths": [root.join("prompts")], "theme_paths": [root.join("themes")],
    })).unwrap()).unwrap();
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join(if root.join("reverse-requests").exists() {
            "src/extensions/resource_paths/fixture.py"
        } else {
            "src/extensions/resource_paths/consumer_fixture.py"
        });
    let hooks = if deferred {
        "[\"session_start\", \"resources_discover\", \"before_prompt\"]"
    } else {
        "[\"session_start\", \"resources_discover\"]"
    };
    std::fs::write(
        bundle.join("extension.toml"),
        format!(
            r#"
name = "consumer-peer"
version = "0.1.0"
api_version = "0.4"
[entrypoint]
command = "python3"
args = [{script:?}, {root:?}]
[contributes]
hooks = {hooks}
commands = ["release-start"]
"#
        ),
    )
    .unwrap();
    let mut config =
        super::super::tests::executable_extension_config(&workspace, &extensions, "consumer-peer");
    config.mode = crate::config::Mode::Print {
        prompt: "test".into(),
    };
    config.start_extension_processes = start_processes;
    config.theme = Some("consumer-proof".into());
    let boot = bootstrap(config).unwrap();
    let launch = resolve_launch_print(&boot, "configured-consumer").unwrap();
    if authorized && deferred {
        crate::app::bootstrap::build_app_first_frame_first(boot, launch, "BASE INSTRUCTIONS".into())
            .unwrap()
    } else if authorized {
        crate::app::bootstrap::build_app_with_resource_consumer(
            boot,
            launch,
            "BASE INSTRUCTIONS".into(),
        )
        .unwrap()
    } else {
        // Same Mode::Print: capability comes from constructor, not Mode.
        build_app(boot, launch, "BASE INSTRUCTIONS".into()).unwrap()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deferred_frontend_attach_activates_resource_consumer_and_retirement_guard() {
    for early_prompt in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let mut app = configured_app_with_timing(&root, true, true, true);
        assert!(!app.resource_paths_pending());
        assert!(app.executable_extensions.processes.is_empty());
        tokio::time::timeout(Duration::from_secs(10), async {
            if early_prompt {
                app.await_extension_prompt_hooks().await.unwrap();
            } else {
                while app.executable_extensions.startup_pending() {
                    app.pump_extension_startup().await.unwrap();
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        })
        .await
        .unwrap();
        assert!(
            app.resource_paths_pending(),
            "newly attached contributor must publish"
        );
        let captures = Arc::new(Mutex::new(Vec::new()));
        app.client.register_host_stream_transport(
            app.model.endpoint.id.clone(),
            Arc::new(Capture(captures.clone())),
        );
        assert!(
            complete(&mut app).await.is_err(),
            "unpublished resources fence requests"
        );
        assert!(captures.lock().unwrap().is_empty());
        app.refresh_resource_paths_headless().await.unwrap();
        assert!(app.config.theme_paths.contains(&root.join("themes")));
        assert!(render(&app, "consumer-proof").is_ok());
        assert!(!app.resource_paths_pending());
        app.pump_extension_startup().await.unwrap();
        assert!(
            !app.resource_paths_pending(),
            "no duplicate activation or discovery"
        );
        complete(&mut app).await.unwrap();
        assert_eq!(captures.lock().unwrap().len(), 1);
        let calls = std::fs::read_to_string(root.join("consumer-calls.jsonl")).unwrap();
        assert!(calls.find("session_start").unwrap() < calls.find("resources_discover").unwrap());
        assert_eq!(calls.matches("resources_discover").count(), 1);
        app.executable_extensions.processes[0].shutdown().await;
        complete(&mut app).await.unwrap();
        assert_eq!(captures.lock().unwrap().len(), 2);
        assert!(app.resource_paths_pending());
        app.executable_extensions.retire_active_resources();
        assert!(
            complete(&mut app).await.is_err(),
            "retiring the frontend binding revokes the new guard"
        );
        assert_eq!(captures.lock().unwrap().len(), 2);
        app.executable_extensions.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn authorized_frontend_constructor_drives_genuine_app_startup_before_first_request() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let mut app = configured_app(&root, true, true);
    assert!(app.resource_paths_pending());
    assert_eq!(app.executable_extensions.processes.len(), 1);
    let captures = Arc::new(Mutex::new(Vec::new()));
    app.client.register_host_stream_transport(
        app.model.endpoint.id.clone(),
        Arc::new(Capture(captures.clone())),
    );
    app.refresh_resource_paths_headless().await.unwrap();
    assert!(render(&app, "consumer-proof")
        .unwrap()
        .text
        .contains("PROMPT-SENTINEL argument"));
    assert!(app
        .skills
        .load(&"consumer-proof".into())
        .unwrap()
        .instructions
        .contains("SKILL-BODY-SENTINEL"));
    complete(&mut app).await.unwrap();
    assert_eq!(
        captures.lock().unwrap()[0]
            .system
            .as_ref()
            .unwrap()
            .matches("CATALOG-SENTINEL")
            .count(),
        1
    );
    let calls = std::fs::read_to_string(root.join("consumer-calls.jsonl")).unwrap();
    assert!(calls.find("session_start").unwrap() < calls.find("resources_discover").unwrap());
    assert_eq!(calls.matches("resources_discover").count(), 1);
    let offer = std::fs::read_to_string(root.join("initialize.jsonl")).unwrap();
    assert!(offer.contains("resource_paths_v1"));
    app.executable_extensions.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mode_does_not_authorize_discovery_and_process_denial_stays_authoritative() {
    for (authorized, start_processes) in [(false, true), (true, false)] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let mut app = configured_app(&root, authorized, start_processes);
        assert!(!app.resource_paths_pending());
        app.refresh_resource_paths_headless().await.unwrap();
        let offer = std::fs::read_to_string(root.join("initialize.jsonl")).unwrap_or_default();
        assert!(!offer.contains("resource_paths_v1"));
        let calls = std::fs::read_to_string(root.join("consumer-calls.jsonl")).unwrap_or_default();
        assert!(!calls.contains("resources_discover"));
        if !start_processes {
            assert!(offer.is_empty());
        }
        app.executable_extensions.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headless_resource_phase_answers_reverse_requests_with_real_refusals() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    std::fs::write(root.join("reverse-requests"), "headless").unwrap();
    let mut app = configured_app(&root, true, true);
    tokio::time::timeout(
        Duration::from_secs(10),
        app.refresh_resource_paths_headless(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        app.prompts.contains("consumer-proof"),
        "a refusal must let the peer finish, not timeout and withdraw"
    );
    let replies = std::fs::read_to_string(root.join("reverse-replies.jsonl")).unwrap();
    let replies = replies
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0]["hook"], "session_start");
    assert_eq!(replies[1]["hook"], "resources_discover");
    assert!(replies
        .iter()
        .all(|reply| reply["reply"]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("no foreground session")));
    app.executable_extensions.shutdown().await;
}
