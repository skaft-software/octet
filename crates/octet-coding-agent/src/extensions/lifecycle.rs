//! ExecutableExtensions discovery, start, reload, shutdown and telemetry.

use super::*;

#[cfg(all(test, unix))]
#[path = "lifecycle_exit_tests.rs"]
mod lifecycle_exit_tests;

/// Extensions that declare a session-operation hook (`model_turn_start`/`model_turn_end` and the
/// compaction/tree callbacks) receive the owner-fenced session snapshot with every hook request.
/// Long sessions exceed the ordinary 1 MiB extension frame and the snapshot is refused rather than
/// truncated, so the hook fails before the extension sees it. Give those extensions room for a full
/// snapshot; other extensions keep the bounded default.
const SESSION_HOOK_MESSAGE_BYTES: usize = 32 * 1024 * 1024;

/// Frame limit the manifest's hooks need.
///
/// Boot, deferred attach and post-setup Python activation all project the same
/// limit, so a late activation receives exactly the frame it would have had at
/// startup; every other extension keeps the bounded default.
fn extension_message_bytes(descriptor: &DiscoveredExtension) -> usize {
    if descriptor.manifest.contributes.hooks.iter().any(|hook| {
        matches!(
            hook,
            ExtensionHook::ModelTurnStart
                | ExtensionHook::ModelTurnEnd
                | ExtensionHook::SessionBeforeCompact
                | ExtensionHook::SessionCompact
                | ExtensionHook::SessionBeforeTree
                | ExtensionHook::SessionTree
        )
    }) {
        SESSION_HOOK_MESSAGE_BYTES
    } else {
        octet_agent::extension_process::DEFAULT_EXTENSION_MESSAGE_BYTES
    }
}

impl ExecutableExtensions {
    /// Discovers and starts extensions with a fresh ordinary-host runtime manager.
    ///
    /// Product bootstrap uses [`Self::discover_and_start_with_provider_runtime`]
    /// to retain compatible workspace services across an App rebuild. This
    /// wrapper preserves the direct construction seam used by focused tests,
    /// which all drive real extension processes.
    #[cfg(all(test, unix))]
    pub fn discover_and_start(
        config: &Config,
        session: &Session,
        model: &Model,
        reasoning: &ReasoningConfig,
        sessions: &SessionStore,
        host: &mut ExtensionHost,
    ) -> Self {
        Self::discover_and_start_with_runtime_manager(
            config, session, model, reasoning, sessions, host, None,
        )
    }

    /// Discovers a static catalog, binds the current session, and activates
    /// eager lifecycle profiles through the supplied durable manager.
    ///
    /// Reached from the `discover_and_start` test seam and from the
    /// process-startup suite, so it shares that suite's platform gate.
    #[cfg(all(test, unix))]
    pub fn discover_and_start_with_runtime_manager(
        config: &Config,
        session: &Session,
        model: &Model,
        reasoning: &ReasoningConfig,
        sessions: &SessionStore,
        host: &mut ExtensionHost,
        runtime_manager: Option<ExtensionRuntimeManager>,
    ) -> Self {
        Self::discover_and_start_with_provider_runtime(
            config,
            session,
            model,
            reasoning,
            sessions,
            host,
            runtime_manager,
            ExtensionProviderRuntime::default(),
            crate::app::resource_paths::ResourceConsumerCapability::Disabled,
            None,
        )
    }

    /// Discovers and starts extensions using one product-owned provider runtime.
    ///
    /// Bootstrap and rebuild pass the same value through this seam so API 0.3
    /// declarations keep their process-owner fences while the App is replaced.
    #[cfg(all(test, unix))]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn discover_and_start_with_provider_runtime(
        config: &Config,
        session: &Session,
        model: &Model,
        reasoning: &ReasoningConfig,
        sessions: &SessionStore,
        host: &mut ExtensionHost,
        runtime_manager: Option<ExtensionRuntimeManager>,
        provider_runtime: ExtensionProviderRuntime,
        resource_consumer: crate::app::resource_paths::ResourceConsumerCapability,
        remote_ui_consumer: Option<&crate::tui::view::InteractiveShell>,
    ) -> Self {
        Self::discover_and_start_with_provider_runtime_and_reason(
            config,
            session,
            model,
            reasoning,
            sessions,
            host,
            runtime_manager,
            provider_runtime,
            resource_consumer,
            remote_ui_consumer,
            "startup",
            ExtensionStartupTiming::Synchronous,
        )
    }

    /// Discovers and starts extensions using one product-owned provider runtime.
    ///
    /// Bootstrap and rebuild pass the same value through this seam so API 0.3
    /// declarations keep their process-owner fences while the App is replaced.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn discover_and_start_with_provider_runtime_and_reason(
        config: &Config,
        session: &Session,
        model: &Model,
        reasoning: &ReasoningConfig,
        sessions: &SessionStore,
        host: &mut ExtensionHost,
        runtime_manager: Option<ExtensionRuntimeManager>,
        provider_runtime: ExtensionProviderRuntime,
        resource_consumer: crate::app::resource_paths::ResourceConsumerCapability,
        remote_ui_consumer: Option<&crate::tui::view::InteractiveShell>,
        session_start_reason: &'static str,
        extension_startup_timing: ExtensionStartupTiming,
    ) -> Self {
        Self::discover_and_start_for_selection(
            config,
            session,
            Some((model, reasoning)),
            sessions,
            host,
            runtime_manager,
            provider_runtime,
            resource_consumer,
            remote_ui_consumer,
            session_start_reason,
            extension_startup_timing,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn discover_and_start_for_selection(
        config: &Config,
        session: &Session,
        selection: Option<(&Model, &ReasoningConfig)>,
        sessions: &SessionStore,
        host: &mut ExtensionHost,
        runtime_manager: Option<ExtensionRuntimeManager>,
        provider_runtime: ExtensionProviderRuntime,
        resource_consumer: crate::app::resource_paths::ResourceConsumerCapability,
        remote_ui_consumer: Option<&crate::tui::view::InteractiveShell>,
        session_start_reason: &'static str,
        extension_startup_timing: ExtensionStartupTiming,
    ) -> Self {
        let resolver = ResourceResolver::new(config.workspace.clone(), config.workspace_trusted);
        let snapshot = resolver.discover(ResourceKind::Extension, &config.extension_paths);
        let mut diagnostics = snapshot
            .diagnostics()
            .iter()
            .map(|diagnostic| {
                format!(
                    "{}: {}: {}",
                    match diagnostic.level {
                        ResourceDiagnosticLevel::Info => "info",
                        ResourceDiagnosticLevel::Warning => "warning",
                    },
                    diagnostic.path.display(),
                    diagnostic.message
                )
            })
            .collect::<Vec<_>>();

        let (policy, trust_grants) = extension_policy(config, &mut diagnostics);

        // Read through the shared no-follow, bounded boundary, then construct
        // the protocol catalog from validated values. A second filename that
        // declares the same manifest name is retained only as a diagnostic.
        let mut by_name = BTreeMap::<String, DiscoveredExtension>::new();
        for resource in snapshot.resources() {
            let Some(descriptor) =
                load_extension_descriptor(&resolver, resource, &policy, &mut diagnostics)
            else {
                continue;
            };
            if let Some(first) = by_name.get(&descriptor.manifest.name) {
                diagnostics.push(format!(
                    "warning: {}: extension {:?} duplicates {}; the first manifest wins",
                    descriptor.manifest_path.display(),
                    descriptor.manifest.name,
                    first.manifest_path.display()
                ));
            } else {
                by_name.insert(descriptor.manifest.name.clone(), descriptor);
            }
        }

        crate::output::checked_diagnostics(
            crate::output::DiagnosticComponent::Resource("extensions"),
            diagnostics.clone(),
            true,
        );

        let discovered_names = by_name.keys().cloned().collect::<BTreeSet<_>>();
        for name in &config.enabled_extensions {
            if !discovered_names.contains(name) {
                diagnostics.push(format!(
                    "warning: enabled extension {name:?} was not discovered"
                ));
            }
        }
        for grant in &trust_grants {
            if !by_name.values().any(|descriptor| grant.matches(descriptor)) {
                diagnostics.push(format!(
                    "info: trust grant {:?} has no matching discovered extension source",
                    grant.display()
                ));
            }
        }
        for name in &config.invocation_trusted_extensions {
            if !discovered_names.contains(name) {
                diagnostics.push(format!(
                    "info: one-shot trust grant {name:?} has no discovered extension"
                ));
            }
        }

        let mut descriptors = by_name.into_values().collect::<Vec<_>>();
        for descriptor in &mut descriptors {
            apply_experimental_streamable_http_mcp_gate(
                descriptor,
                config.experimental_streamable_http_mcp,
            );
        }
        let defer_pi_mirror = extension_startup_timing == ExtensionStartupTiming::AfterFirstFrame
            && descriptors
                .iter()
                .any(|descriptor| pi_mirror::needs_preparation(descriptor, config));
        let pi_mirror_directory = if defer_pi_mirror {
            None
        } else {
            pi_mirror::prepare(&mut descriptors, config, &mut diagnostics)
        };
        // The captured mirror's resource hook is synthetic. Provider-only
        // preflight has no resource owner and must not declare that hook.
        if pi_mirror_directory.is_some()
            && resource_consumer == crate::app::resource_paths::ResourceConsumerCapability::Disabled
        {
            for descriptor in &mut descriptors {
                if descriptor.manifest.name == "octet-pi-compat" {
                    descriptor
                        .manifest
                        .contributes
                        .hooks
                        .retain(|hook| *hook != ExtensionHook::ResourcesDiscover);
                }
            }
        }
        let mut needs_host_authority = false;
        // A surface that never starts extension processes gets no grant hints:
        // no grant could change the outcome there.
        for descriptor in descriptors
            .iter()
            .filter(|_| config.start_extension_processes)
        {
            match descriptor
                .activation
                .start_decision(descriptor.source, config.workspace_trusted)
            {
                ExtensionStartDecision::NeedsHostAuthority => {
                    diagnostics.push(format!(
                        "warning: {}: extension {:?} is enabled but needs host authority; grant trusted_extensions = [{:?}] in user config or pass --trust-extension {} for this invocation",
                        descriptor.manifest_path.display(),
                        descriptor.manifest.name,
                        persistent_trust_grant(descriptor),
                        descriptor.manifest.name
                    ));
                    needs_host_authority = true;
                }
                ExtensionStartDecision::NeedsWorkspaceTrust => {
                    diagnostics.push(format!(
                        "warning: {}: trust this workspace first to start the project extension {:?}",
                        descriptor.manifest_path.display(), descriptor.manifest.name
                    ));
                }
                ExtensionStartDecision::Allowed | ExtensionStartDecision::Disabled => {}
            }
        }
        if needs_host_authority {
            diagnostics.push(CONTROLLED_EXTENSION_START_DIAGNOSTIC.to_owned());
        }
        let mut host_state = host_state_for_selection(session, selection, sessions);
        host_state.project_trusted = Some(config.workspace_trusted);
        host_state.has_pending_messages =
            remote_ui_consumer.map(InteractiveShell::has_pending_messages);
        host_state.mode = Some(
            match config.mode {
                Mode::Interactive => "tui",
                Mode::Print { .. } => "print",
                Mode::Rpc => "rpc",
            }
            .into(),
        );
        let has_enabled = descriptors
            .iter()
            .any(|descriptor| descriptor.activation.enabled);
        // The native-host protocol never starts extension processes, and
        // --no-process/--no-shell deny them independently of host authority.
        // Discovery remains available for diagnostics.
        if !config.start_extension_processes && has_enabled {
            diagnostics.push(NATIVE_HOST_EXTENSION_START_DIAGNOSTIC.to_owned());
        } else if !config.sandbox.process_execution_allowed() && has_enabled {
            diagnostics.push(
                "executable extensions were not started: process execution is disabled by --no-process/--no-shell".to_owned(),
            );
        }
        let execution_allowed =
            config.start_extension_processes && config.sandbox.process_execution_allowed();
        let startable = descriptors
            .iter()
            .filter(|descriptor| {
                execution_allowed
                    && descriptor
                        .activation
                        .start_decision(descriptor.source, config.workspace_trusted)
                        == ExtensionStartDecision::Allowed
            })
            .cloned()
            .collect::<Vec<_>>();
        let ToolClashes {
            kept: startable,
            turned_off: tool_clashes,
            withheld: withheld_tools,
        } = turn_off_tool_clashes(startable);
        for (name, reason) in &tool_clashes {
            diagnostics.push(format!(
                "warning: extension {name:?} was turned off: {reason}"
            ));
        }
        for (name, tools) in &withheld_tools {
            if name == PI_BRIDGE_EXTENSION_NAME {
                continue; // The adapter names each actual Pi package/tool in its warning.
            }
            diagnostics.push(format!(
                "note: extension {name:?} does not expose its tools {}: a Pi extension provides them",
                tools.iter().cloned().collect::<Vec<_>>().join(", ")
            ));
        }

        // Bind before initialize. An already constructed native shell is the
        // consumer even when the calling process's stdout is not a TTY (an
        // embedded frontend or the real-shell acceptance fixture). Without a
        // supplied shell, ordinary terminal bootstrap keeps its existing gate.
        // A supplied inactive shell cannot fall back to an unrelated stdout.
        let remote_ui_wake = if matches!(&config.mode, Mode::Interactive) {
            match remote_ui_consumer {
                Some(shell) => shell.extension_remote_ui_binding(),
                None => {
                    crate::tui::terminal::TerminalCapabilities::detect(config.color, config.plain)
                        .interactive
                        .then(|| {
                            INTERACTIVE_REMOTE_UI_WAKE
                                .get_or_init(|| Arc::new(tokio::sync::Notify::new()))
                                .clone()
                        })
                }
            }
        } else {
            None
        };
        host_state.has_ui = Some(remote_ui_wake.is_some());
        if remote_ui_wake.is_some() {
            host_state.keybindings = Some(remote_ui_consumer.map_or_else(
                || {
                    crate::tui::keymap::keybindings::KeybindingsManager::for_user()
                        .get_resolved_bindings()
                },
                crate::tui::view::InteractiveShell::extension_keybindings,
            ));
        }
        let event_bus = Arc::new(ExtensionEventBus::default());
        let (session_lifecycle_service, session_lifecycle_receiver) = if selection.is_some()
            && active_session_lifecycle_enabled(config)
            && startable.iter().any(extension_session_lifecycle_eligible)
        {
            let (service, receiver) =
                ExtensionSessionLifecycleService::channel(SESSION_LIFECYCLE_QUEUE_CAPACITY)
                    .expect("fixed session lifecycle queue capacity is bounded");
            (
                Some(service.with_compaction().with_model_control()),
                Some(receiver),
            )
        } else {
            (None, None)
        };

        // Discovery remains static. Catalog construction reads bounded source
        // identity only; the durable manager is the sole owner allowed to
        // activate a process after policy/trust gates have admitted it.
        // Apply execution policy to retained runtimes as well as new starts.
        // Keep the discovered activation above intact for actionable status;
        // catalog ineligibility retires even still-trusted workspace services.
        crate::app::bootstrap::startup_phase("extensions.digest.begin");
        let catalog = ExtensionRuntimeCatalog::from_descriptors(descriptors.iter().cloned().map(
            |mut descriptor| {
                pi_mirror::bind_tool_ownership(&mut descriptor, &withheld_tools);
                descriptor.activation.enabled &= execution_allowed
                    && descriptor
                        .activation
                        .start_decision(descriptor.source, config.workspace_trusted)
                        == ExtensionStartDecision::Allowed
                    && !tool_clashes.contains_key(&descriptor.manifest.name);
                descriptor
            },
        ));
        crate::app::bootstrap::startup_phase("extensions.digest.ready");
        crate::app::bootstrap::startup_phase("extensions.discover.ready");
        crate::app::bootstrap::startup_count(
            "extensions.digest.files",
            catalog.digest_work().files,
        );
        crate::app::bootstrap::startup_count(
            "extensions.digest.bytes",
            catalog.digest_work().bytes,
        );
        crate::app::bootstrap::startup_count(
            "extensions.digest.inactive",
            catalog.digest_work().inactive,
        );
        diagnostics.extend(catalog.diagnostics().iter().map(|diagnostic| {
            format!(
                "warning: extension {:?}: runtime catalog {}",
                diagnostic.extension, diagnostic.message
            )
        }));
        // Every discovered descriptor, keyed by name. The status summaries of a
        // deferred fleet are rebuilt from this map on every attach, so disabled
        // and failed extensions keep their discovery-time entries.
        let descriptors_by_name = descriptors
            .iter()
            .map(|descriptor| (descriptor.manifest.name.clone(), descriptor.clone()))
            .collect::<BTreeMap<_, _>>();
        let mut managed_runtime = runtime_manager;
        let mut runtime_binding = None;
        let mut starts = Vec::<(String, Result<ExtensionProcess, String>)>::new();
        let mut deferred_startup = None;
        if !descriptors.is_empty() || managed_runtime.is_some() {
            if managed_runtime.is_none() {
                match ExtensionRuntimeDomain::ordinary(&config.workspace) {
                    Ok(domain) => managed_runtime = Some(ExtensionRuntimeManager::new(domain)),
                    Err(error) => diagnostics.push(format!(
                        "error: executable extension runtime domain could not be created: {error}"
                    )),
                }
            }
            if let Some(manager) = managed_runtime.clone() {
                let bulk_storage = match manager.bulk_storage() {
                    Ok(storage) => Some(storage),
                    Err(error) => {
                        diagnostics.push(format!(
                            "warning: extension bulk storage unavailable: {error}"
                        ));
                        None
                    }
                };
                // Configuration only: deriving the authoritative private home
                // performs no provisioning, filesystem creation or download.
                // Explicit action-scoped consent is never retained by the fleet.
                let python_runtime = match super::status::private_python_runtime_config(None) {
                    Ok(runtime) => Some(runtime),
                    Err(error) => {
                        diagnostics.push(format!(
                            "warning: private Python runtime location unavailable: {error}"
                        ));
                        None
                    }
                };
                // The advisor reviews with its own child session and publishes
                // no model tool of its own, so an enabled advisor is enough for
                // the host to serve child sessions; subagents and the Pi bridge
                // still need their spawn tool to be available.
                let subagent_spawn_available = selection
                    .is_some_and(|(model, _)| model.spec.capabilities.tools)
                    && config.tool_available("subagent_spawn");
                let activation_plan = ExtensionActivationPlan {
                    workspace: config.workspace.clone(),
                    python_runtime,
                    // Admission is supplied by the actual App consumer constructor,
                    // never inferred from Mode, an enabled factory or a manifest.
                    resource_paths: resource_consumer
                        == crate::app::resource_paths::ResourceConsumerCapability::AppFrontend,
                    host_state: host_state.clone(),
                    remote_ui: remote_ui_wake.clone(),
                    bulk_store: bulk_storage,
                    flag_values: config.extension_flag_values.clone(),
                    subagent_spawn_available,
                    session_lifecycle: session_lifecycle_service.clone(),
                    event_bus: Some(event_bus.clone()),
                    provider_registry: Some(provider_runtime.registry()),
                    withheld_tools: withheld_tools.clone(),
                };
                let startable_names = startable
                    .iter()
                    .map(|descriptor| descriptor.manifest.name.clone())
                    .collect::<Vec<_>>();
                // Both first-party child-session owners may negotiate this
                // service, but only while their own grant holds: an owner that
                // still waits for `subagent_spawn` must not be awaited.
                let agent_sessions_pending = startable_names
                    .iter()
                    .any(|name| agent_sessions_granted(name, subagent_spawn_available));
                crate::app::bootstrap::startup_count(
                    "extensions.handshake.requested",
                    startable_names.len(),
                );
                crate::app::bootstrap::startup_phase("extensions.handshake.begin");
                let owner = session.resource_owner_key();
                match extension_startup_timing {
                    ExtensionStartupTiming::Synchronous => {
                        let activation_result = block_on_runtime(async move {
                            manager.replace_catalog(catalog).await;
                            let binding = manager
                                .bind_session(owner)
                                .map_err(|error| anyhow::anyhow!(error.to_string()))?;
                            let starts = binding
                                .activate_eager(startable_names, |entry| {
                                    activation_plan.runtime_for(&entry.descriptor)
                                })
                                .await;
                            Ok::<_, anyhow::Error>((binding, starts))
                        });
                        crate::app::bootstrap::startup_phase("extensions.handshake.ready");
                        match activation_result {
                            Ok(Ok((binding, activations))) => {
                                runtime_binding = Some(binding);
                                for activation in activations {
                                    starts.push(activation_start(activation));
                                }
                            }
                            Ok(Err(error)) => diagnostics.push(format!(
                                "error: executable extensions could not bind to the runtime manager: {error}"
                            )),
                            Err(error) => diagnostics.push(format!(
                                "error: executable extensions could not start: {error}"
                            )),
                        }
                    }
                    ExtensionStartupTiming::AfterFirstFrame if defer_pi_mirror => {
                        deferred_startup = Some(spawn_deferred_pi_preparation(
                            startable,
                            &descriptors_by_name,
                            activation_plan,
                            tool_clashes.clone(),
                            agent_sessions_pending,
                            config,
                        ));
                    }
                    ExtensionStartupTiming::AfterFirstFrame => {
                        // Flattened because the async block already returns a
                        // `Result`: one binding error, one failure report.
                        let bound = block_on_runtime(async move {
                            manager.replace_catalog(catalog).await;
                            let binding = manager
                                .bind_session(owner)
                                .map_err(|error| anyhow::anyhow!(error.to_string()))?;
                            Ok::<_, anyhow::Error>(binding)
                        })
                        .and_then(|bound| bound);
                        match bound {
                            Ok(binding) => {
                                runtime_binding = Some(binding.clone());
                                deferred_startup = Some(spawn_deferred_startup(
                                    binding,
                                    startable,
                                    &descriptors_by_name,
                                    &activation_plan,
                                    tool_clashes.clone(),
                                    agent_sessions_pending,
                                ));
                            }
                            Err(error) => diagnostics.push(format!(
                                "error: executable extensions could not bind to the runtime manager: {error}"
                            )),
                        }
                    }
                }
            }
        }

        let mut extensions = Self::default();
        extensions.pi_mirror_directory = pi_mirror_directory;
        extensions.provider_runtime = provider_runtime;
        extensions.runtime_manager = managed_runtime;
        extensions.runtime_binding = runtime_binding;
        extensions.diagnostics.extend(diagnostics);
        extensions.event_bus = Some(event_bus);
        extensions.remote_ui_wake = remote_ui_wake;
        extensions.session_lifecycle_service = session_lifecycle_service;
        extensions.session_lifecycle_receiver = session_lifecycle_receiver;
        extensions.session_id = host_state.session_id.clone();
        extensions.session_start_reason = session_start_reason;
        extensions.host_state = Mutex::new(host_state);
        extensions.workspace = config.workspace.clone();
        extensions.resource_owner = Some(session.resource_owner_key());
        extensions.rescan_config = Some(config.clone());
        extensions.rescan_global_config = crate::cli::global_config_path();
        extensions.effect_policy = config.effect_policy;
        extensions.modeless = selection.is_none();
        // Compute the host facts before installing: each installed process
        // receives them with the actual native history before either immediate
        // or deferred session_start callbacks. Initialize's coarse model/skill
        // projection deliberately does not expose a namespace-independent
        // session mirror.
        extensions.refresh_host_state_for_selection(session, selection, sessions);
        extensions.publish_host_state_to_starts(&starts, session);
        // One install path for boot and late attach. A deferred fleet installs
        // an empty batch here (every extension keeps its discovered summary)
        // and installs each settled handshake through the same method.
        if let Err(error) = block_on_runtime(extensions.install_activations(
            host,
            &descriptors_by_name,
            starts,
            &tool_clashes,
        )) {
            extensions.diagnostics.push(format!(
                "error: executable extension activation could not be installed: {error}"
            ));
        }
        extensions.deferred_startup = deferred_startup;
        extensions.start_policy_supervisors();
        extensions.start_session_lifecycle();
        extensions.bind_tool_host(host);
        crate::app::bootstrap::startup_phase("extensions.installed");
        extensions
    }

    /// How many extension processes are attached to the live host.
    pub(crate) fn attached_count(&self) -> usize {
        self.processes.len()
    }

    /// Whether any process handshake is still owed after the first frame.
    pub(crate) fn startup_pending(&self) -> bool {
        self.deferred_startup
            .as_ref()
            .is_some_and(|deferred| !deferred.pending.is_empty())
    }

    /// Names of the extensions whose handshake is still in flight.
    pub(crate) fn pending_startup_names(&self) -> Vec<String> {
        self.deferred_startup
            .as_ref()
            .map(|deferred| deferred.pending.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Names of the still-starting extensions that own an awaited prompt hook.
    ///
    /// This is exactly the set a submission waits for; every other pending
    /// extension attaches in the background.
    pub(crate) fn pending_prompt_hook_names(&self) -> Vec<String> {
        self.deferred_startup
            .as_ref()
            .map(|deferred| deferred.pending_prompt_hooks.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Whether an admitted first-party child-session owner is still starting.
    pub(crate) fn pending_agent_session_service(&self) -> bool {
        self.deferred_startup
            .as_ref()
            .is_some_and(|deferred| deferred.agent_sessions_pending)
    }

    /// Pi can use child sessions too, but only subagents supplies the worker
    /// observation surface required for Ultra reasoning.
    pub(crate) fn pending_subagents_service(&self) -> bool {
        self.deferred_startup.as_ref().is_some_and(|deferred| {
            deferred.agent_sessions_pending && deferred.pending.contains(SUBAGENTS_EXTENSION_NAME)
        })
    }

    /// Installs every extension handshake that already settled.
    ///
    /// `host` is the host the running Agent consults, so a late attach reaches
    /// its observers, session-operation hooks, and dynamic tool registry. The
    /// pump never awaits a handshake: it drains what has landed and returns, so
    /// it is safe at any interactive boundary, including before a submission.
    pub(crate) async fn pump_deferred_startup(
        &mut self,
        host: &mut octet_agent::ExtensionHost,
        session: &Session,
    ) -> DeferredStartupProgress {
        let Some(mut deferred) = self.deferred_startup.take() else {
            return DeferredStartupProgress::default();
        };
        if let Some(preparation) = &deferred.pi_preparation {
            if !preparation.task.is_finished() {
                self.deferred_startup = Some(deferred);
                return DeferredStartupProgress::default();
            }
            self.finish_deferred_pi_preparation(&mut deferred).await;
        }
        let starts = drain_deferred_activations(&mut deferred);
        let mut progress = DeferredStartupProgress::default();
        if !starts.is_empty() {
            self.publish_host_state_to_starts(&starts, session);
            let installed = self
                .install_activations(host, &deferred.descriptors, starts, &deferred.tool_clashes)
                .await;
            progress.attached = installed.attached;
            progress.notices = installed.notices;
            progress.changed = installed.changed;
            crate::app::bootstrap::startup_phase("extensions.attached");
            crate::app::bootstrap::startup_count(
                "extensions.attached.processes",
                progress.attached.len(),
            );
        }
        if deferred.pending.is_empty() {
            // The deferred state has served its purpose: the fleet is complete
            // and a settled startup must not keep presenting as in progress.
            finish_deferred_startup(&mut deferred);
        } else {
            self.deferred_startup = Some(deferred);
        }
        progress
    }

    async fn finish_deferred_pi_preparation(&mut self, deferred: &mut DeferredExtensionStartup) {
        deferred.pi_preparation.as_mut().unwrap().wait().await;
        let mut preparation = deferred.pi_preparation.take().unwrap();
        let result = preparation.result.take().unwrap();
        let capture_failure = result.as_ref().err().map(ToString::to_string);
        let descriptor = deferred
            .descriptors
            .get_mut(PI_BRIDGE_EXTENSION_NAME)
            .unwrap();
        let mut diagnostics = Vec::new();
        self.pi_mirror_directory =
            pi_mirror::finish_preparation(descriptor, result, &mut diagnostics);
        self.diagnostics.extend(diagnostics);
        let ToolClashes {
            kept: startable,
            turned_off,
            withheld,
        } = turn_off_tool_clashes(
            deferred
                .pending
                .iter()
                .filter_map(|name| {
                    let descriptor = &deferred.descriptors[name];
                    descriptor.activation.enabled.then(|| descriptor.clone())
                })
                .collect(),
        );
        let mut tool_clashes = deferred.tool_clashes.clone();
        tool_clashes.extend(turned_off);
        for (name, tools) in &withheld {
            if name == PI_BRIDGE_EXTENSION_NAME {
                continue; // The adapter reports only tools actually registered by a package.
            }
            self.diagnostics.push(format!(
                "note: extension {name:?} does not expose its tools {}: a Pi extension provides them",
                tools.iter().cloned().collect::<Vec<_>>().join(", ")
            ));
        }
        preparation.plan.withheld_tools = withheld.clone();
        preparation.plan.host_state = self.host_state.lock().unwrap().clone();
        let config = self.rescan_config.as_ref().unwrap();
        let catalog =
            ExtensionRuntimeCatalog::from_descriptors(deferred.descriptors.values().cloned().map(
                |mut descriptor| {
                    pi_mirror::bind_tool_ownership(&mut descriptor, &withheld);
                    descriptor.activation.enabled &= config.start_extension_processes
                        && config.sandbox.process_execution_allowed()
                        && descriptor
                            .activation
                            .start_decision(descriptor.source, config.workspace_trusted)
                            == ExtensionStartDecision::Allowed
                        && !tool_clashes.contains_key(&descriptor.manifest.name);
                    descriptor
                },
            ));
        self.diagnostics
            .extend(catalog.diagnostics().iter().map(|diagnostic| {
                format!(
                    "warning: extension {:?}: runtime catalog {}",
                    diagnostic.extension, diagnostic.message
                )
            }));
        let manager = self.runtime_manager.as_ref().unwrap();
        manager.replace_catalog(catalog).await;
        match manager.bind_session(self.resource_owner.clone().unwrap()) {
            Ok(binding) => {
                self.runtime_binding = Some(binding.clone());
                *deferred = spawn_deferred_startup(
                    binding,
                    startable,
                    &deferred.descriptors,
                    &preparation.plan,
                    tool_clashes,
                    deferred.agent_sessions_pending,
                );
            }
            Err(error) => self.diagnostics.push(format!(
                "error: executable extensions could not bind to the runtime manager: {error}"
            )),
        }
        if let Some(error) = capture_failure {
            deferred
                .queued
                .push((PI_BRIDGE_EXTENSION_NAME.to_owned(), Err(error)));
        }
    }

    /// Wait for the prompt owners without taking their fleet across a wait.
    /// Pi awaits input and before_agent_start before starting the first turn:
    /// packages/coding-agent/src/core/agent-session.ts:1956,2072. Its prompt
    /// hooks have no deadline; cancellation belongs to the native input owner.
    /// Activation itself retains its existing process/factory supervision.
    pub(crate) async fn await_pending_prompt_hooks(
        &mut self,
        host: &mut octet_agent::ExtensionHost,
        session: &Session,
    ) -> anyhow::Result<()> {
        loop {
            if let Some(preparation) = self
                .deferred_startup
                .as_mut()
                .and_then(|deferred| deferred.pi_preparation.as_mut())
            {
                preparation.wait().await;
            }
            let Some(mut deferred) = self.deferred_startup.take() else {
                return Ok(());
            };
            if deferred.pi_preparation.is_some() {
                self.finish_deferred_pi_preparation(&mut deferred).await;
            }
            let starts = drain_deferred_activations(&mut deferred);
            let descriptors = deferred.descriptors.clone();
            let tool_clashes = deferred.tool_clashes.clone();
            let ready = deferred.pending_prompt_hooks.is_empty();
            if deferred.pending.is_empty() {
                finish_deferred_startup(&mut deferred);
            } else {
                self.deferred_startup = Some(deferred);
            }
            if !starts.is_empty() {
                self.publish_host_state_to_starts(&starts, session);
                self.install_activations(host, &descriptors, starts, &tool_clashes)
                    .await;
            }
            if ready {
                return Ok(());
            }
            // recv is cancellation-safe. Keep workers and queued completions in
            // self so Escape/Ctrl-C cancels only this submission, not startup.
            if let Some(deferred) = self.deferred_startup.as_mut() {
                if let Some(activation) = deferred.completions.recv().await {
                    queue_deferred_activation(deferred, activation);
                }
            }
        }
    }

    /// Installs one batch of completed activations into a live fleet.
    ///
    /// Boot and late attach share this exact path: the same first-party-then-
    /// external catalogue registration order, the same summary digests, the
    /// same session-start delivery, and the same failure reporting. `host` is
    /// the host the running Agent consults, so a late attach reaches observers
    /// and session hooks.
    async fn install_activations(
        &mut self,
        host: &mut octet_agent::ExtensionHost,
        descriptors: &BTreeMap<String, DiscoveredExtension>,
        starts: Vec<(String, Result<ExtensionProcess, String>)>,
        tool_clashes: &BTreeMap<String, String>,
    ) -> DeferredStartupProgress {
        let mut progress = DeferredStartupProgress::default();
        let mut ready = Vec::new();
        // Tool-name clashes decided at discovery keep their recorded reason
        // across a later batch, and a failure recorded earlier is never erased
        // by a batch that does not mention it.
        let mut start_failures = self.start_failures.clone();
        start_failures.extend(
            tool_clashes
                .iter()
                .map(|(name, reason)| (name.clone(), format!("turned off: {reason}"))),
        );
        for (name, start) in starts {
            match start {
                Ok(process) => ready.push(process),
                Err(error) => {
                    self.diagnostics
                        .push(format!("error: extension {name:?} launch failed: {error}"));
                    start_failures.insert(name.clone(), clip_lifecycle_reason(&error, 4 * 1024));
                    progress.notices.push(startup_failure_notice(&name, &error));
                }
            }
        }
        if !ready.is_empty() {
            // API 0.3 provider declarations are reverse RPCs intentionally sent
            // after initialize. Observe their bounded startup barrier before
            // the caller projects models from the registry.
            self.provider_runtime
                .await_initial_registrations_async(&ready)
                .await;
            // Register tool catalogs before observers/hooks so all live
            // processes have a host-owned dynamic group. A compatible shared
            // process was detached from the previous App binding before this
            // point. First-party catalogs register first, so a clash found only
            // at runtime turns the external extension off instead of failing
            // startup.
            let (first_party, external): (Vec<_>, Vec<_>) = ready
                .iter()
                .partition(|process| first_party_tool_owner(&process.descriptor().manifest.name));
            let mut turned_off = BTreeSet::new();
            for process in first_party.into_iter().chain(external) {
                if let Err(error) = process.try_register_dynamic_tool_catalog(host) {
                    let name = process.descriptor().manifest.name.clone();
                    self.diagnostics.push(format!(
                        "warning: extension {name:?} was turned off: {error}"
                    ));
                    start_failures.insert(name.clone(), format!("turned off: {error}"));
                    progress.notices.push(startup_failure_notice(&name, &error));
                    turned_off.insert(name);
                }
            }
            ready.retain(|process| !turned_off.contains(&process.descriptor().manifest.name));
            for process in &ready {
                host.load(process);
            }
            if !ready.is_empty() {
                self.attach_session_lifecycle(&ready).await;
            }
            progress.attached = ready
                .iter()
                .map(|process| process.descriptor().manifest.name.clone())
                .collect();
            progress.changed = !progress.attached.is_empty();
            self.receivers
                .extend(ready.iter().map(ExtensionProcess::subscribe));
            self.processes.extend(ready);
        }
        progress.changed |= !progress.notices.is_empty();
        self.start_failures = start_failures;
        let (shortcuts, diagnostics) = register_extension_shortcuts(&self.processes);
        self.shortcuts = shortcuts;
        self.diagnostics.extend(diagnostics);
        let runtime_statuses = self
            .runtime_manager
            .as_ref()
            .map(ExtensionRuntimeManager::statuses)
            .unwrap_or_default()
            .into_iter()
            .map(|status| (status.provenance.extension.clone(), status))
            .collect::<BTreeMap<_, _>>();
        self.summaries = descriptors
            .values()
            .map(|descriptor| {
                let process = self
                    .processes
                    .iter()
                    .find(|process| process.descriptor().manifest.name == descriptor.manifest.name);
                extension_summary(
                    descriptor,
                    process,
                    &self.start_failures,
                    runtime_statuses.get(&descriptor.manifest.name).cloned(),
                )
            })
            .collect();
        progress
    }

    /// Delivers the session-start lifecycle to freshly attached processes.
    ///
    /// The partition rule is the same one synchronous boot uses: a process
    /// whose session start can await durable session work runs under the
    /// frontend's event pump, never inside the attach boundary.
    async fn attach_session_lifecycle(&mut self, processes: &[ExtensionProcess]) {
        let Some(session_id) = self.session_id.clone() else {
            return;
        };
        let event = ExtensionLifecycleEvent::SessionStarted {
            session_id,
            run_id: None,
        };
        self.diagnostics
            .extend(notify_lifecycle_all(processes, event).await);
        let Some(resource_owner) = self.resource_owner.clone() else {
            return;
        };
        let (deferred_processes, immediate): (Vec<_>, Vec<_>) =
            processes.iter().cloned().partition(|process| {
                session_hooks_need_frontend_pump(process, self.remote_ui_wake.is_some())
            });
        self.pending_session_hook_starts.extend(
            deferred_processes
                .into_iter()
                .filter(ExtensionProcess::declares_session_hooks)
                .map(|process| (process, resource_owner.clone())),
        );
        self.diagnostics.extend(
            start_session_hooks_all(&immediate, &resource_owner, self.session_start_reason).await,
        );
        self.session_lifecycle_started = true;
        self.session_started_at = Instant::now();
    }

    /// Bind the final host-policed catalog after static tools and policy are assembled.
    pub fn bind_tool_host(&mut self, host: &octet_agent::ExtensionHost) {
        self.tool_host = Some(host.clone());
    }

    /// Returns the durable process-fleet owner, if discovery created one.
    ///
    /// App rebuilds retain this exact manager and only replace their session
    /// binding, which allows a compatible workspace service to survive without
    /// transferring process ownership to a session object.
    pub fn runtime_manager(&self) -> Option<ExtensionRuntimeManager> {
        self.runtime_manager.clone()
    }

    /// Returns the shared product provider runtime retained across App rebuilds.
    pub(crate) fn provider_runtime(&self) -> ExtensionProviderRuntime {
        self.provider_runtime.clone()
    }

    /// Activates one explicitly selected extension after its private Python
    /// runtime has been provisioned, then publishes the process through the
    /// same host-owned registries as startup activation.
    pub(crate) async fn activate_python_extension(
        &mut self,
        extension: &str,
    ) -> anyhow::Result<()> {
        let python_runtime = super::status::private_python_runtime_config(None)?;
        self.activate_python_extension_with_runtime(extension, python_runtime)
            .await
    }

    async fn activate_python_extension_with_runtime(
        &mut self,
        extension: &str,
        python_runtime: octet_agent::extension_process::PythonRuntimeConfig,
    ) -> anyhow::Result<()> {
        if self
            .processes
            .iter()
            .any(|process| process.descriptor().manifest.name == extension && process.is_running())
        {
            // Setup is also offered for live extensions; provisioning a runtime
            // for one that is already publishing its tools must not fail.
            return Ok(());
        }
        let binding = self
            .runtime_binding
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("extension runtime session is unavailable"))?;
        let manager = self
            .runtime_manager
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("extension runtime catalogue is unavailable"))?;
        let catalog = manager.catalog();
        let entry = catalog
            .get(extension)
            .ok_or_else(|| anyhow::anyhow!("selected extension was not discovered"))?;
        let mut runtime = ExtensionRuntimeConfig::new(self.workspace.clone());
        // Mirrors the eager interactive startup closure: the selected extension
        // is reactivated with the same host-owned services it would have had at
        // startup, using the already configured private runtime location.
        runtime.max_message_bytes = extension_message_bytes(&entry.descriptor);
        runtime.python_runtime = Some(python_runtime);
        runtime.host_state = self
            .host_state
            .lock()
            .expect("extension host state")
            .clone();
        runtime.pi_settings = super::pi_mirror::settings_binding(
            &entry.descriptor,
            &self.workspace,
            runtime.host_state.project_trusted == Some(true),
        );
        runtime.remote_ui = self.remote_ui_wake.clone();
        runtime.transcript_render = runtime.remote_ui.is_some();
        runtime.resource_paths = true;
        runtime.tool_composition = true;
        runtime.provider_pipeline = true;
        runtime.provider_registry = Some(self.provider_runtime.registry());
        runtime.bulk_store = manager.bulk_storage().ok();
        if let Some(config) = self.rescan_config.as_ref() {
            runtime.flag_values = config
                .extension_flag_values
                .get(extension)
                .cloned()
                .unwrap_or_default();
            runtime.agent_sessions =
                agent_sessions_granted(extension, config.tool_available("subagent_spawn"));
        }
        // Isolated lifecycle owners also receive the session event bus; shared
        // workspace services reject either service at activation, exactly as at
        // startup, so they must never be attached implicitly.
        if extension_session_lifecycle_eligible(&entry.descriptor) {
            runtime.session_lifecycle = self.session_lifecycle_service.clone();
            runtime.event_bus = self.event_bus.clone();
        }

        let lease = binding.activate(extension, runtime).await?;
        let process = lease.process().clone();
        let registration = {
            let host = self
                .tool_host
                .as_mut()
                .ok_or_else(|| anyhow::anyhow!("extension tool host is unavailable"))?;
            let registration = process.try_register_dynamic_tool_catalog(host);
            if registration.is_ok() {
                host.load(&process);
            }
            registration
        };
        if let Err(error) = registration {
            let reason = format!("turned off: {error}");
            self.diagnostics.push(format!(
                "warning: extension {extension:?} was turned off: {error}"
            ));
            self.start_failures.insert(extension.to_owned(), reason);
            anyhow::bail!("extension tool catalogue registration failed: {error}");
        }
        self.receivers.push(process.subscribe());
        let contributions = process.contributions();
        if let Some(summary) = self
            .summaries
            .iter_mut()
            .find(|item| item.name == extension)
        {
            summary.running = true;
            summary.api_version = process.api_version().to_owned();
            summary.negotiated_features = process.negotiated_features().iter().cloned().collect();
            summary.tools = contributions
                .tools
                .iter()
                .map(|tool| tool.name.clone())
                .collect();
            summary.commands = contributions
                .commands
                .iter()
                .map(|command| command.name.clone())
                .collect();
            summary.hooks = contributions.hooks.clone();
            summary.ui = contributions.ui.clone();
            summary.health = Some(process.health_snapshot());
            (summary.telemetry_schema, summary.compatibility) = extension_compatibility(
                extension,
                true,
                &summary.negotiated_features,
                summary.health.as_ref(),
            );
        }
        self.processes.push(process.clone());
        self.start_failures.remove(extension);
        self.start_policy_supervisors();
        self.activate_new_process_session_lifecycle(process).await;
        let (shortcuts, diagnostics) = register_extension_shortcuts(&self.processes);
        self.shortcuts = shortcuts;
        self.diagnostics.extend(diagnostics);
        self.provider_runtime
            .await_initial_registrations_async(&self.processes)
            .await;
        Ok(())
    }

    async fn activate_new_process_session_lifecycle(&mut self, process: ExtensionProcess) {
        if let Some(session_id) = self.session_id.clone() {
            let event = ExtensionLifecycleEvent::SessionStarted {
                session_id,
                run_id: None,
            };
            let messages = notify_lifecycle_all(std::slice::from_ref(&process), event).await;
            self.diagnostics.extend(messages);
        }
        if process.declares_session_hooks() {
            if let Some(owner) = self.resource_owner.clone() {
                self.pending_session_hook_starts.push((process, owner));
            }
        }
    }

    /// Wait only when choosing a model actually depends on a provider extension.
    pub(crate) fn await_startup_provider_catalog(&self) -> anyhow::Result<()> {
        block_on_runtime(
            self.provider_runtime
                .await_initial_registrations_async(&self.processes),
        )?;
        Ok(())
    }

    /// Projects the current registry snapshot into this App's local catalog.
    ///
    /// Callers own the catalog/client mutation boundary; executable extensions
    /// retain only declarations and process handles.
    pub(crate) fn synchronize_provider_catalog(
        &mut self,
        catalog: &mut ModelCatalog,
        client: &AiClient,
    ) -> Vec<String> {
        let diagnostics = self
            .provider_runtime
            .synchronize(catalog, client, &self.processes);
        self.diagnostics.extend(diagnostics.clone());
        diagnostics
    }

    pub(crate) fn synchronize_provider_catalog_report(
        &mut self,
        catalog: &mut ModelCatalog,
        client: &AiClient,
    ) -> ProviderCatalogReport {
        let report = self
            .provider_runtime
            .synchronize_report(catalog, client, &self.processes);
        if report.checked {
            self.diagnostics.extend(report.problems.iter().cloned());
        }
        report
    }

    /// Withdraws this host's provider projection before its processes stop.
    pub(crate) fn clear_provider_catalog(&mut self, catalog: &mut ModelCatalog, client: &AiClient) {
        self.provider_runtime.clear(catalog, client);
    }

    /// Enables requests only after an interactive application has a safely
    /// bound active session. Startup and rebuild leave the queue inactive.
    pub fn activate_session_lifecycle_driver(&self) {
        if let Some(service) = &self.session_lifecycle_service {
            service.activate();
        }
    }

    /// Fences queued work before shutdown or replacement of the owning app.
    pub fn deactivate_session_lifecycle_driver(&self) {
        if let Some(service) = &self.session_lifecycle_service {
            service.deactivate();
        }
    }

    /// Takes one current active-session request at an interactive idle boundary.
    pub fn next_session_lifecycle_request(&mut self) -> Option<ExtensionSessionLifecycleRequest> {
        self.session_lifecycle_receiver
            .as_mut()
            .and_then(ExtensionSessionLifecycleReceiver::try_next)
    }

    /// Busy controls acknowledge queue admission, never an in-flight mutation.
    pub fn next_model_control_request(&mut self) -> Option<ExtensionSessionLifecycleRequest> {
        self.session_lifecycle_receiver
            .as_mut()
            .and_then(ExtensionSessionLifecycleReceiver::try_next_model_control)
    }

    pub(crate) fn model_control_owner_is_current(
        &self,
        owner: &octet_agent::extension_process::ExtensionResourceOwner,
    ) -> bool {
        self.resource_owner.as_deref() == Some(owner.session_id.as_str())
            && self
                .processes
                .iter()
                .any(|process| process.resource_owner_is_live(owner))
    }

    pub fn bind_agent_sessions(&self, agent: &Agent) -> anyhow::Result<usize> {
        let mut bound = 0;
        for process in &self.processes {
            if agent
                .bind_extension_agent_sessions(process)
                .with_context(|| {
                    format!(
                        "could not bind agent_sessions for extension {:?}",
                        process.descriptor().manifest.name
                    )
                })?
            {
                bound += 1;
            }
        }
        Ok(bound)
    }

    pub fn has_dynamic_tool_provider(&self) -> bool {
        self.processes
            .iter()
            .any(|process| process.supports_feature(EXTENSION_FEATURE_DYNAMIC_TOOLS))
    }

    pub(super) fn start_policy_supervisors(&mut self) {
        let Ok(handle) = Handle::try_current() else {
            if !self.processes.is_empty() {
                self.diagnostics
                    .push("warning: extension policy supervision requires the octet Tokio runtime");
            }
            return;
        };
        // A reload replaces the subscriptions, not the policy authority. Never
        // leave duplicate responders attached to a retained process.
        for task in self.policy_supervisors.drain(..) {
            task.abort();
        }
        let effect_policy = self.effect_policy;
        self.policy_supervisors
            .extend(self.processes.iter().cloned().map(|process| {
                let mut events = process.subscribe();
                handle.spawn(async move {
                    loop {
                        match events.recv().await {
                            Ok(ExtensionEvent::PolicyEvaluationRequested {
                                request_id,
                                generation,
                                parent_request_id,
                                intent,
                            }) => {
                                let response = mcp_policy_response(
                                    effect_policy,
                                    &process,
                                    generation,
                                    parent_request_id,
                                    &intent,
                                );
                                let _ = process
                                    .respond_to_policy_evaluation(request_id, generation, response)
                                    .await;
                            }
                            Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                            Err(broadcast::error::RecvError::Closed) => break,
                        }
                    }
                })
            }));
    }

    pub(super) fn start_session_lifecycle(&mut self) {
        if self.processes.is_empty() || self.session_lifecycle_started {
            return;
        }
        let processes = self.processes.clone();
        if let Some(session_id) = self.session_id.clone() {
            let event = ExtensionLifecycleEvent::SessionStarted {
                session_id,
                run_id: None,
            };
            match block_on_runtime(async move { notify_lifecycle_all(&processes, event).await }) {
                Ok(messages) => self.diagnostics.extend(messages),
                Err(error) => self.diagnostics.push(format!(
                    "warning: extension session lifecycle could not start: {error}"
                )),
            }
        }
        let start_reason = self.session_start_reason;
        if let Some(resource_owner) = self.resource_owner.clone() {
            let has_remote_ui = self.remote_ui_wake.is_some();
            let (deferred_processes, processes): (Vec<_>, Vec<_>) = self
                .processes
                .iter()
                .cloned()
                .partition(|process| session_hooks_need_frontend_pump(process, has_remote_ui));
            self.pending_session_hook_starts.extend(
                deferred_processes
                    .into_iter()
                    .filter(|process| process.declares_session_hooks())
                    .map(|process| (process, resource_owner.clone())),
            );
            match block_on_runtime(async move {
                start_session_hooks_all(&processes, &resource_owner, start_reason).await
            }) {
                Ok(messages) => self.diagnostics.extend(messages),
                Err(error) => self.diagnostics.push(format!(
                    "warning: extension session hooks could not start: {error}"
                )),
            }
        }
        self.session_lifecycle_started = true;
        self.session_started_at = Instant::now();
    }

    pub(crate) fn set_telemetry(&mut self, telemetry: Option<octet_agent::TelemetryObserver>) {
        self.telemetry = telemetry;
    }

    /// Status is memory-only. Actual rejected records are new loss events, not
    /// repeatable configuration problems, and never affect session accounting.
    pub(super) fn poll_telemetry(&mut self) {
        let Some(observer) = &self.telemetry else {
            return;
        };
        let status = observer.status();
        if status.rejected_records > self.telemetry_rejected {
            crate::output::stderr!(
                "warning: optional telemetry lost {} record(s); session accounting is unaffected",
                status.rejected_records - self.telemetry_rejected
            );
            self.telemetry_rejected = status.rejected_records;
        }
        if status.write_error != self.telemetry_error {
            if let Some(error) = status.write_error {
                crate::output::stderr!("warning: optional telemetry writer failed: {error:?}");
            }
            self.telemetry_error = status.write_error;
        }
    }

    pub(super) async fn shutdown_telemetry(&mut self) {
        self.poll_telemetry();
        let Some(observer) = self.telemetry.take() else {
            return;
        };
        // Neither disk waits nor bounded writer joins belong on the async
        // control owner. Await the explicit deadline before normal exit/rebuild.
        if let Err(error) =
            tokio::task::spawn_blocking(move || shutdown_telemetry_observer(observer)).await
        {
            crate::output::stderr!("warning: optional telemetry shutdown worker failed: {error}");
        }
    }

    pub(super) fn cancel_session_hook_starts(&mut self) {
        self.pending_session_hook_starts.clear();
        for task in self.session_hook_start_tasks.drain(..) {
            task.abort();
        }
    }

    pub(super) fn schedule_session_hook_starts(&mut self) {
        self.session_hook_start_tasks
            .retain(|task| !task.is_finished());
        let reason = self.session_start_reason;
        for (process, owner) in self.pending_session_hook_starts.drain(..) {
            let tx = self.background_tx.clone();
            self.session_hook_start_tasks.push(tokio::spawn(async move {
                // The process owns its bounded request deadline. The shell is
                // free to service ui/open while this hook awaits its result.
                if process
                    .start_session_hook_binding_with_reason(owner, reason)
                    .await.is_err()
                {
                    let _ = tx
                        .send(ExtensionBackgroundUpdate::Diagnostics(vec![format!(
                            "warning: {}: session_start hook failed; session continues without its startup changes. Run /reload; update or disable the extension if this keeps happening.",
                            process.descriptor().manifest.name,
                        )]))
                        .await;
                }
            }));
        }
    }

    pub(super) fn cancel_background_work(&mut self) {
        self.active_commands.clear();
        self.deferred_startup.take();
        self.cancel_session_hook_starts();
        for task in self.renderer_tasks.drain(..) {
            task.abort();
        }
        self.cancel_editor_autocomplete();
        for task in self.shortcut_tasks.drain(..) {
            task.abort();
        }
        for task in self.confirmation_tasks.drain(..) {
            task.abort();
        }
        for task in self.input_tasks.drain(..) {
            task.abort();
        }
        for task in self.policy_supervisors.drain(..) {
            task.abort();
        }
        self.confirmation_denials.clear();
        self.input_cancellations.clear();
        while self.background_rx.try_recv().is_ok() {}
    }

    async fn settle_session_lifecycle(&mut self, reload: bool) {
        if self.session_lifecycle_started {
            let outcome = if reload {
                ExtensionLifecycleOutcome::Interrupted
            } else {
                self.last_lifecycle_outcome
                    .unwrap_or(ExtensionLifecycleOutcome::Shutdown)
            };
            let reason = reload.then_some("reload");
            if let Some(resource_owner) = self.resource_owner.clone() {
                let diagnostics = settle_session_hooks_all_with_reason(
                    &self.processes,
                    &resource_owner,
                    outcome,
                    reason,
                )
                .await;
                self.diagnostics.extend(diagnostics);
            }
            if let Some(session_id) = self.session_id.clone() {
                let diagnostics = notify_lifecycle_all(
                    &self.processes,
                    ExtensionLifecycleEvent::SessionSettled {
                        session_id,
                        run_id: None,
                        outcome,
                        duration_ms: duration_millis(self.session_started_at.elapsed()),
                        reason: reason.map(str::to_owned),
                    },
                )
                .await;
                self.diagnostics.extend(diagnostics);
            }
            self.session_lifecycle_started = false;
        }
    }

    pub(super) fn retire_active_resources(&self) {
        self.resource_paths_live
            .store(false, std::sync::atomic::Ordering::Release);
        // Authority ends before fallible observational hooks or native cleanup.
        if let Some(owner) = &self.resource_owner {
            for process in &self.processes {
                process.retire_resource_owner(owner);
            }
        }
    }

    /// Releases this App/session's attachment to the durable process fleet.
    ///
    /// Isolated profiles are stopped. Explicitly shared workspace services are
    /// deliberately left with the runtime manager so a compatible replacement
    /// App can bind them without a stop/restart gap. Interactive callers must
    /// revoke the terminal grant with their shell before releasing this owner.
    pub async fn release_binding(&mut self) {
        self.release_binding_for_transition(false).await;
    }

    async fn release_binding_for_transition(&mut self, reload: bool) {
        if !reload {
            self.discard_provider_reload();
        }
        self.retire_active_resources();
        self.clear_pi_mcp_registrations().await;
        // A replacement App must not inherit work queued against the old
        // owner. Isolated lifecycle processes are stopped below; shared and
        // legacy processes never receive this service.
        self.deactivate_session_lifecycle_driver();
        self.remote_ui
            .revoke("the foreground extension binding ended");
        // Aborting a Tokio task only requests cancellation. Wait until its
        // process-group guard has actually dropped before releasing the owner;
        // otherwise an old Pi capture can continue writing after release.
        if let Some(preparation) = self
            .deferred_startup
            .as_mut()
            .and_then(|startup| startup.pi_preparation.as_mut())
        {
            preparation.cancel().await;
        }
        self.cancel_background_work();
        self.settle_session_lifecycle(reload).await;
        for process in &self.processes {
            process.detach_dynamic_tool_catalog();
        }
        if let Some(binding) = self.runtime_binding.take() {
            // `ExtensionProcess::shutdown` is individually bounded. Do not
            // cancel binding release midway: a dropped release future has
            // already closed the binding and must finish detaching its keys.
            binding.release().await;
        } else {
            let processes = self.processes.clone();
            let shutdowns =
                futures_util::future::join_all(processes.iter().map(ExtensionProcess::shutdown));
            let _ = tokio::time::timeout(SHUTDOWN_DEADLINE, shutdowns).await;
        }
        self.processes.clear();
        self.receivers.clear();
        for summary in &mut self.summaries {
            summary.running = false;
        }
        self.shutdown_telemetry().await;
    }

    /// Synchronous App rebuild boundary that preserves the durable manager.
    pub fn release_binding_blocking(&mut self) {
        let _ = block_on_runtime(self.release_binding());
    }

    pub(crate) fn release_binding_for_reload_blocking(&mut self) {
        let _ = block_on_runtime(self.release_binding_for_transition(true));
    }

    /// Gracefully stops every runtime owned by this host after releasing the
    /// current session binding. Each protocol shutdown has its own hard timeout
    /// in `ExtensionProcess`; the outer timeout prevents terminal restoration
    /// from being delayed indefinitely.
    pub async fn shutdown(&mut self) {
        // Terminal intent must fence restart/activation before session_end can
        // await, time out, or kill its generation. Rebuild release is not terminal.
        if let Some(manager) = &self.runtime_manager {
            manager.begin_shutdown();
        }
        for process in &self.processes {
            process.begin_shutdown();
        }
        self.release_binding().await;
        if let Some(manager) = self.runtime_manager.take() {
            let _ = tokio::time::timeout(SHUTDOWN_DEADLINE, manager.shutdown()).await;
        }
    }

    /// Synchronous terminal shutdown boundary.
    pub fn shutdown_blocking(&mut self) {
        let _ = block_on_runtime(self.shutdown());
    }

    // Compatibility convenience for in-crate lifecycle tests; production
    // callers retain typed reload outcomes and report problems separately.
    // Every caller drives real extension processes, so this exists on unix
    // test builds only.
    #[cfg(all(test, unix))]
    pub async fn reload(&mut self) -> Vec<String> {
        self.reload_report().await.into_notices()
    }

    #[cfg_attr(not(test), allow(dead_code))] // used by tests only
    pub(crate) async fn reload_report(&mut self) -> ExtensionReloadReport {
        let results = self.prepare_resource_process_reload().await;
        self.finish_resource_process_reload(results).await
    }

    /// Borrow-free replacement: the existing terminal owner must pump reverse
    /// UI while the new generation's session_start is awaited inside reload.
    pub(crate) fn prepare_resource_process_reload(
        &mut self,
    ) -> impl Future<
        Output = Vec<(
            String,
            Result<octet_agent::extension_process::ExtensionReloadReport, String>,
        )>,
    > + Send
           + 'static {
        self.prepare_provider_reload();
        self.resource_paths_epoch
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.cancel_background_work();
        let manager = self.runtime_manager.clone();
        let processes = self.processes.clone();
        async move {
            if let Some(manager) = manager {
                let names = processes
                    .iter()
                    .map(|process| process.descriptor().manifest.name.clone())
                    .collect::<BTreeSet<_>>();
                futures_util::future::join_all(names.into_iter().map(|name| {
                    let manager = manager.clone();
                    async move { (name.clone(), manager.reload(&name).await) }
                }))
                .await
                .into_iter()
                .flat_map(|(name, results)| {
                    results.into_iter().map(move |result| {
                        (name.clone(), result.map_err(|error| error.to_string()))
                    })
                })
                .collect::<Vec<_>>()
            } else {
                let reloads = processes.into_iter().map(|process| async move {
                    let name = process.descriptor().manifest.name.clone();
                    (
                        name,
                        process.reload().await.map_err(|error| error.to_string()),
                    )
                });
                // Concurrent polling preserves input order without serializing
                // unrelated extension reloads behind a hung child.
                futures_util::future::join_all(reloads).await
            }
        }
    }

    pub(crate) async fn finish_resource_process_reload(
        &mut self,
        results: Vec<(
            String,
            Result<octet_agent::extension_process::ExtensionReloadReport, String>,
        )>,
    ) -> ExtensionReloadReport {
        let mut output = ExtensionReloadReport::default();
        let mut reloaded = BTreeSet::new();
        let mut completed_mutations = Vec::new();
        for (name, result) in results {
            match result {
                Ok(report) => {
                    reloaded.insert(name.clone());
                    output.processes.push((
                        name.clone(),
                        Ok(format!(
                            "reloaded {name} (generation {}, previous shutdown {})",
                            report.generation,
                            if report.previous_shutdown_graceful {
                                "clean"
                            } else {
                                "forced"
                            }
                        )),
                    ));
                    let resource = opaque_extension_resource_id(&name);
                    let mutation_id = format!("resource-reload:{resource}:{}", report.generation);
                    if let Some(mutation) = PostMutationContext::new(
                        mutation_id,
                        PostMutationKind::Resource,
                        vec![resource],
                        report.generation,
                        PostMutationState::Committed,
                    ) {
                        completed_mutations.push(mutation);
                    }
                }
                Err(error) => output.processes.push((
                    name.clone(),
                    Err(format!("unable to reload {name}: {error}")),
                )),
            }
        }
        self.await_reloaded_provider_registrations(&reloaded).await;
        self.complete_provider_reload(Some(&reloaded));
        for mutation in completed_mutations {
            let rescans = self
                .notify_post_mutation_within(mutation, POST_RELOAD_MUTATION_RPC_DEADLINE)
                .await;
            output.details.extend(rescans.into_iter().map(|request| {
                format!(
                    "extension {:?} requested bounded rescan of {} resource(s)",
                    request.extension,
                    request.resource_ids.len()
                )
            }));
        }
        self.start_policy_supervisors();
        let (shortcuts, diagnostics) = register_extension_shortcuts(&self.processes);
        self.shortcuts = shortcuts;
        output.shortcuts = diagnostics;
        output.events = self.drain_events();
        self.discard_stale_host_requests();
        // A generation replacement is a product resource mutation. Drain the
        // bounded rescan queue it just admitted so an admitted hook cannot leave
        // resolver work queued forever. Re-resolution reuses the same trusted
        // discovery path; a stale or unavailable owner is dropped with a
        // diagnostic and a changed source is never activated implicitly.
        output.rescans = self.drain_post_mutation_report();
        output
    }

    /// Waits for post-initialize provider declarations from just-reloaded owners
    /// before callers can reconcile their host-owned model routes.
    pub(super) async fn await_reloaded_provider_registrations(&self, reloaded: &BTreeSet<String>) {
        if reloaded.is_empty() {
            return;
        }
        let processes = self
            .processes
            .iter()
            .filter(|process| reloaded.contains(&process.descriptor().manifest.name))
            .cloned()
            .collect::<Vec<_>>();
        self.provider_runtime
            .await_initial_registrations_async(&processes)
            .await;
    }
}

/// The Pi bridge ships in the official catalog, but every tool it carries
/// comes from a third-party Pi package.
pub(super) const PI_BRIDGE_EXTENSION_NAME: &str = "octet-pi-compat";

/// First-party extensions that may create native child agent sessions.
///
/// `octet-subagents` owns the delegation tools, `octet-advisor` runs its own
/// reviewer session, and the Pi bridge exposes the same host authority to
/// `createAgentSession` callers. No other name is granted it. Ownership is
/// necessary, never sufficient: [`agent_sessions_granted`] also requires the
/// delegation tool for the owners that delegate through it.
fn agent_session_owner(name: &str) -> bool {
    name == SUBAGENTS_EXTENSION_NAME
        || name == PI_BRIDGE_EXTENSION_NAME
        || name == ADVISOR_EXTENSION_NAME
}

/// Whether the named first-party owner receives the child-session service.
///
/// Subagents and the Pi bridge delegate through `subagent_spawn`, so they hold
/// the service only while that tool is available to the model; the advisor
/// publishes no model tool and runs its own reviewer session, so being a
/// startable owner is enough for it. Boot, deferred attach and post-setup
/// Python activation all decide per owner through this rule.
fn agent_sessions_granted(name: &str, subagent_spawn_available: bool) -> bool {
    agent_session_owner(name) && (name == ADVISOR_EXTENSION_NAME || subagent_spawn_available)
}

fn first_party_tool_owner(name: &str) -> bool {
    name != PI_BRIDGE_EXTENSION_NAME && crate::extension_bundle::is_official_bundle(name)
}

/// The outcome of resolving tool-name clashes with first-party extensions.
struct ToolClashes {
    kept: Vec<DiscoveredExtension>,
    /// Extensions turned off entirely, by name with the reason.
    turned_off: BTreeMap<String, String>,
    /// Tool names withheld from an extension that keeps running, by extension.
    withheld: BTreeMap<String, BTreeSet<String>>,
}

fn turn_off_tool_clashes(startable: Vec<DiscoveredExtension>) -> ToolClashes {
    let owners = startable
        .iter()
        .filter(|descriptor| first_party_tool_owner(&descriptor.manifest.name))
        .flat_map(|descriptor| {
            descriptor
                .manifest
                .contributes
                .tools
                .iter()
                .map(|tool| (tool.clone(), descriptor.manifest.name.clone()))
        })
        .collect::<BTreeMap<_, _>>();
    let pi_tools = startable
        .iter()
        .filter(|descriptor| descriptor.manifest.name == PI_BRIDGE_EXTENSION_NAME)
        .flat_map(|descriptor| descriptor.manifest.contributes.tools.iter().cloned())
        .collect::<BTreeSet<_>>();
    let mut turned_off = BTreeMap::new();
    let mut withheld = BTreeMap::new();
    // Native delegation owns a different fleet from Pi async runs. Reserve all
    // enabled subagent names, including ones a Pi factory only registers late.
    // Pi packages/coding-agent/src/core/extensions/runner.ts:636-647 keeps the
    // first extension registration; agent-session.ts:3641-3645 lets extensions
    // replace builtins. This product boundary keeps the native fleet reachable.
    let subagent_tools = owners
        .iter()
        .filter(|(_, owner)| owner.as_str() == SUBAGENTS_EXTENSION_NAME)
        .map(|(tool, _)| tool.clone())
        .collect::<BTreeSet<_>>();
    if !subagent_tools.is_empty()
        && startable
            .iter()
            .any(|descriptor| descriptor.manifest.name == PI_BRIDGE_EXTENSION_NAME)
    {
        withheld.insert(PI_BRIDGE_EXTENSION_NAME.to_owned(), subagent_tools);
    }
    let kept = startable
        .into_iter()
        .filter(|descriptor| {
            if descriptor.manifest.name == PI_BRIDGE_EXTENSION_NAME {
                return true;
            }
            if descriptor.manifest.name == SUBAGENTS_EXTENSION_NAME {
                return true;
            }
            if first_party_tool_owner(&descriptor.manifest.name) {
                let clashing = descriptor
                    .manifest
                    .contributes
                    .tools
                    .iter()
                    .filter(|tool| pi_tools.contains(*tool))
                    .cloned()
                    .collect::<BTreeSet<_>>();
                if !clashing.is_empty() {
                    withheld.insert(descriptor.manifest.name.clone(), clashing);
                }
                return true;
            }
            let clashing = descriptor
                .manifest
                .contributes
                .tools
                .iter()
                .filter_map(|tool| owners.get(tool).map(|owner| (tool, owner)))
                .collect::<Vec<_>>();
            if clashing.is_empty() {
                return true;
            }
            turned_off.insert(
                descriptor.manifest.name.clone(),
                format!(
                    "its tool {} clashes with a first-party extension",
                    clashing
                        .iter()
                        .map(|(tool, owner)| format!("`{tool}` (provided by {owner:?})"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            );
            false
        })
        .collect();
    ToolClashes {
        kept,
        turned_off,
        withheld,
    }
}

/// Plain wording for a classified startup failure without host detail.
fn startup_failure_reason(
    failure: octet_agent::extension_runtime::ExtensionRuntimeFailure,
) -> &'static str {
    use octet_agent::extension_runtime::ExtensionRuntimeFailure as Failure;
    match failure {
        Failure::NotEligible => "it is not enabled and trusted",
        Failure::StaleSource => "its source changed while starting",
        Failure::Launch => "its process exited during startup",
        Failure::Protocol => "it failed the startup handshake",
        Failure::StartupTimeout => "it did not finish starting in time",
        Failure::ManagerClosed => "octet was shutting down",
    }
}

/// Runtime configuration projected for every activated process.
///
/// Boot and deferred attach share this projection so a late attach receives
/// exactly the host services the synchronous path would have provided.
struct ExtensionActivationPlan {
    workspace: PathBuf,
    python_runtime: Option<octet_agent::extension_process::PythonRuntimeConfig>,
    resource_paths: bool,
    host_state: ExtensionHostState,
    remote_ui: Option<Arc<tokio::sync::Notify>>,
    bulk_store: Option<octet_agent::BulkStorage>,
    flag_values: BTreeMap<String, BTreeMap<String, serde_json::Value>>,
    /// Whether the model can call `subagent_spawn`; the owners that delegate
    /// through that tool are granted child sessions only while it is true.
    subagent_spawn_available: bool,
    session_lifecycle: Option<ExtensionSessionLifecycleService>,
    event_bus: Option<Arc<ExtensionEventBus>>,
    provider_registry: Option<Arc<octet_agent::ExtensionProviderRegistry>>,
    /// Tool names withheld from a still-running extension, by extension name.
    withheld_tools: BTreeMap<String, BTreeSet<String>>,
}

impl ExtensionActivationPlan {
    fn runtime_for(&self, descriptor: &DiscoveredExtension) -> ExtensionRuntimeConfig {
        let mut runtime = ExtensionRuntimeConfig::new(self.workspace.clone());
        runtime.python_runtime = self.python_runtime.clone();
        runtime.resource_paths = self.resource_paths;
        runtime.provider_pipeline = true;
        // The awaited session-operation hooks carry the whole session snapshot;
        // an oversized one refuses the callback instead of truncating it.
        runtime.max_message_bytes = extension_message_bytes(descriptor);
        runtime.host_state = self.host_state.clone();
        runtime.pi_settings = super::pi_mirror::settings_binding(
            descriptor,
            &self.workspace,
            self.host_state.project_trusted == Some(true),
        );
        runtime.remote_ui = self.remote_ui.clone();
        // Both interactive frontends consume the same bounded asynchronous
        // transcript snapshots. Headless hosts have neither this wake nor the
        // presentation driver.
        runtime.transcript_render = runtime.remote_ui.is_some();
        // Generic request-scoped composition is offered to API 0.4 extensions.
        // Authority is attached later, only to live model-tool contexts, never
        // commands.
        runtime.tool_composition = true;
        runtime.bulk_store = self.bulk_store.clone();
        runtime.flag_values = self
            .flag_values
            .get(&descriptor.manifest.name)
            .cloned()
            .unwrap_or_default();
        runtime.withheld_tools = self
            .withheld_tools
            .get(&descriptor.manifest.name)
            .cloned()
            .unwrap_or_default();
        runtime.agent_sessions =
            agent_sessions_granted(&descriptor.manifest.name, self.subagent_spawn_available);
        runtime.session_lifecycle = if extension_session_lifecycle_eligible(descriptor) {
            self.session_lifecycle.clone()
        } else {
            None
        };
        if extension_session_lifecycle_eligible(descriptor) {
            runtime.event_bus = self.event_bus.clone();
        }
        runtime.provider_registry = self.provider_registry.clone();
        runtime
    }
}

/// One settled activation as the install path consumes it.
fn activation_start(
    activation: octet_agent::extension_runtime::ExtensionRuntimeActivation,
) -> (String, Result<ExtensionProcess, String>) {
    let name = activation.extension;
    let detail = activation.detail;
    match (activation.outcome, activation.process) {
        (ExtensionRuntimeActivationOutcome::Ready, Some(process)) => (name, Ok(process)),
        (outcome, _) => (
            name,
            Err(match outcome {
                ExtensionRuntimeActivationOutcome::Inactive => {
                    "extension is not eligible for activation".to_owned()
                }
                ExtensionRuntimeActivationOutcome::StaleSource => {
                    "extension source changed before activation".to_owned()
                }
                ExtensionRuntimeActivationOutcome::ResourceExhausted(error) => error.to_string(),
                ExtensionRuntimeActivationOutcome::Failed(failure) => {
                    detail.unwrap_or_else(|| startup_failure_reason(failure).to_owned())
                }
                ExtensionRuntimeActivationOutcome::Ready => {
                    "runtime activation returned no process".to_owned()
                }
            }),
        ),
    }
}

fn activation_to_start(
    activation: DeferredActivation,
) -> (String, Result<ExtensionProcess, String>) {
    match activation {
        DeferredActivation::Ready { name, process } => (name, Ok(process)),
        DeferredActivation::Failed { name, detail } => (name, Err(detail)),
    }
}

pub(super) struct DeferredPiPreparation {
    task: JoinHandle<anyhow::Result<(tempfile::TempDir, ExtensionManifest)>>,
    result: Option<anyhow::Result<(tempfile::TempDir, ExtensionManifest)>>,
    plan: ExtensionActivationPlan,
}

impl DeferredPiPreparation {
    async fn cancel(&mut self) {
        if self.result.is_none() {
            self.task.abort();
            let _ = (&mut self.task).await;
        }
    }

    async fn wait(&mut self) {
        if self.result.is_none() {
            self.result = Some(
                (&mut self.task)
                    .await
                    .map_err(anyhow::Error::from)
                    .and_then(|result| result),
            );
        }
    }
}

impl Drop for DeferredPiPreparation {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn spawn_deferred_pi_preparation(
    startable: Vec<DiscoveredExtension>,
    descriptors: &BTreeMap<String, DiscoveredExtension>,
    plan: ExtensionActivationPlan,
    tool_clashes: BTreeMap<String, String>,
    agent_sessions_pending: bool,
    config: &Config,
) -> DeferredExtensionStartup {
    let descriptor = descriptors[PI_BRIDGE_EXTENSION_NAME].clone();
    let config = config.clone();
    let task = tokio::spawn(async move {
        crate::app::bootstrap::startup_phase("extensions.pi_mirror.prepare.begin");
        let result = pi_mirror::prepare_admitted(&descriptor, &config).await;
        crate::app::bootstrap::startup_phase("extensions.pi_mirror.prepare.end");
        result
    });
    let (_, completions) = mpsc::unbounded_channel();
    DeferredExtensionStartup {
        completions,
        queued: Vec::new(),
        pending: startable
            .iter()
            .map(|descriptor| descriptor.manifest.name.clone())
            .collect(),
        pending_prompt_hooks: startable
            .iter()
            .filter(|descriptor| {
                descriptor.manifest.name == PI_BRIDGE_EXTENSION_NAME
                    || descriptor
                        .manifest
                        .contributes
                        .hooks
                        .contains(&ExtensionHook::BeforePrompt)
            })
            .map(|descriptor| descriptor.manifest.name.clone())
            .collect(),
        descriptors: descriptors.clone(),
        tool_clashes,
        agent_sessions_pending,
        pi_preparation: Some(DeferredPiPreparation {
            task,
            result: None,
            plan,
        }),
        tasks: Vec::new(),
    }
}

/// Starts one activation task per admitted extension and hands the caller the
/// state that later installs each settled handshake.
///
/// Independent extensions start concurrently (the same fan-out the synchronous
/// path uses); completion order is what decides attach order, exactly as if the
/// processes had reported to a frontend that was already live.
fn spawn_deferred_startup(
    binding: ExtensionSessionBinding,
    startable: Vec<DiscoveredExtension>,
    descriptors: &BTreeMap<String, DiscoveredExtension>,
    plan: &ExtensionActivationPlan,
    tool_clashes: BTreeMap<String, String>,
    agent_sessions_pending: bool,
) -> DeferredExtensionStartup {
    let (completions_tx, completions) = mpsc::unbounded_channel();
    let descriptors = descriptors.clone();
    let pending = startable
        .iter()
        .map(|descriptor| descriptor.manifest.name.clone())
        .collect::<BTreeSet<_>>();
    let pending_prompt_hooks = startable
        .iter()
        .filter(|descriptor| {
            descriptor
                .manifest
                .contributes
                .hooks
                .contains(&ExtensionHook::BeforePrompt)
        })
        .map(|descriptor| descriptor.manifest.name.clone())
        .collect::<BTreeSet<_>>();
    let mut tasks = Vec::new();
    for descriptor in startable {
        let name = descriptor.manifest.name.clone();
        let runtime = plan.runtime_for(&descriptor);
        let binding = binding.clone();
        let completions = completions_tx.clone();
        let task = tokio::spawn(async move {
            let activation = match binding.activate(&name, runtime).await {
                Ok(lease) => DeferredActivation::Ready {
                    name,
                    process: lease.process().clone(),
                },
                Err(error) => DeferredActivation::Failed {
                    name,
                    detail: clip_lifecycle_reason(&error.to_string(), 4 * 1024),
                },
            };
            let _ = completions.send(activation);
        });
        tasks.push(task);
    }
    drop(completions_tx);
    DeferredExtensionStartup {
        completions,
        queued: Vec::new(),
        pending,
        pending_prompt_hooks,
        descriptors,
        tool_clashes,
        agent_sessions_pending,
        pi_preparation: None,
        tasks,
    }
}

/// Drains every settled activation without waiting for another handshake.
fn drain_deferred_activations(
    deferred: &mut DeferredExtensionStartup,
) -> Vec<(String, Result<ExtensionProcess, String>)> {
    let mut starts = std::mem::take(&mut deferred.queued);
    loop {
        match deferred.completions.try_recv() {
            Ok(activation) => queue_deferred_activation(deferred, activation),
            Err(mpsc::error::TryRecvError::Empty) => break,
            Err(mpsc::error::TryRecvError::Disconnected) => {
                // Every activation task has reported. Anything still pending
                // settled without a result (an aborted task), which the caller
                // reports as a launch failure instead of a silent disappearance.
                for name in std::mem::take(&mut deferred.pending) {
                    starts.push((
                        name,
                        Err("extension activation did not report a result".to_owned()),
                    ));
                }
                deferred.pending_prompt_hooks.clear();
                break;
            }
        }
    }
    // Completions received above are queued by `queue_deferred_activation`;
    // include them in this pump before the caller can observe an empty pending
    // set and discard the deferred state.
    starts.extend(std::mem::take(&mut deferred.queued));
    starts
}

/// Records one settled activation as a start the install path will consume.
fn queue_deferred_activation(
    deferred: &mut DeferredExtensionStartup,
    activation: DeferredActivation,
) {
    let (name, result) = activation_to_start(activation);
    deferred.pending.remove(&name);
    deferred.pending_prompt_hooks.remove(&name);
    deferred.queued.push((name, result));
}

/// Marks a deferred startup complete: every task has reported, every process
/// that will ever attach has attached.
fn finish_deferred_startup(deferred: &mut DeferredExtensionStartup) {
    for task in deferred.tasks.drain(..) {
        task.abort();
    }
    crate::app::bootstrap::startup_phase("extensions.settled");
}

/// Whether one process's session start must run under the frontend's event
/// pump rather than the blocking attach boundary.
fn session_hooks_need_frontend_pump(process: &ExtensionProcess, has_remote_ui: bool) -> bool {
    // Resource startup must run under the frontend's event pump, even without
    // remote UI. It can await durable session work (or a real headless refusal)
    // before discovery is admitted.
    (process.supports_feature(octet_agent::extension_process::EXTENSION_FEATURE_RESOURCE_PATHS)
        && process
            .contributions()
            .hooks
            .contains(&ExtensionHook::ResourcesDiscover))
        || process.supports_feature("mcp_registration_v1")
        || (has_remote_ui && process.supports_feature(EXTENSION_FEATURE_REMOTE_UI))
}

/// One extension's status summary, for boot and for each late attach.
fn extension_summary(
    descriptor: &DiscoveredExtension,
    process: Option<&ExtensionProcess>,
    start_failures: &BTreeMap<String, String>,
    runtime_status: Option<octet_agent::extension_runtime::ExtensionRuntimeStatus>,
) -> ExtensionSummary {
    let contributions = process.map(ExtensionProcess::contributions);
    let health = process.map(ExtensionProcess::health_snapshot).or_else(|| {
        start_failures
            .get(&descriptor.manifest.name)
            .map(|error| ExtensionHealthSnapshot {
                state: ExtensionHealthState::Parked,
                generation: 0,
                pending_requests: 0,
                last_error: Some(error.clone()),
            })
    });
    let negotiated_features: Vec<String> = process
        .map(|process| process.negotiated_features().iter().cloned().collect())
        .unwrap_or_default();
    let running = process.is_some_and(ExtensionProcess::is_running);
    let (telemetry_schema, compatibility) = extension_compatibility(
        &descriptor.manifest.name,
        running,
        &negotiated_features,
        health.as_ref(),
    );
    let manifest_path = descriptor.manifest_path.clone();
    let manifest_digest = sha256_manifest(&manifest_path);
    let bundle_digest = installed_bundle_digest(&manifest_path);
    ExtensionSummary {
        name: descriptor.manifest.name.clone(),
        version: descriptor.manifest.version.clone(),
        manifest_path,
        manifest_digest,
        bundle_digest,
        source: descriptor.source,
        enabled: descriptor.activation.enabled,
        trusted: descriptor.activation.trust == ExtensionTrust::Trusted,
        running,
        api_version: process
            .map(|process| process.api_version().to_owned())
            .unwrap_or_else(|| descriptor.manifest.api_version.clone()),
        negotiated_features,
        telemetry_schema,
        compatibility,
        health,
        runtime: runtime_status,
        tools: contributions
            .map(|value| value.tools.iter().map(|tool| tool.name.clone()).collect())
            .unwrap_or_else(|| descriptor.manifest.contributes.tools.clone()),
        commands: contributions
            .map(|value| {
                value
                    .commands
                    .iter()
                    .map(|command| command.name.clone())
                    .collect()
            })
            .unwrap_or_else(|| descriptor.manifest.contributes.commands.clone()),
        hooks: descriptor.manifest.contributes.hooks.clone(),
        ui: descriptor.manifest.contributes.ui.clone(),
        // Live declarations are overlaid by `summaries()` from the shared
        // registry; discovery alone has no provider state.
        providers: Vec::new(),
    }
}

#[cfg(test)]
mod tool_clash_tests {
    use super::*;

    fn descriptor(name: &str, tools: &[&str]) -> DiscoveredExtension {
        let manifest = octet_agent::ExtensionManifest::parse(&format!(
            "name = {name:?}\nversion = \"0.1.0\"\napi_version = \"0.4\"\n\n[entrypoint]\ncommand = \"node\"\n\n[contributes]\ntools = {tools:?}\n"
        ))
        .unwrap();
        DiscoveredExtension {
            manifest,
            manifest_path: PathBuf::from(format!("/{name}/extension.toml")),
            source: ExtensionSource::Explicit,
            activation: octet_agent::extension_process::ExtensionActivation {
                enabled: true,
                trust: ExtensionTrust::Trusted,
            },
        }
    }

    fn names(extensions: &[DiscoveredExtension]) -> Vec<&str> {
        extensions
            .iter()
            .map(|extension| extension.manifest.name.as_str())
            .collect()
    }

    /// The bridge mirrors many unrelated Pi factories. One factory's tool
    /// sharing a name with a first-party tool must not turn the others off.
    #[test]
    fn pi_tool_precedence_preserves_native_subagent_tools() {
        let clashes = turn_off_tool_clashes(vec![
            descriptor("octet-web-search", &["web_search"]),
            descriptor("octet-subagents", &["subagent_wait"]),
            descriptor(
                PI_BRIDGE_EXTENSION_NAME,
                &["web_search", "subagent_wait", "mirror_only"],
            ),
        ]);
        assert_eq!(
            names(&clashes.kept),
            vec![
                "octet-web-search",
                "octet-subagents",
                PI_BRIDGE_EXTENSION_NAME
            ]
        );
        assert!(clashes.turned_off.is_empty(), "{:?}", clashes.turned_off);
        assert_eq!(
            clashes.withheld,
            BTreeMap::from([
                (
                    PI_BRIDGE_EXTENSION_NAME.to_owned(),
                    BTreeSet::from(["subagent_wait".to_owned()])
                ),
                (
                    "octet-web-search".to_owned(),
                    BTreeSet::from(["web_search".to_owned()])
                ),
            ])
        );
    }

    #[test]
    fn native_subagent_ownership_reserves_late_pi_names_independent_of_order() {
        let native = descriptor("octet-subagents", &["subagent_wait", "subagent_spawn"]);
        let pi = descriptor(PI_BRIDGE_EXTENSION_NAME, &["pi_only"]);
        for descriptors in [vec![native.clone(), pi.clone()], vec![pi, native]] {
            let clashes = turn_off_tool_clashes(descriptors);
            assert_eq!(clashes.kept.len(), 2);
            assert!(clashes.turned_off.is_empty());
            assert_eq!(
                clashes.withheld,
                BTreeMap::from([(
                    PI_BRIDGE_EXTENSION_NAME.to_owned(),
                    BTreeSet::from(["subagent_wait".to_owned(), "subagent_spawn".to_owned()]),
                )])
            );
        }
    }

    #[test]
    fn pi_tools_override_octet_only_first_party_tools_without_disabling_either_process() {
        let clashes = turn_off_tool_clashes(vec![
            descriptor("octet-web-search", &["web_search", "native_only"]),
            descriptor(PI_BRIDGE_EXTENSION_NAME, &["web_search", "fetch_content"]),
        ]);
        assert_eq!(clashes.kept.len(), 2);
        assert!(clashes.turned_off.is_empty());
        assert!(!clashes.withheld.contains_key(PI_BRIDGE_EXTENSION_NAME));
        assert_eq!(
            clashes.withheld.get("octet-web-search"),
            Some(&BTreeSet::from(["web_search".into()]))
        );
    }

    #[test]
    fn an_ordinary_external_extension_is_still_turned_off_whole() {
        let clashes = turn_off_tool_clashes(vec![
            descriptor("octet-web-search", &["web_search"]),
            descriptor("external-search", &["web_search", "external_only"]),
        ]);
        assert_eq!(names(&clashes.kept), vec!["octet-web-search"]);
        assert!(clashes.withheld.is_empty());
        assert!(clashes.turned_off.get("external-search").is_some_and(
            |reason| reason.contains("`web_search` (provided by \"octet-web-search\")")
        ));
    }

    #[test]
    fn a_bridge_without_a_clash_is_untouched() {
        let clashes = turn_off_tool_clashes(vec![
            descriptor("octet-web-search", &["web_search"]),
            descriptor(PI_BRIDGE_EXTENSION_NAME, &["mirror_only"]),
        ]);
        assert_eq!(clashes.kept.len(), 2);
        assert!(clashes.turned_off.is_empty() && clashes.withheld.is_empty());
    }
}

#[cfg(test)]
mod agent_session_grant_tests {
    use super::*;

    fn descriptor(name: &str) -> DiscoveredExtension {
        let manifest = octet_agent::ExtensionManifest::parse(&format!(
            "name = {name:?}\nversion = \"0.1.0\"\napi_version = \"0.4\"\n\n[entrypoint]\ncommand = \"node\"\n"
        ))
        .unwrap();
        DiscoveredExtension {
            manifest,
            manifest_path: PathBuf::from(format!("/{name}/extension.toml")),
            source: ExtensionSource::Explicit,
            activation: octet_agent::extension_process::ExtensionActivation {
                enabled: true,
                trust: ExtensionTrust::Trusted,
            },
        }
    }

    fn plan() -> ExtensionActivationPlan {
        ExtensionActivationPlan {
            workspace: PathBuf::from("/workspace"),
            python_runtime: None,
            resource_paths: false,
            host_state: ExtensionHostState::default(),
            remote_ui: None,
            bulk_store: None,
            flag_values: BTreeMap::new(),
            subagent_spawn_available: true,
            session_lifecycle: None,
            event_bus: None,
            provider_registry: None,
            withheld_tools: BTreeMap::new(),
        }
    }

    fn hook_descriptor(name: &str, hooks: &[&str]) -> DiscoveredExtension {
        let manifest = octet_agent::ExtensionManifest::parse(&format!(
            "name = {name:?}\nversion = \"0.1.0\"\napi_version = \"0.4\"\n\n[entrypoint]\ncommand = \"node\"\n\n[contributes]\nhooks = {hooks:?}\n"
        ))
        .unwrap();
        DiscoveredExtension {
            manifest,
            manifest_path: PathBuf::from(format!("/{name}/extension.toml")),
            source: ExtensionSource::Explicit,
            activation: octet_agent::extension_process::ExtensionActivation {
                enabled: true,
                trust: ExtensionTrust::Trusted,
            },
        }
    }

    /// An awaited session-operation hook carries the whole session snapshot with
    /// every request; on a long session that snapshot exceeds the ordinary 1 MiB
    /// frame and is refused instead of truncated, so only those extensions are
    /// lifted to a frame that fits it.
    #[test]
    fn session_operation_hook_extension_gets_a_larger_frame() {
        let plan = plan();
        let hooked = plan.runtime_for(&hook_descriptor("octet-advisor", &["model_turn_end"]));
        assert_eq!(hooked.max_message_bytes, SESSION_HOOK_MESSAGE_BYTES);
        assert!(hooked.max_message_bytes > 16 * 1024 * 1024);
        let other = plan.runtime_for(&hook_descriptor("ordinary-hook", &["after_tool_call"]));
        assert_eq!(
            other.max_message_bytes,
            octet_agent::extension_process::DEFAULT_EXTENSION_MESSAGE_BYTES
        );
        assert_eq!(other.max_message_bytes, 1024 * 1024);
    }

    /// The shipped advisor manifest parses and receives the child-session
    /// service its reviewer runs on.
    #[test]
    fn shipped_advisor_manifest_parses_and_receives_agent_sessions() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../extensions/octet-advisor/extension.toml");
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        let manifest = octet_agent::ExtensionManifest::parse(&text)
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        assert_eq!(manifest.name, ADVISOR_EXTENSION_NAME);
        assert_eq!(manifest.api_version, "0.4");
        assert_eq!(manifest.contributes.commands, vec!["advisor".to_owned()]);
        assert_eq!(
            manifest.contributes.hooks,
            vec![octet_agent::ExtensionHook::ModelTurnEnd]
        );
        let discovered = DiscoveredExtension {
            manifest,
            manifest_path: path,
            source: ExtensionSource::Explicit,
            activation: octet_agent::extension_process::ExtensionActivation {
                enabled: true,
                trust: ExtensionTrust::Trusted,
            },
        };
        assert!(
            plan().runtime_for(&discovered).agent_sessions,
            "octet-advisor must receive agent_sessions"
        );
    }

    /// Pi `createAgentSession` needs the same native child-session authority the
    /// delegation extension already had, and nothing else receives it by name.
    #[test]
    fn only_first_party_child_session_owners_receive_agent_sessions() {
        let plan = plan();
        for name in [
            SUBAGENTS_EXTENSION_NAME,
            PI_BRIDGE_EXTENSION_NAME,
            ADVISOR_EXTENSION_NAME,
        ] {
            assert!(
                plan.runtime_for(&descriptor(name)).agent_sessions,
                "{name} must receive agent_sessions"
            );
        }
        for name in ["octet-web-search", "external-delegation"] {
            assert!(
                !plan.runtime_for(&descriptor(name)).agent_sessions,
                "{name} must not receive agent_sessions"
            );
        }
    }

    /// An enabled advisor alone must not hand the child-session service to the
    /// owners that delegate through `subagent_spawn`: they are granted it only
    /// while that tool is actually available to the model.
    #[test]
    fn agent_sessions_follow_the_delegation_tool_per_owner() {
        let mut denied = plan();
        denied.subagent_spawn_available = false;
        assert!(
            !denied
                .runtime_for(&descriptor(SUBAGENTS_EXTENSION_NAME))
                .agent_sessions,
            "octet-subagents must not receive agent_sessions without subagent_spawn"
        );
        assert!(
            !denied
                .runtime_for(&descriptor(PI_BRIDGE_EXTENSION_NAME))
                .agent_sessions,
            "octet-pi-compat must not receive agent_sessions without subagent_spawn"
        );
        assert!(
            denied
                .runtime_for(&descriptor(ADVISOR_EXTENSION_NAME))
                .agent_sessions,
            "octet-advisor publishes no model tool and must receive agent_sessions"
        );
        for name in [
            SUBAGENTS_EXTENSION_NAME,
            PI_BRIDGE_EXTENSION_NAME,
            ADVISOR_EXTENSION_NAME,
        ] {
            assert!(
                plan().runtime_for(&descriptor(name)).agent_sessions,
                "{name} must receive agent_sessions while subagent_spawn is available"
            );
        }
    }

    /// Post-setup Python activation applies the same frame limit boot does, so
    /// an extension that failed on its missing Python runtime and was later
    /// activated through `/extensions setup` still gets its session snapshot.
    #[test]
    fn python_activation_applies_the_hook_frame_limit() {
        assert_eq!(
            extension_message_bytes(&hook_descriptor("octet-advisor", &["model_turn_end"])),
            SESSION_HOOK_MESSAGE_BYTES
        );
        assert_eq!(
            extension_message_bytes(&hook_descriptor("ordinary-hook", &["after_tool_call"])),
            octet_agent::extension_process::DEFAULT_EXTENSION_MESSAGE_BYTES
        );
    }
}

#[cfg(all(test, unix))]
#[path = "manifest_diagnostic_tests.rs"]
mod manifest_diagnostic_tests;
