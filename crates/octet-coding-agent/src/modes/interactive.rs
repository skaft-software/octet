#![allow(missing_docs)]

use std::collections::VecDeque;
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use futures_util::{FutureExt, Stream, StreamExt};
use octet_agent::extension_api_v04::MAX_JSON_RPC_ID_BYTES;
#[cfg(windows)]
use octet_agent::extension_process::WindowsProcessLaunch;
#[cfg(unix)]
use octet_agent::extension_process::{wait_for_bash_process, BashProcessLaunch};
use octet_agent::extension_process::{
    ExtensionInputRequest, ExtensionSessionLifecycleError, ExtensionSessionLifecycleOperation,
    ExtensionSessionLifecycleRequest, MAX_EXTENSION_TERMINAL_INPUT_BYTES,
};
use octet_agent::{
    analyze_session_cache_stats, AgentCompactionMode, AgentError, AgentEvent, EffectBroker,
    EffectIntent, EntryId, GoalDecision, GoalStatus, GoalTurnSource, OutputChannel, Run,
    RunControl, Session, ToolEffect, ToolProgress, ToolProgressSink,
};
use octet_ai::{Model, ModelId, ReasoningConfig, ReasoningMode, ToolCallId};
use tokio::time::{Instant, Interval, MissedTickBehavior};

use crate::app::bootstrap::{
    build_app_first_frame_first, effective_compaction_threshold_fraction, estimate_text_tokens,
    open_launch_session, resolve_launch_interactive, terminal_goal_session_id, Bootstrap,
    SessionSelection,
};
#[cfg(test)]
use crate::app::bootstrap::{build_app_with_resource_consumer as build_app, rebuild_app};
use crate::app::{
    apply_reconfig, level_from_reasoning, reasoning_label, requested_thinking_to_reasoning,
    supported_levels_with_subagents, App, Reconfig,
};
use crate::commands::{self, Command};
#[cfg(test)]
use crate::compaction::attempt_compaction;
use crate::compaction::{context_window, estimate_next_request_tokens, CompactionOutcome};
use crate::config::{CompactionMode, Config, ResumeSelector, SandboxPolicy, ThinkingLevel};
use crate::modes::{HostRunOutcome, RUN_STREAM_LOST_MESSAGE};
use crate::presentation::RunId;
use crate::prompts::{render_and_record, RenderedPrompt};
use crate::provider_setup::{
    CompletedSetup, DiscoveryProfile, ExistingProviderSummary, ProviderSetupError,
    ProviderSetupService, ProviderSetupState, SetupAuthentication, SetupAuthority,
    SetupCredentialSummary, SetupDraft, SetupModel,
};
use crate::resources::{compose_instructions, expand_skill_command};
use crate::tui::composer::ComposedInput;
use crate::tui::keymap::{self, InputAction};
use crate::tui::pickers::{
    self, confirmation_picker, extension_confirmation_picker, extension_input_picker,
    extension_picker, message_picker, optional_model_picker, pick_list_with_preview,
    provider_setup_picker, read_only_document, read_only_document_live_styled, session_picker,
    subagent_picker, thinking_picker, SubagentPickerSnapshot,
};
use crate::tui::terminal::TerminalInput as EventStream;
use crate::tui::theme::OctetTheme;
use crate::tui::theme::{
    background_from_terminal_rgb, compiled_file_theme_name, is_reserved_theme_name,
    load_named_theme_for_background, load_theme, load_theme_for_background, selectable_file_themes,
    TerminalBackground, TerminalThemeChoice,
};
use crate::tui::view::{
    InteractiveShell, OrdinarySurfaceMetadata, OverlayInputResult, Panel, PanelAction, PanelResult,
    SubagentPanel,
};

mod extension_menu;
mod external_editor;
mod model_controls;
mod modeless;
mod onboarding;
mod provider_removal;
mod session_tree_menu;
mod settings_menu;

use extension_menu::{
    authority_label, extension_options_menu, install_official_extensions,
    python_runtime_setup_available, set_extension_enabled, set_extension_host_authority,
    setup_python_runtime, ExtensionMenuOutcome,
};

/// Ordered controls sent to the frozen Agent during an active run.
enum ControlIntent {
    /// Retractable live steering whose payload and recall receipt already live
    /// in the shell queue. Sending through `steer_retractable` keeps the
    /// receipt authoritative, so an Option/Alt+Up recall before delivery is a
    /// successful no-op instead of a duplicate append. Nonretractable `/answer`
    /// steering keeps using [`ControlIntent::FinishNow`].
    SteerPrepared(octet_agent::PreparedSteering),
    FinishNow(octet_agent::UserInput),
}

type ControlFuture = Pin<Box<dyn Future<Output = Result<(), AgentError>>>>;
type SubagentStop = Pin<Box<dyn Future<Output = anyhow::Result<String>> + Send>>;

/// The narrow broadcast seam that brackets one frontend-owned host dialog with
/// exactly one `dialog/started`/`dialog/settled` pair, whatever its outcome.
trait DialogLifecycleSink {
    fn open_dialog(&self, dialog: &str);
    fn close_dialog(&self, dialog: &str);
}

impl DialogLifecycleSink for crate::extensions::ExtensionLifecycleSnapshot {
    fn open_dialog(&self, dialog: &str) {
        crate::extensions::ExtensionLifecycleSnapshot::dialog_started(self, dialog);
    }

    fn close_dialog(&self, dialog: &str) {
        crate::extensions::ExtensionLifecycleSnapshot::dialog_settled(self, dialog);
    }
}

/// Present one host-owned dialog under a single dialog boundary.
///
/// The settled boundary is published on every outcome, including refusal,
/// cancellation, picker errors, and shutdown, and it is published exactly once
/// because the boundary is not part of the picker's own control flow.
async fn present_host_dialog<S, F, T>(dialogs: &S, dialog: &'static str, present: F) -> T
where
    S: DialogLifecycleSink + ?Sized,
    F: Future<Output = T>,
{
    dialogs.open_dialog(dialog);
    let outcome = present.await;
    dialogs.close_dialog(dialog);
    outcome
}

struct InteractiveExtensionConfirmations<'a, S> {
    shell: &'a mut InteractiveShell,
    input: &'a mut S,
    /// Process handles captured before the extension runtime took its mutable
    /// borrow, so a presented dialog can still announce its boundary.
    dialogs: &'a crate::extensions::ExtensionLifecycleSnapshot,
    /// Set once the terminal input source ends or fails. From then on the
    /// command loop waits only on the command itself and a real shutdown.
    input_retired: bool,
}

impl<S> crate::extensions::ExtensionConfirmationHandler for InteractiveExtensionConfirmations<'_, S>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    fn command_shell(&mut self) -> Option<&mut InteractiveShell> {
        Some(self.shell)
    }

    fn wait_for_command_event<'a>(
        &'a mut self,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<Option<Event>>> + 'a>> {
        Box::pin(async move {
            if self.input_retired {
                crate::tui::terminal::wait_for_shutdown_signal().await;
                return Ok(None);
            }
            tokio::select! {
                biased;
                _ = crate::tui::terminal::wait_for_shutdown_signal() => Ok(None),
                event = self.input.next() => match event {
                    Some(Ok(event)) => Ok(Some(event)),
                    Some(Err(error)) => {
                        // A read failure retires the source instead of failing the
                        // command the user already started: the command still ends
                        // on its own bounded request, and only a real shutdown may
                        // cancel it. The user keeps seeing the command's progress.
                        self.input_retired = true;
                        self.shell.notice(format!(
                            "terminal input unavailable; waiting for the command to finish: {error}"
                        ));
                        self.shell.render();
                        crate::tui::terminal::wait_for_shutdown_signal().await;
                        Ok(None)
                    }
                    None => {
                        // The source ended: no further input is available, which is
                        // not a cancellation of the command in flight.
                        self.input_retired = true;
                        self.shell.notice(
                            "terminal input ended; waiting for the command to finish",
                        );
                        self.shell.render();
                        crate::tui::terminal::wait_for_shutdown_signal().await;
                        Ok(None)
                    }
                },
            }
        })
    }

    fn command_event(&mut self, event: Event) -> bool {
        match event {
            Event::Key(key) if keymap::is_close_key(&key) => {
                self.shell.request_close();
                true
            }
            Event::Key(key) if is_ctrl_c(&key) => true,
            Event::Resize(columns, rows) => {
                self.shell.set_size(columns, rows);
                self.shell.render();
                false
            }
            event => {
                let _ = handle_cancellable_wait_input(self.shell, event);
                self.shell.render();
                false
            }
        }
    }

    fn wait_for_cancel<'a>(&'a mut self) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + 'a>> {
        Box::pin(async move {
            loop {
                let event = tokio::select! {
                    biased;
                    _ = crate::tui::terminal::wait_for_shutdown_signal() => return Ok(()),
                    event = self.input.next() => event,
                };
                match event {
                    Some(Ok(Event::Key(key))) if keymap::is_close_key(&key) => {
                        self.shell.request_close();
                        return Ok(());
                    }
                    Some(Ok(Event::Key(key)))
                        if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat)
                            && key.code == KeyCode::Char('c')
                            && key.modifiers.contains(KeyModifiers::CONTROL) =>
                    {
                        return Ok(());
                    }
                    Some(Ok(Event::Resize(columns, rows))) => {
                        self.shell.set_size(columns, rows);
                        self.shell.render();
                    }
                    Some(Ok(_)) => {}
                    Some(Err(error)) => return Err(error.into()),
                    None => return Ok(()),
                }
            }
        })
    }

    fn progress(&mut self, extension: &str, progress: &ToolProgress) {
        // Raw command output and status are intentionally not transcript
        // content. The typed decoration is already bounded and terminal-safe,
        // so it is the one semantic progress surface suitable for Pi's live
        // status detail.
        let ToolProgress::Decoration(decoration) = progress else {
            return;
        };
        let detail = decoration
            .detail()
            .map(|detail| format!(" · {detail}"))
            .unwrap_or_default();
        self.shell
            .set_status_detail(format!("{extension}: {}{detail}", decoration.label()));
        self.shell.render();
    }

    fn finish_progress(&mut self, _extension: &str) {
        self.shell.set_status_detail(String::new());
        self.shell.render();
    }

    fn confirm_effect<'a>(
        &'a mut self,
        _extension: &'a str,
        request: &'a octet_agent::tool::ToolConfirmation,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<bool>> + 'a>> {
        let dialogs = self.dialogs;
        Box::pin(present_host_dialog(dialogs, "confirm", async move {
            tokio::select! {
                biased;
                _ = crate::tui::terminal::wait_for_shutdown_signal() => {
                    anyhow::bail!("shutdown requested while awaiting effect confirmation")
                }
                result = confirmation_picker(self.shell, self.input, request) => result,
            }
        }))
    }

    fn confirm<'a>(
        &'a mut self,
        extension: &'a str,
        request: &'a octet_agent::extension_process::ConfirmationRequest,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<bool>> + 'a>> {
        let dialogs = self.dialogs;
        Box::pin(present_host_dialog(dialogs, "confirm", async move {
            tokio::select! {
                biased;
                _ = crate::tui::terminal::wait_for_shutdown_signal() => {
                    anyhow::bail!("shutdown requested while awaiting extension confirmation")
                }
                result = extension_confirmation_picker(
                    self.shell,
                    self.input,
                    extension,
                    request,
                ) => result,
            }
        }))
    }

    fn input<'a>(
        &'a mut self,
        _extension: &'a str,
        request: &'a octet_agent::extension_process::ExtensionInputRequest,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<Option<String>>> + 'a>> {
        let dialogs = self.dialogs;
        Box::pin(present_host_dialog(dialogs, "input", async move {
            tokio::select! {
                biased;
                _ = crate::tui::terminal::wait_for_shutdown_signal() => {
                    anyhow::bail!("shutdown requested while awaiting extension input")
                }
                result = extension_input_picker(self.shell, self.input, request) => result,
            }
        }))
    }
}

/// A command frontend may lend its existing shell/input to the sole idle App
/// owner, but only after the command pump has released its fleet borrow.
trait InteractiveCommandFrontend: crate::extensions::ExtensionConfirmationHandler {
    fn apply_lifecycle<'a>(
        &'a mut self,
        app: &'a mut App,
        request: ExtensionSessionLifecycleRequest,
    ) -> Pin<Box<dyn Future<Output = bool> + 'a>>;
}

impl<S> InteractiveCommandFrontend for InteractiveExtensionConfirmations<'_, S>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    fn apply_lifecycle<'a>(
        &'a mut self,
        app: &'a mut App,
        request: ExtensionSessionLifecycleRequest,
    ) -> Pin<Box<dyn Future<Output = bool> + 'a>> {
        Box::pin(execute_command_session_lifecycle(
            app, self.shell, self.input, request,
        ))
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_interactive_extension_command<H: InteractiveCommandFrontend>(
    app: &mut App,
    frontend: &mut H,
    extension: Option<&str>,
    name: &str,
    arguments: Vec<String>,
    attended: bool,
    approval_budget: usize,
) -> anyhow::Result<Option<String>> {
    app.executable_extensions.refresh_host_state(
        app.agent.session(),
        &app.model,
        &app.reasoning,
        &app.sessions,
    );
    let Some(command) = app.executable_extensions.prepare_owned_command(
        extension,
        name,
        arguments,
        attended,
        approval_budget,
    ) else {
        return Ok(None);
    };
    finish_interactive_extension_command(app, frontend, command)
        .await
        .map(Some)
}

async fn finish_interactive_extension_command<H: InteractiveCommandFrontend>(
    app: &mut App,
    frontend: &mut H,
    mut command: crate::extensions::OwnedExtensionCommand,
) -> anyhow::Result<String> {
    let failure = loop {
        match command
            .advance(
                &mut app.executable_extensions,
                frontend,
                true,
                Some((&mut app.agent, &app.sessions)),
            )
            .await
        {
            Ok(Some(request)) => {
                // This is an idle owner, not a recursive callback into a
                // borrowed Agent. Lifecycle work retains its existing pumps;
                // none of those pumps dispatches further session mutations.
                if command
                    .during_lifecycle(frontend.apply_lifecycle(app, request))
                    .await
                {
                    command.session_replaced();
                }
            }
            Ok(None) => break None,
            Err(error) => break Some(error),
        }
    };
    command
        .finish(&mut app.executable_extensions, frontend, failure)
        .await
}

async fn run_interactive_presentation_action<H: InteractiveCommandFrontend>(
    app: &mut App,
    frontend: &mut H,
    extension: &str,
    action_id: &str,
) -> anyhow::Result<String> {
    let action = app
        .executable_extensions
        .resolve_presentation_action(extension, action_id)?;
    if action.destructive {
        let request = octet_agent::extension_process::ConfirmationRequest {
            parent_request_id: None,
            prompt: format!("Run {}?", action.label),
            detail: Some(format!("Declared by extension {extension:?}")),
            destructive: true,
            default: false,
        };
        if !frontend.confirm(extension, &request).await? {
            anyhow::bail!("extension presentation action was denied");
        }
    }
    run_interactive_extension_command(
        app,
        frontend,
        Some(extension),
        &action.command,
        action.arguments,
        false,
        usize::from(action.destructive),
    )
    .await?
    .ok_or_else(|| {
        anyhow::anyhow!("extension presentation action routed to an unavailable command")
    })
}

async fn execute_command_session_lifecycle<S>(
    app: &mut App,
    shell: &mut InteractiveShell,
    input: &mut S,
    request: ExtensionSessionLifecycleRequest,
) -> bool
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    if matches!(
        request.operation(),
        ExtensionSessionLifecycleOperation::Reload
    ) {
        if request.is_cancelled() {
            return false;
        }
        if refuse_resource_reload(app, shell) {
            request.respond(Err(ExtensionSessionLifecycleError::Failed));
            return false;
        }
        app.executable_extensions
            .revoke_terminal_grant_for_shell(shell, "the extensions are being reloaded");
        app.mark_resource_paths_reload();
        // This receipt schedules reload, as at the ordinary idle boundary. It
        // must precede the old generation's drain: the live command awaits it.
        // during_lifecycle keeps that command polled while the real reload
        // pumps reverse requests, drains the old owner and activates candidates.
        request.respond(Ok(app.goal_session_id.clone()));
        match reload_resource_processes(app, shell, input).await {
            Ok(report) => {
                // One outcome line instead of a notice per process, detail,
                // shortcut and event: only failures are worth the transcript.
                let problems: Vec<String> = report
                    .processes
                    .into_iter()
                    .filter_map(|(_, outcome)| outcome.err())
                    .chain(
                        report
                            .rescans
                            .checked
                            .into_iter()
                            .flat_map(|(_, problems)| problems),
                    )
                    .collect();
                shell.report_reload_outcome(&problems, true);
            }
            Err(error) => shell.error(format!("extension reload failed: {error:#}")),
        }
        for notice in app.synchronize_extension_provider_catalog() {
            shell.notice(notice);
        }
        request_extension_ui(shell, app);
        update_status(shell, app);
        shell.render();
        // Even a same-path reload or failed candidate must not import prompt
        // contributions from the command which requested retirement.
        return true;
    }
    let replaced = execute_extension_session_lifecycle(app, shell, input, request).await;
    if replaced {
        shell.herdr_session_changed(
            herdr_session_id(app),
            Some("resume"),
            herdr_launch_scope(app),
        );
    }
    replaced
}

/// Reconfiguration work requested while the Agent is active. It is applied
/// only after `Run` is dropped at the next idle boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PendingIdleAction {
    Login(Option<String>),
    Setup,
    Logout(Option<String>),
    ChangeModel(ModelId),
    /// Accepted from the original issued extension owner, rechecked at idle.
    ExtensionModelControl {
        owner: octet_agent::extension_process::ExtensionResourceOwner,
        selection: octet_agent::extension_process::ExtensionModelControl,
    },
    ExtensionActiveThinking {
        owner: octet_agent::extension_process::ExtensionResourceOwner,
        level: String,
        reasoning: ReasoningConfig,
    },
    Fast(bool),
    CacheWarming(octet_agent::CacheWarmMode),
    /// Preference is already saved and sent to the active session owner.
    SyncCacheWarming(octet_agent::CacheWarmMode),
    ChangeThinking(ReasoningConfig),
    /// Reserves idle capacity until the active owner's durable boundary is known.
    ActiveThinkingSelection(ReasoningConfig),
    ChangeThinkingLevel(ThinkingLevel),
    /// Save the active-run selection as the startup preference at the idle
    /// boundary. Key handling must never wait on config I/O.
    PersistThinkingPreference(String),
    PickModel,
    PickThinking,
    NewSession,
    ResumeSession(Option<String>),
    Import(PathBuf),
    /// Intent only: prepare and confirm a fresh snapshot under idle ownership.
    Share,
    Tree,
    Fork,
    Clone,
    Compact,
    CompactWithInstructions(String),
    AutoCompact(Option<commands::AutoCompactSetting>),
    ShowContext,
    ReloadResources,
    Skills(commands::SkillsSubcommand),
    // `/goal` deliberately has no queued form: it is applied the instant it is
    // submitted, mid-run or idle. Deferring it to the next idle boundary was
    // the reported defect, so the queue cannot even represent it.
    /// Extension management that owns the application (menu, reload, actions).
    Extensions(commands::ExtensionsSubcommand),
    /// A menu leaf intent revalidated under fresh idle ownership and approval.
    ExtensionMenuEffect(Box<extension_menu::Effect>),
    /// Worker commands that need the idle application owner (wait, reattach,
    /// inspect, and pane planning); live list and stop controls never queue here.
    Subagents(Vec<String>),
    /// `/pi` lifecycle and setup review, applied only with idle application ownership.
    Pi(commands::PiSubcommand),
    /// Display is already changed; only config synchronization/persistence waits.
    SyncTheme(String),
    SyncImages(bool),
    SyncDurations(bool),
    /// The screen and preference already changed. Retain each exact write until
    /// the idle reload owner can acknowledge it; receipt chains never coalesce.
    AcknowledgeTuiPreference(crate::reload::AppliedConfigWrite),
    /// `/scoped-models` mutations that must own the application catalog and the
    /// shell's cycling list. Reports are rendered immediately instead.
    ScopedModels(commands::ScopedModelsCommand),
    /// Durable record of a shell escape that ran during an active run.
    RecordShellEscape(commands::ShellEscapeRecord),
}

/// Push an idle action while preserving ordering barriers. Adjacent model or
/// thinking changes and preference intents collapse to the latest request;
/// sessions, compaction, and checked write receipts never collapse or disappear.
pub fn push_pending_action(queue: &mut VecDeque<PendingIdleAction>, action: PendingIdleAction) {
    let same_kind = matches!(
        (&queue.back(), &action),
        (
            Some(PendingIdleAction::ChangeModel(_)),
            PendingIdleAction::ChangeModel(_)
        ) | (Some(PendingIdleAction::Fast(_)), PendingIdleAction::Fast(_))
            | (
                Some(
                    PendingIdleAction::ChangeThinking(_)
                        | PendingIdleAction::ChangeThinkingLevel(_)
                        | PendingIdleAction::ActiveThinkingSelection(_)
                ),
                PendingIdleAction::ChangeThinking(_)
                    | PendingIdleAction::ChangeThinkingLevel(_)
                    | PendingIdleAction::ActiveThinkingSelection(_)
            )
            | (
                Some(PendingIdleAction::SyncCacheWarming(_)),
                PendingIdleAction::SyncCacheWarming(_)
            )
            | (
                Some(PendingIdleAction::PersistThinkingPreference(_)),
                PendingIdleAction::PersistThinkingPreference(_)
            )
            | (
                Some(PendingIdleAction::SyncTheme(_)),
                PendingIdleAction::SyncTheme(_)
            )
            | (
                Some(PendingIdleAction::SyncImages(_)),
                PendingIdleAction::SyncImages(_)
            )
            | (
                Some(PendingIdleAction::SyncDurations(_)),
                PendingIdleAction::SyncDurations(_)
            )
    );
    if same_kind {
        let _ = queue.pop_back();
    }
    queue.push_back(action);
}

enum Idle {
    Submit(ComposedInput),
    Command(String),
    SessionLifecycle(ExtensionSessionLifecycleRequest),
    /// The live-reload supervisor has stale layers past their debounce deadline.
    /// `run_interactive_once` applies them in the fixed order resources →
    /// extensions → host before the next prompt is drawn.
    ReloadDue,
    GoalContinuation,
    CycleThinking,
    ExternalEditor,
    /// An extension message woke the idle session; its queued follow-up is armed.
    ExtensionWake,
    Quit,
}

#[allow(clippy::too_many_arguments)]
async fn wait_for_prompt<S>(
    shell: &mut InteractiveShell,
    input: &mut S,
    extension_tick: &mut Interval,
    executable_extensions: &mut crate::extensions::ExecutableExtensions,
    goal_deadline: Option<Instant>,
    reload_tick: &mut Interval,
    reload_watcher: &crate::reload::ReloadWatcher,
    reload: &mut crate::reload::ReloadSupervisor,
    mut agent: Option<&mut octet_agent::Agent>,
) -> anyhow::Result<Idle>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    let mut cache_warming_failed = false;
    let mut delegation_telemetry = agent
        .as_deref()
        .and_then(octet_agent::Agent::delegation_telemetry);
    let remote_ui_wake = executable_extensions.remote_ui_wake();
    loop {
        executable_extensions.sync_editor_autocomplete(shell);
        if shell.close_requested() {
            return Ok(Idle::Quit);
        }
        tokio::select! {
            biased;
            _ = crate::tui::terminal::wait_for_shutdown_signal() => {
                return Ok(Idle::Quit);
            }
            maybe = async {
                if let Some(event) = executable_extensions.take_ready_composer_event(shell) {
                    Some(Ok(event))
                } else { input.next().await }
            } => {
                let event = match maybe {
                    Some(Ok(event)) => event,
                    Some(Err(error)) => return Err(error.into()),
                    None => return Ok(Idle::Quit),
                };
                if executable_extensions.route_remote_ui_event(shell, &event, false) {
                    continue;
                }
                // Search owns its query before any extension or clipboard
                // admission; pasted paths/text must not become composer input.
                if shell.intercept_transcript_input(&event) {
                    continue;
                }
                observe_extension_terminal_event(executable_extensions, &event);
                if matches!(&event, Event::Key(key) if keymap::is_close_key(key)) {
                    shell.request_close();
                    return Ok(Idle::Quit);
                }
                // Panels are driven by picker functions that own the event
                // stream. If a panel leaks here (shouldn't happen), Esc closes it.
                if shell.has_panel() {
                    match &event {
                        Event::Mouse(_) => continue,
                        Event::Resize(columns, rows) => {
                            shell.set_size(*columns, *rows);
                            shell.render();
                            continue;
                        }
                        Event::Key(key)
                            if key.kind == KeyEventKind::Press && key.code == KeyCode::Esc =>
                        {
                            shell.close_panel();
                            shell.render();
                            continue;
                        }
                        _ => continue,
                    }
                }
                if shell.has_overlay() {
                    let footer_cancel = shell.footer_report_cancel(&event);
                    match event {
                        Event::Mouse(_) if !footer_cancel => continue,
                        Event::Resize(columns, rows) => {
                            shell.set_size(columns, rows);
                            shell.render();
                            continue;
                        }
                        _ => match shell.overlay_input(&event) {
                            OverlayInputResult::Consumed => {
                                shell.render();
                                continue;
                            }
                            OverlayInputResult::Closed => {
                                shell.clear_error();
                                shell.render();
                                continue;
                            }
                            OverlayInputResult::Legacy => {
                                shell.close_overlay();
                                shell.clear_error();
                                shell.render();
                                continue;
                            }
                        },
                    }
                }
                if executable_extensions.dispatch_shortcut_for_event(&event).is_some() {
                    // Shortcuts report their actual result through background updates.
                    // Routine controls must not create a transcript row on dispatch.
                    continue;
                }
                // The clipboard gesture is resolved before translation: the
                // native read is asynchronous and the translator has no action
                // that can await it. A failed read falls through untouched.
                if paste_clipboard_text(shell, &event).await {
                    continue;
                }
                match shell.translate_input(Some(event), false) {
                    InputAction::SlashMenu(action) => {
                        if shell.slash_menu(action) {
                            return Ok(Idle::Command(shell.drain_editor()));
                        }
                        shell.render();
                    }
                    InputAction::CompleteSlashCommand => {
                        shell.complete_slash_command();
                        shell.render();
                    }
                    InputAction::CompletePath => {
                        if executable_extensions.accept_editor_autocomplete(shell) {
                            shell.render();
                        } else if !executable_extensions
                            .request_editor_autocomplete(shell.extension_editor_snapshot())
                        {
                            shell.complete_path();
                            shell.render();
                        }
                    }
                    InputAction::Edit(action) => {
                        shell.apply_edit(action);
                        shell.render();
                    }
                    InputAction::Resize(columns, rows) => {
                        shell.set_size(columns, rows);
                        shell.render();
                    }
                    InputAction::Scroll(direction) => {
                        shell.scroll(direction);
                        shell.render();
                    }
                    InputAction::ScrollLines(direction) => {
                        shell.scroll_lines(direction);
                        shell.render();
                    }
                    InputAction::JumpToTail => {
                        shell.jump_to_tail();
                        shell.render();
                    }
                    InputAction::SelectAllTranscript => {
                        shell.select_all_transcript();
                        shell.render();
                    }
                    InputAction::CopyTranscriptSelection => {
                        if shell.copy_selected_plain_text().is_some() {
                            shell.notice("copied to clipboard");
                        }
                        shell.render();
                    }
                    InputAction::TranscriptPointer(gesture) => {
                        match gesture {
                            crate::tui::keymap::PointerGesture::Begin { row, col, extend } => {
                                shell.begin_transcript_selection(row, col, extend);
                            }
                            crate::tui::keymap::PointerGesture::Extend { row, col } => {
                                shell.extend_transcript_selection(row, col);
                            }
                            crate::tui::keymap::PointerGesture::End { row, col } => {
                                shell.end_transcript_selection(row, col);
                            }
                        }
                        shell.render();
                    }
                    InputAction::ShowCompactionSummary => {
                        shell.show_compaction_summary();
                        shell.render();
                    }
                    InputAction::ToggleDisclosure => {
                        shell.toggle_disclosure();
                        shell.render();
                    }
                    InputAction::ToggleThinking => {
                        shell.toggle_thinking();
                        shell.render();
                    }
                    InputAction::CycleThinking => return Ok(Idle::CycleThinking),
                    InputAction::ExternalEditor => return Ok(Idle::ExternalEditor),
                    InputAction::EditQueued => {
                        shell.edit_queued_message();
                        shell.render();
                    }
                    InputAction::ClearEditor => {
                        shell.clear_editor();
                        shell.render();
                    }
                    InputAction::Close => {
                        shell.clear_error();
                        shell.render();
                    }
                    InputAction::Submit(_) => return Ok(Idle::Submit(shell.drain_composed())),
                    InputAction::Command(text) => return Ok(Idle::Command(shell.consume_command_text(text))),
                    InputAction::Closed => return Ok(Idle::Quit),
                    InputAction::FocusGained => apply_focus_transition(shell, true),
                    InputAction::FocusLost => apply_focus_transition(shell, false),
                    InputAction::Ignore | InputAction::Abort | InputAction::DispatchQueued
                    | InputAction::Queue(_) | InputAction::Steer(_) => {}
                }
            }
            _ = async {
                match goal_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            } => return Ok(Idle::GoalContinuation),
            _ = crate::extensions::remote_ui::notified(&remote_ui_wake) => {
                if apply_extension_background(shell, executable_extensions) { shell.render(); }
                if executable_extensions.is_modeless() { return Ok(Idle::ExtensionWake); }
            }
            _ = extension_tick.tick() => {
                if executable_extensions.is_modeless() { return Ok(Idle::ExtensionWake); }
                if executable_extensions.startup_pending() {
                    // The outer loop owns `&mut App` and the shell: it installs
                    // settled handshakes, re-projects what they contribute, and
                    // renders the result. This waiter only reports that there is
                    // work to do.
                    return Ok(Idle::ExtensionWake);
                }
                // A modal is an in-progress interactive action, not a safe
                // active-session replacement boundary. Keep the bounded
                // request queued until the frontend returns to its prompt.
                if !shell.has_panel() && !shell.has_overlay() {
                    if let Some(request) = executable_extensions.next_session_lifecycle_request() {
                        if matches!(
                            request.operation(),
                            ExtensionSessionLifecycleOperation::Reload
                        ) {
                            // API 0.3 `session/reload` is a first-class reload
                            // trigger (Pi's `ctx.reload()`), not only a file
                            // change: mark resources and extensions stale and
                            // let the idle boundary apply them in order.
                            reload.request(
                                std::time::Instant::now(),
                                crate::reload::ReloadRequester::ExtensionSessionReload,
                            );
                        }
                        return Ok(Idle::SessionLifecycle(request));
                    }
                }
                if apply_extension_background(shell, executable_extensions) {
                    shell.render();
                }
                if wake_for_extension_messages(shell, agent.as_deref_mut(), executable_extensions).await? {
                    return Ok(Idle::ExtensionWake);
                }
            }
            // Live reload: sample on the poll interval, then hand a due pass
            // back to the caller. `begin` and the reloads themselves stay in
            // the outer loop, which owns `&mut App`.
            _ = reload_tick.tick() => {
                let now = std::time::Instant::now();
                if let Some(observed) =
                    reload_watcher.poll(reload, &crate::reload::SystemMetadata, now)
                {
                    if observed.first_observation {
                        if let Some(notice) = reload_watcher.watches().limit_notice() {
                            shell.notice(notice);
                            shell.render();
                        }
                    }
                    for notice in reload.checked_problems(
                        crate::reload::ReloadComponent::WatchCoverage,
                        observed.cap_notice().into_iter().collect(),
                        false,
                    ) {
                        shell.notice(notice);
                        shell.render();
                    }
                    if observed.anything_changed() && !observed.due {
                        // Queued evidence always carries a debounce deadline;
                        // without one it would wait forever, so say so loudly
                        // rather than silently never applying it.
                        debug_assert!(
                            reload.deadline().is_some(),
                            "queued live-reload evidence must carry a debounce deadline"
                        );
                    }
                }
                if reload.is_due(now) {
                    return Ok(Idle::ReloadDue);
                }
            }
            snapshot = async {
                let receiver = delegation_telemetry.as_mut().expect("delegation observer");
                receiver.changed().await.ok()?;
                receiver.borrow_and_update().clone()
            }, if delegation_telemetry.is_some() => {
                match snapshot {
                    Some(snapshot) => {
                        if shell.set_subagent_telemetry(Some(&snapshot), true) {
                            shell.render();
                        }
                    }
                    None => delegation_telemetry = None,
                }
            }
            warm = async {
                match agent.as_deref_mut() {
                    Some(agent) => agent.drive_cache_warming().await,
                    None => std::future::pending().await,
                }
            }, if !cache_warming_failed => {
                match warm {
                    Ok(event) => shell.on_cache_warming_event(&event),
                    Err(_) => {
                        // Background maintenance cannot end the prompt loop,
                        // and a persistence failure must not spin or retry.
                        cache_warming_failed = true;
                        shell.notice("Cache warming stopped; usage may be uncertain. See /cache-warming.");
                    }
                }
                if let Some(agent) = agent.as_deref() {
                    shell.set_session_accounting(agent.session());
                }
                shell.render();
            }
        }
    }
}

/// Durable goal state a live run can still reach.
///
/// `Run` owns `&mut Agent` for the whole turn, so the frontend cannot lend it
/// `&App` and cannot call the idle goal dispatcher. These are exactly the
/// application fields the goal command touches: the shared durable store, the
/// session key that store is addressed by, and the driver, whose state is
/// already `Arc`-shared with `app.goal_driver`, so a command applied mid-run is
/// the same command the idle boundary would have applied.
#[derive(Clone)]
pub(crate) struct GoalAccess {
    store: Arc<octet_agent::DurableGoalStore>,
    driver: octet_agent::GoalDriver,
    session_id: String,
}

/// A live run that cannot address the durable goal at all.
///
/// `/goal` under an active run fails closed with this reason: it is rendered to
/// the user, never queued to the next idle boundary, and never a silent no-op.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum ActiveGoalError {
    /// The session carries no durable goal identity, so neither a read nor a
    /// mutation can be addressed. Bootstrap requires one, so this means the run
    /// cannot reconstruct the key it would have to mutate.
    #[error("the session has no durable goal identity, so the goal store cannot be addressed")]
    UnaddressableSession,
}

impl GoalAccess {
    /// Address the durable goal of an application whose `Agent` is not borrowed.
    fn from_app(app: &App) -> Result<Self, ActiveGoalError> {
        Self::from_parts(
            app.goal_store.clone(),
            app.goal_driver.clone(),
            app.goal_session_id.clone(),
        )
    }

    fn from_parts(
        store: Arc<octet_agent::DurableGoalStore>,
        driver: octet_agent::GoalDriver,
        session_id: String,
    ) -> Result<Self, ActiveGoalError> {
        if session_id.is_empty() {
            return Err(ActiveGoalError::UnaddressableSession);
        }
        Ok(Self {
            store,
            driver,
            session_id,
        })
    }

    fn status_text(&self) -> anyhow::Result<String> {
        let goal = self.store.get(&self.session_id)?;
        let Some(goal) = goal else {
            return Ok("No goal is configured for this session.".to_owned());
        };
        let remaining = goal
            .turn_budget
            .map(|budget| {
                format!(
                    " · {} turn{} remaining",
                    budget.saturating_sub(goal.turns_used),
                    if budget.saturating_sub(goal.turns_used) == 1 {
                        ""
                    } else {
                        "s"
                    }
                )
            })
            .unwrap_or_default();
        Ok(format!(
            "{} goal: {}{}",
            goal_status_label(goal.status),
            goal.objective,
            remaining
        ))
    }

    fn arm_deadline(&self) -> anyhow::Result<Option<Instant>> {
        match self.driver.turn_settled(GoalTurnSource::User, "", false)? {
            GoalDecision::Wait { delay, .. } => Ok(Some(Instant::now() + delay)),
            _ => Ok(None),
        }
    }

    fn recovered_deadline(&self) -> anyhow::Result<Option<Instant>> {
        if self
            .store
            .get(&self.session_id)?
            .is_some_and(|goal| goal.status == GoalStatus::Active)
        {
            self.arm_deadline()
        } else {
            Ok(None)
        }
    }
}

fn goal_status_label(status: GoalStatus) -> &'static str {
    match status {
        GoalStatus::Active => "Active",
        GoalStatus::Paused => "Paused",
        GoalStatus::Complete => "Complete",
        GoalStatus::Blocked => "Blocked",
        GoalStatus::BudgetLimited => "Budget limited",
        _ => "Unknown",
    }
}

fn recovered_goal_deadline(app: &App) -> anyhow::Result<Option<Instant>> {
    GoalAccess::from_app(app)?.recovered_deadline()
}

/// The idle dispatcher's `/goal` arm: address the durable goal of the current
/// application and apply the command now. Idle and mid-run `/goal` both call
/// [`apply_goal_command`], so their durable effect and driver state cannot
/// diverge.
fn apply_idle_goal_command(
    app: &App,
    shell: &mut InteractiveShell,
    command: commands::GoalCommand,
    goal_deadline: &mut Option<Instant>,
) -> anyhow::Result<()> {
    apply_goal_command(&GoalAccess::from_app(app)?, shell, command, goal_deadline)
}

/// Apply `/goal` now, against durable state, wherever the command was typed.
///
/// The same producer serves the idle dispatcher and a live run: `/goal` is
/// never queued to the next idle boundary, so a mid-run objective, pause,
/// resume, or clear mutates the store at that instant and leaves the driver
/// armed exactly as an idle command would.
fn apply_goal_command(
    access: &GoalAccess,
    shell: &mut InteractiveShell,
    command: commands::GoalCommand,
    goal_deadline: &mut Option<Instant>,
) -> anyhow::Result<()> {
    use octet_agent::GoalAction as DurableGoalAction;

    match command {
        commands::GoalCommand::Help => shell.show_report_facts(
            "Goal help",
            "Browse commands for the current session goal",
            "Goal commands\n\n/goal <objective>\n/goal status\n/goal pause\n/goal resume\n/goal clear"
                .to_owned(),
        ),
        commands::GoalCommand::Status => match access.status_text() {
            Ok(status) => shell.show_report_facts(
                "Goal status",
                "Review the current session goal",
                status,
            ),
            Err(error) => shell.error(format!("unable to read goal: {error}")),
        },
        commands::GoalCommand::Set(objective) => {
            match access.store.set(&access.session_id, &objective, None) {
                Ok(goal) => {
                    access.driver.user_spoke();
                    *goal_deadline = access.arm_deadline()?;
                    shell.notice(format!(
                        "goal set · {} goal: {}",
                        goal_status_label(goal.status), goal.objective
                    ));
                }
                Err(error) => shell.error(format!("unable to set goal: {error}")),
            }
        }
        commands::GoalCommand::Pause => {
            match access
                .store
                .apply(&access.session_id, DurableGoalAction::Pause)
            {
                Ok(Some(goal)) => {
                    *goal_deadline = None;
                    access.driver.user_spoke();
                    shell.notice(format!("goal paused · {}", goal.objective));
                }
                Ok(None) => shell.error("no goal is configured for this session".to_owned()),
                Err(error) => shell.error(format!("unable to pause goal: {error}")),
            }
        }
        commands::GoalCommand::Resume => {
            match access
                .store
                .apply(&access.session_id, DurableGoalAction::Resume)
            {
                Ok(Some(goal)) => {
                    access.driver.user_spoke();
                    *goal_deadline = access.arm_deadline()?;
                    shell.notice(format!("goal resumed · {}", goal.objective));
                }
                Ok(None) => shell.error("no goal is configured for this session".to_owned()),
                Err(error) => shell.error(format!("unable to resume goal: {error}")),
            }
        }
        commands::GoalCommand::Clear => {
            match access
                .store
                .apply(&access.session_id, DurableGoalAction::Clear)
            {
                Ok(None) => {
                    *goal_deadline = None;
                    access.driver.user_spoke();
                    shell.notice("goal cleared");
                }
                Ok(Some(_)) => unreachable!("clearing a goal returns no state"),
                Err(error) => shell.error(format!("unable to clear goal: {error}")),
            }
        }
    }
    Ok(())
}
fn settle_goal(
    app: &App,
    shell: &mut InteractiveShell,
    source: GoalTurnSource,
    response: &str,
    made_tool_call: bool,
    completed: bool,
) -> Option<GoalDecision> {
    if !completed {
        let _ = app.goal_driver.session_error();
        return None;
    }
    match app
        .goal_driver
        .turn_settled(source, response, made_tool_call)
    {
        Ok(decision) => Some(decision),
        Err(error) => {
            let _ = app.goal_driver.session_error();
            shell.error(format!("unable to update goal state: {error}"));
            None
        }
    }
}

fn answer_now_prompt(instruction: Option<String>) -> String {
    const DIRECTIVE: &str = "Answer now using only the evidence already gathered. Do not call tools. State any remaining uncertainty.";
    instruction
        .map(|instruction| format!("{}\n\n{DIRECTIVE}", instruction.trim()))
        .unwrap_or_else(|| DIRECTIVE.to_owned())
}

fn answer_now_input(instruction: Option<String>) -> ComposedInput {
    let display = instruction
        .as_deref()
        .map(str::trim)
        .filter(|instruction| !instruction.is_empty())
        .map(|instruction| format!("/answer {instruction}"))
        .unwrap_or_else(|| "/answer".to_owned());
    ComposedInput::for_answer(display, answer_now_prompt(instruction))
}

fn queue_command(command: Command, queue: &mut VecDeque<PendingIdleAction>) -> anyhow::Result<()> {
    let action = match command {
        Command::Login(provider) => PendingIdleAction::Login(provider),
        Command::Setup => PendingIdleAction::Setup,
        Command::Logout(provider) => PendingIdleAction::Logout(provider),
        Command::Model(Some(id)) => PendingIdleAction::ChangeModel(ModelId(id)),
        Command::Model(None) => PendingIdleAction::PickModel,
        Command::Thinking(Some(level)) => match ThinkingLevel::parse(&level)? {
            ThinkingLevel::Off => PendingIdleAction::ChangeThinking(ReasoningConfig::Off),
            level => PendingIdleAction::ChangeThinkingLevel(level),
        },
        Command::Thinking(None) => PendingIdleAction::PickThinking,
        Command::CacheWarming(Some(mode)) => PendingIdleAction::CacheWarming(mode),
        Command::New => PendingIdleAction::NewSession,
        Command::Resume(id) => PendingIdleAction::ResumeSession(id),
        Command::Import(path) => PendingIdleAction::Import(path),
        Command::Share => PendingIdleAction::Share,
        Command::Tree => PendingIdleAction::Tree,
        Command::Fork => PendingIdleAction::Fork,
        Command::Clone => PendingIdleAction::Clone,
        Command::Compact => PendingIdleAction::Compact,
        Command::CompactWithInstructions(instructions) => {
            PendingIdleAction::CompactWithInstructions(instructions)
        }
        Command::AutoCompact(setting) => PendingIdleAction::AutoCompact(setting),
        Command::Context => PendingIdleAction::ShowContext,
        Command::Reload => PendingIdleAction::ReloadResources,
        Command::Skills(sub) => PendingIdleAction::Skills(sub),
        Command::Pi(sub) => PendingIdleAction::Pi(sub),
        // `/goal` is applied the instant it is submitted, mid-run or idle. It
        // has no queued form: queueing it is exactly the reported defect, so an
        // attempt to queue one fails closed instead of deferring the command.
        Command::Goal(_) => {
            anyhow::bail!("`/goal` is applied immediately and is never queued as an idle action")
        }
        other => anyhow::bail!("{other:?} cannot be queued as an idle action"),
    };
    push_pending_action(queue, action);
    Ok(())
}

/// Drive only cancellation-safe, locally owned futures here (never a detached
/// lifecycle worker). Dropping the future stops local work, not remote billing
/// or effects that completed before cancellation. Animation remains owned by
/// the renderer thread; input does not need a periodic redraw loop.
async fn await_with_ctrl_c<F, S>(
    future: F,
    shell: &mut InteractiveShell,
    input: &mut S,
) -> Option<F::Output>
where
    F: std::future::Future,
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    await_with_ctrl_c_and_extensions(future, shell, input, None).await
}

/// Keep the existing frontend reverse-request consumer live while the Agent is
/// borrowed by an awaited compaction hook. Never dispatch lifecycle mutations
/// from this pump; they remain queued for the outer idle owner.
async fn await_with_ctrl_c_and_extensions<F, S>(
    future: F,
    shell: &mut InteractiveShell,
    input: &mut S,
    mut extensions: Option<&mut crate::extensions::ExecutableExtensions>,
) -> Option<F::Output>
where
    F: std::future::Future,
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    let mut future = Box::pin(future);
    let mut input_open = true;
    let remote_ui_wake = extensions
        .as_deref()
        .and_then(|extensions| extensions.remote_ui_wake());
    let mut frontend_tick = tokio::time::interval(Duration::from_millis(50));
    frontend_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        if let Some(extensions) = extensions.as_deref_mut() {
            if apply_extension_background(shell, extensions) {
                shell.render();
            }
        }
        tokio::select! {
            biased;
            _ = crate::tui::terminal::wait_for_shutdown_signal() => {
                shell.request_close();
                return None;
            }
            event = input.next(), if input_open => match event {
                Some(Ok(event)) => {
                    if extensions.as_deref_mut().is_some_and(|extensions| {
                        extensions.route_remote_ui_event(shell, &event, false)
                    }) {
                        continue;
                    }
                    if shell.intercept_transcript_input(&event) {
                        continue;
                    }
                    // A clipboard paste is still admitted while a cancellable
                    // operation runs; a failed read keeps the event unchanged.
                    if paste_clipboard_text(shell, &event).await {
                        continue;
                    }
                    if handle_cancellable_wait_input(shell, event) {
                        return None;
                    }
                }
                Some(Err(error)) => {
                    shell.error(format!("terminal input failed: {error}"));
                    shell.request_close();
                    return None;
                }
                None => input_open = false,
            },
            output = &mut future => return Some(output),
            _ = crate::extensions::remote_ui::notified(&remote_ui_wake), if extensions.is_some() => {},
            _ = frontend_tick.tick(), if extensions.is_some() => {},
        }
    }
}

fn handle_cancellable_wait_input(shell: &mut InteractiveShell, event: Event) -> bool {
    if matches!(&event, Event::Key(key) if keymap::is_close_key(key)) {
        shell.cancel_wait_submissions("interrupted");
        shell.request_close();
        return true;
    }
    if let Event::Resize(columns, rows) = event {
        shell.set_size(columns, rows);
        shell.render();
        return false;
    }
    if shell.has_overlay() {
        // Pointer motion is not a dismissal, as in the idle and active loops.
        if matches!(event, Event::Mouse(_)) {
            return false;
        }
        match shell.overlay_input(&event) {
            OverlayInputResult::Consumed => {}
            OverlayInputResult::Closed => shell.clear_error(),
            OverlayInputResult::Legacy => shell.close_overlay(),
        }
        shell.render();
        return false;
    }
    match shell.translate_input(Some(event), true) {
        InputAction::Abort | InputAction::DispatchQueued => {
            shell.cancel_wait_submissions("interrupted");
            shell.render();
            return true;
        }
        InputAction::Closed => {
            shell.cancel_wait_submissions("interrupted");
            shell.request_close();
            return true;
        }
        InputAction::ClearEditor => shell.clear_editor(),
        InputAction::ExternalEditor => {
            shell.notice("Wait until the current operation finishes to open the external editor.")
        }
        InputAction::Edit(action) => shell.apply_edit(action),
        InputAction::ToggleDisclosure => shell.toggle_disclosure(),
        InputAction::ToggleThinking => {
            shell.toggle_thinking();
        }
        InputAction::ShowCompactionSummary => shell.show_compaction_summary(),
        InputAction::Scroll(direction) => shell.scroll(direction),
        InputAction::ScrollLines(direction) => shell.scroll_lines(direction),
        InputAction::JumpToTail => shell.jump_to_tail(),
        InputAction::SlashMenu(action) => {
            if shell.slash_menu(action) {
                // The native popup owns Enter before a Pi editor sees it. Its
                // accepted command needs the same wait latch as Command below;
                // otherwise the first /reload during session_start disappears.
                // Pi 9c9ce854 packages/coding-agent/src/modes/interactive/
                // interactive-mode.ts:3376-3379 routes /reload before model input.
                let text = shell.pending().to_owned();
                if !shell.queue_wait_command(text) && !shell.thinking_submission_pending() {
                    shell.notice("busy · draft kept");
                }
            }
        }
        InputAction::CompleteSlashCommand => shell.complete_slash_command(),
        InputAction::CompletePath => shell.complete_path(),
        InputAction::CycleThinking => shell.cycle_thinking_during_wait(),
        InputAction::Queue(_) | InputAction::Steer(_) | InputAction::Submit(_) => {
            // An ordinary prompt is latched once and sent when the wait ends,
            // so Enter never has to be repeated. Shell escapes are never
            // admitted as delayed model input; a repeat Enter stays silent.
            if !shell.queue_thinking_submission() && !shell.thinking_submission_pending() {
                shell.notice("busy · draft kept");
            }
        }
        // A typed command is latched once and run by the idle command path
        // when the wait ends (same session/route), never as model input.
        InputAction::Command(text) => {
            if !shell.queue_wait_command(text) && !shell.thinking_submission_pending() {
                shell.notice("busy · draft kept");
            }
        }
        InputAction::Close => shell.clear_error(),
        _ => return false,
    }
    shell.render();
    false
}

/// The shell's side of a prompt hook wait: it keeps answering the extensions'
/// remote UI (a Pi custom editor's calls are synchronous) and takes the same
/// cancel keys as any other cancellable wait.
struct ShellPromptFrontend<'a, S> {
    shell: &'a mut InteractiveShell,
    input: &'a mut S,
    input_open: bool,
    /// The status row's own text while a wait is shown in its place.
    replaced_status: Option<String>,
}

impl<'a, S> ShellPromptFrontend<'a, S> {
    fn new(shell: &'a mut InteractiveShell, input: &'a mut S) -> Self {
        Self {
            shell,
            input,
            input_open: true,
            replaced_status: None,
        }
    }
}

impl<S> crate::extensions::PromptFrontend for ShellPromptFrontend<'_, S>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    fn serve(&mut self, extensions: &mut crate::extensions::ExecutableExtensions) -> bool {
        if crate::tui::terminal::received_shutdown_signal().is_some() {
            self.shell.request_close();
            return false;
        }
        if apply_extension_background(self.shell, extensions) {
            self.shell.render();
        }
        while self.input_open {
            let Some(next) = self.input.next().now_or_never() else {
                break;
            };
            match next {
                Some(Ok(event)) => {
                    if extensions.route_remote_ui_event(self.shell, &event, false)
                        || self.shell.intercept_transcript_input(&event)
                    {
                        continue;
                    }
                    if handle_cancellable_wait_input(self.shell, event) {
                        return false;
                    }
                }
                Some(Err(error)) => {
                    self.shell.error(format!("terminal input failed: {error}"));
                    self.shell.request_close();
                    return false;
                }
                None => self.input_open = false,
            }
        }
        true
    }

    fn waiting_for(&mut self, extension: Option<&str>) {
        match extension {
            Some(name) => {
                let status = format!("waiting for {name} · Esc cancels");
                self.replaced_status = self.shell.set_extension_loading_status(Some(status));
            }
            None => {
                let status = self.replaced_status.take();
                self.shell.set_extension_loading_status(status);
            }
        }
        self.shell.render();
    }
}

/// A prompt wait's result, with a frontend cancellation as `None`.
fn prompt_wait_result<T>(result: anyhow::Result<T>) -> Option<anyhow::Result<T>> {
    match result {
        Err(error) if error.is::<crate::extensions::PromptWaitCancelled>() => None,
        result => Some(result),
    }
}

async fn after_response_with_frontend<S>(
    extensions: &mut crate::extensions::ExecutableExtensions,
    shell: &mut InteractiveShell,
    input: &mut S,
    response: &str,
) -> Option<Vec<String>>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    let work = extensions.begin_after_response(response);
    let output = await_with_ctrl_c_and_extensions(work, shell, input, Some(extensions)).await?;
    let messages = extensions.finish_after_response(output);
    if apply_extension_background(shell, extensions) {
        shell.render();
    }
    Some(messages)
}

/// Manual and queued compaction share the same input owner and settlement path.
async fn compact_interactively<S>(
    app: &mut App,
    shell: &mut InteractiveShell,
    input: &mut S,
    force: bool,
    instructions: Option<&str>,
) where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    if let Some(message) = cost_limit_message(app) {
        shell.error(message);
        return;
    }
    shell.set_run_label("compacting…");
    shell.render();
    app.executable_extensions.notify_compaction_started_all();
    let original_keep = app.config.compaction.keep_recent_tokens;
    if force {
        app.config.compaction.keep_recent_tokens = 1;
    }
    let result = if app.config.compaction.mode == CompactionMode::NativeResponses {
        // Native Responses retains its separate non-token manual API.
        await_with_ctrl_c_and_extensions(
            crate::compaction::attempt_compaction_for_agent(
                &mut app.agent,
                &app.config.compaction,
                instructions,
                octet_agent::CancellationToken::default(),
            ),
            shell,
            input,
            Some(&mut app.executable_extensions),
        )
        .await
    } else {
        let cancellation = octet_agent::CancellationToken::default();
        let mut compaction = Box::pin(crate::compaction::attempt_compaction_for_agent(
            &mut app.agent,
            &app.config.compaction,
            instructions,
            cancellation.clone(),
        ));
        match await_with_ctrl_c_and_extensions(
            compaction.as_mut(),
            shell,
            input,
            Some(&mut app.executable_extensions),
        )
        .await
        {
            Some(result) => Some(result),
            None => {
                // Do not drop the owner mid-hook/provider request: drive its
                // cancellation through accounting and policy restoration. A
                // post-commit failure must still report the retained checkpoint.
                cancellation.cancel();
                match compaction.await {
                    Err(error)
                        if matches!(
                            error.downcast_ref::<AgentError>(),
                            Some(AgentError::Cancelled)
                        ) =>
                    {
                        None
                    }
                    result => Some(result),
                }
            }
        }
    };
    app.config.compaction.keep_recent_tokens = original_keep;
    // Clear the transient activity on every result before publishing the one
    // settled frame, including errors and cancellation of a held-open response.
    shell.set_run_label("idle");
    match result {
        Some(Ok(outcome)) => {
            app.executable_extensions.notify_compaction_settled_all();
            report_compaction(shell, &outcome, app.agent.session());
        }
        Some(Err(error)) => {
            app.executable_extensions
                .notify_compaction_failed_all(&error.to_string());
            shell.error(format!("compaction failed: {error}"));
        }
        None => {
            // A cancelled boundary still settles; nothing failed.
            app.executable_extensions.notify_compaction_settled_all();
            shell.notice("compaction cancelled · completed work is retained");
        }
    }
    if let Some(message) = cost_limit_message(app) {
        shell.error(message);
    }
    update_status(shell, app);
    shell.render();
}

const LIFECYCLE_SHUTDOWN_GRACE: Duration = Duration::from_millis(1400);
const RAW_CTRL_C_SIGNAL: i32 = 2;

fn is_ctrl_c(key: &crossterm::event::KeyEvent) -> bool {
    matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat)
        && key.code == KeyCode::Char('c')
        && key.modifiers.contains(KeyModifiers::CONTROL)
}

/// Declared clipboard paste gesture. `app.clipboard.pasteImage` defaults to
/// ctrl+v, or alt+v on Windows (`tui/keymap/keybindings.rs`). The gesture is
/// resolved here rather than in the keymap because the native read is
/// asynchronous: the translator has no action that can await it. The event is
/// otherwise unbound, so this consumes nothing the translator would deliver.
///
/// Required keymap change (recorded, not made — another worker owns
/// `keymap.rs`): add `InputAction::PasteImage`, return it from
/// `translate_input` for this same key, and reserve the key in
/// `is_reserved_extension_shortcut`; then this predicate can be deleted.
fn is_clipboard_paste_key(key: &crossterm::event::KeyEvent) -> bool {
    if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
        return false;
    }
    let expected = if cfg!(target_os = "windows") {
        KeyModifiers::ALT
    } else {
        KeyModifiers::CONTROL
    };
    key.code == KeyCode::Char('v') && key.modifiers == expected
}

/// Insert native clipboard text into the composer through the bracketed-paste
/// path, so consent, path attachment, and large-paste classification stay
/// identical to a terminal-originated paste. Returns `true` only when the
/// gesture was consumed: an unavailable, empty, or oversized clipboard falls
/// through to the existing behaviour (terminal bracketed paste plus the
/// retained copy buffer) instead of reporting a paste that did not happen.
async fn paste_clipboard_text(shell: &mut InteractiveShell, event: &Event) -> bool {
    if !matches!(event, Event::Key(key) if is_clipboard_paste_key(key)) {
        return false;
    }
    let Some(text) = clipboard_read::read_text().await else {
        return false;
    };
    if !shell.paste_composer_slot(text.clone()) {
        shell.apply_edit(crate::tui::keymap::EditAction::Paste(text));
    }
    shell.render();
    true
}

/// Settle only into the exact editor revision that admitted the native read.
/// Any intervening text/cursor edit (including extension replacement) invalidates
/// both its text and fallback gesture. The normal composer must still own focus;
/// search/panels/tool input must never receive its result. Snapshot text is cloned
/// only at admission, completion, and fallback replay—not on each loop poll.
fn settle_active_clipboard_read(
    shell: &mut InteractiveShell,
    revision: u64,
    text: Option<String>,
    gesture: Option<Event>,
) -> Option<Event> {
    let editor = shell.extension_editor_snapshot();
    if !editor.focused || editor.revision != revision {
        return None;
    }
    if let Some(text) = text {
        if !shell.paste_composer_slot(text.clone()) {
            shell.apply_edit(crate::tui::keymap::EditAction::Paste(text));
        }
        shell.render();
        None
    } else {
        gesture
    }
}

mod clipboard_read;
mod resource_paths;
use resource_paths::{refresh_resource_paths, reload_resource_processes};

/// Forward only normalized, bounded observations. Extensions never receive the
/// terminal event itself and cannot influence the host keymap or resize path.
fn observe_extension_terminal_event(
    executable_extensions: &mut crate::extensions::ExecutableExtensions,
    event: &Event,
) {
    if executable_extensions.terminal_grant_is_active() {
        // A ceded holder owns raw input. A second observer must never see the
        // same keystroke, and the host must not answer a resize the child owns.
        return;
    }
    match event {
        Event::Resize(columns, rows) => {
            executable_extensions.observe_terminal_resize(*columns, *rows);
        }
        Event::Key(key) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
            // Debug formatting escapes control characters in `KeyCode::Char`,
            // so this never turns a terminal escape sequence into extension data.
            executable_extensions
                .observe_terminal_input(format!("key:{:?}:{:?}", key.modifiers, key.code));
        }
        Event::Paste(text) => {
            let mut normalized = String::from("paste:");
            for character in text.chars() {
                let encoded = match character {
                    '\n' => "\\n".to_owned(),
                    '\r' => "\\r".to_owned(),
                    '\t' => "\\t".to_owned(),
                    character if character.is_control() => "�".to_owned(),
                    character => character.to_string(),
                };
                if normalized.len().saturating_add(encoded.len())
                    > MAX_EXTENSION_TERMINAL_INPUT_BYTES
                {
                    break;
                }
                normalized.push_str(&encoded);
            }
            executable_extensions.observe_terminal_input(normalized);
        }
        _ => {}
    }
}

/// Keep raw-terminal input, resize handling, rendering, and termination
/// signals live while a bounded lifecycle operation runs elsewhere. Ordinary
/// typing/paste stays in the draft, including input retained by the startup
/// appearance probe. Ctrl-C becomes the same coordinated SIGINT shutdown used
/// by the signal thread; Ctrl-D records a close request and lets the owned
/// operation settle before its caller exits.
///
/// An empty `label` is the silent startup form: nothing is rendered for the
/// phase, while cancellation and shutdown diagnostics still name the operation
/// as `startup` (see [`run_blocking_startup_lifecycle`]).
async fn await_lifecycle<F, T, S>(
    shell: &mut InteractiveShell,
    input: &mut S,
    label: &str,
    operation: F,
) -> anyhow::Result<T>
where
    F: Future<Output = anyhow::Result<T>>,
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    let mut operation = Box::pin(operation);
    let mut input_open = true;
    // Display text is empty for silent startup phases; diagnostics still need a
    // name so a cancelled or signalled wait remains attributable.
    let operation_name = if label.is_empty() { "startup" } else { label };
    shell.set_run_label(label);
    shell.render();

    loop {
        tokio::select! {
            biased;
            signal = crate::tui::terminal::wait_for_shutdown_signal() => {
                shell.set_run_label("shutting down…");
                shell.render();
                let _ = tokio::time::timeout(LIFECYCLE_SHUTDOWN_GRACE, &mut operation).await;
                anyhow::bail!("shutdown signal {signal} received during {operation_name}");
            }
            result = &mut operation => {
                shell.set_run_label("idle");
                return result;
            }
            event = input.next(), if input_open => match event {
                Some(Ok(Event::Key(key))) if is_ctrl_c(&key) => {
                    crate::tui::terminal::request_coordinated_shutdown(RAW_CTRL_C_SIGNAL)?;
                    shell.set_run_label("shutting down…");
                    shell.render();
                    let _ = tokio::time::timeout(LIFECYCLE_SHUTDOWN_GRACE, &mut operation).await;
                    anyhow::bail!("Ctrl-C cancelled {operation_name}");
                }
                Some(Ok(Event::Key(key))) if keymap::is_close_key(&key) => {
                    shell.request_close();
                    shell.set_run_label("closing…");
                    shell.render();
                }
                Some(Ok(Event::Resize(columns, rows))) => {
                    shell.set_size(columns, rows);
                    shell.render();
                }
                Some(Ok(event)) => {
                    if shell.intercept_transcript_input(&event) {
                        continue;
                    }
                    // Submission is not admitted during lifecycle work, but
                    // ordinary editing must not lose the probe's saved input.
                    // The same holds for a native clipboard paste.
                    if paste_clipboard_text(shell, &event).await {
                        continue;
                    }
                    let _ = handle_cancellable_wait_input(shell, event);
                }
                Some(Err(error)) => {
                    // A blocking lifecycle worker cannot be aborted safely: it
                    // may own the only App and dropping its JoinHandle merely
                    // detaches it. Treat terminal input failure like loss of the
                    // controlling TTY, announce coordinated shutdown, and give
                    // the owned operation the same bounded settlement window as
                    // an explicit signal before returning the original error.
                    let shutdown =
                        crate::tui::terminal::request_coordinated_shutdown(RAW_CTRL_C_SIGNAL);
                    shell.set_run_label("shutting down…");
                    shell.render();
                    let _ = tokio::time::timeout(LIFECYCLE_SHUTDOWN_GRACE, &mut operation).await;
                    return match shutdown {
                        Ok(()) => Err(error.into()),
                        Err(shutdown_error) => Err(anyhow::anyhow!(
                            "terminal input failed: {error}; coordinated shutdown also failed: {shutdown_error}"
                        )),
                    };
                }
                None => input_open = false,
            },
        }
    }
}

/// Keep terminal input, resize handling and repainting live while awaited work
/// that owns the whole application runs.
///
/// Extension startup, provider registration and activation installs belong to
/// the extension fleet and its processes, with their own deadlines and
/// barriers. They must never become the input deadline: the frontend owns the
/// only terminal input stream, so anything awaited on this task without a pump
/// is a keystroke nobody reads. The work owns the `App`, so the pump serves only
/// what the shell can serve alone (editing, resize, repaint), exactly like
/// [`await_lifecycle`] for work that moved to a worker thread.
///
/// The owned work is never dropped mid-flight: a Ctrl-C key asks for the same
/// coordinated shutdown as the signal thread, and a delivered signal is already
/// announced, so either way the work settles before the caller's shutdown path
/// runs on a complete `App`.
async fn pump_owned<F, T, S>(
    shell: &mut InteractiveShell,
    input: &mut S,
    work: F,
) -> anyhow::Result<T>
where
    F: Future<Output = T>,
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    let mut work = Box::pin(work);
    let mut tick = tokio::time::interval(Duration::from_millis(50));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut input_open = true;
    let mut shutting_down = false;
    loop {
        tokio::select! {
            biased;
            result = &mut work => return Ok(result),
            _ = crate::tui::terminal::wait_for_shutdown_signal() => {
                // The signal thread already announced this shutdown; asking for
                // it again would take the emergency exit and kill the fleet
                // mid-attach. Announce once and let the owned work settle, so
                // the caller's shutdown path still owns a complete `App`.
                if !shutting_down {
                    shutting_down = true;
                    shell.set_run_label("shutting down…");
                    shell.render();
                }
            }
            event = input.next(), if input_open => match event {
                Some(Ok(Event::Key(key))) if is_ctrl_c(&key) => {
                    if !shutting_down {
                        shutting_down = true;
                        crate::tui::terminal::request_coordinated_shutdown(RAW_CTRL_C_SIGNAL)?;
                        shell.set_run_label("shutting down…");
                        shell.render();
                    }
                }
                Some(Ok(Event::Resize(columns, rows))) => {
                    shell.set_size(columns, rows);
                    shell.render();
                }
                Some(Ok(event)) => {
                    if shell.intercept_transcript_input(&event) {
                        continue;
                    }
                    // Submission is the outer loop's decision. Ordinary editing
                    // and a native clipboard paste stay admitted, so a draft
                    // typed while extensions attach is never lost.
                    if paste_clipboard_text(shell, &event).await {
                        continue;
                    }
                    let _ = handle_cancellable_wait_input(shell, event);
                }
                Some(Err(error)) => {
                    // The terminal is gone; the same coordinated shutdown owns
                    // the rest of the process. The owned work still settles.
                    if !shutting_down {
                        shutting_down = true;
                        crate::tui::terminal::request_coordinated_shutdown(RAW_CTRL_C_SIGNAL)?;
                    }
                    input_open = false;
                    shell.error(format!("terminal input failed: {error}"));
                }
                None => input_open = false,
            },
            _ = tick.tick() => shell.render(),
        }
    }
}

pub(crate) async fn run_blocking_lifecycle<T, W, S>(
    shell: &mut InteractiveShell,
    input: &mut S,
    label: &str,
    work: W,
) -> anyhow::Result<T>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
    T: Send + 'static,
    W: FnOnce() -> anyhow::Result<T> + Send + 'static,
{
    let task = tokio::task::spawn_blocking(work);
    await_lifecycle(shell, input, label, async move {
        task.await
            .map_err(|error| anyhow::anyhow!("{label} worker failed: {error}"))?
    })
    .await
}

/// Diagnostic names for startup work. Ordinary startup stays unbranded;
/// explicitly enabled Pi setup preparation also gets a visible loading label.
const STARTUP_MODELS_OPERATION: &str = "model discovery";
const STARTUP_APP_OPERATION: &str = "startup build";
const STARTUP_PI_APP_OPERATION: &str = "Pi setup preparation";
const STARTUP_SESSION_OPERATION: &str = "session open";

fn startup_app_operation(config: &Config) -> &'static str {
    if config.start_extension_processes
        && config.sandbox.process_execution_allowed()
        && config
            .enabled_extensions
            .iter()
            .any(|name| name == "octet-pi-compat")
    {
        STARTUP_PI_APP_OPERATION
    } else {
        STARTUP_APP_OPERATION
    }
}

/// Run one startup phase with a typeable composer. Pi preparation is named on
/// screen because cold registration capture can take tens of seconds. Other
/// phases retain silent startup; phase durations stay in `OCTET_STARTUP_TRACE`.
pub(crate) async fn run_blocking_startup_lifecycle<T, W, S>(
    shell: &mut InteractiveShell,
    input: &mut S,
    operation: &'static str,
    work: W,
) -> anyhow::Result<T>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
    T: Send + 'static,
    W: FnOnce() -> anyhow::Result<T> + Send + 'static,
{
    let task = tokio::task::spawn_blocking(work);
    let label = if operation == STARTUP_PI_APP_OPERATION {
        "Loading your Pi setup…"
    } else {
        ""
    };
    await_lifecycle(shell, input, label, async move {
        task.await
            .map_err(|error| anyhow::anyhow!("{operation} worker failed: {error}"))?
            .map_err(|error| anyhow::anyhow!("{operation} failed: {error}"))
    })
    .await
}

fn validate_provider(provider: Option<&str>) -> anyhow::Result<&str> {
    match provider.unwrap_or("codex") {
        "codex" | "openai-codex" | "openai" => Ok("codex"),
        "custom" | "openai-custom" => Ok("custom"),
        other => anyhow::bail!("unknown provider {other:?}; supported: codex, custom"),
    }
}

fn codex_login_document(progress: &crate::auth::codex::LoginProgress) -> String {
    use crate::auth::codex::{DeviceLoginPhase, LoginFallback, LoginProgress};
    let body = match progress {
        LoginProgress::Starting => "Preparing ChatGPT sign-in…".to_owned(),
        LoginProgress::Browser { url, callback_port } => format!(
            "Opening OpenAI sign-in in your browser. If it does not open, copy this URL:\n\n{url}\n\nWaiting for a callback on 127.0.0.1:{callback_port} (up to 5 minutes)…"
        ),
        LoginProgress::Fallback(reason) => match reason {
            LoginFallback::BusyCallbackPorts => "The registered callback ports are busy; using a device code instead.",
            LoginFallback::NoBrowserOpener => "No browser opener could be started; using a device code instead.",
            LoginFallback::LimitedCredential => "OpenAI issued a limited browser credential; continuing with a device code. Nothing was saved.",
        }.to_owned(),
        LoginProgress::Device { user_code, phase } => {
            let status = match phase {
                DeviceLoginPhase::Waiting => "Waiting for authorization (up to 15 minutes)…",
                DeviceLoginPhase::SlowDown => "Waiting for authorization; OpenAI requested slower polling…",
                DeviceLoginPhase::Exchanging => "Authorization received; exchanging the device code…",
            };
            format!(
                "Open this URL and enter the code shown below:\n\n{}\n\nCode: {user_code}\n\n{status}",
                crate::auth::codex::DEVICE_VERIFICATION_URI,
            )
        }
        LoginProgress::Exchanging => "Authorization received; exchanging for the private credential…".to_owned(),
        LoginProgress::Saving => "Authorization received; waiting to save the private credential…".to_owned(),
        LoginProgress::SignedIn => "Signed in to ChatGPT. The credential has been saved.".to_owned(),
    };
    format!(
        "{body}\n\nClose this sheet to cancel while authorization is pending. Ctrl+C also cancels. Your conversation draft is kept."
    )
}

/// This is a cancellation-safe, frontend-owned OAuth future, not lifecycle work:
/// close/EOF must drop it rather than grant a worker time to save credentials.
/// The panel owns all editing input, keeping the parent draft/caret/chips intact.
async fn await_codex_login<F, S>(
    shell: &mut InteractiveShell,
    input: &mut S,
    mut progress: tokio::sync::watch::Receiver<crate::auth::codex::LoginProgress>,
    operation: F,
) -> anyhow::Result<Option<()>>
where
    F: Future<Output = anyhow::Result<()>>,
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    use crate::auth::codex::LoginProgress;
    shell.open_panel(Panel::ReadOnlyDocument {
        title: "ChatGPT sign-in".into(),
        text: codex_login_document(&progress.borrow_and_update()).into(),
        styled: false,
        scroll_from_bottom: 0,
    });
    shell.set_run_label("signing in to ChatGPT…");
    shell.begin_terminal_operation();
    shell.set_terminal_auth_progress(&progress.borrow());
    shell.render();
    let mut operation = Box::pin(operation);
    let mut progress_open = true;
    let outcome = loop {
        tokio::select! {
            biased;
            _ = crate::tui::terminal::wait_for_shutdown_signal() => {
                shell.request_close();
                break Ok(matches!(*progress.borrow(), LoginProgress::SignedIn).then_some(()));
            }
            event = input.next() => {
                let event = match event {
                    Some(Ok(event)) => event,
                    Some(Err(error)) => {
                        shell.request_close();
                        if matches!(*progress.borrow(), LoginProgress::SignedIn) {
                            shell.error(format!("terminal input failed after ChatGPT sign-in: {error}"));
                            break Ok(Some(()));
                        }
                        break Err(error.into());
                    }
                    None => {
                        shell.request_close();
                        break Ok(matches!(*progress.borrow(), LoginProgress::SignedIn).then_some(()));
                    }
                };
                if matches!(&event, Event::Key(key) if keymap::is_close_key(key)) {
                    shell.request_close();
                    break Ok(matches!(*progress.borrow(), LoginProgress::SignedIn).then_some(()));
                }
                if matches!(&event, Event::Key(key) if is_ctrl_c(key))
                    || shell.panel_input(&event).is_some()
                {
                    // A late cancel after the non-yielding credential commit
                    // is success, never a false claim of cancelled persistence.
                    break Ok(matches!(*progress.borrow(), LoginProgress::SignedIn).then_some(()));
                }
                if matches!(event, Event::FocusGained) {
                    shell.request_tern_focus_resync();
                }
                shell.render();
            }
            result = &mut operation => {
                break if matches!(*progress.borrow(), LoginProgress::SignedIn) {
                    Ok(Some(()))
                } else {
                    result.map(|()| Some(()))
                };
            }
            changed = progress.changed(), if progress_open => {
                if changed.is_err() {
                    progress_open = false;
                } else {
                    shell.update_read_only_document(codex_login_document(&progress.borrow_and_update()));
                    shell.set_terminal_auth_progress(&progress.borrow());
                    shell.render();
                }
            }
        }
    };
    // Drop OAuth before restoring the composer; nothing can save in the gap.
    drop(operation);
    shell.close_panel();
    shell.set_run_label("idle");
    if matches!(outcome, Ok(Some(()))) {
        shell.set_terminal_auth_progress(&LoginProgress::SignedIn);
    } else {
        shell.finish_terminal_auth(&outcome);
    }
    shell.request_tern_focus_resync();
    shell.render();
    outcome
}

#[cfg(test)]
#[path = "interactive/tests/native_auth_tests.rs"]
mod native_auth_tests;

/// Render transient sign-in instructions without suspending the renderer, then
/// refresh the catalog. No instructions/code enter the transcript or session.
async fn login_codex_catalog<S>(
    shell: &mut InteractiveShell,
    input: &mut S,
) -> anyhow::Result<Option<octet_ai::ModelCatalog>>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    let store = crate::auth::codex::CredentialStore::new(crate::auth::codex::default_path())
        .with_default_legacy_import();
    let (sender, progress) = crate::auth::codex::login_progress_channel();
    match await_codex_login(
        shell,
        input,
        progress,
        crate::auth::codex::login_with_progress(&store, sender),
    )
    .await
    {
        Ok(Some(())) if !shell.close_requested() => {}
        Ok(Some(())) => {
            shell.finish_terminal_operation(true);
            shell.render();
            return Ok(None);
        }
        Ok(None) => {
            shell.notice("ChatGPT login cancelled; no credential was saved");
            shell.render();
            return Ok(None);
        }
        Err(error) => {
            shell.error(format!("ChatGPT login failed: {error:#}"));
            shell.render();
            return Ok(None);
        }
    }

    let catalog = match reload_codex_login_catalog(
        shell,
        input,
        crate::app::bootstrap::model_catalog,
    )
    .await
    {
        Ok(catalog) => catalog,
        Err(error) => {
            shell.error(format!(
                "ChatGPT login succeeded, but reloading models failed: {error:#}"
            ));
            shell.render();
            return Ok(None);
        }
    };
    Ok(Some(catalog))
}

async fn reload_codex_login_catalog<S, W>(
    shell: &mut InteractiveShell,
    input: &mut S,
    work: W,
) -> anyhow::Result<octet_ai::ModelCatalog>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
    W: FnOnce() -> anyhow::Result<octet_ai::ModelCatalog> + Send + 'static,
{
    let result = run_blocking_lifecycle(shell, input, "reloading models…", work)
        .await
        .and_then(|catalog| {
            if !catalog
                .models()
                .any(|model| model.endpoint.0 == crate::auth::codex::ENDPOINT_ID)
            {
                anyhow::bail!("no Codex models could be registered");
            }
            Ok(catalog)
        });
    shell.finish_terminal_operation(result.is_ok());
    shell.render();
    result
}

/// Keep sign-in native, then make the new models available immediately without
/// restarting the current Agent.
async fn login_codex(
    app: &mut App,
    shell: &mut InteractiveShell,
    input: &mut EventStream,
) -> anyhow::Result<()> {
    if let Some(catalog) = login_codex_catalog(shell, input).await? {
        app.catalog = catalog;
        shell.clear_error();
        shell.notice("signed in to ChatGPT; use /model to select a Codex model");
        shell.render();
    }
    Ok(())
}

/// Reuse the first-run wizard at an idle boundary without replacing the
/// current session, model selection, or user default.
async fn setup_provider(
    mut app: App,
    shell: &mut InteractiveShell,
    input: &mut EventStream,
) -> anyhow::Result<App> {
    let result = match onboarding::configure(shell, input, &app.config, false).await? {
        Some(onboarding::SetupOutcome::Configured(result)) => *result,
        Some(onboarding::SetupOutcome::Remove) => {
            return provider_removal::remove_provider(app, shell, input).await;
        }
        None => return Ok(app),
    };
    let active_route_updated = result.configured_endpoint == Some(app.model.endpoint.id.0.as_str())
        || result.model.as_ref() == Some(&app.model.spec.id);
    let selected = result.model.clone();
    if let Err(error) = app.apply_provider_setup_catalog(result.catalog, result.notes) {
        shell.error(format!(
            "Provider saved, but models could not be loaded: {error}"
        ));
        shell.render();
        return Ok(app);
    }
    shell.set_model_cycle(app.model_cycle());
    shell.clear_error();
    if active_route_updated {
        shell.notice(format!(
            "Provider saved. Reselect /model {} to use the updated credentials; the current session is unchanged.",
            app.model.spec.id.0
        ));
    } else if let Some(model) = selected {
        shell.notice(format!(
            "Provider saved. Use /model to select {} (current model unchanged).",
            model.0
        ));
    } else {
        shell.notice(
            "Provider saved. Use /model to select one of its models (current model unchanged).",
        );
    }
    shell.render();
    Ok(app)
}

/// Remove the octet-owned credential and catalog entries together. If the active
/// model is a Codex model, choose its replacement before deleting anything so
/// cancellation leaves both the session and credentials untouched.
async fn logout_codex(
    mut app: App,
    shell: &mut InteractiveShell,
    input: &mut EventStream,
) -> anyhow::Result<App> {
    let catalog = crate::app::bootstrap::model_catalog_without_codex()?;
    let replacement = if app.model.endpoint.id.0 == crate::auth::codex::ENDPOINT_ID {
        shell.notice("select a replacement model before signing out");
        let Some(model) = optional_model_picker(shell, input, &catalog).await? else {
            shell.notice("logout cancelled");
            return Ok(app);
        };
        Some(model)
    } else {
        None
    };

    // Transition while authentication and the old catalog are still intact.
    // If rebuilding the Agent fails, the user remains signed in rather than
    // being stranded on a model whose credential was already deleted.
    if let Some(model) = replacement {
        app = transition(app, shell, input, Reconfig::Model(model)).await?;
    }

    let store = crate::auth::codex::CredentialStore::new(crate::auth::codex::default_path())
        .with_default_legacy_import();
    if let Err(error) = store.delete_async().await {
        shell.error(format!("ChatGPT logout failed: {error:#}"));
        return Ok(app);
    }
    app.catalog = catalog;
    shell.clear_error();
    shell.notice("signed out of ChatGPT");
    shell.render();
    Ok(app)
}

/// Save a default custom provider registry and reload the catalog.
fn login_custom(shell: &mut InteractiveShell) -> anyhow::Result<()> {
    use crate::auth::custom::{
        self, CustomAuthConfig, CustomCredential, CustomProvider, CustomRegistry,
    };
    let store = custom::CredentialStore::new(custom::default_path());
    let path = custom::default_path();

    if store.load_registry()?.is_some() {
        shell.notice(format!(
            "custom provider registry already configured at {}; use /logout custom first to replace it",
            path.display()
        ));
        return Ok(());
    }

    let provider = CustomProvider {
        api: Default::default(),
        kind: None,
        label: "Local endpoint".into(),
        credential: CustomCredential {
            base_url: "http://localhost:1234/v1/".into(),
            api_key: String::new(),
            api_name: "local-model".into(),
            headers: Vec::new(),
            models: Vec::new(),
            auto_discover: true,
        },
        auth: Some(CustomAuthConfig::None),
        api_key_env: None,
        cache: None,
        startup_timeout_secs: None,
        lifecycle_feedback: false,
    };
    store.save_registry(&CustomRegistry::single("local", provider))?;
    shell.notice(format!(
        "custom provider registry template saved to {}\n\
         edit it with your provider details, then /reload to register the models",
        path.display()
    ));
    Ok(())
}

/// Remove custom endpoint credentials and rebuild the catalog.
async fn logout_custom(
    mut app: App,
    shell: &mut InteractiveShell,
    input: &mut EventStream,
) -> anyhow::Result<App> {
    use crate::auth::custom;

    let store = custom::CredentialStore::new(custom::default_path());
    if store.load_registry()?.is_none() {
        shell.notice("no custom provider registry configured");
        return Ok(app);
    }

    // Pick a replacement model if the active model belongs to any custom
    // provider in the unified registry.
    let needs_replacement = custom::is_endpoint_id(&app.model.endpoint.id.0);
    if needs_replacement {
        let catalog = crate::app::bootstrap::model_catalog()?;
        // Temporarily remove custom from consideration.
        shell.notice("select a replacement model before signing out");
        let Some(model) = optional_model_picker(shell, input, &catalog).await? else {
            shell.notice("logout cancelled");
            return Ok(app);
        };
        app = transition(app, shell, input, Reconfig::Model(model)).await?;
    }

    store.delete()?;
    // Rebuild catalog without the custom endpoint.
    let catalog = crate::app::bootstrap::model_catalog()?;
    // model_catalog() will no longer find the credential, so the custom model
    // won't be registered. But if we just deleted, it might still show. Force a
    // fresh rebuild by calling base_model_catalog + codex registration directly
    // is complex; for now just reload.
    app.catalog = catalog;
    shell.clear_error();
    shell.notice("custom endpoint removed");
    shell.render();
    Ok(app)
}

fn show_hotkeys(shell: &mut InteractiveShell) {
    let text = shell.hotkeys_markdown();
    shell.show_report_markdown("Hotkeys", "Resolved user keybindings", &text);
}

fn copy_last_assistant(shell: &mut InteractiveShell) {
    if shell.copy_last_assistant().is_some() {
        shell.notice("Copied the last assistant message");
    } else {
        shell.error("There is no assistant message to copy yet".into());
    }
}

/// Refuse unsupported routes before either applying or queueing a tier change.
fn fast_route_available(shell: &mut InteractiveShell, model: &Model) -> bool {
    if commands::codex_fast_tier_endpoint(model) {
        true
    } else {
        shell.error(format!(
            "`/fast` is only available on Codex Responses routes; {} is not one, so nothing changed",
            commands::model_route_label(model),
        ));
        false
    }
}

/// Apply only while the App owns the idle Agent; never mutate an active Run.
fn apply_fast_command(app: &mut App, shell: &mut InteractiveShell, requested: Option<bool>) {
    if !fast_route_available(shell, &app.model) {
        return;
    }
    if let Some(enabled) = requested {
        if let Err(error) = app.set_fast_mode(enabled) {
            shell.error(format!("`/fast` not applied: {error}"));
            return;
        }
        update_status(shell, app);
    }
    shell.notice(format!(
        "{}; current live session only (restart or a different session resets it). Priority billing is not fully qualified across requests and reservations; enabling it marks session cost uncertain.",
        commands::fast_status_text(&app.model, app.agent.service_tier()),
    ));
}

fn active_fast_status(
    inspection: &ActiveRunInspection,
    queue: &VecDeque<PendingIdleAction>,
) -> String {
    let mut status =
        commands::fast_status_text(&inspection.model, inspection.service_tier).to_owned();
    // Queue order matters: a model/session change between toggles is a barrier,
    // so report all queued switches without pretending any has been applied.
    for action in queue {
        if let PendingIdleAction::Fast(enabled) = action {
            status.push_str(if *enabled {
                "\nFast mode on queued for the next idle boundary (route rechecked then)"
            } else {
                "\nFast mode off queued for the next idle boundary (route rechecked then)"
            });
        }
    }
    status
}

/// Apply a terminal keyboard-focus transition (`?1004` reporting).
///
/// A stale press, drag, or hover must not resume when focus returns, and a
/// returning window must repaint immediately. The shell owns pointer state;
/// settling a gesture whose pointer is outside the transcript clears the
/// pending press anchor and the drag flag and creates no selection. An
/// already-copied selection is a copy buffer, not transient interaction state,
/// so it survives.
fn apply_focus_transition(shell: &mut InteractiveShell, gained: bool) {
    if !gained {
        shell.begin_transcript_selection(u16::MAX, u16::MAX, false);
    } else {
        // A returning window may have lost native keyboard focus while Tern
        // kept the pane visible (no TSP `Visible` event): ask the native
        // surface to force a frame and re-assert `composer.editor` focus.
        shell.request_tern_focus_resync();
    }
    shell.render();
}

/// Read-only application facts a live run may inspect while its own
/// agent/session borrow is held by `Run`.
///
/// An active run owns `&mut Agent`, so the frontend cannot reach
/// `app.agent.session()`. Session-scoped reports therefore re-open the same
/// session file read-only by path — the same handle the live `/subagents`
/// drill-in already uses through the run's delegation binding. Nothing here
/// mutates the running session or the frozen agent.
#[derive(Clone)]
pub struct ActiveRunInspection {
    workspace: PathBuf,
    invocation_cwd: PathBuf,
    session_path: PathBuf,
    /// Captured host authorization namespace; stop admission must not re-read a
    /// potentially large live transcript on the input thread.
    resource_owner: String,
    model: Model,
    catalog: octet_ai::ModelCatalog,
    /// The committed reasoning selection for this run.
    ///
    /// Captured so the thinking cycle can advance from the typed selection
    /// instead of the footer's display string, which cannot round-trip a token
    /// budget or a normalized effort.
    reasoning: ReasoningConfig,
    sessions: crate::session_store::SessionStore,
    /// The launch sandbox policy, so a local shell escape applies the same
    /// process/shell gates and limits as the model `bash` tool.
    sandbox: SandboxPolicy,
    /// The launch effect policy, so a local shell escape takes the ordinary
    /// process approval decision instead of inventing a second one.
    effect_policy: octet_agent::EffectPolicy,
    subagents_available: bool,
    service_tier: Option<octet_ai::ServiceTier>,
    /// Durable goal state, or the typed reason the run cannot address it.
    ///
    /// Captured like every other fact here; the goal store and the driver hold
    /// no borrow of the application, so `/goal` mutates durable state mid-run
    /// instead of being deferred to the next idle boundary.
    goal: Result<GoalAccess, ActiveGoalError>,
    /// Effective `/settings` facts (defaults, theme, transport, images).
    settings: commands::SettingsSurface,
    /// Captured compaction policy so mid-run `/context` derives the same
    /// free-space/buffer slices as the idle report without borrowing the app.
    compaction: crate::config::CompactionPolicy,
    extension_menu: extension_menu::Snapshot,
    cache_warming_status: octet_agent::CacheWarmingStatus,
    cache_warming_control: Option<RunControl>,
    /// The launch ordered cycling scope, rendered by `/scoped-models` mid-run.
    model_scope: Option<Vec<crate::cli::parity::ScopedModel>>,
    /// Whether the catalog holds only the routes this launch proved it needs.
    ///
    /// A narrowed picker waits for idle ownership of the app, then opens from
    /// the current catalog while deferred fleet discovery runs independently.
    #[cfg(test)]
    catalog_is_narrowed: bool,
}

impl ActiveRunInspection {
    /// The provider's display label, falling back to its endpoint id. Extension
    /// providers have generated endpoint ids that mean nothing to a person.
    fn provider_label(&self) -> &str {
        self.catalog
            .endpoint_label(&self.model.endpoint.id)
            .unwrap_or(&self.model.endpoint.id.0)
    }

    /// Whether this run's catalog is missing providers the launch deferred.
    ///
    /// Test-only observation of the capture above; the production picker opens
    /// from the current catalog and defers fleet discovery on its own.
    #[cfg(test)]
    fn is_narrowed(&self) -> bool {
        self.catalog_is_narrowed
    }

    /// Snapshot the application facts a run cannot borrow without cancelling it.
    pub fn capture(app: &App) -> Self {
        Self {
            workspace: app.config.workspace.clone(),
            invocation_cwd: app.config.invocation_cwd.clone(),
            session_path: app.agent.session().path().to_path_buf(),
            resource_owner: app.agent.session().resource_owner_key(),
            model: app.model.clone(),
            catalog: app.catalog.clone(),
            reasoning: app.reasoning.clone(),
            sandbox: app.config.sandbox.clone(),
            effect_policy: app.config.effect_policy,
            #[cfg(test)]
            catalog_is_narrowed: !app.readiness.is_fleet(),
            sessions: app.sessions.clone(),
            subagents_available: app.subagents_available(),
            service_tier: app.agent.service_tier(),
            goal: GoalAccess::from_app(app),
            settings: commands::SettingsSurface::capture(app),
            compaction: app.config.compaction.clone(),
            extension_menu: extension_menu::Snapshot::capture(app),
            cache_warming_status: app.agent.cache_warming_status(),
            cache_warming_control: None,
            model_scope: app.model_scope.clone(),
        }
    }

    fn cache_warming_text(&self, session: &Session) -> String {
        let (mode, status) = self.cache_warming_control.as_ref().map_or_else(
            || {
                (
                    self.settings.cache_warming,
                    self.cache_warming_status.clone(),
                )
            },
            |control| (control.cache_warming_mode(), control.cache_warming_status()),
        );
        commands::cache_warming_text(mode, &status, session)
    }

    fn session_id(&self) -> Option<&str> {
        self.session_path.file_stem().and_then(|stem| stem.to_str())
    }

    /// Re-read the live session without repairing, truncating, or appending.
    fn read_only_session(&self) -> anyhow::Result<Session> {
        Ok(Session::open_read_only(&self.session_path)?)
    }

    /// The durable goal of this run, or the typed reason it is unaddressable.
    fn goal_access(&self) -> Result<&GoalAccess, &ActiveGoalError> {
        self.goal.as_ref()
    }
}

/// Install a panel, but leave input and the caller-driven Run with the main loop.
fn open_active_thinking(shell: &mut InteractiveShell, inspection: &ActiveRunInspection) {
    let levels = supported_levels_with_subagents(&inspection.model, inspection.subagents_available);
    let mut items: Vec<String> = levels.iter().map(|level| level.label().into()).collect();
    if let Some(surface) = codex_context_surface(&inspection.model) {
        items.push(pickers::codex_context_menu_row(&surface));
    }
    let (_, current) = shell.selected_identity();
    let selected = levels
        .iter()
        .position(|level| level.label() == current.trim_end_matches(" (queued)"))
        .unwrap_or(0);
    if let Some(item) = items.get_mut(selected) {
        item.push_str(" (current)");
    }
    shell.open_panel(Panel::SelectList {
        surface: OrdinarySurfaceMetadata::with_purpose(
            "Select thinking level",
            "Choose effort for the next supported response boundary and startup default",
        ),
        descriptions: vec![None; items.len()],
        items,
        selected,
        filter: String::new(),
        action: PanelAction::SelectThinking(levels),
    });
}

fn open_active_codex_context(
    shell: &mut InteractiveShell,
    surface: &commands::CodexContextSurface,
) {
    let mut items = vec![format!(
        "Keep the current {} window",
        surface.effective_window()
    )];
    let mut descriptions = vec![Some("no change".into())];
    if let Some(target) = surface.raise_target() {
        items.push(format!("Use {target} tokens on the next launch"));
        descriptions.push(Some(surface.raise_instruction(target)));
    }
    shell.open_panel(Panel::SelectList {
        surface: OrdinarySurfaceMetadata::with_purpose(
            "Codex context window",
            surface.summary_lines().join(" · "),
        ),
        items,
        descriptions,
        selected: 0,
        filter: String::new(),
        action: PanelAction::ProviderSetup(vec!["codex-context".into()]),
    });
}

const MAX_PENDING_IDLE_ACTIONS: usize = 64;
const PI_COMPAT_EXTENSION_NAME: &str = "octet-pi-compat";

/// Commands with an idle-owned effect need admission before consuming the draft.
fn active_command_needs_idle_slot(command: &Command) -> bool {
    match command {
        Command::Login(_)
        | Command::Setup
        | Command::Logout(_)
        | Command::Model(Some(_))
        | Command::Thinking(Some(_))
        | Command::Compact
        | Command::CompactWithInstructions(_)
        | Command::AutoCompact(_)
        | Command::Reload
        | Command::New
        | Command::Resume(_)
        | Command::Import(_)
        | Command::Share
        | Command::Tree
        | Command::Fork
        | Command::Clone
        | Command::CacheWarming(Some(_))
        | Command::Skills(_)
        | Command::Unknown(_)
        | Command::Theme(Some(_))
        | Command::Bash(_) => true,
        Command::Fast(value) => value.is_some(),
        Command::Pi(sub) => !matches!(sub, commands::PiSubcommand::Status),
        Command::Extensions(sub) => !matches!(
            sub,
            commands::ExtensionsSubcommand::Menu
                | commands::ExtensionsSubcommand::Status
                | commands::ExtensionsSubcommand::Inspect { .. }
        ),
        // Display settings retain a deferred write or checked acknowledgement.
        // Reserve capacity before changing either the screen or its preference.
        Command::Settings(sub) => matches!(
            sub,
            commands::SettingsCommand::Theme(Some(_))
                | commands::SettingsCommand::Images(Some(_))
                | commands::SettingsCommand::Durations(Some(_))
                | commands::SettingsCommand::TuiMode(Some(_))
        ),
        Command::ScopedModels(sub) => !matches!(sub, commands::ScopedModelsCommand::Show),
        Command::Model(None)
        | Command::Thinking(None)
        | Command::Theme(None)
        | Command::Verbose(_)
        | Command::Answer(_)
        | Command::Status
        | Command::Context
        | Command::Help(_)
        | Command::Hotkeys
        | Command::Copy
        | Command::Session
        | Command::Cost
        | Command::Cache
        | Command::CacheWarming(None)
        | Command::Update
        | Command::Changelog
        | Command::Name(_)
        | Command::Export(_)
        | Command::Exit
        | Command::Debug
        | Command::Prompt(_)
        | Command::Goal(_) => false,
    }
}

fn stage_active_thinking(
    queue: &mut VecDeque<PendingIdleAction>,
    reasoning: &ReasoningConfig,
) -> bool {
    if let Some(action) = queue
        .iter_mut()
        .find(|action| model_controls::is_active_thinking(action))
    {
        *action = PendingIdleAction::ActiveThinkingSelection(reasoning.clone());
        return true;
    }
    if queue.len() >= MAX_PENDING_IDLE_ACTIONS {
        return false;
    }
    push_pending_action(
        queue,
        PendingIdleAction::ActiveThinkingSelection(reasoning.clone()),
    );
    true
}

/// Coalesce adjacent selections, not keystrokes, so an idle-only route still
/// reflects every press immediately without filling the command queue.
fn stage_idle_thinking(queue: &mut VecDeque<PendingIdleAction>, level: ThinkingLevel) -> bool {
    let replaces = matches!(
        queue.back(),
        Some(
            PendingIdleAction::ChangeThinking(_)
                | PendingIdleAction::ChangeThinkingLevel(_)
                | PendingIdleAction::ActiveThinkingSelection(_)
        )
    );
    if !replaces && queue.len() >= MAX_PENDING_IDLE_ACTIONS {
        return false;
    }
    // Resolve portable intent at its ordered boundary: an earlier model switch
    // may replace this route's budget control with an effort control.
    push_pending_action(queue, PendingIdleAction::ChangeThinkingLevel(level));
    true
}

/// Channel admission is not application. On every terminal outcome, preserve a
/// selection that never reached the durable response boundary for the idle owner.
fn settle_active_thinking(
    shell: &mut InteractiveShell,
    inspection: &ActiveRunInspection,
    queue: &mut VecDeque<PendingIdleAction>,
) {
    if !queue.iter().any(|action| {
        matches!(
            action,
            PendingIdleAction::ActiveThinkingSelection(_)
                | PendingIdleAction::ExtensionActiveThinking { .. }
        )
    }) {
        return;
    }
    let effective = inspection
        .read_only_session()
        .ok()
        .and_then(|session| {
            session
                .responses_reasoning(&inspection.model.endpoint.id, &inspection.model.spec.id)
                .ok()
                .flatten()
                .map(|(_, reasoning)| reasoning)
        })
        .unwrap_or_else(|| inspection.reasoning.clone());
    model_controls::settle_active_controls(queue, &effective);
    let mut latest = None;
    for action in queue.iter_mut() {
        if let PendingIdleAction::ChangeThinkingLevel(level) = action {
            latest = Some((level.label().to_owned(), false));
        } else if let PendingIdleAction::ChangeThinking(reasoning) = action {
            latest = Some((reasoning_label(reasoning), false));
        } else if let PendingIdleAction::ActiveThinkingSelection(reasoning) = action {
            let label = reasoning_label(reasoning);
            let applied = *reasoning == effective;
            latest = Some((label.clone(), applied));
            *action = if applied {
                PendingIdleAction::PersistThinkingPreference(label)
            } else {
                PendingIdleAction::ChangeThinking(reasoning.clone())
            };
        }
    }
    if let Some((label, applied)) = latest {
        let display = if applied {
            label.clone()
        } else {
            format!("{label} (queued)")
        };
        shell.set_identity(
            inspection.provider_label(),
            &inspection.model.spec.id.0,
            &display,
        );
        shell.notice(if applied {
            format!("thinking: {label}")
        } else {
            format!("thinking: {label} · next turn")
        });
    }
}

fn apply_active_theme(
    shell: &mut InteractiveShell,
    requested: Option<String>,
    queue: &mut VecDeque<PendingIdleAction>,
) -> anyhow::Result<()> {
    let mut config = shell
        .runtime_config()
        .cloned()
        .context("display configuration is unavailable")?;
    let Some(choice) = requested else {
        let background = shell.theme().background();
        let mut keys: Vec<_> = TerminalThemeChoice::all()
            .into_iter()
            .map(|choice| choice.key().to_owned())
            .collect();
        let mut previews: Vec<_> = TerminalThemeChoice::all()
            .into_iter()
            .map(|choice| {
                if choice == TerminalThemeChoice::Auto
                    && TerminalThemeChoice::from_config(&config) == Some(TerminalThemeChoice::Auto)
                {
                    return shell.theme();
                }
                let mut preview_config = config.clone();
                preview_config.theme = Some(choice.key().to_owned());
                load_theme(&preview_config)
            })
            .collect();
        for (_, _, key, theme) in compiled_file_theme_picker_entries(&config, background) {
            keys.push(key);
            previews.push(theme);
        }
        for (key, theme) in crate::tui::theme::selectable_file_themes(&config, background) {
            keys.push(key);
            previews.push(theme);
        }
        let current = config.theme.as_deref().unwrap_or("auto");
        let selected = keys
            .iter()
            .position(|key| key.eq_ignore_ascii_case(current))
            .unwrap_or(0);
        shell.open_theme_preview_panel(Panel::SelectList {
            surface: OrdinarySurfaceMetadata::with_purpose(
                "Theme",
                "Preview display; save at idle",
            ),
            items: keys.clone(),
            descriptions: vec![None; keys.len()],
            selected,
            filter: String::new(),
            action: PanelAction::SelectTheme {
                keys,
                previews: previews.into(),
            },
        });
        return Ok(());
    };
    let selector = TerminalThemeChoice::parse(&choice)
        .map_or(choice.clone(), |choice| choice.key().to_owned());
    config.theme = Some(selector.clone());
    config.theme_explicit = true;
    // Named themes fail closed before changing the live display or its config.
    let theme = if TerminalThemeChoice::parse(&choice).is_some() {
        crate::tui::theme::load_theme(&config)
    } else {
        crate::tui::theme::load_named_theme(&choice, &config)?
    };
    apply_active_theme_snapshot(shell, selector, theme, queue)
}

fn apply_active_theme_snapshot(
    shell: &mut InteractiveShell,
    selector: String,
    theme: OctetTheme,
    queue: &mut VecDeque<PendingIdleAction>,
) -> anyhow::Result<()> {
    let mut config = shell
        .runtime_config()
        .cloned()
        .context("display configuration is unavailable")?;
    config.theme = Some(selector.clone());
    config.theme_explicit = true;
    shell.set_theme(theme);
    shell.set_runtime_config(config);
    push_pending_action(queue, PendingIdleAction::SyncTheme(selector));
    shell.notice("theme display updated; preference saves at the next idle boundary");
    Ok(())
}

/// Handle a slash command while the model is running.
///
/// Anything observable through [`ActiveRunInspection`] or the run's own context
/// snapshot renders immediately through the same producers the idle dispatcher
/// uses. Commands that must *transition* the application (session changes,
/// model selection, extension reload) still queue a [`PendingIdleAction`], but
/// they never leave the user with only a "next idle boundary" notice.
#[allow(clippy::too_many_arguments)]
async fn handle_active_command<S, F>(
    shell: &mut InteractiveShell,
    command: Command,
    inspection: &ActiveRunInspection,
    extensions: &mut crate::extensions::ExecutableExtensions,
    context: &octet_agent::ContextSnapshot,
    goal_deadline: &mut Option<Instant>,
    open_delegated: F,
    input: &mut S,
    queue: &mut VecDeque<PendingIdleAction>,
    quit_requested: &mut bool,
    extension_menu: &mut extension_menu::State,
) -> anyhow::Result<()>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
    F: Fn(&str, &str) -> Result<Option<Session>, Box<AgentError>>,
{
    let template = matches!(&command, Command::Unknown(text)
    if split_prompt_invocation(text).is_some_and(|(name, _)| {
        !commands::is_reserved_slash_command_name(name)
            && extensions.command_owner(name).is_none()
            && shell.has_prompt_template(name)
    }));
    let live_extension = matches!(&command, Command::Unknown(text)
        if split_prompt_invocation(text).is_some_and(|(name, _)| name != "subagents" && extensions.command_owner(name).is_some()));
    if active_command_needs_idle_slot(&command)
        && !live_extension
        && !template
        && queue.len() >= MAX_PENDING_IDLE_ACTIONS
    {
        anyhow::bail!("command queue is full; retry after the idle boundary");
    }
    extension_menu.cancel();
    match command {
        Command::Status => {
            let mut status = shell.status_detail();
            if inspection
                .model
                .responses_features()
                .reasoning_effort_updates
            {
                let selected = shell.selected_identity().1;
                status = status
                    .lines()
                    .map(|line| {
                        if line.starts_with("Reasoning      ") {
                            format!("Reasoning      {selected}")
                        } else {
                            line.to_owned()
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                status.push_str("\nThinking is host-selected, not provider acknowledgement.");
            }
            if !queue.is_empty() {
                status.push_str(&format!("\nQueued idle actions: {}", queue.len()));
                if queue
                    .iter()
                    .any(|action| matches!(action, PendingIdleAction::Fast(_)))
                {
                    status.push_str(&format!("\n{}", active_fast_status(inspection, queue)));
                }
            }
            shell.show_status_text_with_telemetry(status);
        }
        Command::Changelog => shell.show_changelog(),
        Command::Hotkeys => show_hotkeys(shell),
        Command::Copy => copy_last_assistant(shell),
        Command::Session => match inspection.read_only_session() {
            Ok(session) => shell.show_report_facts(
                "Session",
                "Durable session facts",
                format!(
                    "{}\n\n{}",
                    commands::session_text(
                        &session,
                        &crate::presentation::ModelLabels::from_catalog(&inspection.catalog)
                    ),
                    inspection.cache_warming_text(&session)
                ),
            ),
            Err(error) => shell.error(format!("session report unavailable: {error}")),
        },
        Command::Help(topic) => shell.show_report_facts(
            "Help",
            "Browse commands and keyboard shortcuts",
            commands::help_text(&inspection.workspace, topic.as_deref()),
        ),
        Command::Cost => match inspection.read_only_session() {
            Ok(session) => shell.show_report_facts(
                "Cost",
                "Review session token usage and estimated cost",
                commands::cost_text(&session, &inspection.model),
            ),
            Err(error) => shell.error(format!("cost report unavailable: {error}")),
        },
        Command::Cache => match inspection.read_only_session() {
            Ok(session) => shell.show_report_facts(
                "Cache",
                "Review session cache accounting",
                format!(
                    "{}\n\n{}",
                    commands::cache_text(&session),
                    inspection.cache_warming_text(&session)
                ),
            ),
            Err(error) => shell.error(format!("cache report unavailable: {error}")),
        },
        Command::CacheWarming(None) => match inspection.read_only_session() {
            Ok(session) => shell.show_report_facts(
                "Cache warming",
                "Billable refresh policy",
                inspection.cache_warming_text(&session),
            ),
            Err(error) => shell.error(format!("cache warming report unavailable: {error}")),
        },
        Command::CacheWarming(Some(mode)) => {
            if let Err(error) = crate::cli::persist_cache_warming(mode) {
                shell.error(format!("failed to save cache warming: {error}"));
            } else {
                if let Some(control) = &inspection.cache_warming_control {
                    if let Err(error) = control.set_cache_warming_mode(mode) {
                        shell.error(error.to_string());
                    }
                }
                push_pending_action(queue, PendingIdleAction::SyncCacheWarming(mode));
                shell.notice(format!(
                    "Cache warming: {} (saved to user config)",
                    crate::config::cache_warming_label(mode)
                ));
            }
        }
        Command::Theme(requested) => apply_active_theme(shell, requested, queue)?,
        // A template catalogue is resource-owned text, not a built-in fact grammar.
        Command::Prompt(None) => shell.show_report_text(
            "Prompts",
            "Available prompt templates",
            shell.prompt_templates_report(),
        ),
        Command::Prompt(Some(invocation)) => {
            shell.queue_follow_up(ComposedInput::from_text(format!("/{invocation}")));
            shell.notice("prompt template queued for expansion at the next idle boundary");
        }
        Command::Context => {
            shell.show_context_report(crate::tui::context::ContextReport::from_live_breakdown(
                &context.context,
                &inspection.model,
                &inspection.compaction,
            ))
        }
        Command::Update => {
            // The check is a bounded local request. Run events buffer until it
            // settles, exactly like the live `/subagents` panel, and the next
            // select iteration owns any shutdown the signal arm requests.
            shell.show_overlay_text("Checking for updates…".into());
            shell.render();
            tokio::select! {
                biased;
                _ = crate::tui::terminal::wait_for_shutdown_signal() => {
                    shell.request_close();
                }
                result = crate::update::check() => match result {
                    Ok(status) => shell.show_overlay_text(match status {
                        crate::update::UpdateStatus::Available { .. } => {
                            format!("{status}\n\nRun `octet update` to install.")
                        }
                        status => status.to_string(),
                    }),
                    Err(error) => shell.error(format!("update check failed: {error}")),
                },
            }
        }
        Command::Verbose(value) => {
            let enabled = value.unwrap_or(!shell.verbose_tools());
            shell.set_verbose_tools(enabled);
            // `/verbose` remains the one command for the whole transcript, so it
            // steers thinking too. Ctrl+O and Ctrl+T stay independent.
            shell.set_thinking_expanded(enabled);
            shell.notice(format!(
                "verbose transcript {}",
                if enabled { "enabled" } else { "disabled" }
            ));
        }
        Command::Name(name) => match inspection.session_id() {
            Some(id) => match name {
                Some(name) => match inspection.sessions.rename(id, &name) {
                    Ok(metadata) => {
                        shell.set_session_name(metadata.name.as_deref());
                        shell.notice(format!(
                            "session named {}",
                            metadata.name.as_deref().unwrap_or("(unnamed)")
                        ));
                    }
                    Err(error) => shell.error(error.to_string()),
                },
                None => match inspection.sessions.load_metadata(id) {
                    Ok(metadata) => shell.notice(format!(
                        "session name: {}",
                        metadata
                            .name
                            .as_deref()
                            .unwrap_or("(derived from first prompt)")
                    )),
                    Err(error) => shell.error(error.to_string()),
                },
            },
            None => shell.error("current session has no valid id".into()),
        },
        Command::Export(output) => match inspection.session_id() {
            Some(id) => match commands::export_for_frontend(
                &inspection.sessions,
                id,
                output,
                &inspection.invocation_cwd,
                if shell.theme().background() == TerminalBackground::Light {
                    "light"
                } else {
                    "dark"
                },
            ) {
                Ok(report) => shell.show_overlay_text(format!(
                    "Exported {}\nRedacted {} potentially sensitive values{}",
                    report.destination.display(),
                    report.redaction_count,
                    if report.ignored_torn_tail {
                        "\nIgnored an interrupted final append; use `octet sessions repair`."
                    } else {
                        ""
                    }
                )),
                Err(error) => shell.error(error.to_string()),
            },
            None => shell.error("current session has no valid id".into()),
        },
        Command::Extensions(commands::ExtensionsSubcommand::Menu) => {
            extension_menu.open(inspection.extension_menu.clone(), shell);
        }
        Command::Pi(commands::PiSubcommand::Status) => {
            let summary = extensions
                .summaries()
                .into_iter()
                .find(|summary| summary.name == PI_COMPAT_EXTENSION_NAME);
            let enabled = summary.as_ref().map(|summary| summary.enabled);
            shell.show_overlay_text(pi_compat_status(enabled, summary));
        }
        Command::Extensions(commands::ExtensionsSubcommand::Status) => {
            shell.show_overlay_text(extensions.inspect_text());
        }
        Command::Extensions(commands::ExtensionsSubcommand::Inspect { reference }) => {
            let principal = extensions.presentation_session_reference_principal(&reference);
            match principal {
                Some(principal) => {
                    match open_delegated(&principal, &reference) {
                        Ok(Some(session)) => {
                            let theme = shell.theme();
                            let width = shell.read_only_document_width();
                            let verbose_tools = shell.verbose_tools();
                            match delegated_session_text(&session, &theme, width, verbose_tools) {
                                Ok(text) => shell.show_styled_overlay_text(
                                    delegated_session_overlay_text(&text, &theme),
                                ),
                                Err(error) => shell
                                    .error(format!("failed to inspect delegated session: {error}")),
                            }
                        }
                        Ok(None) => shell.error(
                            "delegated session reference is unavailable for this parent".into(),
                        ),
                        Err(error) => {
                            shell.error(format!("failed to inspect delegated session: {error}"))
                        }
                    }
                }
                None => shell.error(
                    "delegated session reference is unavailable, stale, or owned by another extension"
                        .into(),
                ),
            }
        }
        Command::Extensions(sub) => {
            // The management menu, reload, and actions own the application and
            // its executable extensions, so they still run through the idle
            // dispatcher — but their current state renders now.
            shell.show_overlay_text(extensions.inspect_text());
            push_pending_action(queue, PendingIdleAction::Extensions(sub));
            shell.notice("extension action queued; it runs when the current response finishes");
        }
        Command::Fast(requested) => {
            if fast_route_available(shell, &inspection.model) {
                if let Some(enabled) = requested {
                    push_pending_action(queue, PendingIdleAction::Fast(enabled));
                }
                shell.notice(active_fast_status(inspection, queue));
            }
        }
        Command::Goal(goal) => match inspection.goal_access() {
            // Applied now, against the same durable store and driver the idle
            // dispatcher uses. The run in progress is untouched: it is not
            // restarted, and the armed deadline is recomputed from the settled
            // turn exactly as it is for an idle `/goal`.
            Ok(access) => {
                if let Err(error) = apply_goal_command(access, shell, goal, goal_deadline) {
                    shell.error(format!("/goal failed: {error:#}"));
                }
            }
            // Fail closed. The typed reason is rendered; the command is never
            // queued and never a silent no-op.
            Err(error) => shell.error(format!("/goal failed: {error}")),
        },
        Command::Debug => {
            let rendered = shell.dump_rendered_frame().await;
            match inspection.read_only_session() {
                Ok(session) => {
                    write_debug_report(shell, &session, None, rendered).await;
                }
                Err(error) => shell.error(format!("/debug unavailable: {error}")),
            }
        }
        Command::Model(None) => {
            let mut presentation = pickers::model_picker_presentation(&inspection.catalog);
            let (current, _) = shell.selected_identity();
            if let Some(index) = presentation.ids.iter().position(|id| id.0 == current) {
                presentation.labels[index].push_str(" (current)");
            }
            shell.open_panel(Panel::SelectList {
                surface: OrdinarySurfaceMetadata::with_purpose(
                    "Select model",
                    "Choose the model for subsequent prompts and the startup default",
                ),
                items: presentation.labels,
                descriptions: presentation.descriptions,
                selected: 0,
                filter: String::new(),
                action: PanelAction::SelectGroupedModel {
                    models: presentation.ids,
                    providers: presentation.providers,
                    details: presentation.details,
                    scope: None,
                },
            });
        }
        Command::Thinking(None) => open_active_thinking(shell, inspection),
        Command::Settings(sub) => {
            match sub {
                commands::SettingsCommand::Menu => {
                    let show_images = shell.runtime_config().map_or(inspection.settings.show_images, |config| config.show_images);
                    shell.open_panel(settings_menu::root_panel(
                        show_images,
                        shell.shows_durations(),
                        crate::cli::tui_mode(),
                        settings_menu::QueueModes::saved(),
                    ));
                }
                commands::SettingsCommand::Show => {
                    let mut settings = inspection.settings.clone();
                    if let Some(config) = shell.runtime_config() {
                        settings.theme = config.theme.clone();
                        settings.show_images = config.show_images;
                    }
                    if let Some(control) = &inspection.cache_warming_control {
                        settings.cache_warming = control.cache_warming_mode();
                    }
                    let mut text = commands::settings_text(&settings);
                    text.push('\n');
                    text.push_str(&tui_mode_report());
                    text.push('\n');
                    text.push_str(&duration_report(shell));
                    shell.show_report_facts(
                        "Settings",
                        "Effective display, launch, and session settings",
                        text,
                    );
                }
                commands::SettingsCommand::TuiMode(None) => shell.notice(tui_mode_report()),
                commands::SettingsCommand::QueueMode(kind, None) => shell.notice(queue_mode_report(kind)),
                commands::SettingsCommand::Transport => shell.notice(format!(
                    "transport {} (declared by the {} route; not a user preference)",
                    inspection.settings.transport, inspection.settings.endpoint,
                )),
                commands::SettingsCommand::Padding => shell.notice(
                    "editor padding is compiled into the active theme layout; octet persists no padding override"
                        .to_owned(),
                ),
                commands::SettingsCommand::Theme(requested) => apply_active_theme(shell, requested, queue)?,
                commands::SettingsCommand::Images(None) => shell.notice(format!("inline images {}", if shell.runtime_config().is_some_and(|config| config.show_images) { "enabled" } else { "disabled" })),
                commands::SettingsCommand::Images(Some(enabled)) => {
                    let mut config = shell.runtime_config().cloned().context("display configuration is unavailable")?;
                    config.show_images = enabled;
                    shell.set_runtime_config(config);
                    push_pending_action(queue, PendingIdleAction::SyncImages(enabled));
                    shell.notice("image display updated; preference saves at the next idle boundary");
                }
                commands::SettingsCommand::Durations(None) => shell.notice(duration_report(shell)),
                commands::SettingsCommand::Durations(Some(enabled)) => {
                    let mut config = shell.runtime_config().cloned().context("display configuration is unavailable")?;
                    config.show_durations = Some(enabled);
                    shell.set_runtime_config(config);
                    push_pending_action(queue, PendingIdleAction::SyncDurations(enabled));
                }
                // Preferences apply the moment they are issued, mid-run or idle:
                // they are written now, and a delivery mode also reaches the
                // running turn through its control handle.
                commands::SettingsCommand::QueueMode(kind, Some(mode)) => {
                    save_queue_mode(shell, extensions, inspection.cache_warming_control.as_ref(), kind, mode).await;
                }
                commands::SettingsCommand::TuiMode(Some(mode)) => {
                    if let Some(write) = save_tui_mode(shell, extensions, mode).await {
                        push_pending_action(queue, PendingIdleAction::AcknowledgeTuiPreference(write));
                    }
                }
                commands::SettingsCommand::DefaultModel(None) => shell.notice(format!(
                    "default model for new sessions: {}",
                    inspection
                        .settings
                        .default_model
                        .as_deref()
                        .unwrap_or("(chosen at startup or by the session)")
                )),
                commands::SettingsCommand::DefaultModel(Some(id)) => {
                    save_default_model(shell, extensions, &inspection.catalog, id).await;
                }
                commands::SettingsCommand::DefaultReasoning(None) => shell.notice(format!(
                    "default reasoning: {}",
                    inspection.settings.reasoning
                )),
                commands::SettingsCommand::DefaultReasoning(Some(level)) => {
                    save_default_reasoning(shell, extensions, level).await;
                }
            }
        }
        Command::ScopedModels(sub) => {
            let mut available = inspection
                .catalog
                .models()
                .map(|spec| (spec.id.0.clone(), spec.endpoint.0.clone()))
                .collect::<Vec<_>>();
            available.sort();
            match sub {
                commands::ScopedModelsCommand::Show => shell.show_report_facts(
                    "Scoped models",
                    "Ordered model cycling scope",
                    commands::scoped_models_text(inspection.model_scope.as_deref(), &available),
                ),
                // Scope mutation owns the App's catalog-backed scope and the
                // shell's cycling list, so it queues for the idle boundary but
                // reports the decision immediately.
                mutation => {
                    push_pending_action(queue, PendingIdleAction::ScopedModels(mutation));
                    shell.notice("model scope change queued for the next idle boundary");
                }
            }
        }
        Command::Bash(escape) => {
            let prefix = if escape.excluded { "!!" } else { "!" };
            if !inspection.sandbox.process_execution_allowed() {
                shell.error("shell commands are disabled by --no-process/--no-shell".to_owned());
            } else if escape.command.trim().is_empty() {
                shell.notice(format!("usage: {prefix}<shell command>"));
            } else if !matches!(
                approve_shell_escape(shell, input, inspection.effect_policy, &escape.command)
                    .await?,
                ShellEscapeApproval::Approved
            ) {
                shell.error(format!("{prefix} command was not approved"));
            } else {
                extensions.notify_user_bash_all(&escape.command);
                shell.on_local_command_submitted(&format!("{prefix}{}", escape.command));
                let outcome = run_local_shell(
                    shell,
                    input,
                    &inspection.workspace,
                    &inspection.sandbox,
                    &escape.command,
                )
                .await?;
                if outcome.shutting_down {
                    // The drive loop owns the ordered shutdown (abort, drain,
                    // process-group cleanup); the escape only requests it.
                    shell.request_close();
                } else if let Some(refusal) = outcome.refusal {
                    shell.error(refusal);
                } else {
                    // The run owns the session writer, so the durable record is
                    // appended by the idle owner without breaking tool-result
                    // ordering; the context decision is fixed now.
                    push_pending_action(
                        queue,
                        PendingIdleAction::RecordShellEscape(commands::ShellEscapeRecord::new(
                            escape.command,
                            outcome.output,
                            outcome.exit_code,
                            escape.excluded,
                        )),
                    );
                    shell.notice(if escape.excluded {
                        "shell result recorded at the next idle boundary; excluded from model context"
                            .to_owned()
                    } else {
                        "shell result recorded at the next idle boundary; added to model context"
                            .to_owned()
                    });
                }
            }
        }
        Command::Exit => *quit_requested = true,
        Command::Unknown(text) => {
            if let Some(arguments) = subagents_command_arguments(&text, extensions) {
                push_pending_action(queue, PendingIdleAction::Subagents(arguments));
                shell.notice("subagent command queued for the next idle boundary");
                shell.render();
                return Ok(());
            }
            let name = split_prompt_invocation(&text).map_or("", |(name, _)| name);
            if name == "subagents" {
                // This reserved name is supplied by the first-party extension,
                // not a malformed built-in when its owner is absent.
                shell.error(if extensions.command_owner(name).is_some() {
                    "first-party subagent command is unavailable".into()
                } else {
                    format!("unknown command: {text}")
                });
            } else if commands::is_reserved_slash_command_name(name)
                && !extensions.shadows_native_command(name)
            {
                shell.error(format!("invalid syntax for built-in command: {text}"));
            } else if let Some(owner) = extensions.command_owner(name) {
                if name == "subagents" {
                    shell.error("first-party subagent command is unavailable".into());
                } else {
                    let arguments = split_prompt_invocation(&text)
                        .map_or("", |(_, arguments)| arguments)
                        .split_whitespace()
                        .map(str::to_owned)
                        .collect();
                    if extensions.active_commands.len() >= MAX_PENDING_IDLE_ACTIONS {
                        shell.notice_error(format!("extension {owner} command /{name} not started: too many active commands; retry when one finishes"));
                    } else if let Some(registered) =
                        extensions.registered_command_name(&owner, name)
                    {
                        // Native dispatch must cross the process boundary here: the
                        // adapter cannot undo a command held in the host's idle queue.
                        // Pi: packages/coding-agent/src/core/agent-session.ts:2120-2129,
                        // 2201-2225 executes extension commands before streaming input
                        // admission and treats a throwing handler as handled.
                        if let Some(command) = extensions.prepare_owned_command(
                            Some(&owner),
                            &registered,
                            arguments,
                            // This is concurrent with the response, not a modal
                            // attended action: retain the ordinary request budget.
                            false,
                            0,
                        ) {
                            // Pi getters follow the current branch, not the last
                            // idle publication (core/session-manager.ts:1480-1490).
                            // Only the active Run can obtain that history safely.
                            let command = if let Some(control) = &inspection.cache_warming_control {
                                command.with_run_history(control.clone())
                            } else {
                                command
                            };
                            extensions.active_commands.push((name.to_owned(), command));
                        } else {
                            shell.notice_error(format!("extension {owner} command /{name} unavailable; check /extensions status"));
                        }
                    }
                }
            } else if shell.has_prompt_template(name) {
                shell.queue_follow_up(ComposedInput::from_text(text));
                shell.notice("prompt template queued for expansion at the next idle boundary");
                return Ok(());
            } else {
                shell.error(format!("unknown command: {text}"));
            }
        }
        command => match queue_command(command, queue) {
            Ok(()) => shell.notice("command queued for the next idle boundary"),
            Err(error) => shell.error(error.to_string()),
        },
    }
    shell.render();
    Ok(())
}

/// Route one active-run submission through the shell-escape dispatcher when it
/// is a `!`/`!!` command.
///
/// Returns `false` for an ordinary prompt, which then takes the existing queue
/// or steer path unchanged. An escape is consumed here: it keeps the ordinary
/// process gate, approval, bounded capture, and context decision instead of
/// silently becoming model input.
#[allow(clippy::too_many_arguments)]
async fn dispatch_active_shell_escape<S>(
    composed: &ComposedInput,
    run: &mut Run<'_>,
    shell: &mut InteractiveShell,
    input: &mut S,
    executable_extensions: &mut crate::extensions::ExecutableExtensions,
    inspection: &ActiveRunInspection,
    goal_deadline: &mut Option<Instant>,
    queue: &mut VecDeque<PendingIdleAction>,
    quit_requested: &mut bool,
) -> anyhow::Result<bool>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    let Some(escape) = commands::BashEscape::parse(&composed.display_text) else {
        return Ok(false);
    };
    let context = run.context_snapshot();
    handle_active_command(
        shell,
        Command::Bash(escape),
        inspection,
        executable_extensions,
        &context,
        goal_deadline,
        |principal: &str, reference: &str| {
            run.open_delegated_session_reference(principal, reference)
                .map_err(Box::new)
        },
        input,
        queue,
        quit_requested,
        &mut extension_menu::State::default(),
    )
    .await?;
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn request_active_close(
    control: &RunControl,
    shell: &mut InteractiveShell,
    run_id: RunId,
    input_open: &mut bool,
    aborting: &mut bool,
    intents: &mut VecDeque<ControlIntent>,
    in_flight: &mut Option<ControlFuture>,
    quit_requested: &mut bool,
) {
    shell.request_close();
    *input_open = false;
    control.abort();
    *aborting = true;
    intents.clear();
    *in_flight = None;
    *quit_requested = true;
    shell.set_run_preparing(run_id, "cancelling");
    shell.render();
}

fn confirmation_action(tool_name: Option<&str>) -> &str {
    match tool_name {
        Some(name) if matches!(name, "bash" | "edit" | "write") => name,
        Some(_) => "extension",
        None => "tool",
    }
}

fn confirmation_notice(tool_name: Option<&str>, confirmed: bool) -> String {
    format!(
        "{} action {}",
        confirmation_action(tool_name),
        if confirmed { "approved" } else { "denied" }
    )
}

/// The fan-out seam the run driver uses to publish assistant message
/// boundaries without owning any batching decision.
trait MessageLifecycleSink {
    fn message_started(&mut self, message_id: &str);
    fn message_delta(&mut self, delta: &str);
    fn message_settled(&mut self, message_id: &str);
}

impl MessageLifecycleSink for crate::extensions::ExecutableExtensions {
    fn message_started(&mut self, message_id: &str) {
        self.notify_message_started_all(message_id);
    }

    fn message_delta(&mut self, delta: &str) {
        self.push_message_delta_all(delta);
    }

    fn message_settled(&mut self, message_id: &str) {
        self.notify_message_settled_all(message_id);
    }
}

/// Producer-side state for one assistant message boundary.
///
/// One boundary covers one logical model turn: the first streamed text
/// increment opens it, a provider retry keeps it open (the retry is the same
/// logical turn), and the turn's terminal event settles it. Deltas are handed
/// to the host verbatim; the host coalescer owns every batching and flush
/// decision, so this producer never opens a second batching layer and never
/// causes one host notification per streamed increment.
#[derive(Default)]
struct AssistantMessageLifecycle {
    sequence: u64,
    message_id: Option<String>,
}

impl AssistantMessageLifecycle {
    /// Fold one run event into the assistant message boundary.
    fn observe(&mut self, sink: &mut impl MessageLifecycleSink, event: &AgentEvent) {
        match event {
            AgentEvent::OutputDelta {
                channel: OutputChannel::Text,
                text,
            } => self.delta(sink, text),
            // The turn commit and any terminal run outcome close an open
            // boundary exactly once; settling an already-settled boundary is a
            // no-op, and a turn that never streamed text never opens one.
            AgentEvent::TurnFinished { .. } | AgentEvent::RunFinished { .. } => {
                self.settle(sink);
            }
            _ => {}
        }
    }

    /// Open the boundary on the first non-empty text increment, then forward
    /// the increment unchanged.
    fn delta(&mut self, sink: &mut impl MessageLifecycleSink, text: &str) {
        if text.is_empty() {
            return;
        }
        if self.message_id.is_none() {
            self.sequence += 1;
            let message_id = format!("assistant-{}", self.sequence);
            sink.message_started(&message_id);
            self.message_id = Some(message_id);
        }
        sink.message_delta(text);
    }

    /// Close the open boundary, if any.
    fn settle(&mut self, sink: &mut impl MessageLifecycleSink) {
        if let Some(message_id) = self.message_id.take() {
            sink.message_settled(&message_id);
        }
    }
}

/// Pending consent contains only bounded requests, never buffered Run events.
/// Dropping an unanswered interaction is fail-closed, including error paths.
struct ActiveToolInteraction {
    id: ToolCallId,
    tool: Option<String>,
    request: ActiveToolRequest,
}

enum ActiveToolRequest {
    Confirmation(octet_agent::tool::ToolConfirmation),
    Input(
        octet_agent::tool::ToolInputRequest,
        pickers::SecretInputBuffer,
    ),
}

impl Drop for ActiveToolInteraction {
    fn drop(&mut self) {
        match &self.request {
            ActiveToolRequest::Confirmation(request) => request.respond(false),
            ActiveToolRequest::Input(request, _) => request.cancel(),
        }
    }
}

impl ActiveToolInteraction {
    fn request_bytes(&self) -> usize {
        match &self.request {
            ActiveToolRequest::Confirmation(request) => request
                .prompt
                .len()
                .saturating_add(request.detail.as_ref().map_or(0, String::len))
                .saturating_add(request.technical_detail.as_ref().map_or(0, String::len)),
            ActiveToolRequest::Input(request, _) => request.prompt.len(),
        }
    }

    fn from_event(
        event: &AgentEvent,
        tools: &std::collections::HashMap<ToolCallId, (String, serde_json::Value)>,
    ) -> Option<Self> {
        let AgentEvent::ToolProgress { id, progress, .. } = event else {
            return None;
        };
        let request = match progress {
            ToolProgress::Confirmation(request) => ActiveToolRequest::Confirmation(request.clone()),
            ToolProgress::Input(request) => {
                ActiveToolRequest::Input(request.clone(), Default::default())
            }
            _ => return None,
        };
        Some(Self {
            id: id.clone(),
            tool: tools.get(id).map(|(name, _)| name.clone()),
            request,
        })
    }

    fn open(&self, shell: &mut InteractiveShell) {
        match &self.request {
            ActiveToolRequest::Confirmation(request) => {
                shell.set_terminal_permission_pending(true);
                Self::open_confirmation(request, shell);
            }
            ActiveToolRequest::Input(request, _) => {
                shell.begin_tool_input(&request.prompt, request.secret)
            }
        }
    }

    fn open_confirmation(
        request: &octet_agent::tool::ToolConfirmation,
        shell: &mut InteractiveShell,
    ) {
        let mut items = if request.default {
            vec!["Approve".into(), "Deny".into()]
        } else {
            vec!["Deny".into(), "Approve".into()]
        };
        if request.technical_detail.is_some() {
            items.push("Technical details".into());
        }
        let descriptions = vec![request.detail.clone(); items.len()];
        shell.open_panel(Panel::SelectList {
            surface: OrdinarySurfaceMetadata::new(request.prompt.clone()),
            items,
            descriptions,
            selected: 0,
            filter: String::new(),
            action: PanelAction::Confirmation,
        });
    }

    fn input(&mut self, shell: &mut InteractiveShell, event: &Event) -> bool {
        match &mut self.request {
            ActiveToolRequest::Confirmation(request) => {
                let cancelled = matches!(event, Event::Key(key) if key.kind == KeyEventKind::Press
                    && key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL));
                let result = if cancelled {
                    shell.close_panel();
                    Some((PanelResult::Cancel, PanelAction::Confirmation))
                } else {
                    shell.panel_input(event)
                };
                let Some((result, action)) = result else {
                    return false;
                };
                if matches!(action, PanelAction::ReadOnlyDocument) && !cancelled {
                    Self::open_confirmation(request, shell);
                    return false;
                }
                if matches!(result, PanelResult::Confirm(2)) {
                    if let Some(detail) = &request.technical_detail {
                        shell.open_panel(Panel::ReadOnlyDocument {
                            title: "Technical details · Esc to return".into(),
                            text: detail.clone().into(),
                            styled: false,
                            scroll_from_bottom: 0,
                        });
                        return false;
                    }
                }
                let confirmed = matches!(result, PanelResult::Confirm(index) if index < 2 && (index == 0) == request.default);
                request.respond(confirmed);
                let notice = confirmation_notice(self.tool.as_deref(), confirmed);
                if confirmed {
                    shell.notice_success(notice);
                } else {
                    shell.notice_error(notice);
                }
                true
            }
            ActiveToolRequest::Input(request, secret) => {
                use sexy_tui_rs::TextEditAction;

                let event = if request.secret {
                    event.clone()
                } else {
                    shell.tool_input_event(event)
                };
                match &event {
                    Event::Key(key)
                        if key.kind == KeyEventKind::Press && key.code == KeyCode::Enter =>
                    {
                        if shell.tool_input_overflowed() {
                            *secret = Default::default();
                            shell.clear_tool_input_value();
                            return false;
                        }
                        let answer = shell.end_tool_input();
                        let bytes = if request.secret {
                            secret.take()
                        } else {
                            answer
                                .expect("ordinary tool input has an editor")
                                .into_bytes()
                        };
                        request.respond(bytes);
                        return true;
                    }
                    Event::Key(key)
                        if key.kind == KeyEventKind::Press
                            && (key.code == KeyCode::Esc
                                || (key.code == KeyCode::Char('c')
                                    && key.modifiers.contains(KeyModifiers::CONTROL))) =>
                    {
                        *secret = Default::default();
                        shell.end_tool_input();
                        request.cancel();
                        shell.notice("interactive command input cancelled");
                        return true;
                    }
                    Event::Key(key)
                        if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
                    {
                        if request.secret {
                            match key.code {
                                KeyCode::Backspace => secret.backspace(),
                                KeyCode::Char(character)
                                    if !key.modifiers.intersects(
                                        KeyModifiers::CONTROL
                                            | KeyModifiers::ALT
                                            | KeyModifiers::SUPER,
                                    ) =>
                                {
                                    if secret.byte_len().saturating_add(character.len_utf8()) > 4096
                                    {
                                        shell.mark_tool_input_overflow();
                                    }
                                    secret.push(character);
                                }
                                _ => {}
                            }
                        } else {
                            let action = match key.code {
                                KeyCode::Backspace => Some(TextEditAction::Backspace),
                                KeyCode::Delete => Some(TextEditAction::Delete),
                                KeyCode::Left => Some(TextEditAction::Left),
                                KeyCode::Right => Some(TextEditAction::Right),
                                KeyCode::Up => Some(TextEditAction::Up),
                                KeyCode::Down => Some(TextEditAction::Down),
                                KeyCode::Home => Some(TextEditAction::Home),
                                KeyCode::End => Some(TextEditAction::End),
                                KeyCode::Char(character)
                                    if !key.modifiers.intersects(
                                        KeyModifiers::CONTROL
                                            | KeyModifiers::ALT
                                            | KeyModifiers::SUPER,
                                    ) =>
                                {
                                    Some(TextEditAction::Char(character))
                                }
                                _ => None,
                            };
                            if let Some(action) = action {
                                shell.edit_tool_input(action);
                            }
                        }
                    }
                    Event::Paste(paste) => {
                        if request.secret {
                            let bytes = paste.trim_end_matches(['\r', '\n']).len();
                            if secret.byte_len().saturating_add(bytes) > 4096 {
                                shell.mark_tool_input_overflow();
                            }
                            secret.extend_paste(paste);
                        } else {
                            shell.edit_tool_input(TextEditAction::Paste(paste.clone()));
                        }
                    }
                    Event::Resize(columns, rows) => shell.set_size(*columns, *rows),
                    _ => {}
                }
                false
            }
        }
    }
}

fn active_subagent_snapshot(
    extensions: &crate::extensions::ExecutableExtensions,
) -> Option<SubagentPickerSnapshot> {
    subagent_view_entries(extensions)
        .map(|(title, entries)| subagent_picker_snapshot(&title, &entries, Vec::new()))
}

fn active_subagent_panel(snapshot: &SubagentPickerSnapshot) -> SubagentPanel {
    SubagentPanel {
        node_ids: snapshot.node_ids.clone(),
        groups: snapshot.groups.clone(),
        collapsed: true,
        revealed_node: None,
        state_filter: None,
    }
}

fn open_active_subagent_list(
    shell: &mut InteractiveShell,
    extensions: &crate::extensions::ExecutableExtensions,
) -> bool {
    let Some(snapshot) =
        active_subagent_snapshot(extensions).filter(|snapshot| !snapshot.items.is_empty())
    else {
        shell.notice("No subagents for this session.");
        return false;
    };
    let action = PanelAction::SelectSubagent(active_subagent_panel(&snapshot));
    shell.open_panel(Panel::SelectList {
        surface: OrdinarySurfaceMetadata::new(snapshot.title),
        items: snapshot.items,
        descriptions: snapshot.descriptions,
        selected: 0,
        filter: String::new(),
        action,
    });
    true
}

fn refresh_active_subagent_list(
    shell: &mut InteractiveShell,
    extensions: &crate::extensions::ExecutableExtensions,
) {
    if let Some(snapshot) = active_subagent_snapshot(extensions) {
        let panel = active_subagent_panel(&snapshot);
        shell.refresh_subagent_panel(snapshot.title, snapshot.items, snapshot.descriptions, panel);
    }
}

fn open_active_subagent_document(
    shell: &mut InteractiveShell,
    extensions: &crate::extensions::ExecutableExtensions,
    run: &Run<'_>,
    id: &str,
    opening: bool,
) {
    // Re-resolve both the node and opaque principal/reference for every read;
    // a stale panel must never confer another generation's session authority.
    let entry = subagent_view_entries(extensions)
        .and_then(|(_, entries)| entries.into_iter().find(|entry| entry.node_id == id));
    let Some(entry) = entry else {
        if opening {
            shell.notice("subagent state changed; select it again to view");
            open_active_subagent_list(shell, extensions);
        } else {
            shell.update_read_only_document(
                "Subagent is no longer available to this owner; return to the list.".into(),
            );
        }
        return;
    };
    let text = match entry.session_reference.as_deref().and_then(|reference| {
        extensions
            .presentation_session_reference_principal(reference)
            .map(|principal| (principal, reference))
    }) {
        Some((principal, reference)) => {
            match run.open_delegated_session_reference(&principal, reference) {
                Ok(Some(session)) => delegated_session_text(
                    &session,
                    &shell.theme(),
                    shell.read_only_document_width(),
                    shell.verbose_tools(),
                )
                .unwrap_or_else(|error| {
                    crate::tui::view::sanitize_for_terminal(&format!(
                        "Failed to render delegated transcript: {error}"
                    ))
                }),
                Ok(None) => crate::tui::view::sanitize_for_terminal(&entry.fallback_detail),
                Err(error) => crate::tui::view::sanitize_for_terminal(&format!(
                    "Failed to open delegated transcript: {error}"
                )),
            }
        }
        None => crate::tui::view::sanitize_for_terminal(&entry.fallback_detail),
    };
    if opening {
        shell.open_panel(Panel::ReadOnlyDocument {
            title: format!("{} · read-only transcript", entry.label),
            text: text.into(),
            styled: true,
            scroll_from_bottom: 0,
        });
    } else {
        shell.update_read_only_document_styled(text);
    }
}

fn show_active_subagent_stop_result(shell: &mut InteractiveShell, result: anyhow::Result<String>) {
    match result {
        Ok(output) => shell.show_extension_output(
            "Subagent stop",
            format!("Stop request responded; terminal settlement is not confirmed. Check /subagents.\n\n{output}"),
        ),
        Err(error) => shell.error(format!("subagent stop not confirmed: {error}; check /subagents")),
    }
    shell.render();
}

/// Drive one active frozen-Agent run. Control sends are queued locally, and
/// their bounded sends are polled alongside input and the run stream. Channel
/// admission is not a delivery acknowledgement; only SteeringDelivered is.
#[allow(clippy::too_many_arguments)]
pub async fn drive_active_run<S>(
    run: &mut Run<'_>,
    control: &RunControl,
    shell: &mut InteractiveShell,
    input: &mut S,
    pending_actions: &mut VecDeque<PendingIdleAction>,
    quit_requested: &mut bool,
    max_cost_microdollars: Option<u64>,
    cost_warning_microdollars: Option<u64>,
    executable_extensions: &mut crate::extensions::ExecutableExtensions,
    made_tool_call: &mut bool,
    inspection: &ActiveRunInspection,
    goal_deadline: &mut Option<Instant>,
) -> anyhow::Result<HostRunOutcome>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    let run_id = shell
        .current_run_id()
        .ok_or_else(|| anyhow::anyhow!("cannot drive a run without presentation state"))?;
    executable_extensions.bind_pending_message_control(control);
    let mut intents = VecDeque::<ControlIntent>::new();
    let mut in_flight: Option<ControlFuture> = None;
    // Loop-owned, not spawned: dropping this future also drops the helper's
    // kill-on-drop child. No clipboard task can outlive the run.
    let mut clipboard: Option<Pin<Box<dyn Future<Output = Option<String>>>>> = None;
    let mut clipboard_gesture = None;
    let mut clipboard_revision = 0;
    let mut clipboard_fallback = None;
    let mut pending_reasoning: Option<ReasoningConfig> = None;
    // The cycle cursor is updated on keypress, not when the asynchronous control
    // send is admitted. Rapid Shift+Tab presses therefore each advance once.
    let mut selected_reasoning = inspection.reasoning.clone();
    let mut last_control_reasoning = inspection.reasoning.clone();
    let mut pending_reasoning_announce = true;
    // One pending latest choice and one bounded channel admission; never spawn
    // a control sender that could outlive the caller-driven run.
    type ReasoningSend =
        Pin<Box<dyn Future<Output = (ReasoningConfig, bool, Result<(), AgentError>)>>>;
    let mut reasoning_send: Option<ReasoningSend> = None;
    let mut aborting = false;
    let mut dispatch_queued = false;
    shell.settle_queued_follow_ups(false);
    let mut input_open = true;
    let mut last_run_cost = 0u64;
    let mut extension_tick = tokio::time::interval(Duration::from_millis(50));
    extension_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut tool_calls =
        std::collections::HashMap::<ToolCallId, (String, serde_json::Value)>::new();
    let mut assistant_message = AssistantMessageLifecycle::default();
    let mut interactions = VecDeque::<ActiveToolInteraction>::new();
    let mut extension_menu = extension_menu::State::default();
    let mut extension_collection: Option<extension_menu::OwnedCollection> = None;
    let mut subagents_open = false;
    let mut subagent_document = None::<String>;
    let mut subagent_refresh: Option<Pin<Box<dyn Future<Output = anyhow::Result<String>> + Send>>> =
        None;
    let mut subagent_refresh_error = None::<String>;
    // Each accepted control keeps its owned extension request until its response
    // arrives, even if the root finishes first. Never spawn a detached mutation.
    let mut subagent_stops = VecDeque::<SubagentStop>::new();
    let mut subagent_stop: Option<SubagentStop> = None;
    // Retain the root outcome while owned stop requests finish, using this same
    // input/event loop rather than a blocking drain or a detached mutation task.
    let mut settled_outcome = None;
    let mut update_check: Option<
        Pin<Box<dyn Future<Output = anyhow::Result<crate::update::UpdateStatus>>>>,
    > = None;
    let mut update_report_open = false;
    let remote_ui_wake = executable_extensions.remote_ui_wake();
    let mut modal_refresh = tokio::time::interval(Duration::from_secs(1));
    modal_refresh.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        if extension_menu.is_open()
            && !shell.panel_action_matches(|action| extension_menu.owns_action(action))
        {
            extension_menu.cancel();
            extension_collection = None;
        }
        executable_extensions.route_run_appends(run);
        executable_extensions.refresh_frontend_pending_messages(shell);
        executable_extensions.sync_editor_autocomplete(shell);
        if shell.set_pending_controls(model_controls::queue_labels(pending_actions)) {
            shell.render();
        }
        if settled_outcome.is_some() {
            // Ctrl+C can arrive after root settlement while a stop response is
            // pending. It must still revoke previously armed follow-up dispatch.
            if aborting && !dispatch_queued {
                shell.settle_queued_follow_ups(false);
            }
            if subagent_stop.is_none() && subagent_stops.is_empty() {
                return Ok(settled_outcome.take().expect("settled root outcome"));
            }
            if *quit_requested || shell.close_requested() {
                shell.error("subagent stop response interrupted by shutdown; check /subagents after restart".into());
                shell.render();
                return Ok(HostRunOutcome::shutdown());
            }
        }
        if aborting || shell.close_requested() {
            if extension_menu.is_open() {
                extension_menu.cancel();
                shell.close_panel();
            }
            extension_collection = None;
            clipboard = None;
            clipboard_gesture = None;
            clipboard_fallback = None;
            if !interactions.is_empty() {
                interactions.clear();
                shell.set_terminal_permission_pending(false);
                shell.close_panel();
                shell.set_tool_input_prompt(None);
            }
        }
        if shell.close_requested() && !*quit_requested {
            request_active_close(
                control,
                shell,
                run_id,
                &mut input_open,
                &mut aborting,
                &mut intents,
                &mut in_flight,
                quit_requested,
            );
        }
        if !aborting && in_flight.is_none() {
            if let Some(intent) = intents.pop_front() {
                let control = control.clone();
                in_flight = Some(Box::pin(async move {
                    match intent {
                        ControlIntent::SteerPrepared(prepared) => {
                            control.steer_retractable(prepared).await
                        }
                        ControlIntent::FinishNow(text) => control.finish_now(text).await,
                    }
                }));
            }
        }

        if !aborting && reasoning_send.is_none() {
            if let Some(reasoning) = pending_reasoning.take() {
                let announce = pending_reasoning_announce;
                let control = control.clone();
                reasoning_send = Some(Box::pin(async move {
                    let result = control.set_reasoning(reasoning.clone()).await;
                    (reasoning, announce, result)
                }));
            }
        }
        if aborting {
            pending_reasoning = None;
            reasoning_send = None;
        }
        if subagent_stop.is_none() {
            subagent_stop = subagent_stops.pop_front();
        }

        let composer_input_ready = executable_extensions.composer_input_ready(shell);
        tokio::select! {
            biased;
            _ = crate::tui::terminal::wait_for_shutdown_signal() => {
                drop(clipboard.take());
                control.abort();
                *quit_requested = true;
                shell.restore_queued_steering();
                shell.set_run_preparing(run_id, "shutting down");
                shell.render();
                octet_agent::extension_process::terminate_bash_process_groups(
                    Duration::from_millis(400),
                )
                .await;
                return Ok(HostRunOutcome::shutdown());
            }
            (index, event) = async {
                let futures: Vec<_> = executable_extensions.active_commands.iter_mut()
                    .map(|(_, command)| Box::pin(command.next_event())).collect();
                let (event, index, _) = futures_util::future::select_all(futures).await;
                (index, event)
            }, if !executable_extensions.active_commands.is_empty() => {
                let (name, mut command) = executable_extensions.active_commands.remove(index);
                let extension = command.extension_name().to_owned();
                let dialogs = executable_extensions.lifecycle_snapshot();
                let mut frontend = InteractiveExtensionConfirmations {
                    shell, input, dialogs: &dialogs, input_retired: !input_open,
                };
                let settled = matches!(event, crate::extensions::OwnedCommandEvent::Settled);
                let failure = command.handle_event(event, executable_extensions, &mut frontend).await.err();
                if settled || failure.is_some() {
                    let result = command.finish(executable_extensions, &mut frontend, failure).await;
                    show_live_extension_result(shell, &extension, &name, result);
                } else {
                    executable_extensions.active_commands.insert(index, (name, command));
                }
            }
            result = futures_util::future::OptionFuture::from(extension_collection.as_mut().map(|collection| collection.future.as_mut())), if extension_collection.is_some() => {
                extension_collection = None;
                if let Some(completion) = result {
                    extension_menu.complete(completion, executable_extensions, shell);
                    shell.render();
                }
            }
            result = futures_util::future::OptionFuture::from(reasoning_send.as_mut().map(|f| f.as_mut())), if reasoning_send.is_some() => {
                reasoning_send = None;
                if let Some((reasoning, announce, result)) = result {
                    match result {
                        Ok(()) => {
                            last_control_reasoning = reasoning.clone();
                            let label = reasoning_label(&reasoning);
                            if selected_reasoning == reasoning && announce {
                                shell.set_identity(
                                    inspection.provider_label(),
                                    &inspection.model.spec.id.0,
                                    &format!("{label} (queued)"),
                                );
                                shell.notice(format!("thinking: {label} · next turn"));
                            }
                        }
                        Err(error) if selected_reasoning == reasoning => {
                            selected_reasoning = last_control_reasoning.clone();
                            pending_actions.retain(|action| !matches!(action, PendingIdleAction::ActiveThinkingSelection(choice) | PendingIdleAction::ExtensionActiveThinking { reasoning: choice, .. } if choice == &reasoning));
                            if last_control_reasoning != inspection.reasoning {
                                stage_active_thinking(pending_actions, &last_control_reasoning);
                            }
                            let label = reasoning_label(&last_control_reasoning);
                            let display = if last_control_reasoning != inspection.reasoning {
                                format!("{label} (queued)")
                            } else {
                                label
                            };
                            shell.set_identity(
                                inspection.provider_label(),
                                &inspection.model.spec.id.0,
                                &display,
                            );
                            shell.error(format!("thinking unchanged: {error}"));
                        }
                        Err(_) => {}
                    }
                }
                shell.render();
            }
            result = futures_util::future::OptionFuture::from(clipboard.as_mut().map(|f| f.as_mut())), if clipboard.is_some() => {
                clipboard = None;
                // A background extension can replace the composer without an
                // InputAction. Fence completion as well as explicit handoffs.
                clipboard_fallback = settle_active_clipboard_read(
                    shell, clipboard_revision, result.flatten(), clipboard_gesture.take(),
                );
            }
            result = futures_util::future::OptionFuture::from(in_flight.as_mut().map(|f| f.as_mut())), if in_flight.is_some() => {
                // A run may have ended before a pending control was delivered.
                // That error is harmless; no detached send survives this loop.
                let _ = result;
                in_flight = None;
            }
            result = futures_util::future::OptionFuture::from(update_check.as_mut().map(|future| future.as_mut())), if update_check.is_some() => {
                update_check = None;
                if let Some(result) = result {
                    match result {
                        Ok(status) => {
                            let text = match status {
                                crate::update::UpdateStatus::Available { .. } => format!("{status}\n\nRun `octet update` to install."),
                                status => status.to_string(),
                            };
                            if update_report_open && interactions.is_empty() && !shell.has_panel() {
                                shell.show_overlay_text(text);
                            } else { shell.notice(text); }
                        }
                        Err(error) => shell.error(format!("update check failed: {error}")),
                    }
                }
                shell.render();
            }
            result = futures_util::future::OptionFuture::from(subagent_stop.as_mut().map(|future| future.as_mut())), if subagent_stop.is_some() => {
                subagent_stop = None;
                if let Some(result) = result {
                    show_active_subagent_stop_result(shell, result);
                }
            }
            result = futures_util::future::OptionFuture::from(subagent_refresh.as_mut().map(|future| future.as_mut())), if subagent_refresh.is_some() => {
                subagent_refresh = None;
                let error = result.and_then(Result::err).map(|error| format!("subagent view live refresh failed; showing the last accepted state: {error}"));
                if error != subagent_refresh_error {
                    if let Some(error) = error.as_ref() {
                        executable_extensions.record_subagent_refresh_error(error);
                    }
                    subagent_refresh_error = error;
                }
                apply_extension_background(shell, executable_extensions);
                if subagents_open && subagent_document.is_none() && interactions.is_empty() {
                    refresh_active_subagent_list(shell, executable_extensions);
                }
                shell.render();
            }
            _ = modal_refresh.tick(), if subagents_open && interactions.is_empty() => {
                if subagent_refresh.is_none() { subagent_refresh = executable_extensions.subagent_status_check(); }
                if let Some(id) = subagent_document.as_deref() {
                    open_active_subagent_document(shell, executable_extensions, run, id, false);
                } else { refresh_active_subagent_list(shell, executable_extensions); }
                shell.render();
            }
            _ = crate::extensions::remote_ui::notified(&remote_ui_wake) => {
                if apply_extension_background(shell, executable_extensions) { shell.render(); }
            }
            _ = extension_tick.tick() => {
                if let Some(request) = executable_extensions.next_model_control_request() {
                    if let Some(reasoning) = model_controls::admit_busy_control(
                        request, executable_extensions, inspection, pending_actions, shell, aborting,
                    ) {
                        selected_reasoning = reasoning.clone();
                        pending_reasoning = Some(reasoning);
                        pending_reasoning_announce = true;
                    }
                    shell.set_pending_controls(model_controls::queue_labels(pending_actions));
                    shell.render();
                }
                if apply_extension_background(shell, executable_extensions) {
                    shell.render();
                }
                deliver_extension_messages_to_run(shell, control, &mut intents);
            }
            incoming = async {
                if let Some(event) = clipboard_fallback.take() {
                    (Some(Ok(event)), true)
                } else if composer_input_ready {
                    (None, false)
                } else {
                    (input.next().await, false)
                }
            }, if input_open => {
                let (maybe, clipboard_replay) = incoming;
                let maybe = if composer_input_ready && maybe.is_none() {
                    let Some(event) = executable_extensions.take_ready_composer_event(shell) else { continue; };
                    Some(Ok(event))
                } else { maybe };
                let event = match maybe {
                    Some(Ok(event)) => event,
                    Some(Err(error)) => {
                        control.abort();
                        shell.fail_run(run_id, format!("terminal input failed: {error}"));
                        return Err(error.into());
                    }
                    None => {
                        // A fused/closed stream is immediately ready forever.
                        // Disable this select branch after the first EOF so it
                        // cannot starve the Agent's terminal RunFinished event.
                        input_open = false;
                        control.abort();
                        aborting = true;
                        intents.clear();
                        in_flight = None;
                        shell.set_run_preparing(run_id, "cancelling");
                        shell.render();
                        *quit_requested = true;
                        continue;
                    }
                };
                if !clipboard_replay && executable_extensions.route_remote_ui_event(shell, &event, true) {
                    continue;
                }
                if clipboard_replay {
                    // A higher-priority branch may have changed ownership since
                    // the failed read settled on the preceding select iteration.
                    let editor = shell.extension_editor_snapshot();
                    if !editor.focused || editor.revision != clipboard_revision {
                        continue;
                    }
                }
                // Search owns its query before any extension or clipboard
                // admission; pasted paths/text must not become composer input.
                if !clipboard_replay && interactions.is_empty() && !shell.has_panel() && shell.intercept_transcript_input(&event) {
                    continue;
                }
                if !clipboard_replay {
                    observe_extension_terminal_event(executable_extensions, &event);
                }
                if !clipboard_replay && matches!(&event, Event::Key(key) if keymap::is_close_key(key)) {
                    request_active_close(
                        control,
                        shell,
                        run_id,
                        &mut input_open,
                        &mut aborting,
                        &mut intents,
                        &mut in_flight,
                        quit_requested,
                    );
                    continue;
                }
                // Tool consent preempts ordinary inspection. No provider events are
                // buffered by a modal and no request can hide behind a report.
                if let Some(interaction) = interactions.front_mut().filter(|_| !clipboard_replay) {
                    if interaction.input(shell, &event) {
                        interactions.pop_front();
                        shell.set_terminal_permission_pending(false);
                        if let Some(next) = interactions.front() { next.open(shell); }
                    }
                    shell.render();
                    continue;
                }
                if !clipboard_replay && shell.has_panel() {
                    // Ctrl+C remains draft-sensitive even while an ordinary picker
                    // owns navigation. Escape only dismisses that picker.
                    if matches!(&event, Event::Key(key) if key.kind == KeyEventKind::Press
                        && key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL)) {
                        if !shell.pending().is_empty() {
                            clipboard = None;
                            clipboard_gesture = None;
                            shell.clear_editor();
                        } else {
                            control.abort(); aborting = true;
                            intents.clear(); in_flight = None;
                            shell.close_panel(); subagents_open = false; subagent_document = None;
                            shell.set_run_preparing(run_id, "cancelling");
                        }
                        shell.render(); continue;
                    }
                    if subagents_open && subagent_document.is_none()
                        && matches!(&event, Event::Key(key) if key.kind == KeyEventKind::Press
                            && key.code == KeyCode::Char('x') && key.modifiers == KeyModifiers::CONTROL)
                    {
                        let target = shell
                            .selected_subagent_node()
                            .and_then(|node| subagent_stop_target(executable_extensions, &node));
                        if let Some(target) = target {
                            if subagent_stops.len() + usize::from(subagent_stop.is_some()) >= 8 {
                                shell.error("subagent stop queue is full; retry after a response".into());
                            } else if aborting || *quit_requested || shell.close_requested() {
                                shell.error("subagent stop not admitted while closing".into());
                            } else {
                                match executable_extensions.subagent_stop_control(target, &inspection.resource_owner) {
                                    Ok(stop) => {
                                        subagent_stops.push_back(stop);
                                        shell.notice("subagent stop queued; waiting for the owner-bound response (not terminal settlement)");
                                    }
                                    Err(error) => shell.error(format!("subagent stop not admitted: {error}")),
                                }
                            }
                        } else {
                            shell.error("the selected worker is not running".into());
                        }
                        shell.render();
                        continue;
                    }
                    if let Some((result, action)) = shell.panel_input(&event) {
                        if extension_menu.owns_action(&action) {
                            extension_collection = None;
                            match result {
                                PanelResult::Cancel => extension_menu.back(shell),
                                PanelResult::Confirm(index) => {
                                    let selection = extension_menu.select(index, executable_extensions, shell);
                                    extension_collection = selection.collection;
                                    if let Some(effect) = selection.effect {
                                        if aborting || *quit_requested || shell.close_requested() {
                                            shell.error("extension action not admitted while closing".into());
                                        } else if pending_actions.len() >= MAX_PENDING_IDLE_ACTIONS {
                                            shell.error("command queue is full; extension unchanged".into());
                                        } else {
                                            push_pending_action(pending_actions, PendingIdleAction::ExtensionMenuEffect(Box::new(effect)));
                                            shell.notice("extension action queued; it runs when the current response finishes");
                                        }
                                    }
                                }
                                PanelResult::Select(_) => {}
                            }
                            shell.render();
                            continue;
                        }
                        match (result, action) {
                            (PanelResult::Confirm(index), PanelAction::SelectGroupedModel { models, .. }) => {
                                if let Some(id) = models.get(index) {
                                    if pending_actions.len() >= MAX_PENDING_IDLE_ACTIONS {
                                        shell.error("command queue is full; model unchanged".into());
                                    } else {
                                        push_pending_action(pending_actions, PendingIdleAction::ChangeModel(id.clone()));
                                        shell.notice("model change queued for the next idle boundary");
                                    }
                                }
                            }
                            (PanelResult::Confirm(index), PanelAction::SelectTheme { keys, previews }) => {
                                if let (Some(key), Some(theme)) = (keys.get(index), previews.get(index)) {
                                    if pending_actions.len() >= MAX_PENDING_IDLE_ACTIONS {
                                        shell.error("command queue is full; theme unchanged".into());
                                    } else if let Err(error) = apply_active_theme_snapshot(shell, key.clone(), theme.clone(), pending_actions) {
                                        shell.error(error.to_string());
                                    }
                                }
                            }
                            (PanelResult::Confirm(index), PanelAction::SelectSettings(commands)) => {
                                if let Some(sub) = commands.get(index).cloned() {
                                    let show_images = shell.runtime_config().map_or(inspection.settings.show_images, |config| config.show_images);
                                    if !open_settings_destination(shell, &sub, &inspection.catalog, &inspection.model, inspection.subagents_available, show_images, crate::cli::tui_mode()) {
                                        let command = Command::Settings(sub);
                                        if active_command_needs_idle_slot(&command) && pending_actions.len() >= MAX_PENDING_IDLE_ACTIONS {
                                            shell.error("command queue is full; setting unchanged".into());
                                        } else {
                                            let context = run.context_snapshot();
                                            if let Err(error) = handle_active_command(
                                                shell, command, inspection, executable_extensions, &context,
                                                goal_deadline, |principal: &str, reference: &str| {
                                                    run.open_delegated_session_reference(principal, reference).map_err(Box::new)
                                                }, input, pending_actions, quit_requested, &mut extension_menu,
                                            ).await {
                                                shell.error(format!("settings change failed: {error}"));
                                            }
                                        }
                                    }
                                }
                            }
                            (PanelResult::Confirm(index), PanelAction::SelectThinking(levels)) => {
                                if let Some(level) = levels.get(index) {
                                    let reasoning = match requested_thinking_to_reasoning(*level,
                                        &inspection.model, inspection.subagents_available) {
                                        Ok(reasoning) => reasoning,
                                        Err(error) => {
                                            shell.error(format!("thinking unchanged: {error}"));
                                            shell.render();
                                            continue;
                                        }
                                    };
                                    if inspection.model.responses_features().reasoning_effort_updates && !aborting && model_controls::can_apply_reasoning_at_response(pending_actions) {
                                        if !stage_active_thinking(pending_actions, &reasoning) {
                                            shell.error("command queue is full; thinking unchanged".into());
                                            shell.render();
                                            continue;
                                        }
                                        pending_reasoning = Some(reasoning.clone());
                                        pending_reasoning_announce = true;
                                    } else if !stage_idle_thinking(pending_actions, *level) {
                                        shell.error("command queue is full; thinking unchanged".into());
                                        shell.render();
                                        continue;
                                    }
                                    selected_reasoning = reasoning.clone();
                                    shell.set_identity(inspection.provider_label(), &inspection.model.spec.id.0,
                                        &format!("{} (queued)", reasoning_label(&reasoning)));
                                } else if let Some(surface) = codex_context_surface(&inspection.model) {
                                    open_active_codex_context(shell, &surface);
                                }
                            }
                            (result, PanelAction::ProviderSetup(kind)) if kind.first().is_some_and(|kind| kind == "codex-context") => {
                                if matches!(result, PanelResult::Confirm(1)) {
                                    if let Some(surface) = codex_context_surface(&inspection.model) {
                                        if let Some(target) = surface.raise_target() {
                                            match surface.raise(target) {
                                                Ok(window) => shell.notice(format!("Codex context window raise to {window} tokens accepted: {}", surface.raise_instruction(target))),
                                                Err(reason) => shell.error(format!("Codex context window unchanged at {} tokens: {reason}", surface.effective_window())),
                                            }
                                        }
                                    }
                                }
                                open_active_thinking(shell, inspection);
                            }
                            (PanelResult::Confirm(index), PanelAction::SelectSubagent(panel)) => {
                                subagent_document = panel.node_ids.get(index).cloned();
                                if let Some(id) = subagent_document.as_deref() {
                                    open_active_subagent_document(shell, executable_extensions, run, id, true);
                                }
                            }
                            (_, PanelAction::ReadOnlyDocument) if subagents_open => {
                                subagent_document = None;
                                open_active_subagent_list(shell, executable_extensions);
                            }
                            _ => { subagents_open = false; subagent_document = None; }
                        }
                    }
                    shell.preview_highlighted_theme();
                    shell.render();
                    continue;
                }
                if shell.has_overlay() {
                    let footer_cancel = shell.footer_report_cancel(&event);
                    match event {
                        Event::Mouse(_) if !footer_cancel => continue,
                        Event::Resize(columns, rows) => {
                            shell.set_size(columns, rows);
                            shell.render();
                            continue;
                        }
                        _ => match shell.overlay_input(&event) {
                            OverlayInputResult::Consumed => {
                                shell.render();
                                continue;
                            }
                            OverlayInputResult::Closed => {
                                update_report_open = false;
                                shell.clear_error();
                                shell.render();
                                continue;
                            }
                            OverlayInputResult::Legacy => {
                                update_report_open = false;
                                shell.close_overlay();
                                shell.clear_error();
                                shell.render();
                                continue;
                            }
                        },
                    }
                }
                if (!clipboard_replay).then(|| executable_extensions.dispatch_shortcut_for_event(&event)).flatten().is_some() {
                    // As at idle, only actual shortcut results belong in the transcript.
                    continue;
                }
                // Keep polling input and the run while a native helper waits.
                // Coalesce held/repeated gestures to one bounded read.
                if !clipboard_replay && matches!(&event, Event::Key(key) if is_clipboard_paste_key(key)) {
                    if !aborting && clipboard.is_none() {
                        clipboard_revision = shell.extension_editor_snapshot().revision;
                        clipboard = Some(Box::pin(clipboard_read::read_text()));
                        clipboard_gesture = Some(event);
                    }
                    continue;
                }
                let action = match shell.translate_input(Some(event), true) {
                    InputAction::SlashMenu(action) => {
                        if shell.slash_menu(action) {
                            InputAction::Command(shell.pending())
                        } else {
                            shell.render();
                            continue;
                        }
                    }
                    action => action,
                };
                // These actions consume or replace the draft that admitted the
                // read. Its eventual text must not enter the next composer.
                if matches!(&action, InputAction::Queue(_) | InputAction::Steer(_)
                    | InputAction::Command(_) | InputAction::EditQueued | InputAction::ClearEditor)
                {
                    clipboard = None;
                    clipboard_gesture = None;
                }
                match action {
                    InputAction::CompletePath => {
                        if executable_extensions.accept_editor_autocomplete(shell) {
                            shell.render();
                        } else if !executable_extensions
                            .request_editor_autocomplete(shell.extension_editor_snapshot())
                        {
                            shell.complete_path();
                            shell.render();
                        }
                    }
                    InputAction::Abort | InputAction::DispatchQueued => {
                        // Ctrl+C always revokes an earlier Escape dispatch;
                        // Escape cannot arm a cancellation already requested by Ctrl+C.
                        if matches!(action, InputAction::Abort) || !aborting {
                            dispatch_queued = matches!(action, InputAction::DispatchQueued);
                        }
                        control.abort();
                        // A steer send can be waiting for acknowledgement or
                        // still be only a local intent. Stop dispatching both,
                        // then let SteeringDelivered/RunFinished settle which
                        // entries became durable before restoring the rest.
                        aborting = true;
                        intents.clear();
                        in_flight = None;
                        shell.set_run_preparing(run_id, "cancelling");
                        shell.render();
                    }
                    InputAction::EditQueued => {
                        shell.edit_queued_message();
                        shell.render();
                    }
                    InputAction::ClearEditor => {
                        shell.clear_editor();
                        shell.render();
                    }
                    InputAction::Queue(_) => {
                        if !aborting {
                            if commands::BashEscape::parse(&shell.pending()).is_some() && pending_actions.len() >= MAX_PENDING_IDLE_ACTIONS {
                                shell.error("command queue is full; draft and attachments retained".into());
                                shell.render();
                                continue;
                            }
                            if shell.queued_follow_up_len() >= MAX_PENDING_IDLE_ACTIONS {
                                shell.error("follow-up queue is full; draft and attachments retained".into());
                                shell.render();
                                continue;
                            }
                            let composed = shell.drain_composed();
                            if !dispatch_active_shell_escape(
                                &composed,
                                run,
                                shell,
                                input,
                                executable_extensions,
                                inspection,
                                goal_deadline,
                                pending_actions,
                                quit_requested,
                            )
                            .await?
                            {
                                shell.queue_follow_up(composed);
                            }
                        }
                        shell.render();
                    }
                    InputAction::Steer(_) => {
                        if !aborting {
                            if commands::BashEscape::parse(&shell.pending()).is_some() && pending_actions.len() >= MAX_PENDING_IDLE_ACTIONS {
                                shell.error("command queue is full; draft and attachments retained".into());
                                shell.render();
                                continue;
                            }
                            let composed = shell.drain_composed();
                            if !composed.is_empty()
                                && !dispatch_active_shell_escape(
                                    &composed,
                                    run,
                                    shell,
                                    input,
                                    executable_extensions,
                                    inspection,
                                    goal_deadline,
                                    pending_actions,
                                    quit_requested,
                                )
                                .await?
                            {
                                // Reserve synchronously before publishing a shell receipt.
                                // A full/ended control queue has accepted no payload, so its
                                // editable projection returns directly to the composer instead
                                // of becoming a stale FIFO entry ahead of later steering.
                                let ComposedInput {
                                    display_text,
                                    transcript_text,
                                    parts,
                                    attachments,
                                    ..
                                } = composed;
                                match control.prepare_steer(parts) {
                                    Ok((prepared, receipt)) => {
                                        shell.queue_retractable_steering(
                                            receipt,
                                            transcript_text,
                                            display_text,
                                            attachments,
                                        );
                                        intents.push_back(ControlIntent::SteerPrepared(prepared));
                                    }
                                    Err(error) => {
                                        shell.restore_unqueued_steering(display_text, attachments);
                                        shell.error(format!("could not queue steering: {error}"));
                                    }
                                }
                            }
                        }
                        shell.render();
                    }

                    InputAction::Command(text) if text.starts_with("/skill:") => {
                        // Selecting a skill from the slash popup emits Command
                        // even though its invocation is an ordinary prompt.
                        // Keep the same follow-up path as typed Enter while a
                        // run owns the agent; expansion happens at admission.
                        if !aborting {
                            if shell.queued_follow_up_len() >= MAX_PENDING_IDLE_ACTIONS {
                                shell.error("follow-up queue is full; draft and attachments retained".into());
                                shell.render();
                                continue;
                            }
                            let composed = shell.drain_composed();
                            shell.queue_follow_up(composed);
                        }
                        shell.render();
                    }
                    InputAction::Command(text) => {
                        if aborting && matches!(commands::parse(&text), Command::Answer(_)) {
                            shell.notice("run is settling · answer request kept in the draft");
                            shell.render();
                            continue;
                        }
                        let parsed = executable_extensions.parse_command(&text);
                        let prompt_template = match &parsed {
                            Command::Prompt(Some(_)) => true,
                            Command::Unknown(text) => split_prompt_invocation(text).is_some_and(|(name, _)| {
                                !commands::is_reserved_slash_command_name(name)
                                    && executable_extensions.command_owner(name).is_none()
                                    && shell.has_prompt_template(name)
                            }),
                            _ => false,
                        };
                        if prompt_template && shell.queued_follow_up_len() >= MAX_PENDING_IDLE_ACTIONS {
                            shell.error("follow-up queue is full; draft and attachments retained".into());
                            shell.render();
                            continue;
                        }
                        let live_subagent_control = match &parsed {
                            Command::Unknown(text) => subagents_command_arguments(text, executable_extensions).is_some_and(|args| subagent_list_requested(&args) || matches!(args.as_slice(), [action, _] if action == "stop")),
                            _ => false,
                        };
                        let live_thinking = matches!(&parsed, Command::Thinking(Some(_))) && inspection.model.responses_features().reasoning_effort_updates && !aborting && model_controls::can_apply_reasoning_at_response(pending_actions);
                        let replaces_thinking = matches!(&parsed, Command::Thinking(Some(_))) && (
                            (live_thinking && pending_actions.iter().any(model_controls::is_active_thinking))
                            || matches!(pending_actions.back(), Some(PendingIdleAction::ChangeThinking(_)
                                | PendingIdleAction::ChangeThinkingLevel(_) | PendingIdleAction::ActiveThinkingSelection(_)))
                        );
                        let live_extension = matches!(&parsed, Command::Unknown(text)
                            if split_prompt_invocation(text).is_some_and(|(name, _)| name != "subagents" && executable_extensions.command_owner(name).is_some()));
                        if live_extension && executable_extensions.active_commands.len() >= MAX_PENDING_IDLE_ACTIONS {
                            shell.notice_error("extension command capacity reached; draft retained, retry when a command finishes");
                            shell.render();
                            continue;
                        }
                        if active_command_needs_idle_slot(&parsed) && !live_extension && !prompt_template && !live_subagent_control && !replaces_thinking && pending_actions.len() >= MAX_PENDING_IDLE_ACTIONS {
                            shell.error("command queue is full; draft and attachments retained".into());
                            shell.render();
                            continue;
                        }
                        let command = executable_extensions.parse_command(&shell.consume_command_text(text));
                        if let Command::Thinking(Some(level)) = &command {
                            let requested = ThinkingLevel::parse(level).and_then(|level| requested_thinking_to_reasoning(
                                level, &inspection.model, inspection.subagents_available,
                            ).map(|reasoning| (level, reasoning)));
                            match requested {
                                Err(error) => { shell.error(error.to_string()); shell.render(); continue; }
                                Ok((_, reasoning)) if inspection.model.responses_features().reasoning_effort_updates && !aborting && model_controls::can_apply_reasoning_at_response(pending_actions) => {
                                    if !stage_active_thinking(pending_actions, &reasoning) {
                                        shell.error("command queue is full; thinking unchanged".into());
                                        shell.render();
                                        continue;
                                    }
                                    selected_reasoning = reasoning.clone();
                                    shell.set_identity(inspection.provider_label(), &inspection.model.spec.id.0,
                                        &format!("{} (queued)", reasoning_label(&reasoning)));
                                    pending_reasoning = Some(reasoning);
                                    pending_reasoning_announce = true;
                                    shell.render();
                                    continue;
                                }
                                Ok((level, reasoning)) => {
                                    if stage_idle_thinking(pending_actions, level) {
                                        selected_reasoning = reasoning.clone();
                                        shell.set_identity(inspection.provider_label(), &inspection.model.spec.id.0,
                                            &format!("{} (queued)", reasoning_label(&reasoning)));
                                        shell.notice(format!("thinking: {} · next turn", reasoning_label(&reasoning)));
                                    } else {
                                        shell.error("command queue is full; thinking unchanged".into());
                                    }
                                    shell.render();
                                    continue;
                                }
                            }
                        }
                        let was_quit = matches!(command, Command::Exit);
                        if matches!(command, Command::Update) {
                            if update_check.is_none() { update_check = Some(Box::pin(crate::update::check())); }
                            update_report_open = true;
                            shell.show_overlay_text("Checking for updates…".into());
                            shell.render();
                            continue;
                        }
                        if let Command::Answer(instruction) = &command {
                            if !aborting {
                                let composed = answer_now_input(instruction.clone());
                                shell.queue_steering(&composed);
                                intents.push_back(ControlIntent::FinishNow(
                                    composed.into_user_input(),
                                ));
                                shell.notice(
                                    "answer requested · tools disabled at the next safe boundary",
                                );
                            }
                            shell.render();
                            continue;
                        }
                        if let Command::Unknown(text) = &command {
                            if let Some(arguments) = subagents_command_arguments(text, executable_extensions) {
                                if subagent_list_requested(&arguments) {
                                    subagents_open = open_active_subagent_list(shell, executable_extensions);
                                    subagent_document = None;
                                    shell.render();
                                    continue;
                                }
                                if let [action, target] = arguments.as_slice() {
                                    if action == "stop" {
                                        if subagent_stops.len() + usize::from(subagent_stop.is_some()) >= 8 {
                                            shell.error("subagent stop queue is full; retry after a response".into());
                                        } else if aborting || *quit_requested || shell.close_requested() {
                                            shell.error("subagent stop not admitted while closing".into());
                                        } else {
                                            match executable_extensions.subagent_stop_control(target.clone(), &inspection.resource_owner) {
                                                Ok(stop) => {
                                                    subagent_stops.push_back(stop);
                                                    shell.notice("subagent stop queued; waiting for the owner-bound response (not terminal settlement)");
                                                }
                                                Err(error) => shell.error(format!("subagent stop not admitted: {error}")),
                                            }
                                        }
                                        shell.render();
                                        continue;
                                    }
                                }
                            }
                        }
                        extension_collection = None;
                        let context = run.context_snapshot();
                        if let Err(error) = handle_active_command(
                            shell,
                            command,
                            inspection,
                            executable_extensions,
                            &context,
                            goal_deadline,
                            |principal: &str, reference: &str| {
                                run.open_delegated_session_reference(principal, reference).map_err(Box::new)
                            },
                            input,
                            pending_actions,
                            quit_requested,
                            &mut extension_menu,
                        )
                        .await
                        {
                            shell.error(format!("command failed: {error}"));
                        }
                        if was_quit {
                            control.abort();
                            aborting = true;
                            intents.clear();
                            in_flight = None;
                            shell.set_run_preparing(run_id, "cancelling");
                            shell.render();
                        }
                    }
                    InputAction::CompleteSlashCommand => {
                        shell.complete_slash_command();
                        shell.render();
                    }
                    InputAction::Edit(action) => {
                        shell.apply_edit(action);
                        shell.render();
                    }
                    InputAction::Resize(columns, rows) => {
                        shell.set_size(columns, rows);
                        shell.render();
                    }
                    InputAction::Scroll(direction) => {
                        shell.scroll(direction);
                        shell.render();
                    }
                    InputAction::ScrollLines(direction) => {
                        shell.scroll_lines(direction);
                        shell.render();
                    }
                    InputAction::JumpToTail => {
                        shell.jump_to_tail();
                        shell.render();
                    }
                    InputAction::SelectAllTranscript => {
                        shell.select_all_transcript();
                        shell.render();
                    }
                    InputAction::CopyTranscriptSelection => {
                        if shell.copy_selected_plain_text().is_some() {
                            shell.notice("copied to clipboard");
                        }
                        shell.render();
                    }
                    InputAction::TranscriptPointer(gesture) => {
                        match gesture {
                            crate::tui::keymap::PointerGesture::Begin { row, col, extend } => {
                                shell.begin_transcript_selection(row, col, extend);
                            }
                            crate::tui::keymap::PointerGesture::Extend { row, col } => {
                                shell.extend_transcript_selection(row, col);
                            }
                            crate::tui::keymap::PointerGesture::End { row, col } => {
                                shell.end_transcript_selection(row, col);
                            }
                        }
                        shell.render();
                    }
                    InputAction::ShowCompactionSummary => {
                        shell.show_compaction_summary();
                        shell.render();
                    }
                    InputAction::ToggleDisclosure => {
                        shell.toggle_disclosure();
                        shell.render();
                    }
                    InputAction::ToggleThinking => {
                        shell.toggle_thinking();
                        shell.render();
                    }
                    InputAction::CycleThinking => {
                        let levels = supported_levels_with_subagents(&inspection.model, inspection.subagents_available);
                        let requested = next_thinking_level(&levels, Some(&selected_reasoning), &inspection.model)
                            .and_then(|level| requested_thinking_to_reasoning(level, &inspection.model, inspection.subagents_available)
                                .map(|reasoning| (level, reasoning)));
                        match requested {
                            Ok((level, reasoning)) => {
                                let live = inspection.model.responses_features().reasoning_effort_updates
                                    && !aborting && model_controls::can_apply_reasoning_at_response(pending_actions);
                                let staged = if live {
                                    stage_active_thinking(pending_actions, &reasoning)
                                } else {
                                    stage_idle_thinking(pending_actions, level)
                                };
                                if staged {
                                    selected_reasoning = reasoning.clone();
                                    if live {
                                        pending_reasoning = Some(reasoning.clone());
                                        pending_reasoning_announce = false;
                                    }
                                    shell.set_identity(inspection.provider_label(), &inspection.model.spec.id.0,
                                        &format!("{} (queued)", reasoning_label(&reasoning)));
                                } else {
                                    shell.error("command queue is full; thinking unchanged".into());
                                }
                            }
                            Err(error) => shell.error(format!("thinking unchanged: {error}")),
                        }
                        shell.render();
                    }
                    InputAction::Close => {
                        shell.clear_error();
                        shell.render();
                    }
                    InputAction::FocusGained => apply_focus_transition(shell, true),
                    InputAction::FocusLost => apply_focus_transition(shell, false),
                    InputAction::Closed => {
                        request_active_close(
                            control,
                            shell,
                            run_id,
                            &mut input_open,
                            &mut aborting,
                            &mut intents,
                            &mut in_flight,
                            quit_requested,
                        );
                    }
                    InputAction::ExternalEditor => {
                        shell.notice("Wait until the current operation finishes to open the external editor.");
                        shell.render();
                    }
                    InputAction::Ignore | InputAction::Submit(_) => {}
                    InputAction::SlashMenu(_) => unreachable!(
                        "slash-menu actions are handled before active command dispatch"
                    ),
                }
            }
            event = run.next(), if settled_outcome.is_none() => match event {
                Some(event) => {
                    if matches!(&event, AgentEvent::TurnStarted) && inspection.model.responses_features().reasoning_effort_updates {
                        if let Ok(session) = inspection.read_only_session() {
                            if let Ok(Some((_, reasoning))) = session.responses_reasoning(&inspection.model.endpoint.id, &inspection.model.spec.id) {
                                let display = if selected_reasoning == reasoning {
                                    reasoning_label(&reasoning)
                                } else {
                                    format!("{} (queued)", reasoning_label(&selected_reasoning))
                                };
                                shell.set_identity(inspection.provider_label(), &inspection.model.spec.id.0, &display);
                                if model_controls::acknowledge_response_boundary(pending_actions, &reasoning) {
                                    executable_extensions.refresh_host_state(&session, &inspection.model, &reasoning, &inspection.sessions);
                                    shell.set_pending_controls(model_controls::queue_labels(pending_actions));
                                    shell.notice(format!("thinking: {}", reasoning_label(&reasoning)));
                                }
                            }
                        }
                    }
                    if let AgentEvent::ToolStarted { id, name, args } = &event {
                        *made_tool_call = true;
                        tool_calls.insert(id.clone(), (name.clone(), args.clone()));
                    }
                    if let Some(interaction) = ActiveToolInteraction::from_event(&event, &tool_calls) {
                        if aborting || *quit_requested || interactions.len() >= 32
                            || interactions.iter().map(ActiveToolInteraction::request_bytes).sum::<usize>()
                                .saturating_add(interaction.request_bytes()) > 256 * 1024
                        {
                            // Bound both request count and bytes; private input buffers
                            // additionally retain at most 4 KiB per request.
                            // Saturation is an explicit denial, never implicit consent.
                            shell.notice_error("interactive tool request denied while cancelling or at the pending-request limit");
                        } else {
                            if interactions.is_empty() {
                                extension_menu.cancel();
                                extension_collection = None;
                                shell.close_panel(); shell.close_overlay();
                                update_report_open = false;
                                subagents_open = false; subagent_document = None;
                                interaction.open(shell);
                            }
                            interactions.push_back(interaction);
                        }
                    }
                    if let AgentEvent::ToolFinished { id, .. } = &event {
                        let was_front = interactions.front().is_some_and(|request| &request.id == id);
                        interactions.retain(|request| &request.id != id);
                        if was_front {
                            shell.set_terminal_permission_pending(false);
                            shell.close_panel(); shell.set_tool_input_prompt(None);
                            if let Some(next) = interactions.front() { next.open(shell); }
                        }
                    }
                    shell.on_run_event(run_id, &event);
                    assistant_message.observe(executable_extensions, &event);
                    if let AgentEvent::CustomMessageCommitted { entry_id, message, timestamp_unix_ms } = &event {
                        executable_extensions.notify_custom_message_committed_all(entry_id, message, *timestamp_unix_ms);
                    }
                    if let AgentEvent::ToolFinished { id, result, .. } = &event {
                        if let Some((name, arguments)) = tool_calls.remove(id) {
                            let (output, is_error) = match result {
                                Ok(output) => (Some(output.text.clone()), output.is_error()),
                                Err(error) => (Some(error.message.clone()), true),
                            };
                            executable_extensions.request_tool_render(
                                id.clone(),
                                &name,
                                arguments,
                                output,
                                is_error,
                            );
                            for message in executable_extensions.drain_events() {
                                shell.notice(message);
                            }
                        }
                    }
                    if let AgentEvent::TurnFinished {
                        session_cost_microdollars,
                        run_cost_microdollars,
                        ..
                    } = &event
                    {
                        let turn_cost = run_cost_microdollars.saturating_sub(last_run_cost);
                        if cost_warning_microdollars.is_some_and(|threshold| turn_cost >= threshold)
                        {
                            shell.notice(format!(
                                "turn cost warning: {} reached the {} threshold",
                                crate::commands::format_microdollars(turn_cost),
                                crate::commands::format_microdollars_cents(
                                    cost_warning_microdollars.unwrap_or_default()
                                )
                            ));
                        }
                        last_run_cost = *run_cost_microdollars;
                        if let (Some(limit), Some(total)) =
                            (max_cost_microdollars, *session_cost_microdollars)
                        {
                            if total >= limit {
                                shell.error(format!(
                                    "Session cost limit of {} reached.",
                                    crate::commands::format_microdollars_cents(limit)
                                ));
                                control.abort();
                                aborting = true;
                                intents.clear();
                                in_flight = None;
                            }
                        }
                    }
                    if matches!(&event, AgentEvent::CacheWarmed { .. }) {
                        // Read exact cumulative accounting without attributing
                        // refresh traffic to assistant timing or cache metrics.
                        if let Ok(session) = inspection.read_only_session() {
                            shell.set_session_accounting(&session);
                        }
                    }
                    let run_finished = matches!(&event, AgentEvent::RunFinished { .. });
                    if run_finished {
                        extension_menu.cancel();
                        extension_collection = None;
                        settle_active_thinking(shell, inspection, pending_actions);
                        interactions.clear();
                        shell.set_terminal_permission_pending(false);
                        shell.close_panel();
                        shell.set_tool_input_prompt(None);
                        // The renderer is asynchronous and coalesces requests.
                        // Restore any steer that lost the final delivery race
                        // before requesting the terminal frame, so idle chrome,
                        // the terminal outcome, and the editor are one atomic
                        // presentation state.
                        shell.restore_queued_steering();
                        let dispatch = !*quit_requested && !shell.close_requested()
                            && matches!(&event, AgentEvent::RunFinished { reason, .. }
                                if matches!(reason, octet_agent::FinishReason::Completed)
                                    || (dispatch_queued && matches!(reason, octet_agent::FinishReason::Aborted)));
                        shell.settle_queued_follow_ups(dispatch);
                    }
                    shell.render();
                    if let AgentEvent::RunFinished { reason, .. } = event {
                        let (endpoint, model) = shell
                            .current_run_route()
                            .unwrap_or_else(|| ("unknown".to_owned(), "unknown".to_owned()));
                        settled_outcome = Some(HostRunOutcome::from_finish_reason(
                            &reason,
                            &endpoint,
                            &model,
                        ));
                    }
                }
                None => {
                    extension_menu.cancel();
                    extension_collection = None;
                    settle_active_thinking(shell, inspection, pending_actions);
                    interactions.clear();
                    shell.set_terminal_permission_pending(false);
                    shell.close_panel();
                    shell.set_tool_input_prompt(None);
                    assistant_message.settle(executable_extensions);
                    shell.restore_queued_steering();
                    shell.fail_run(run_id, RUN_STREAM_LOST_MESSAGE);
                    shell.render();
                    settled_outcome = Some(HostRunOutcome::stream_lost());
                }
            },
        }
    }
}

fn cost_limit_message(app: &App) -> Option<String> {
    let limit = app.config.max_cost_microdollars?;
    (app.agent.session().total_cost_microdollars() >= limit).then(|| {
        format!(
            "Session cost limit of {} reached.",
            crate::commands::format_microdollars_cents(limit)
        )
    })
}

fn prepare_prompt(shell: &mut InteractiveShell) {
    // Errors describe the previous interaction. Once a new prompt is accepted
    // they are stale and must not remain pinned below the active run.
    shell.clear_error();
}

fn status_context_estimate(app: &App) -> u64 {
    // Context is a property of the next request, not cumulative session spend.
    // This borrows Session's cached model-visible messages, so compaction and
    // checkout are reflected immediately without cloning the transcript.
    estimate_next_request_tokens(app, &[])
}

fn update_session_title(
    shell: &mut InteractiveShell,
    store: &crate::session_store::SessionStore,
    session: &Session,
) {
    let name = session
        .path()
        .file_stem()
        .and_then(|stem| stem.to_str())
        .and_then(|id| store.load_metadata(id).ok())
        .and_then(|metadata| metadata.name);
    shell.set_session_name(name.as_deref());
}

fn thinking_selection_owner(app: &App) -> String {
    format!(
        "{}:{}:{}:{:?}",
        app.agent.session().resource_owner_key(),
        app.model.endpoint.id.0,
        app.model.spec.id.0,
        app.reasoning_mode
    )
}

fn update_status(shell: &mut InteractiveShell, app: &App) {
    update_session_title(shell, &app.sessions, app.agent.session());
    let context_estimate = status_context_estimate(app);
    let cache_stats = analyze_session_cache_stats(app.agent.session());
    let endpoint_label = app
        .catalog
        .endpoint_label(&app.model.endpoint.id)
        .unwrap_or(&app.model.endpoint.id.0);
    shell.set_thinking_cycle(
        thinking_selection_owner(app),
        app_thinking_levels(app)
            .into_iter()
            .map(|level| {
                requested_thinking_to_reasoning(level, &app.model, app.subagents_available())
                    .expect("advertised thinking choices are selectable")
            })
            .collect(),
        &app.reasoning,
    );
    let reasoning = shell.deferred_thinking().map_or_else(
        || crate::app::reasoning_label(&app.reasoning),
        |reasoning| format!("{} (queued)", crate::app::reasoning_label(reasoning)),
    );
    shell.set_identity(endpoint_label, &app.model.spec.id.0, &reasoning);
    // The host caches the same inventory labels for chrome and session surfaces.
    shell.set_model_inventory(&app.catalog);
    shell.set_model_theme(&app.model);
    shell.set_model_cycle(app.model_cycle());
    shell.set_status_detail(commands::status_text_with_metrics(
        app,
        None,
        context_estimate,
        &cache_stats,
    ));
    shell.set_input_modalities(app.model.spec.effective_input_modalities());
    shell.set_audio_input_formats(app.model.spec.protocol.audio_input_formats());
    shell.set_workspace(app.config.workspace.clone());
    shell.set_footer_auto_compact(app.config.compaction.mode.enabled());
    shell.set_prompt_templates(app.prompts.descriptors());
    shell.set_skill_commands(Arc::from(
        app.skills
            .descriptors()
            .iter()
            .map(|skill| (format!("skill:{}", skill.id), skill.description.clone()))
            .collect::<Vec<_>>(),
    ));
    shell.set_extension_commands(Arc::from(native_slash_command_suggestions(
        &app.executable_extensions,
    )));
    shell.set_context_estimate(context_estimate, context_window(&app.model));
    shell.set_session_telemetry(
        app.agent.session(),
        cache_stats.latest_raw_hit_rate_basis_points(),
    );
}

fn request_extension_ui(shell: &mut InteractiveShell, app: &mut App) {
    // Owning &mut App proves no Run can have an in-flight request. Startup and
    // other idle hook pumps need the same consumer as an idle command; never
    // leave a synchronous setter waiting behind the hook which called it.
    // Persistent chrome an extension opens before the palette owner has
    // published is held; the native composer keeps the slot until then.
    app.executable_extensions
        .set_chrome_handoff_pending(app.resource_paths_pending(), shell);
    let model_control = app
        .executable_extensions
        .next_model_control_request()
        .map(|request| {
            let result = model_controls::apply_idle_request(app, &request);
            (request, result)
        });
    app.executable_extensions.refresh_host_state(
        app.agent.session(),
        &app.model,
        &app.reasoning,
        &app.sessions,
    );
    app.executable_extensions.refresh_pi_model_catalog(
        &app.catalog,
        app.model_scope.as_deref(),
        &app.model,
    );
    for message in app.executable_extensions.drain_events_for_shell(shell) {
        shell.notice(message);
    }
    if app
        .executable_extensions
        .apply_session_host_requests(&mut app.agent, &app.sessions)
    {
        update_session_title(shell, &app.sessions, app.agent.session());
        shell.notice("extension updated the session metadata");
    }
    let _ = app.executable_extensions.sync_semantic_ui(shell);
    app.executable_extensions
        .sync_editor_state(shell.extension_editor_snapshot());
    shell.set_extension_commands(Arc::from(native_slash_command_suggestions(
        &app.executable_extensions,
    )));
    if let Some((request, result)) = model_control {
        update_status(shell, app);
        request.respond_model_control(result);
    }
}

/// Pi's idle delivery: a message that triggers a turn runs now, through the
/// queued follow-up path (never the local shell-escape path); any other waits
/// for the next prompt. Returns whether the idle session should wake.
async fn wake_for_extension_messages(
    shell: &mut InteractiveShell,
    mut agent: Option<&mut octet_agent::Agent>,
    extensions: &mut crate::extensions::ExecutableExtensions,
) -> anyhow::Result<bool> {
    use octet_agent::extension_process::ExtensionMessageDelivery as Delivery;
    let mut wake = false;
    for message in shell.take_extension_messages() {
        if message.delivery == Delivery::NextTurn {
            shell.queue_next_turn(message.input);
        } else if message.wake {
            shell.queue_follow_up(message.input);
            wake = true;
        } else if let Some(agent) = agent.as_deref_mut() {
            let cursor = agent.session().entries().len();
            agent
                .append_idle_input(message.input.into_user_input())
                .await?;
            for entry in &agent.session().entries()[cursor..] {
                if let Some(custom) = entry
                    .metadata
                    .as_ref()
                    .and_then(|metadata| metadata.custom_message.as_ref())
                {
                    if custom.display {
                        shell.append_custom_transcript_message(
                            &entry.id,
                            custom,
                            entry
                                .timestamp_unix_ms
                                .expect("fresh durable entry timestamp"),
                        );
                    }
                    extensions.notify_custom_message_committed_all(
                        &entry.id,
                        custom,
                        entry
                            .timestamp_unix_ms
                            .expect("fresh durable entry timestamp"),
                    );
                }
            }
        } else {
            // The actual application always supplies its idle session owner.
            shell.queue_extension_message(message);
        }
    }
    if wake {
        shell.settle_queued_follow_ups(true);
    }
    Ok(wake)
}

/// Pi's delivery during a run: steer into the active run, follow up after it,
/// or wait for the next prompt.
fn deliver_extension_messages_to_run(
    shell: &mut InteractiveShell,
    control: &RunControl,
    intents: &mut VecDeque<ControlIntent>,
) {
    use octet_agent::extension_process::ExtensionMessageDelivery as Delivery;
    for message in shell.take_extension_messages() {
        if message.context_only && message.delivery != Delivery::NextTurn {
            for custom in message.input.custom_messages.clone() {
                if let Err(error) = control.try_append_custom(custom) {
                    // A terminal race is appended by the idle session owner, never run.
                    shell.queue_extension_message(message);
                    if !matches!(error, octet_agent::AgentError::RunEnded) {
                        shell.error(error.to_string());
                    }
                    break;
                }
            }
            continue;
        }
        match message.delivery {
            Delivery::Steer => match control.prepare_steer(message.input.clone().into_user_input())
            {
                Ok((prepared, receipt)) => {
                    let ComposedInput {
                        display_text,
                        transcript_text,
                        attachments,
                        ..
                    } = message.input;
                    shell.queue_retractable_steering(
                        receipt,
                        transcript_text,
                        display_text,
                        attachments,
                    );
                    intents.push_back(ControlIntent::SteerPrepared(prepared));
                }
                // A full or ended control queue accepted nothing; run it next.
                Err(_) => shell.queue_follow_up(message.input),
            },
            Delivery::FollowUp => {
                if control
                    .try_follow_up(message.input.clone().into_user_input())
                    .is_err()
                {
                    shell.queue_follow_up(message.input);
                }
            }
            Delivery::NextTurn => shell.queue_next_turn(message.input),
        }
    }
}

fn apply_extension_background(
    shell: &mut InteractiveShell,
    executable_extensions: &mut crate::extensions::ExecutableExtensions,
) -> bool {
    let updates = executable_extensions.drain_background_updates();
    let mut changed = false;
    for message in executable_extensions.drain_post_mutation_rescans() {
        shell.notice(message);
        changed = true;
    }
    for update in updates.rendered_tools {
        shell.apply_extension_tool_renderer(&update.id, &update.segments);
        changed = true;
    }
    for update in updates.autocomplete {
        if executable_extensions.set_editor_autocomplete(shell, update) {
            changed = true;
        }
    }
    for message in updates.shortcut_messages {
        shell.notice(message);
        changed = true;
    }
    for message in executable_extensions.drain_events_for_shell(shell) {
        shell.notice(message);
        changed = true;
    }
    if executable_extensions.sync_semantic_ui(shell) {
        changed = true;
    }
    changed |= executable_extensions.reconcile_editor_autocomplete(shell);
    executable_extensions.sync_editor_state(shell.extension_editor_snapshot());
    // Extension contributions can arrive (or change) after the initial
    // handshake; keep the composer's slash-command list in step so commands
    // like /subagents are enterable as soon as their owning process is ready.
    changed |= shell.set_extension_commands(Arc::from(native_slash_command_suggestions(
        executable_extensions,
    )));
    changed
}

fn report_compaction(shell: &mut InteractiveShell, outcome: &CompactionOutcome, session: &Session) {
    match outcome {
        CompactionOutcome::Compacted { elided } => {
            let usage = session
                .usage_records()
                .iter()
                .rev()
                .find(|record| matches!(record.kind, octet_agent::UsageRecordKind::Compaction));
            let detail = usage.map_or_else(
                || format!("{elided} earlier messages summarized"),
                |record| {
                    let cost = record
                        .cost_microdollars
                        .map(commands::format_microdollars)
                        .unwrap_or_else(|| "cost unavailable".to_owned());
                    let prompt_tokens = record
                        .usage
                        .input_tokens
                        .saturating_add(record.usage.cache_read_tokens)
                        .saturating_add(record.usage.cache_write_tokens);
                    format!(
                        "{prompt_tokens} input tokens summarized · {cost} compaction cost{}",
                        if session.has_uncertain_usage() || session.has_unpriced_usage() {
                            " (session usage or pricing uncertain)"
                        } else {
                            ""
                        }
                    )
                },
            );
            let summary = crate::compaction::latest_compaction(session).and_then(|entry| {
                match &entry.value {
                    octet_agent::EntryValue::Compaction { summary, .. } => Some(summary.clone()),
                    _ => None,
                }
            });
            if let Some(summary) = summary {
                shell.compaction_marker(format!("Context compacted · {detail}"), summary);
            } else {
                shell.error("compaction completed without a durable summary marker".to_owned());
            }
        }
        CompactionOutcome::NativeCompacted => {
            let usage = session
                .usage_records()
                .iter()
                .rev()
                .find(|record| matches!(record.kind, octet_agent::UsageRecordKind::Compaction));
            let detail = usage.map_or_else(
                || "opaque Responses state retained".to_owned(),
                |record| {
                    let cost = record
                        .cost_microdollars
                        .map(commands::format_microdollars)
                        .unwrap_or_else(|| "cost unavailable".to_owned());
                    let prompt_tokens = record
                        .usage
                        .input_tokens
                        .saturating_add(record.usage.cache_read_tokens)
                        .saturating_add(record.usage.cache_write_tokens);
                    format!(
                        "{prompt_tokens} input tokens compacted · {cost} compaction cost{}",
                        if session.has_uncertain_usage() || session.has_unpriced_usage() {
                            " (session usage or pricing uncertain)"
                        } else {
                            ""
                        }
                    )
                },
            );
            shell.native_compaction_marker(format!("Context compacted natively · {detail}"));
        }
        CompactionOutcome::Skipped { reason } => {
            shell.notice(format!("compaction skipped: {reason}"))
        }
    }
}

fn configure_auto_compaction(
    app: &mut App,
    shell: &mut InteractiveShell,
    setting: Option<commands::AutoCompactSetting>,
) -> anyhow::Result<()> {
    let mut candidate_mode = app.config.compaction.mode;
    let mut candidate_threshold = app.config.compaction.threshold_fraction;
    match setting {
        Some(commands::AutoCompactSetting::Mode(mode)) => {
            if mode == CompactionMode::NativeResponses
                && app.model.spec.protocol != octet_ai::Protocol::OpenAiResponses
            {
                shell.error(format!(
                    "native Responses compaction is unavailable for {:?}; select an OpenAI Responses model or use local compaction",
                    app.model.spec.protocol
                ));
                return Ok(());
            }
            if mode == CompactionMode::NativeResponses
                && app
                    .config
                    .compaction
                    .compact_model
                    .as_ref()
                    .is_some_and(|model| model != &app.model.spec.id)
            {
                shell.error(
                    "native Responses compaction requires compaction.compact_model to match the active model"
                        .to_owned(),
                );
                return Ok(());
            }
            candidate_mode = mode;
        }
        Some(commands::AutoCompactSetting::ThresholdPercent(percent)) => {
            candidate_threshold = f64::from(percent) / 100.0;
        }
        None => {}
    }
    let agent_mode = match candidate_mode {
        CompactionMode::Disabled => AgentCompactionMode::Disabled,
        CompactionMode::Local => AgentCompactionMode::Local,
        CompactionMode::NativeResponses => AgentCompactionMode::NativeResponses,
    };
    let mut candidate_config = app.config.clone();
    candidate_config.compaction.mode = candidate_mode;
    candidate_config.compaction.threshold_fraction = candidate_threshold;
    let effective_threshold =
        effective_compaction_threshold_fraction(&candidate_config, &app.model);
    if let Err(error) = app.agent.set_compaction_token_mode(
        agent_mode,
        effective_threshold,
        app.config.compaction.keep_recent_tokens,
    ) {
        shell.error(format!("auto-compaction was not changed: {error}"));
        return Ok(());
    }
    // Publish the candidate only after the Agent accepts it. In particular, a
    // legacy Responses session cannot leave configuration claiming `native`
    // while the Agent safely remains in its previous mode.
    app.config.compaction.mode = candidate_mode;
    shell.set_footer_auto_compact(candidate_mode.enabled());
    app.config.compaction.threshold_fraction = candidate_threshold;
    let threshold_detail = if (effective_threshold - candidate_threshold).abs() < f64::EPSILON {
        format!("{:.0}%", effective_threshold * 100.0)
    } else {
        format!(
            "{:.0}% effective (configured {:.0}%)",
            effective_threshold * 100.0,
            candidate_threshold * 100.0
        )
    };
    shell.notice(format!(
        "auto-compaction {} at {threshold_detail} · keep ~{} recent tokens · this process",
        candidate_mode.label(),
        app.config.compaction.keep_recent_tokens,
    ));
    Ok(())
}

/// Bounded, descriptor-bound observation; unknown files never produce a claim
/// that a config mutation committed. Raw bytes remain inside the host.
fn configuration_snapshot(path: &Path) -> Option<Option<Vec<u8>>> {
    match octet_agent::secure_fs::read_regular_file_bounded(path, 1024 * 1024) {
        Ok(bytes) => Some(Some(bytes)),
        Err(octet_agent::secure_fs::SecureFileError::Io(error))
            if error.kind() == std::io::ErrorKind::NotFound =>
        {
            Some(None)
        }
        Err(_) => None,
    }
}

async fn observe_configuration_commit(
    extensions: &mut crate::extensions::ExecutableExtensions,
    before: Option<Option<Vec<u8>>>,
    path: Option<&Path>,
) -> bool {
    let (Some(before), Some(path)) = (before, path) else {
        return false;
    };
    let Some(after) = configuration_snapshot(path) else {
        return false;
    };
    if before == after {
        return false;
    }
    // An observation owner lives inside this process. No contents, paths,
    // credentials, or user identities appear in its stable notification ID.
    static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let generation = GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    extensions
        .notify_configuration_changed(
            format!("configuration:{generation}"),
            generation,
            octet_agent::PostMutationState::Committed,
        )
        .await;
    true
}

/// Switch to `target` and, once it is active, save it as the default model, as
/// Pi's `setModel` does for every model change (pi-coding-agent 1.5.0
/// dist/core/agent-session.js:2026-2035). The session acknowledges its own
/// write, as a thinking change does. Otherwise
/// the config watcher reloads extensions: the Pi adapter restarts, renames every
/// Pi provider route, and the status bar shows a generated id until a later turn.
async fn switch_and_save_model<S>(
    app: App,
    shell: &mut InteractiveShell,
    input: &mut S,
    target: ModelId,
    reload: &mut crate::reload::ReloadSupervisor,
) -> anyhow::Result<(App, bool)>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    let mut app = transition(app, shell, input, Reconfig::Model(target.clone())).await?;
    if app.model.spec.id != target {
        return Ok((app, false));
    }
    if let Err(error) = persist_configuration(Some(&mut app.executable_extensions), || {
        if let Some(receipt) = crate::cli::persist_model_selection(&target.0)? {
            reload.acknowledge_applied_write(&receipt);
        }
        Ok(())
    })
    .await
    {
        shell.error(format!("failed to save model preference: {error}"));
    }
    Ok((app, true))
}

async fn persist_configuration<T>(
    extensions: Option<&mut crate::extensions::ExecutableExtensions>,
    persist: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let path = extensions
        .as_ref()
        .and_then(|_| crate::cli::global_config_path());
    let before = path.as_deref().and_then(configuration_snapshot);
    let result = persist()?;
    if let Some(extensions) = extensions {
        observe_configuration_commit(extensions, before, path.as_deref()).await;
    }
    Ok(result)
}

/// Reload resources; only failures reach the transcript.
async fn reload_resources<S>(
    app: App,
    shell: &mut InteractiveShell,
    input: &mut S,
) -> anyhow::Result<(App, bool)>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    reload_resources_announcing(app, shell, input, false).await
}

/// Reload resources; `announce_success` adds the green `reload succeeded` note
/// for a reload somebody asked for (`/reload`), never for routine passes such
/// as the file watcher or an extension toggle.
async fn reload_resources_announcing<S>(
    app: App,
    shell: &mut InteractiveShell,
    input: &mut S,
    announce_success: bool,
) -> anyhow::Result<(App, bool)>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    Box::pin(reload_resources_with_timing(
        app,
        shell,
        input,
        announce_success,
        crate::extensions::ExtensionStartupTiming::Synchronous,
    ))
    .await
}

/// Activation uses the same owned deferred fleet as first-frame startup. Only
/// the native host can do this: the adapter cannot release Rust's input owner.
/// Pi keeps rendering across reload and restores focus before session_start:
/// packages/coding-agent/src/modes/interactive/interactive-mode.ts:6558-6585;
/// packages/coding-agent/src/core/agent-session.ts:3776 awaits session_start.
/// Native input remains editable meanwhile, but submission still awaits hooks.
async fn reload_resources_after_toggle<S>(
    app: App,
    shell: &mut InteractiveShell,
    input: &mut S,
) -> anyhow::Result<(App, bool)>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    Box::pin(reload_resources_with_timing(
        app,
        shell,
        input,
        false,
        crate::extensions::ExtensionStartupTiming::AfterFirstFrame,
    ))
    .await
}

async fn reload_resources_with_timing<S>(
    mut app: App,
    shell: &mut InteractiveShell,
    input: &mut S,
    announce_success: bool,
    timing: crate::extensions::ExtensionStartupTiming,
) -> anyhow::Result<(App, bool)>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    // Rebuilding drops the Agent and shuts down its delegated tasks. Check the
    // original owner before recomposing resources or releasing any binding.
    if refuse_resource_reload(&app, shell) {
        return Ok((app, false));
    }
    if let Err(notice) = park_workers_for_reload(&app).await {
        shell.notice(notice);
        return Ok((app, false));
    }
    app.executable_extensions
        .revoke_terminal_grant_for_shell(shell, "the application resources are being reloaded");
    let _diagnostics = crate::output::defer_tui_diagnostics();
    let current_theme = shell.theme();
    let background = current_theme.background();
    let reload_config_scope = announce_success && shell.reload_config_model_scope;
    let mut app = run_blocking_lifecycle(shell, input, "reloading resources…", move || {
        let mut app = app;
        app.system = compose_instructions(&app.config)?;
        app.system_tokens = estimate_text_tokens(&app.system);
        let mut app = crate::app::bootstrap::rebuild_app_for_reload_with_timing(app, timing)?;
        if reload_config_scope {
            app.model_scope = if let Some(patterns) = persisted_model_patterns() {
                app.enrich_catalog()?;
                Some(crate::cli::parity::resolve_catalog_scope(
                    &patterns,
                    &app.catalog,
                )?)
            } else {
                None
            };
        }
        app.mark_resource_paths_reload();
        Ok(app)
    })
    .await?;
    app.executable_extensions
        .activate_session_lifecycle_driver();
    let mut problems = if app.executable_extensions.startup_pending() {
        // The idle pump owns hook/resource readiness; returning this App is
        // editable control, not permission to submit without its hooks.
        Vec::new()
    } else {
        resource_paths::refresh_resource_paths_reporting(&mut app, shell, input).await?
    };
    let (theme, problem) = crate::tui::theme::retain_invalid_file_theme(
        &app.config,
        &current_theme,
        load_theme_for_background(&app.config, background),
    );
    if let Some(problem) = problem {
        if !problems.contains(&problem) {
            problems.push(problem);
        }
    }
    // A rebuild re-resolves the theme from the resources it just produced.
    // Publishing it (rather than forcing it) keeps a reload that changed no
    // theme from replaying the whole transcript for an identical one; the
    // hydration below installs the rebuilt history either way.
    shell.publish_theme(theme);
    shell.set_runtime_config(app.config.clone());
    shell.reload_keybindings();
    app.executable_extensions
        .refresh_frontend_keybindings(shell);
    shell.hydrate(app.agent.session())?;
    // After hydration: it rebuilds the transcript, which would drop the note.
    shell.report_reload_outcome(&problems, announce_success);
    update_status(shell, &app);
    if app.executable_extensions.startup_pending() {
        shell.set_run_label(&pending_extension_label(&app));
        shell.set_extension_loading_status(Some(pending_extension_label(&app)));
    }
    shell.render();
    if timing == crate::extensions::ExtensionStartupTiming::AfterFirstFrame {
        crate::app::bootstrap::startup_phase("extensions.toggle.control-returned");
    }
    Ok((app, true))
}

fn refuse_resource_reload(app: &App, shell: &mut InteractiveShell) -> bool {
    let count = busy_subagent_workers(app);
    if count == 0 {
        return false;
    }
    shell.notice(busy_worker_refusal(app, count));
    true
}

/// How long a forced reload waits for detached workers to park. Workers stop
/// through their cancellation path, so this bounds an unwinding tool call, not
/// ordinary settled workers, which park immediately.
const WORKER_DETACH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Hand parked workers back to the App that kept them after a reload did not
/// replace their owner.
fn reattach_kept_workers(app: &App, shell: &mut InteractiveShell) {
    if let Err(error) = app.agent.reattach_delegated_workers() {
        shell.notice(format!(
            "reload: detached subagent workers could not be reattached yet ({error}); the next turn retries"
        ));
    }
}

fn busy_worker_refusal(app: &App, count: usize) -> String {
    let detach = if app.agent.delegation_team_directory().is_some() {
        ", or run /reload --force to detach them; their sessions are kept and can be continued"
    } else {
        ""
    };
    format!(
        "reload refused: {count} subagent worker(s) are still running or have queued work. Wait for them to finish or stop them{detach}. The current application and workers are unchanged"
    )
}

/// Park every delegated worker before a reload replaces their owner, so each
/// record is durable and the fleet lease is free for the rebuilt agent.
///
/// Returns a refusal notice when a worker did not stop in time; the workers
/// that did park are reattached so the current App keeps them.
async fn park_workers_for_reload(app: &App) -> Result<(), String> {
    park_workers_for_replacement(app, "reload").await
}

pub(super) async fn park_workers_for_replacement(app: &App, operation: &str) -> Result<(), String> {
    if app.agent.active_delegated_worker_count() == 0 {
        return Ok(());
    }
    let remaining = app
        .agent
        .detach_delegated_workers(WORKER_DETACH_TIMEOUT)
        .await;
    if remaining > 0 {
        let _ = app.agent.reattach_delegated_workers();
        return Err(format!(
            "{operation} refused: {remaining} subagent worker(s) still running after {}s. Wait for them to finish or stop them, then retry; the current application is unchanged",
            WORKER_DETACH_TIMEOUT.as_secs()
        ));
    }
    Ok(())
}

/// How one `/reload`-family caller wants the host layer handled.
///
/// The host layer is the only layer that executes a replacement image, so which
/// caller selected it decides what consent exists: plain `/reload` and the
/// queued/extension request path are resources-only, a typed `/reload --force`
/// is its own explicit confirmation, and the automatic `reload_host = true`
/// watcher must defer to an explicit command before any consent is needed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HostPass {
    /// Resources only: never probe, never re-exec.
    ResourcesOnly,
    /// The host layer was selected. `redirect_confirmed` is true when the
    /// caller's own explicit user action already confirmed a retargeted image.
    Allowed { redirect_confirmed: bool },
}

impl HostPass {
    fn may_prompt(self) -> bool {
        matches!(
            self,
            Self::Allowed {
                redirect_confirmed: true
            }
        )
    }
}

#[derive(Debug)]
enum HostReloadResult {
    Unchanged,
    Problem(String),
    Ready(crate::reexec::ReexecPlan),
}

/// `/reload` keeps its existing transactional resource reload, then re-execs
/// only when the on-disk executable changed *and* the caller selected the host
/// layer.
///
/// Returns `Some(plan)` when the caller must leave the TUI and call
/// `plan.exec()` after the loop settles. `None` covers a resources-only reload
/// and every refusal or validation failure, all of which leave this process
/// fully live. The final boolean reports whether the resource rebuild applied;
/// a worker refusal returns the original App and must not be acknowledged as success.
async fn reload_resources_with_reexec<S>(
    app: App,
    shell: &mut InteractiveShell,
    input: &mut S,
    reexec: Option<&mut crate::reexec::ReexecController>,
    host: HostPass,
    reload: &mut crate::reload::ReloadSupervisor,
) -> anyhow::Result<(App, Option<crate::reexec::ReexecPlan>, bool)>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    let before = app.executable_extensions.running_generations();
    let (mut app, applied) = reload_resources_announcing(app, shell, input, true).await?;
    if !applied {
        return Ok((app, None, false));
    }
    remember_rebuilt_extensions(
        reload,
        &before,
        &app.executable_extensions.running_generations(),
    );
    request_extension_ui(shell, &mut app);
    if host == HostPass::ResourcesOnly {
        return Ok((app, None, true));
    }
    let (next, result) = reload_host_with_reexec(app, shell, input, reexec, host).await?;
    app = next;
    let plan = match result {
        HostReloadResult::Unchanged => {
            shell.notice(crate::reexec::notice::RESOURCES_ONLY);
            None
        }
        HostReloadResult::Problem(notice) => {
            shell.notice(notice);
            None
        }
        HostReloadResult::Ready(plan) => Some(plan),
    };
    Ok((app, plan, true))
}

fn remember_rebuilt_extensions(
    reload: &mut crate::reload::ReloadSupervisor,
    before: &std::collections::BTreeMap<String, (String, u64)>,
    after: &std::collections::BTreeMap<String, (String, u64)>,
) {
    for (name, generation) in after {
        if before.get(name) != Some(generation) {
            // A new live instance/generation completed initialization. Retained,
            // stopped, and absent bindings were not successful replacement checks.
            reload.checked_problems(
                crate::reload::ReloadComponent::Extension(name.clone()),
                Vec::new(),
                true,
            );
        }
    }
}

async fn reload_host_with_reexec<S>(
    mut app: App,
    shell: &mut InteractiveShell,
    input: &mut S,
    reexec: Option<&mut crate::reexec::ReexecController>,
    host: HostPass,
) -> anyhow::Result<(App, HostReloadResult)>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    if host.may_prompt() && !cfg!(unix) {
        let failure =
            crate::reexec::ReexecDecision::exec_failed(std::io::ErrorKind::Unsupported.into());
        return Ok((
            app,
            HostReloadResult::Problem(failure.restart_failure_notice()),
        ));
    }
    let Some(reexec) = reexec else {
        return Ok((app, HostReloadResult::Problem(
            "reload failed: restart executable capture; repair the octet installation, then retry /reload --force".into(),
        )));
    };
    let session_id = match restart_session_id(&app) {
        Ok(id) => id,
        Err(reason) => return Ok((app, HostReloadResult::Problem(reason))),
    };
    reexec.set_session_id(session_id);
    // Resolve the executable *now*. An update commonly retargets a symlink or
    // swaps a version-pinned directory (Homebrew, npm, a pinned installer), so
    // the path this process started from is not necessarily the path `/reload`
    // must enter. The observation carries the resolved path into the probe, the
    // exec, and the notice, and reports an update that is still in flight as its
    // own blocked notice instead of an opaque error.
    let observed = reexec.observe_generation();
    let safety = live_reexec_inputs(busy_subagent_workers(&app));
    // A typed `/reload --force` confirms the installed image and requests an
    // actual restart, including when its generation has not changed. Automatic
    // passes still require a changed image and consent before a retarget probe.
    let mut options = crate::reexec::ReexecOptions::refusing_workers();
    if matches!(
        host,
        HostPass::Allowed {
            redirect_confirmed: true
        }
    ) {
        options = options.forcing_restart();
    }
    // Running execution cannot move into a replacement image. Busy workers
    // were refused here or detached by `/reload --force` before this point;
    // the durable-head hook parks the settled ones.
    let decision = loop {
        let decision = reexec_decision(&mut app, reexec, &observed, &safety, options).await;
        match decision {
            crate::reexec::ReexecDecision::ConfirmationRequired { redirect, .. }
                if !options.redirect_confirmed =>
            {
                if !host.may_prompt() {
                    return Ok((
                        app,
                        HostReloadResult::Problem(
                            "reload: binary replacement needs consent; run /reload --force".into(),
                        ),
                    ));
                }
                if confirm_binary_retarget(shell, input, &redirect).await? {
                    options = options.confirming_redirect();
                    continue;
                }
                return Ok((app, HostReloadResult::Problem(
                    "reload cancelled · the replaced binary was not probed or entered; this process is unchanged".into(),
                )));
            }
            other => break other,
        }
    };
    match decision {
        crate::reexec::ReexecDecision::ResourcesOnly => Ok((app, HostReloadResult::Unchanged)),
        problem @ (crate::reexec::ReexecDecision::Refused { .. }
        | crate::reexec::ReexecDecision::Blocked { .. }
        | crate::reexec::ReexecDecision::ExecFailed { .. }
        | crate::reexec::ReexecDecision::ConfirmationRequired { .. }) => {
            let notice = if options.force_restart {
                problem.restart_failure_notice()
            } else {
                problem.notice().unwrap().to_owned()
            };
            Ok((app, HostReloadResult::Problem(notice)))
        }
        crate::reexec::ReexecDecision::Ready(plan) => {
            // Imminent replacement is an occurrence, never deduplicated.
            // Busy workers were refused or detached before this point.
            shell.notice(plan.notice());
            shell.render();
            Ok((app, HostReloadResult::Ready(*plan)))
        }
    }
}

/// One `/reload` decision taken against the live session and extension manager.
///
/// The hooks borrow the session and extension manager for the duration of
/// the decision only; nothing below the validated
/// `Ready` moves the application.
async fn reexec_decision(
    app: &mut App,
    reexec: &crate::reexec::ReexecController,
    observed: &crate::reexec::ExecutableObservation,
    safety: &crate::reexec::LiveSafetyInputs,
    options: crate::reexec::ReexecOptions,
) -> crate::reexec::ReexecDecision {
    let mut hooks = InteractiveReexecHooks {
        agent: &app.agent,
        extensions: &mut app.executable_extensions,
        parked_workers: false,
    };
    let decision = reexec
        .reexec_if_changed(observed, safety, options, &mut hooks)
        .await;
    let parked_workers = hooks.parked_workers;
    if parked_workers && !matches!(decision, crate::reexec::ReexecDecision::Ready(_)) {
        // The image was not replaced: this App keeps the workers it parked.
        let _ = app.agent.reattach_delegated_workers();
    }
    decision
}

/// Ask the user to confirm entering a replaced or moved binary.
///
/// The probe executes the candidate image, so a retargeted image is never
/// probed before this answer. The suggested choice is to keep the current
/// process, and a denied confirmation leaves the binary unexecuted.
async fn confirm_binary_retarget<S>(
    shell: &mut InteractiveShell,
    input: &mut S,
    redirect: &crate::reexec::ExecutableRedirect,
) -> anyhow::Result<bool>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    let detail = "The new image has not been probed or executed yet. Approving runs it once as a \
                  probe and then replaces this process image.";
    let prompt = match redirect {
        crate::reexec::ExecutableRedirect::Moved { from, to } => format!(
            "The octet binary moved from {} to {}. Reload into it?",
            from.display(),
            to.display()
        ),
        crate::reexec::ExecutableRedirect::Replaced { path } => format!(
            "The octet binary at {} was replaced (new file identity). Reload into it?",
            path.display()
        ),
    };
    let request = octet_agent::extension_process::ConfirmationRequest {
        parent_request_id: None,
        prompt,
        detail: Some(detail.to_owned()),
        destructive: false,
        default: false,
    };
    extension_confirmation_picker(shell, input, "octet", &request).await
}

/// Apply one admitted live-reload pass at the interactive idle boundary.
///
/// This is the only place a pass is applied, and it is reachable only from the
/// idle prompt: `Idle::ReloadDue` is produced by `wait_for_prompt`, which runs
/// before any `Run` exists, and the explicit `/reload --dry-run` /
/// `/reload --force` text is handled in the same idle match arm. A run owns the
/// session inside the `Idle::Submit` arm, which never reaches this function, so
/// "never reload while a run owns the session" is enforced by where this is
/// called from — and `ReloadBoundary::Idle`, which `ReloadSupervisor::begin`
/// refuses to bend, is the checked half of the same rule.
///
/// Host consent is checked before any resource rebuild can tear down worker
/// bindings. An admitted host re-exec supersedes in-process rebuilds; otherwise
/// resources precede extension restarts.
async fn apply_live_reload_plan(
    app: App,
    shell: &mut InteractiveShell,
    input: &mut EventStream,
    reload: &mut crate::reload::ReloadSupervisor,
    mut plan: crate::reload::ReloadPlan,
    reexec: Option<&mut crate::reexec::ReexecController>,
    pending_reexec: &mut Option<crate::reexec::ReexecPlan>,
) -> anyhow::Result<App> {
    use crate::reload::{LayerOutcome, ReloadLayer, SkipReason};

    let mut app = app;
    let wants_resources = plan.contains(ReloadLayer::Resources);
    let wants_extensions = plan.contains(ReloadLayer::Extensions);
    let wants_host = plan.contains(ReloadLayer::Host);
    // Settled workers never block: replacing their owner parks them with
    // their outcome and session retained. Busy workers block an automatic
    // pass; `/reload --force` is the explicit decision to detach them.
    let mut workers = busy_subagent_workers(&app);
    let mut detached_workers = false;
    let mut detach_notice = None;
    let mut host_problem = None;
    // Only host-owned workers can be detached; a presentation-only count (no
    // delegation binding) keeps refusing.
    if workers > 0 && plan.is_forced() && app.agent.delegation_team_directory().is_some() {
        match park_workers_for_reload(&app).await {
            Ok(()) => {
                // Reported after the pass: a rebuild rehydrates the transcript.
                detach_notice = Some(format!(
                    "reload: detached {workers} running subagent worker(s); their sessions and queued work are kept. Undelivered tasks resume on the next turn; continue interrupted work with subagent_continue"
                ));
                detached_workers = true;
                workers = 0;
            }
            Err(notice) => {
                for notice in reload.checked_problems(
                    crate::reload::ReloadComponent::Workers,
                    vec![notice],
                    true,
                ) {
                    shell.notice(notice);
                }
                for layer in plan.layers() {
                    plan.record(layer, LayerOutcome::Skipped(SkipReason::NotSelected));
                }
                reload.finish(plan);
                shell.render();
                return Ok(app);
            }
        }
    }
    if workers > 0 {
        for notice in reload.checked_problems(
            crate::reload::ReloadComponent::Workers,
            vec![busy_worker_refusal(&app, workers)],
            false,
        ) {
            shell.notice(notice);
        }
        for layer in plan.layers() {
            plan.record(layer, LayerOutcome::Skipped(SkipReason::NotSelected));
        }
        reload.finish(plan);
        shell.render();
        return Ok(app);
    }
    reload.checked_problems(
        crate::reload::ReloadComponent::Workers,
        Vec::new(),
        plan.is_forced(),
    );
    // A forced pass is the user's explicit confirmation of whatever the
    // executable now is; an automatic host pass defers rather than asking for
    // consent to enter a retargeted image.
    let host_pass = if wants_host {
        HostPass::Allowed {
            redirect_confirmed: plan.is_forced(),
        }
    } else {
        HostPass::ResourcesOnly
    };

    if wants_host {
        let (next, result) = reload_host_with_reexec(app, shell, input, reexec, host_pass).await?;
        app = next;
        match result {
            HostReloadResult::Ready(host_plan) => {
                reload.checked_problems(
                    crate::reload::ReloadComponent::Host,
                    Vec::new(),
                    plan.is_forced(),
                );
                plan.record_reload(ReloadLayer::Host);
                plan.record(
                    ReloadLayer::Extensions,
                    LayerOutcome::Skipped(SkipReason::NotSelected),
                );
                *pending_reexec = Some(host_plan);
            }
            HostReloadResult::Unchanged => {
                reload.checked_problems(
                    crate::reload::ReloadComponent::Host,
                    Vec::new(),
                    plan.is_forced(),
                );
                plan.record(
                    ReloadLayer::Host,
                    LayerOutcome::Skipped(SkipReason::NoChange),
                );
            }
            HostReloadResult::Problem(problem) => {
                for notice in reload.checked_problems(
                    crate::reload::ReloadComponent::Host,
                    vec![problem],
                    plan.is_forced(),
                ) {
                    if plan.is_forced() {
                        // Resource fallback below hydrates the transcript. Hold
                        // this outcome until that can no longer erase it.
                        host_problem = Some(notice);
                    } else {
                        shell.notice(notice);
                    }
                }
                plan.record(ReloadLayer::Host, LayerOutcome::Failed);
            }
        }
    }

    if wants_resources && pending_reexec.is_none() {
        let _automatic = (!plan.is_forced()).then(crate::output::automatic_diagnostics);
        let (next, applied) = reload_resources(app, shell, input).await?;
        app = next;
        if !applied {
            if detached_workers {
                reattach_kept_workers(&app, shell);
            }
            plan.record(ReloadLayer::Resources, LayerOutcome::Failed);
            reload.finish(plan);
            return Ok(app);
        }
        // The rebuilt agent restores the parked fleet from its durable roster.
        detached_workers = false;
        request_extension_ui(shell, &mut app);
        plan.record_reload(ReloadLayer::Resources);
    }
    if detached_workers && pending_reexec.is_none() {
        // No replacement took the detached workers over; this App still owns them.
        reattach_kept_workers(&app, shell);
    }

    if wants_extensions && pending_reexec.is_none() {
        app.executable_extensions
            .revoke_terminal_grant_for_shell(shell, "the extensions are being reloaded");
        let result = reload_resource_processes(&mut app, shell, input).await?;
        let failed = result.processes.iter().any(|(_, result)| result.is_err());
        for notice in extension_reload_notices(reload, result, plan.is_forced()) {
            shell.notice(notice);
        }
        // reload_report already drained typed rescans. Do not merge their
        // discard events or successful generation details into catalog problems.
        let catalog = app
            .executable_extensions
            .synchronize_provider_catalog_report(&mut app.catalog, &app.client);
        for notice in provider_reload_notices(reload, catalog, plan.is_forced()) {
            shell.notice(notice);
        }
        plan.record(
            ReloadLayer::Extensions,
            if failed {
                LayerOutcome::Failed
            } else {
                LayerOutcome::Reloaded
            },
        );
        request_extension_ui(shell, &mut app);
    }

    if let Some(notice) = detach_notice {
        shell.notice(notice);
    }
    if let Some(report) = reload.finish(plan) {
        debug_assert!(
            report.boundary_idle || report.forced,
            "a live-reload pass is applied at the idle boundary"
        );
        debug_assert!(
            !reload.is_in_flight(),
            "finishing a pass always clears the in-flight plan"
        );
        // Typed component feedback above owns automatic diagnostics. Rendering
        // the aggregate here would repeat failures and inspection warnings.
        // A host restart reports its outcome after startup (or after fallback
        // hydration). Aggregate layer reports would duplicate that result and
        // announce success before exec has actually happened.
        if report.forced && !wants_host {
            for notice in report.notices() {
                shell.notice(notice);
            }
            shell.notice(report.summary());
        }
        if let Some(problem) = host_problem {
            shell.notice_error(problem);
        }
        update_status(shell, &app);
        shell.render();
    }
    Ok(app)
}

fn extension_reload_notices(
    reload: &mut crate::reload::ReloadSupervisor,
    result: crate::extensions::ExtensionReloadReport,
    explicit: bool,
) -> Vec<String> {
    use crate::reload::ReloadComponent;
    let mut notices = Vec::new();
    for (name, outcome) in result.processes {
        let problems = match outcome {
            Ok(detail) => {
                if explicit {
                    notices.push(detail);
                }
                Vec::new()
            }
            Err(problem) => vec![problem],
        };
        notices.extend(reload.checked_problems(
            ReloadComponent::Extension(name),
            problems,
            explicit,
        ));
    }
    notices.extend(reload.checked_problems(
        ReloadComponent::ExtensionShortcuts,
        result.shortcuts,
        explicit,
    ));
    for (component, problems) in result.rescans.checked {
        notices.extend(reload.checked_problems(
            ReloadComponent::ExtensionRescan(component),
            problems,
            explicit,
        ));
    }
    if explicit {
        notices.extend(result.details);
        notices.extend(result.rescans.details);
    }
    notices.extend(result.rescans.events);
    // Every event occurrence survives, including identical request-loss notices.
    notices.extend(result.events);
    notices
}

fn provider_reload_notices(
    reload: &mut crate::reload::ReloadSupervisor,
    catalog: crate::extensions::ProviderCatalogReport,
    explicit: bool,
) -> Vec<String> {
    let mut notices = if catalog.checked {
        reload.checked_problems(
            crate::reload::ReloadComponent::ProviderCatalog,
            catalog.problems,
            explicit,
        )
    } else if explicit {
        catalog.problems
    } else {
        Vec::new()
    };
    if explicit {
        notices.extend(catalog.details);
    }
    notices
}

fn reload_interruption_preview(app: &App) -> Vec<String> {
    let mut notices = Vec::new();
    let requests = app.executable_extensions.pending_host_request_count();
    if requests > 0 {
        notices.push(format!("reload: possible interruption of {requests} pending extension host request(s) if their process is replaced"));
    }
    let workers = busy_subagent_workers(app);
    if workers > 0 {
        notices.push(format!("reload: {workers} running subagent worker(s) will be detached by /reload --force; their sessions and queued work are kept"));
    }
    notices
}

/// The two caller-owned operations `crate::reexec` must not implement itself.
struct InteractiveReexecHooks<'a> {
    agent: &'a octet_agent::Agent,
    extensions: &'a mut crate::extensions::ExecutableExtensions,
    /// Whether settled workers were parked for the replacement image.
    parked_workers: bool,
}

#[async_trait::async_trait(?Send)]
impl crate::reexec::ReexecHooks for InteractiveReexecHooks<'_> {
    async fn make_session_durable(&mut self) -> anyhow::Result<()> {
        // Reuse the existing session store: every semantic record is
        // `sync_data`d before its append reports success
        // (`octet-agent/src/session_writer.rs`), so the durable head is made
        // recoverable by observing it rather than by writing a second store.
        // Re-opening replays the file with the same parser `--resume` will.
        let session = self.agent.session();
        let head = session.head_ref().cloned();
        let reopened = Session::open(session.path())?;
        anyhow::ensure!(
            reopened.head_ref() == head.as_ref(),
            "the durable session head does not match the live head"
        );
        // Busy workers were refused or detached before this point; settled
        // workers still hold idle tasks. Park them through their cancellation
        // path so each record is durable before the image is replaced, and the
        // replacement restores them from the roster for later follow-ups.
        if self.agent.active_delegated_worker_count() > 0 {
            self.parked_workers = true;
            let remaining = self
                .agent
                .detach_delegated_workers(WORKER_DETACH_TIMEOUT)
                .await;
            anyhow::ensure!(
                remaining == 0,
                "{remaining} subagent worker(s) did not park before the host replacement"
            );
        }
        Ok(())
    }

    async fn shutdown_extensions(&mut self) -> anyhow::Result<()> {
        // `ExecutableExtensions::shutdown` releases the current session
        // binding and bounds each protocol plus the whole manager with its own
        // hard deadline; no extension child is inherited by the replacement
        // image. The caller can rebuild children after a failed exec.
        self.extensions.shutdown().await;
        self.extensions.discard_stale_host_requests();
        Ok(())
    }
}

/// Live-state inputs for a re-exec decision taken by `/reload`.
///
/// `/reload` is dispatched only at the interactive idle boundary: the main
/// loop drops the active `Run` before queued actions or idle commands run,
/// idle shell escapes are awaited to completion before their outcome returns,
/// every session append is synchronous, and effect approvals are admitted only
/// inside the run pipeline. The five run-owned fields are therefore
/// observations of this boundary rather than guesses. Delegated workers
/// outlive the root run, so their count is read from live state.
fn live_reexec_inputs(background_workers: usize) -> crate::reexec::LiveSafetyInputs {
    crate::reexec::LiveSafetyInputs {
        model_turn_active: false,
        tool_call_active: false,
        shell_child_active: false,
        pending_effect: false,
        session_persistence_in_flight: false,
        background_workers,
    }
}

/// Count delegated workers that replacing this App's owner would interrupt.
///
/// The host count is authoritative whenever delegation is enabled. Settled
/// workers (finished, limit reached, failed, timed out, interrupted) keep a
/// live task only to accept a later follow-up; a rebuild parks them with their
/// outcome and durable session retained, so they never block a reload. The
/// extension presentation is consulted only without a delegation binding, and
/// only for workers it reports as pending or running.
fn busy_subagent_workers(app: &App) -> usize {
    if app.agent.delegation_team_directory().is_some() {
        app.agent.busy_delegated_worker_count()
    } else {
        app.executable_extensions.busy_subagent_worker_count()
    }
}

#[derive(Clone, Debug)]
struct InstalledExtensionChoice {
    name: String,
    label: String,
    description: String,
    enabled: bool,
    toggleable: bool,
}

fn installed_extension_choices(app: &App) -> anyhow::Result<Vec<InstalledExtensionChoice>> {
    let root = crate::extension_package::extensions_root()?;
    let installed = crate::extension_bundle::list_installed(&root)?;
    let summaries = app.executable_extensions.summaries();
    let explicitly_required = app
        .config
        .tools
        .explicit_names()
        .into_iter()
        .flatten()
        .collect::<std::collections::BTreeSet<_>>();
    let current_tools = app
        .agent
        .registered_tool_names()
        .into_iter()
        .collect::<std::collections::BTreeSet<_>>();
    let mut choices = installed
        .into_iter()
        .map(|bundle| {
            let summary = summaries.iter().find(|summary| summary.name == bundle.id);
            let enabled = app
                .config
                .enabled_extensions
                .iter()
                .any(|name| name == &bundle.id);
            let global_source = summary.is_some_and(|summary| {
                matches!(
                    summary.source,
                    octet_agent::extension_process::ExtensionSource::Global
                )
            });
            let unavailable_disable = summary.is_none() && enabled;
            let one_shot_trust_enable = !enabled
                && app
                    .config
                    .invocation_trusted_extensions
                    .iter()
                    .any(|name| name == &bundle.id);
            let alternate_source_trust_enable = !enabled
                && app.config.trusted_extensions.iter().any(|grant| {
                    grant
                        .split_once('@')
                        .is_some_and(|(name, _)| name == bundle.id.as_str())
                });
            let required_tools = summary
                .map(|summary| {
                    summary
                        .tools
                        .iter()
                        .filter(|tool| explicitly_required.contains(tool.as_str()))
                        .cloned()
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let required_by_explicit_tools = enabled && !required_tools.is_empty();
            let colliding_tools = if enabled {
                Vec::new()
            } else {
                summary
                    .map(|summary| {
                        summary
                            .tools
                            .iter()
                            .filter(|tool| current_tools.contains(tool.as_str()))
                            .cloned()
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default()
            };
            let activation_authoritative = !app.config.extension_activation_overridden;
            let toggleable = (global_source || unavailable_disable)
                && activation_authoritative
                && !one_shot_trust_enable
                && !alternate_source_trust_enable
                && !required_by_explicit_tools
                && colliding_tools.is_empty();
            let marker = if enabled { "[x]" } else { "[ ]" };
            let description = match summary {
                Some(_) if !activation_authoritative => format!(
                    "installed {} · activation controlled by project, environment, or CLI; menu is read-only",
                    bundle.version
                ),
                Some(_) if one_shot_trust_enable => format!(
                    "installed {} · one-shot name trust can change source during rebuild; enable on a clean next launch",
                    bundle.version
                ),
                Some(_) if alternate_source_trust_enable => format!(
                    "installed {} · another manifest source has an exact trust grant; enable on a clean next launch",
                    bundle.version
                ),
                Some(_) if required_by_explicit_tools => format!(
                    "installed {} · required by explicit tool(s) {}; disable after removing that allowlist",
                    bundle.version,
                    required_tools.join(", ")
                ),
                Some(_) if !colliding_tools.is_empty() => format!(
                    "installed {} · tool name collision with {}; enable after resolving the active provider",
                    bundle.version,
                    colliding_tools.join(", ")
                ),
                Some(summary) if toggleable => format!(
                    "{} · Host authority: {} · {} · API {}{}",
                    if summary.running {
                        "running"
                    } else {
                        "stopped"
                    },
                    authority_label(&app.config, summary),
                    bundle.version,
                    summary.api_version,
                    if bundle.id == crate::cli::CODEMODE_EXTENSION && crate::cli::pi_codemode_mirrored() {
                        " · also enabled by your Pi settings; Disable here wins"
                    } else {
                        ""
                    },
                ),
                Some(summary) => format!(
                    "installed {} · Host authority: {} · shadowed by {:?} source; toggle unavailable",
                    bundle.version, authority_label(&app.config, summary), summary.source
                ),
                None if unavailable_disable && activation_authoritative => format!(
                    "installed {} · enabled but unavailable in discovery; Enter disables safely",
                    bundle.version
                ),
                None if unavailable_disable => format!(
                    "installed {} · enabled but unavailable; activation override makes the menu read-only",
                    bundle.version
                ),
                None => format!(
                    "installed {} · unavailable in current discovery; cannot enable (see /extensions status)",
                    bundle.version
                ),
            };
            InstalledExtensionChoice {
                name: bundle.id.clone(),
                label: format!("{marker} {}", bundle.id),
                description,
                enabled,
                toggleable,
            }
        })
        .collect::<Vec<_>>();
    // A checkout (`--extension-dir`) or the project can supply extensions that
    // are not installed bundles. Their activation is set where they came from,
    // but their options live here like any other extension's.
    for summary in &summaries {
        if choices.iter().any(|choice| choice.name == summary.name) {
            continue;
        }
        let origin = match summary.source {
            octet_agent::extension_process::ExtensionSource::Project => "the project",
            octet_agent::extension_process::ExtensionSource::Explicit => "--extension-dir",
            octet_agent::extension_process::ExtensionSource::Global => "the extensions directory",
        };
        choices.push(InstalledExtensionChoice {
            name: summary.name.clone(),
            label: format!(
                "{} {}",
                if summary.enabled { "[x]" } else { "[ ]" },
                summary.name
            ),
            description: format!(
                "{} · Host authority: {} · {} · from {origin}; enable or disable it there",
                if summary.running {
                    "running"
                } else {
                    "stopped"
                },
                authority_label(&app.config, summary),
                summary.version,
            ),
            enabled: summary.enabled,
            toggleable: false,
        });
    }
    Ok(choices)
}

async fn extension_management_menu(
    mut app: App,
    shell: &mut InteractiveShell,
    input: &mut EventStream,
) -> anyhow::Result<App> {
    let mut selected = 0usize;
    loop {
        let choices = match installed_extension_choices(&app) {
            Ok(choices) => choices,
            Err(error) => {
                shell.error(format!(
                    "extension menu could not inspect installed bundles: {error}"
                ));
                return Ok(app);
            }
        };
        if choices.is_empty() {
            read_only_document(
                shell,
                input,
                "Extensions",
                "No executable extension bundles are installed.\n\nInstall all five first-party extensions with `/extensions install`, or one with `octet extension install <name>`.".into(),
            )
            .await?;
            return Ok(app);
        }
        let items = choices.iter().map(|choice| choice.label.clone()).collect();
        let descriptions = choices
            .iter()
            .map(|choice| Some(choice.description.clone()))
            .collect();
        let Some(index) = extension_picker(
            shell,
            input,
            OrdinarySurfaceMetadata::with_purpose(
                "Manage extensions",
                "On/off selects activation; Host authority grants run code with your OS permissions (even in safe mode)",
            ),
            items,
            descriptions,
            selected,
        )
        .await?
        else {
            return Ok(app);
        };
        selected = index;
        let choice = &choices[index];
        if choice.enabled {
            // An enabled extension opens straight into its options; Disable is
            // its last entry.
            match extension_options_menu(&mut app, shell, input, &choice.name, choice.toggleable)
                .await?
            {
                ExtensionMenuOutcome::Back => {}
                ExtensionMenuOutcome::ReturnToIdle => return Ok(app),
                ExtensionMenuOutcome::Disable => {
                    (app, _) = set_extension_enabled(app, shell, input, &choice.name, true).await?;
                }
                ExtensionMenuOutcome::GrantHostAuthority => {
                    app =
                        set_extension_host_authority(app, shell, input, &choice.name, true).await?;
                }
                ExtensionMenuOutcome::RevokeHostAuthority => {
                    app = set_extension_host_authority(app, shell, input, &choice.name, false)
                        .await?;
                }
            }
            if shell.close_requested() {
                return Ok(app);
            }
            continue;
        }
        if !choice.toggleable {
            shell.error(format!(
                "{} cannot be toggled from this menu: {}",
                choice.name, choice.description
            ));
            continue;
        }
        let changed;
        (app, changed) = set_extension_enabled(app, shell, input, &choice.name, false).await?;
        let running = app
            .executable_extensions
            .summaries()
            .into_iter()
            .any(|summary| summary.name == choice.name && summary.running && summary.trusted);
        if changed && (running || python_runtime_setup_available(&app, &choice.name)) {
            // Native runtime setup remains reachable without a running factory.
            match extension_options_menu(&mut app, shell, input, &choice.name, true).await? {
                ExtensionMenuOutcome::Disable => {
                    (app, _) = set_extension_enabled(app, shell, input, &choice.name, true).await?;
                }
                ExtensionMenuOutcome::GrantHostAuthority => {
                    app =
                        set_extension_host_authority(app, shell, input, &choice.name, true).await?;
                }
                ExtensionMenuOutcome::RevokeHostAuthority => {
                    app = set_extension_host_authority(app, shell, input, &choice.name, false)
                        .await?;
                }
                ExtensionMenuOutcome::Back => {}
                ExtensionMenuOutcome::ReturnToIdle => return Ok(app),
            }
            if shell.close_requested() {
                return Ok(app);
            }
        }
    }
}

/// The next thinking level when the user presses the cycle gesture.
///
/// One total, typed rule serves both the idle and the active-run paths. It
/// takes the *current selection* as an optional `ReasoningConfig` and always
/// returns a level the active model advertises, so:
/// - a press always advances, including from a selection the model no longer
///   lists or that has no portable level (an unmapped value starts at the first
///   advertised level);
/// - the walk is strictly ascending through the advertised levels and wraps
///   from the last one back to the first; and
/// - no lookup can fail, because an unmappable current value is a start
///   position rather than an error.
///
/// The earlier implementations diverged: the active path matched a display
/// string, so a token-budget or otherwise unlabelled selection silently matched
/// nothing and never cycled, while the idle path propagated a translation
/// failure out of the interactive loop.
fn next_thinking_level(
    levels: &[ThinkingLevel],
    current: Option<&ReasoningConfig>,
    model: &octet_ai::Model,
) -> anyhow::Result<ThinkingLevel> {
    let Some(first) = levels.first().copied() else {
        anyhow::bail!("no thinking levels are available");
    };
    // A selection with no portable level is not an error: treat it as "not
    // positioned yet" so the press lands on the first advertised level.
    let index = current
        .and_then(|reasoning| level_from_reasoning(reasoning, model).ok())
        .and_then(|current| levels.iter().position(|level| *level == current));
    Ok(match index {
        Some(index) => levels[(index + 1) % levels.len()],
        None => first,
    })
}

fn app_thinking_levels(app: &App) -> Vec<ThinkingLevel> {
    supported_levels_with_subagents(&app.model, app.subagents_available())
}

async fn thinking_configuration_picker(
    app: &App,
    shell: &mut InteractiveShell,
    input: &mut EventStream,
) -> anyhow::Result<Option<(ReasoningMode, ThinkingLevel)>> {
    let levels = supported_levels_with_subagents(&app.model, app.subagents_available());
    let codex_context = codex_context_surface(&app.model);
    let Some(level) = thinking_picker(shell, input, &levels, codex_context.as_ref()).await? else {
        return Ok(None);
    };
    Ok(Some((ReasoningMode::Standard, level)))
}

/// Codex context-window facts for the effort menu, or `None` on every other
/// route.
///
/// Source limits come from the registered model, not subscription-plan guesses.
fn codex_context_surface(model: &octet_ai::Model) -> Option<commands::CodexContextSurface> {
    commands::CodexContextSurface::capture(model)
}

fn delegated_session_text(
    session: &Session,
    theme: &OctetTheme,
    width: u16,
    verbose_tools: bool,
) -> anyhow::Result<String> {
    crate::tui::view::delegated_session_document(session, theme, width, verbose_tools)
}

fn delegated_session_overlay_text(transcript: &str, theme: &OctetTheme) -> String {
    let dot = if theme.unicode() { "•" } else { "*" };
    format!(
        "{} {}\n{}\n\n{transcript}",
        theme.settled_event_dot("neutral", dot),
        theme.bold(&theme.fg("foreground", "Delegated worker transcript")),
        theme.dim("read-only · mutation remains owner-bound to agent_sessions"),
    )
}

#[derive(Clone, Debug)]
struct SubagentViewEntry {
    node_id: String,
    label: String,
    description: String,
    /// Declared generic presentation state, lowercased. The panel derives its
    /// group headings from this and never from the row text.
    state: String,
    session_reference: Option<String>,
    fallback_detail: String,
}

/// Display group for one declared generic presentation state.
///
/// Live work is expanded by default; terminal states collapse behind their
/// heading so a long-lived parent session cannot bury its running workers under
/// finished ones. `openall` is adding per-worker model/reasoning to the typed
/// presentation, so the group table stays separate from the row text.
fn subagent_group_for(state: &str) -> (&'static str, u8, bool) {
    match state {
        "running" => ("Running", 0, false),
        "pending" => ("Queued", 1, false),
        "degraded" => ("Blocked", 2, false),
        "active" => ("Active", 3, false),
        "succeeded" => ("Done", 4, true),
        "failed" => ("Failed", 5, true),
        "stopped" | "cancelled" => ("Stopped", 6, true),
        "unavailable" => ("Unavailable", 7, true),
        "empty" | "loading" => ("Pending state", 8, false),
        _ => ("Other", 9, true),
    }
}

/// Order entries into their display groups and derive the group index ranges.
///
/// Only ordering changes here: every worker keeps its stable node id and its
/// opaque session reference, and no session identifier enters the display text.
fn order_subagent_entries(
    entries: Vec<SubagentViewEntry>,
) -> (Vec<SubagentViewEntry>, Vec<crate::tui::view::SubagentGroup>) {
    let mut order: Vec<usize> = (0..entries.len()).collect();
    order.sort_by_key(|index| {
        let (_, priority, _) = subagent_group_for(&entries[*index].state);
        (priority, *index)
    });
    let mut groups: Vec<crate::tui::view::SubagentGroup> = Vec::new();
    let mut ordered: Vec<SubagentViewEntry> = Vec::with_capacity(entries.len());
    for (position, source) in order.into_iter().enumerate() {
        let entry = &entries[source];
        let (label, _, collapsible) = subagent_group_for(&entry.state);
        match groups.last_mut() {
            Some(group) if group.label == label => group.indices.push(position),
            _ => groups.push(crate::tui::view::SubagentGroup {
                label: label.to_owned(),
                indices: vec![position],
                collapsible,
            }),
        }
        ordered.push(entry.clone());
    }
    (ordered, groups)
}

fn subagent_view_entries_from_presentation(
    view: crate::extensions::ExtensionPresentationView,
) -> Option<(String, Vec<SubagentViewEntry>)> {
    // Panel titles are surface names only. Per-worker states live on the group
    // rows and key affordances live in the picker's action footer, so the
    // status label's counts stay in status/telemetry/notices instead of the
    // header. A blank collection title falls back to the surface name rather
    // than inventing chrome.
    let collection = view.snapshot.collection?;
    let title = {
        let declared = collection.title.trim();
        if declared.is_empty() {
            "Subagents".to_owned()
        } else {
            declared.to_owned()
        }
    };
    let detail = collection.detail;
    let entries = collection
        .nodes
        .into_iter()
        .map(|node| {
            let state = format!("{:?}", node.state).to_lowercase();
            let description = node.secondary.clone().unwrap_or_else(|| state.clone());
            let session_reference = node
                .references
                .iter()
                .find(|reference| {
                    reference.kind == octet_agent::ExtensionPresentationReferenceKind::Session
                })
                .map(|reference| reference.id.clone());
            let fallback_detail = detail
                .as_ref()
                .filter(|detail| detail.node_id.as_deref() == Some(node.id.as_str()))
                .map(|detail| detail.body.clone())
                .unwrap_or_else(|| {
                    format!(
                        "{}\n\nState: {state}\nTranscript is not available yet.",
                        node.label
                    )
                });
            SubagentViewEntry {
                node_id: node.id,
                label: node.label,
                description,
                state,
                session_reference,
                fallback_detail,
            }
        })
        .collect();
    Some((title, entries))
}

fn subagent_view_entries(
    extensions: &crate::extensions::ExecutableExtensions,
) -> Option<(String, Vec<SubagentViewEntry>)> {
    let view = extensions
        .presentation_views()
        .into_iter()
        .find(|view| view.extension == "octet-subagents")?;
    subagent_view_entries_from_presentation(view)
}

fn subagent_picker_snapshot(
    title: &str,
    entries: &[SubagentViewEntry],
    notices: Vec<String>,
) -> SubagentPickerSnapshot {
    let (ordered, groups) = order_subagent_entries(entries.to_vec());
    SubagentPickerSnapshot {
        // Surface name only: the rows carry the per-worker states and the
        // picker chrome renders `picker_hints`/`panel_action_footer` for key
        // affordances. Nothing may silently re-add hints or counts here.
        title: title.to_owned(),
        items: ordered.iter().map(|entry| entry.label.clone()).collect(),
        descriptions: ordered
            .iter()
            .map(|entry| Some(entry.description.clone()))
            .collect(),
        node_ids: ordered.iter().map(|entry| entry.node_id.clone()).collect(),
        groups,
        notices,
    }
}

struct SubagentRefreshContext<'a> {
    extensions: &'a mut crate::extensions::ExecutableExtensions,
    last_error: Option<String>,
}

fn refresh_subagent_snapshot<'a, 'extensions>(
    context: &'a mut SubagentRefreshContext<'extensions>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = SubagentPickerSnapshot> + 'a>> {
    Box::pin(async move {
        let refresh_result = tokio::time::timeout(
            Duration::from_millis(750),
            context
                .extensions
                .execute_command_without_confirmation("subagents", vec!["status".into()]),
        )
        .await;
        let refresh_error = match refresh_result {
            Err(_) => Some(
                "subagent view live refresh timed out; showing the last accepted state".to_owned(),
            ),
            Ok(Ok(Some(output))) if output.contains("failed closed") => Some(
                "subagent view live refresh failed closed; showing the last accepted state"
                    .to_owned(),
            ),
            Ok(Ok(Some(_))) => None,
            Ok(Ok(None)) => Some(
                "subagent view live refresh is unavailable; showing the last accepted state"
                    .to_owned(),
            ),
            Ok(Err(error)) => Some(format!(
                "subagent view live refresh failed; showing the last accepted state: {error}"
            )),
        };
        let notices = context.extensions.drain_events();
        if refresh_error != context.last_error {
            if let Some(error) = refresh_error.as_ref() {
                context.extensions.record_subagent_refresh_error(error);
            }
            context.last_error = refresh_error;
        }
        match subagent_view_entries(context.extensions) {
            Some((title, entries)) => subagent_picker_snapshot(&title, &entries, notices),
            None => SubagentPickerSnapshot {
                title: "Subagents".into(),
                items: Vec::new(),
                descriptions: Vec::new(),
                node_ids: Vec::new(),
                groups: Vec::new(),
                notices,
            },
        }
    })
}

/// The stop target (the worker's agent id) behind a live list node, taken from
/// the destructive "stop" action the octet-subagents presentation attaches to
/// that node. A worker without one is not running.
fn subagent_stop_target(
    extensions: &crate::extensions::ExecutableExtensions,
    node_id: &str,
) -> Option<String> {
    let view = extensions
        .presentation_views()
        .into_iter()
        .find(|view| view.extension == "octet-subagents")?;
    let node = view
        .snapshot
        .collection
        .as_ref()?
        .nodes
        .iter()
        .find(|node| node.id == node_id)?;
    node.action_ids.iter().find_map(|action_id| {
        view.snapshot
            .actions
            .iter()
            .find(|action| &action.id == action_id)
            .filter(|action| {
                action.command == "subagents"
                    && action.arguments.first().map(String::as_str) == Some("stop")
            })
            .and_then(|action| action.arguments.get(1).cloned())
    })
}

/// Only executable registrations belong in completion. Built-ins and prompt
/// templates retain their existing precedence in the shell and dispatcher.
fn native_slash_command_suggestions(
    extensions: &crate::extensions::ExecutableExtensions,
) -> Vec<(String, String)> {
    let ready = extensions.summaries();
    extensions
        .command_suggestions()
        .into_iter()
        .filter(|(name, _)| {
            let Some(owner) = extensions.command_owner(name) else {
                return false;
            };
            (name != "subagents" || owner == crate::extensions::SUBAGENTS_EXTENSION_NAME)
                && ready.iter().any(|summary| {
                    summary.name == owner
                        && summary.running
                        && summary.health.as_ref().is_none_or(|health| {
                            health.state == octet_agent::ExtensionHealthState::Ready
                        })
                })
        })
        .collect()
}

/// Admit only the runtime command registered by the first-party package.
fn subagents_command_arguments(
    text: &str,
    extensions: &crate::extensions::ExecutableExtensions,
) -> Option<Vec<String>> {
    let (name, arguments) = split_prompt_invocation(text)?;
    (name == "subagents"
        && extensions.command_owner(name).as_deref()
            == Some(crate::extensions::SUBAGENTS_EXTENSION_NAME))
    .then(|| arguments.split_whitespace().map(str::to_owned).collect())
}

fn subagent_list_requested(arguments: &[String]) -> bool {
    arguments.is_empty()
        || matches!(arguments, [action] if matches!(action.as_str(), "list" | "status"))
}

// Keep runtime-command construction out of the idle dispatcher's poll frame.
fn run_subagents_command<'a, S>(
    app: &'a mut App,
    shell: &'a mut InteractiveShell,
    input: &'a mut S,
    arguments: Vec<String>,
) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + 'a>>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin + 'a,
{
    Box::pin(async move {
        // Revalidate after an idle-boundary reload or session transition. Another
        // extension declaring the same command never gains worker authority.
        if app
            .executable_extensions
            .command_owner("subagents")
            .as_deref()
            != Some(crate::extensions::SUBAGENTS_EXTENSION_NAME)
        {
            shell.error(
                "first-party subagent command is unavailable; see /extensions status".into(),
            );
            return Ok(());
        }
        let open_list = subagent_list_requested(&arguments);
        let dialogs = app.executable_extensions.lifecycle_snapshot();
        let result = {
            let mut confirmations = InteractiveExtensionConfirmations {
                shell,
                input,
                dialogs: &dialogs,
                input_retired: false,
            };
            run_interactive_extension_command(
                app,
                &mut confirmations,
                Some(crate::extensions::SUBAGENTS_EXTENSION_NAME),
                "subagents",
                arguments,
                false,
                0,
            )
            .await
        };
        request_extension_ui(shell, app);
        match result {
            Ok(Some(output)) if open_list => subagents_view(app, shell, input, output).await?,
            Ok(Some(output)) if output.trim().is_empty() => shell.notice("/subagents completed"),
            Ok(Some(output)) => shell.show_extension_output("subagents", output),
            Ok(None) => shell.error("first-party subagent command is unavailable".into()),
            Err(error) => shell.error(format!("subagent command failed: {error}")),
        }
        Ok(())
    })
}

fn show_live_extension_result(
    shell: &mut InteractiveShell,
    extension: &str,
    name: &str,
    result: anyhow::Result<String>,
) {
    match result {
        Ok(output) if output.trim().is_empty() => {}
        Ok(output) => shell.show_extension_output(name, output),
        Err(_) => shell.notice_error(format!(
            "extension {extension} command /{name} failed or timed out; check /extensions status or disable the extension"
        )),
    }
    shell.render();
}

fn run_typed_extension_command<'a, S>(
    app: &'a mut App,
    shell: &'a mut InteractiveShell,
    input: &'a mut S,
    owner: String,
    name: String,
    arguments: Vec<String>,
) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + 'a>>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin + 'a,
{
    Box::pin(async move {
        // Never reroute a queued invocation after reload/session replacement.
        // A collision name is public only: the extension still receives the
        // command it registered.
        let Some(registered) = app
            .executable_extensions
            .registered_command_name(&owner, &name)
            .filter(|_| {
                app.executable_extensions.command_owner(&name).as_deref() == Some(owner.as_str())
                    && native_slash_command_suggestions(&app.executable_extensions)
                        .iter()
                        .any(|(command, _)| command == &name)
            })
        else {
            shell.error(format!("/{name} is unavailable; see /extensions status"));
            return Ok(());
        };
        let dialogs = app.executable_extensions.lifecycle_snapshot();
        let result = {
            let mut confirmations = InteractiveExtensionConfirmations {
                shell,
                input,
                dialogs: &dialogs,
                input_retired: false,
            };
            run_interactive_extension_command(
                app,
                &mut confirmations,
                Some(&owner),
                &registered,
                arguments,
                true,
                0,
            )
            .await
        };
        request_extension_ui(shell, app);
        match result {
            Ok(Some(output)) if output.trim().is_empty() => {}
            Ok(Some(output)) => shell.show_extension_output(&name, output),
            Ok(None) => shell.error(format!("/{name} is unavailable")),
            Err(error) => shell.error(format!("/{name} failed: {error}")),
        }
        Ok(())
    })
}

async fn subagents_view<S>(
    app: &mut App,
    shell: &mut InteractiveShell,
    input: &mut S,
    command_output: String,
) -> anyhow::Result<()>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    let unavailable = (!command_output.trim().is_empty()).then_some(command_output);
    if unavailable.as_deref().is_some_and(|output| {
        output.contains("failed closed")
            || output.contains(" Warning]")
            || output.contains(" Error]")
            || output.contains("confirmation denied")
            || output.contains("input cancelled")
            || output.contains("extension events because the consumer lagged")
            || output
                .lines()
                .any(|line| line.starts_with("warning:") || line.starts_with("error:"))
    }) {
        shell.notice(
            "subagent command reported extension diagnostics; showing the last accepted state (see /extensions status)",
        );
    }
    let mut selected_node_id = None::<String>;
    loop {
        let mut notices = app.executable_extensions.drain_events();
        notices.extend(app.synchronize_extension_provider_catalog());
        let Some((title, entries)) = subagent_view_entries(&app.executable_extensions) else {
            for notice in notices {
                shell.notice(notice);
            }
            read_only_document(
                shell,
                input,
                "Subagents",
                unavailable
                    .as_deref()
                    .unwrap_or("No subagents for this session.")
                    .to_owned(),
            )
            .await?;
            return Ok(());
        };
        if entries.is_empty() {
            for notice in notices {
                shell.notice(notice);
            }
            read_only_document(
                shell,
                input,
                "Subagents",
                unavailable
                    .as_deref()
                    .unwrap_or("No subagents for this session.")
                    .to_owned(),
            )
            .await?;
            return Ok(());
        }
        let initial_selected = selected_node_id
            .as_ref()
            .and_then(|id| entries.iter().position(|entry| &entry.node_id == id))
            .unwrap_or(0);
        let initial = subagent_picker_snapshot(&title, &entries, notices);
        let selected_id = {
            let mut refresh = SubagentRefreshContext {
                extensions: &mut app.executable_extensions,
                last_error: None,
            };
            subagent_picker(
                shell,
                input,
                initial,
                initial_selected,
                &mut refresh,
                refresh_subagent_snapshot,
            )
            .await?
        };
        let Some(selected_id) = selected_id else {
            return Ok(());
        };
        selected_node_id = Some(selected_id.clone());

        // Revalidate the stable node and typed reference against the newest
        // accepted presentation revision immediately before opening it.
        let mut notices = app.executable_extensions.drain_events();
        notices.extend(app.synchronize_extension_provider_catalog());
        for notice in notices {
            shell.notice(notice);
        }
        let Some((_, current_entries)) = subagent_view_entries(&app.executable_extensions) else {
            shell.error("subagent state changed before the transcript could open".into());
            continue;
        };
        let Some(entry) = current_entries
            .iter()
            .find(|entry| entry.node_id == selected_id)
        else {
            shell.error("the selected subagent is no longer available".into());
            continue;
        };
        let reference = entry.session_reference.clone();
        let principal = reference.as_deref().and_then(|reference| {
            app.executable_extensions
                .presentation_session_reference_principal(reference)
        });
        let node_id = entry.node_id.clone();
        let fallback_detail = entry.fallback_detail.clone();
        let theme = shell.theme();
        let verbose_tools = shell.verbose_tools();
        let initial_width = shell.read_only_document_width();
        let initial_text = if let (Some(principal), Some(reference)) =
            (principal.as_deref(), reference.as_deref())
        {
            match app
                .agent
                .open_delegated_session_reference(principal, reference)
            {
                Ok(Some(session)) => {
                    delegated_session_text(&session, &theme, initial_width, verbose_tools)?
                }
                Ok(None) => format!(
                    "{}\n\nThe delegated transcript is no longer available for this parent session.",
                    fallback_detail
                ),
                Err(error) => format!(
                    "{}\n\nFailed to open the delegated transcript: {error}",
                    fallback_detail
                ),
            }
        } else {
            fallback_detail.clone()
        };
        let refresh = |width| {
            let current_fallback = subagent_view_entries(&app.executable_extensions)
                .and_then(|(_, entries)| {
                    entries
                        .into_iter()
                        .find(|candidate| candidate.node_id == node_id)
                })
                .map(|candidate| candidate.fallback_detail)
                .unwrap_or_else(|| fallback_detail.clone());
            let result: anyhow::Result<Option<String>> = if let (Some(principal), Some(reference)) =
                (principal.as_deref(), reference.as_deref())
            {
                match app
                    .agent
                    .open_delegated_session_reference(principal, reference)
                {
                    Ok(Some(session)) => {
                        delegated_session_text(&session, &theme, width, verbose_tools).map(Some)
                    }
                    Ok(None) => Ok(Some(format!(
                        "{}\n\nThe delegated transcript is no longer available for this parent session.",
                        current_fallback
                    ))),
                    Err(error) => Ok(Some(format!(
                        "{}\n\nFailed to open the delegated transcript: {error}",
                        current_fallback
                    ))),
                }
            } else {
                Ok(Some(current_fallback))
            };
            std::future::ready(result)
        };
        read_only_document_live_styled(
            shell,
            input,
            format!("{} · read-only transcript", entry.label),
            initial_text,
            refresh,
        )
        .await?;
        if shell.close_requested() {
            return Ok(());
        }
    }
}

#[cfg(test)]
fn restore_session_head(path: &std::path::Path, head: EntryId) -> anyhow::Result<()> {
    let mut session = Session::open(path)?;
    session.checkout(head)?;
    Ok(())
}

/// Which additive lifecycle notification one reconfiguration owes extensions.
#[derive(Clone, Copy)]
enum HostNotification {
    ModelSelected,
    ReasoningSelected,
    SessionInfoChanged,
}

impl HostNotification {
    /// Classify one reconfiguration before it consumes its payload.
    fn of(reconfig: &Reconfig) -> Self {
        match reconfig {
            Reconfig::Model(_) => Self::ModelSelected,
            Reconfig::Thinking(_) | Reconfig::ThinkingMode { .. } => Self::ReasoningSelected,
            Reconfig::NewSession | Reconfig::Resume(_) | Reconfig::Fork(_) => {
                Self::SessionInfoChanged
            }
        }
    }

    /// Publish the notification to the negotiated v2 subscribers.
    fn publish(self, extensions: &mut crate::extensions::ExecutableExtensions) {
        match self {
            Self::ModelSelected => {
                extensions.notify_model_selected_all();
                extensions.notify_session_info_changed_all();
            }
            Self::ReasoningSelected => extensions.notify_reasoning_selected_all(),
            Self::SessionInfoChanged => extensions.notify_session_info_changed_all(),
        }
    }
}

/// Apply the latest keyboard selection retained by an App-borrowing lifecycle wait.
async fn apply_deferred_thinking<S>(
    mut app: App,
    shell: &mut InteractiveShell,
    input: &mut S,
    reload: &mut crate::reload::ReloadSupervisor,
) -> anyhow::Result<App>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    if shell.deferred_thinking().is_none() {
        return Ok(app);
    }
    // Rebinding to another model/session retires an old wait's selection.
    update_status(shell, &app);
    while let Some(reasoning) = shell.take_deferred_thinking() {
        let selectable = app_thinking_levels(&app).into_iter().any(|level| {
            requested_thinking_to_reasoning(level, &app.model, app.subagents_available())
                .is_ok_and(|choice| choice == reasoning)
        });
        if selectable {
            app = select_thinking(app, shell, input, reasoning, None, reload).await?;
        } else {
            shell.error("thinking unchanged: selected level is no longer available".into());
            shell.cancel_thinking_submission("selected thinking level is no longer available");
            update_status(shell, &app);
            shell.render();
        }
    }
    Ok(app)
}

/// Commit the next idle request's thinking without replacing App or extensions.
/// The Agent validates the advertised choice and observation runtime, persists
/// Config for ordinary routes, and retains qualified Responses replay semantics.
fn select_idle_thinking(app: &mut App, reasoning: ReasoningConfig) -> anyhow::Result<()> {
    if app.model.responses_features().reasoning_effort_updates {
        // Keep the qualified durable replay control; idle selection must not
        // manufacture protocol qualification for other endpoints.
        app.agent.set_reasoning(reasoning)?;
    } else {
        let label = reasoning_label(&reasoning);
        app.agent
            .select_model_at_idle(app.model.clone(), reasoning, label)?;
    }
    app.reasoning = app.agent.reasoning().clone();
    // A chosen effort must outrank Pi's default on every later /reload.
    app.keep_thinking_choice();
    app.executable_extensions.refresh_host_state(
        app.agent.session(),
        &app.model,
        &app.reasoning,
        &app.sessions,
    );
    Ok(())
}

/// Apply a user thinking selection before saving its startup preference.
fn select_thinking<'a, S>(
    app: App,
    shell: &'a mut InteractiveShell,
    input: &'a mut S,
    reasoning: ReasoningConfig,
    picker: Option<(ReasoningMode, ThinkingLevel)>,
    reload: &'a mut crate::reload::ReloadSupervisor,
) -> Pin<Box<dyn Future<Output = anyhow::Result<App>> + 'a>>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin + 'a,
{
    // Queued controls have several selection arms. Keep their rebuild-backed
    // futures heap-owned so the idle dispatcher does not duplicate stack frames.
    Box::pin(async move {
        shell.begin_thinking_wait();
        let result = select_thinking_inner(app, shell, input, reasoning, picker, reload).await;
        shell.end_thinking_wait(result.is_err());
        result
    })
}

async fn select_thinking_inner<S>(
    mut app: App,
    shell: &mut InteractiveShell,
    input: &mut S,
    reasoning: ReasoningConfig,
    picker: Option<(ReasoningMode, ThinkingLevel)>,
    reload: &mut crate::reload::ReloadSupervisor,
) -> anyhow::Result<App>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    let mode = picker.map(|(mode, _)| mode);
    // Preserve the portable picker default (e.g. high, not a model-specific
    // token budget); slash commands retain their effective reasoning label.
    let preference = picker.map_or_else(
        || reasoning_label(&reasoning),
        |(_, level)| level.label().to_owned(),
    );
    let transitioned = mode.is_some_and(|mode| mode != app.reasoning_mode);
    if !transitioned {
        if let Err(error) = select_idle_thinking(&mut app, reasoning.clone()) {
            shell.error(format!("thinking unchanged: {error}"));
            shell.cancel_thinking_submission("thinking change failed");
            update_status(shell, &app);
            shell.render();
            return Ok(app);
        }
    }
    if transitioned {
        // Advance the local cursor before borrowing App. A second press during
        // rebuild must advance from this selection, not from the old effort.
        shell.begin_thinking_selection(&reasoning);
        shell.render();
        let target = reasoning.clone();
        let reconfig = match mode {
            Some(mode) => Reconfig::ThinkingMode { mode, reasoning },
            None => Reconfig::Thinking(reasoning),
        };
        app = transition(app, shell, input, reconfig).await?;
        if app.reasoning != target {
            return Ok(app);
        }
    }
    // Repaint before preference I/O or extension configuration observers. The
    // wait's input owner retains any later presses as one latest local choice.
    update_status(shell, &app);
    shell.render();
    let persisted = await_with_ctrl_c(
        persist_configuration(Some(&mut app.executable_extensions), || {
            let receipt = crate::cli::persist_thinking_selection(&preference, mode)?;
            if let Some(receipt) = receipt {
                reload.acknowledge_applied_write(&receipt);
            }
            Ok(())
        }),
        shell,
        input,
    )
    .await;
    match persisted {
        Some(Err(error)) => {
            let message = format!("failed to save thinking preference: {error}");
            shell.error(message.clone());
            shell.cancel_thinking_submission(&message);
        }
        None => shell.cancel_thinking_submission("thinking change interrupted"),
        Some(Ok(())) => {}
    }
    if !transitioned {
        app.executable_extensions.notify_reasoning_selected_all();
    }
    Ok(app)
}

fn transition<'a, S>(
    app: App,
    shell: &'a mut InteractiveShell,
    input: &'a mut S,
    reconfig: Reconfig,
) -> Pin<Box<dyn Future<Output = anyhow::Result<App>> + 'a>>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin + 'a,
{
    change_session(app, shell, input, reconfig, None)
}

/// Apply `reconfig` and announce it as `done`. As in Pi, nothing is announced
/// when the current session is kept (pi
/// packages/coding-agent/src/modes/interactive/interactive-mode.ts:7354-7367).
fn change_session<'a, S>(
    mut app: App,
    shell: &'a mut InteractiveShell,
    input: &'a mut S,
    reconfig: Reconfig,
    done: Option<&'static str>,
) -> Pin<Box<dyn Future<Output = anyhow::Result<App>> + 'a>>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin + 'a,
{
    // All queued model/session/thinking arms share this heap-owned rebuild.
    Box::pin(async move {
        use octet_agent::extension_process::ExtensionHook;
        let before = match &reconfig {
            Reconfig::NewSession => Some(serde_json::json!({"reason":"new"})),
            Reconfig::Resume(path) => {
                Some(serde_json::json!({"reason":"resume","targetSessionFile":path}))
            }
            _ => None,
        };
        let mut notices = Vec::new();
        if let Some(payload) = before {
            let hook = ExtensionHook::SessionBeforeSwitch;
            match leave_session(&mut app, shell, input, hook, payload).await {
                Some(said) => notices = said,
                None => return Ok(app),
            }
        }
        let app = transition_after_before(app, shell, input, reconfig).await?;
        for notice in notices {
            shell.notice(notice);
        }
        if let Some(done) = done {
            shell.notice(done);
        }
        Ok(app)
    })
}

async fn transition_after_before<S>(
    mut app: App,
    shell: &mut InteractiveShell,
    input: &mut S,
    reconfig: Reconfig,
) -> anyhow::Result<App>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    let direct_reasoning = match &reconfig {
        Reconfig::Thinking(reasoning) => Some(reasoning),
        Reconfig::ThinkingMode { mode, reasoning } if *mode == app.reasoning_mode => {
            Some(reasoning)
        }
        _ => None,
    };
    if let Some(reasoning) = direct_reasoning {
        match select_idle_thinking(&mut app, reasoning.clone()) {
            Ok(()) => {
                app.reasoning = app.agent.reasoning().clone();
                update_status(shell, &app);
                app.executable_extensions.notify_reasoning_selected_all();
            }
            Err(error) => shell.error(format!("thinking unchanged: {error}")),
        }
        return Ok(app);
    }
    let _diagnostics = crate::output::defer_tui_diagnostics();
    if let Reconfig::Model(id) = &reconfig {
        if app.catalog.resolve(id).is_err() {
            app = run_blocking_lifecycle(shell, input, "loading models…", move || {
                let notice = app.enrich_catalog_for_surface();
                Ok((app, notice))
            })
            .await
            .map(|(app, notice)| {
                if let Some(notice) = notice {
                    shell.notice(notice);
                }
                app
            })?;
            shell.set_model_cycle(app.model_cycle());
        }
        if let Err(error) = app.catalog.resolve(id) {
            shell.error(error.to_string());
            return Ok(app);
        }
    }
    app.executable_extensions
        .revoke_terminal_grant_for_shell(shell, "the model or foreground session is changing");
    let had_fast = app.agent.service_tier().is_some();
    let host_notification = HostNotification::of(&reconfig);
    // A transition may replace the active durable session (`/resume`, `/new`,
    // `/fork`, `/clone`). Herdr's pane reference must follow it, exactly as the
    // Pi integration refreshes its session reference on every `agent_start`.
    let previous_session_id = herdr_session_id(&app);
    let start_source = herdr_reconfig_source(&reconfig);
    // A model transition is the user's explicit session choice. It must survive
    // later rebuilds and stay authoritative over session-only resource
    // contributions (for example a mirrored Pi default model).
    let explicit_model_change = matches!(&reconfig, Reconfig::Model(_));
    let explicit_reasoning_change = matches!(
        &reconfig,
        Reconfig::Thinking(_) | Reconfig::ThinkingMode { .. }
    );
    let in_place = if let Reconfig::Model(id) = &reconfig {
        match crate::app::try_apply_model_reconfig(&mut app, id) {
            Ok(selected) => selected,
            Err(error) => {
                shell.error(format!("model unchanged: {error}"));
                return Ok(app);
            }
        }
    } else {
        false
    };
    let mut app = if in_place {
        app
    } else {
        run_blocking_lifecycle(shell, input, "reconfiguring…", move || {
            apply_reconfig(app, reconfig)
        })
        .await?
    };
    if explicit_model_change {
        app.keep_model_choice();
    }
    if explicit_reasoning_change {
        app.keep_thinking_choice();
    }
    if !in_place {
        refresh_resource_paths(&mut app, shell, input).await?;
        shell.hydrate(app.agent.session())?;
        let session_id = herdr_session_id(&app);
        if session_id != previous_session_id {
            shell.herdr_session_changed(session_id, start_source, herdr_launch_scope(&app));
        }
        app.executable_extensions
            .activate_session_lifecycle_driver();
    }
    // Model and thinking changes are acknowledged by stable chrome, not a
    // duplicate transcript notice. Session-operation notices remain caller-owned.
    update_status(shell, &app);
    if had_fast && app.agent.service_tier().is_none() {
        shell.notice("Fast mode: off after the model/session change; use /fast on on a supported route to enable it again");
    }
    host_notification.publish(&mut app.executable_extensions);
    Ok(app)
}

/// The opaque, path-free session id `octet --resume <id>` accepts, when the
/// active session has a usable durable identity.
///
/// Only the id is ever reported: Herdr's Pi integration also sends an
/// `agent_session_path`, and octet deliberately does not — its transcript path
/// never leaves the process.
fn herdr_session_id(app: &App) -> Option<String> {
    resumable_session_id(app.agent.session(), &app.config.session_dir)
}

/// The session a forced restart resumes in the new process. A `--no-session`
/// transcript lives in a store the new process cannot see and is deleted by this
/// one's exit handling, which `exec` would skip, so that restart is refused.
fn restart_session_id(app: &App) -> Result<String, String> {
    if crate::session_store::is_ephemeral_transcript_root(&app.config.session_dir) {
        return Err("reload failed: a --no-session run keeps no session to resume; quit and start octet again to restart".into());
    }
    terminal_goal_session_id(app.agent.session()).map_err(|_| {
        "reload failed: restart session identity; save this session before retrying /reload --force".to_owned()
    })
}

/// The id `octet --resume` accepts, or `None` for a `--no-session` transcript:
/// it is deleted when octet exits, so nothing may offer to resume it.
fn resumable_session_id(session: &Session, session_dir: &Path) -> Option<String> {
    if crate::session_store::is_ephemeral_transcript_root(session_dir) {
        return None;
    }
    terminal_goal_session_id(session).ok()
}

/// A restored lookup needs the same store root and workspace as the live App;
/// a session id alone is only unique within that pair.
fn herdr_launch_scope(app: &App) -> crate::herdr::restore::LaunchScope {
    crate::herdr::restore::LaunchScope::new(
        &app.config.session_dir,
        &app.config.workspace,
        &app.config.invocation_cwd,
    )
}

/// The Pi-style `session_start` reason for a launch selection.
fn herdr_startup_source(selector: &ResumeSelector) -> Option<&'static str> {
    match selector {
        ResumeSelector::New => Some("startup"),
        ResumeSelector::Continue | ResumeSelector::Resume(_) | ResumeSelector::File(_) => {
            Some("resume")
        }
        ResumeSelector::Fork(_) => Some("fork"),
    }
}

/// The Pi-style `session_start` reason for an in-process session transition.
fn herdr_reconfig_source(reconfig: &Reconfig) -> Option<&'static str> {
    match reconfig {
        Reconfig::NewSession => Some("startup"),
        Reconfig::Resume(_) => Some("resume"),
        Reconfig::Fork(_) => Some("fork"),
        Reconfig::Model(_) | Reconfig::Thinking(_) | Reconfig::ThinkingMode { .. } => None,
    }
}

fn bounded_extension_session_id(session_id: String) -> anyhow::Result<String> {
    if session_id.len() > MAX_JSON_RPC_ID_BYTES {
        anyhow::bail!("session identifier exceeds the API 0.3 result bound");
    }
    Ok(session_id)
}

fn session_id_for_path(path: &Path) -> anyhow::Result<String> {
    let session_id = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| anyhow::anyhow!("session path has no valid identifier"))?;
    bounded_extension_session_id(session_id)
}

async fn create_extension_session<S>(
    app: &App,
    shell: &mut InteractiveShell,
    input: &mut S,
) -> anyhow::Result<String>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    let path = app.sessions.new_path(&crate::modes::timestamp());
    run_blocking_lifecycle(shell, input, "creating session…", move || {
        let mut prepared = None;
        let session = open_launch_session(&mut prepared, SessionSelection::CreateNew(path))?;
        bounded_extension_session_id(terminal_goal_session_id(&session)?)
    })
    .await
}

async fn fork_extension_session<S>(
    app: &App,
    shell: &mut InteractiveShell,
    input: &mut S,
    entry_id: Option<String>,
    at: bool,
) -> anyhow::Result<String>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    let sessions = app.sessions.clone();
    let source_path = app.agent.session().path().to_owned();
    let destination = sessions.new_path(&crate::modes::timestamp());
    let checkpoint = match entry_id {
        None => app.agent.session().head(),
        Some(entry_id) => {
            let entry_id = EntryId(entry_id);
            let entry = app.agent.session().entry(&entry_id).ok_or_else(|| {
                anyhow::anyhow!("fork entry `{}` is not in this session", entry_id.0)
            })?;
            if at {
                Some(entry_id)
            } else {
                entry.parent.clone()
            }
        }
    };
    run_blocking_lifecycle(shell, input, "forking session…", move || {
        let path = fork_active_session(&sessions, &source_path, destination, checkpoint.as_ref())?;
        session_id_for_path(&path)
    })
    .await
}

async fn open_extension_session<S>(
    path: PathBuf,
    shell: &mut InteractiveShell,
    input: &mut S,
    label: &'static str,
) -> anyhow::Result<Session>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    run_blocking_lifecycle(shell, input, label, move || {
        let mut prepared = None;
        open_launch_session(&mut prepared, SessionSelection::OpenExisting(path))
    })
    .await
}

pub(super) fn replace_extension_active_session(
    app: &mut App,
    session: Session,
    reason: &'static str,
) -> anyhow::Result<String> {
    replace_extension_active_session_with_setup(app, session, reason, None)
}

fn replace_extension_active_session_with_setup(
    app: &mut App,
    session: Session,
    reason: &'static str,
    setup: Option<(u64, octet_agent::extension_process::ExtensionResourceOwner)>,
) -> anyhow::Result<String> {
    let session_id = bounded_extension_session_id(terminal_goal_session_id(&session)?)?;
    app.agent.replace_session_at_idle(session)?;
    app.goal_session_id = session_id.clone();
    let goal_store: Arc<dyn octet_agent::GoalStore> = app.goal_store.clone();
    app.goal_driver = octet_agent::GoalDriver::new(goal_store, session_id.clone());
    app.executable_extensions
        .transition_active_session_with_setup(
            app.agent.session(),
            &app.model,
            &app.reasoning,
            &app.sessions,
            reason,
            setup,
        );
    // Pi 1.0.2 dist/core/agent-session-runtime.js:120-125 rebinds the
    // retained extension runner before withSession. Native code must rebind
    // its owner-scoped services too; restarting the process loses the command.
    if app.agent.delegation_team_directory().is_some() {
        app.executable_extensions.bind_agent_sessions(&app.agent)?;
    }
    Ok(session_id)
}

async fn prepare_active_extension_session_snapshot<S>(
    app: &mut App,
    shell: &mut InteractiveShell,
    input: &mut S,
    cancellation: &octet_agent::CancellationToken,
) -> anyhow::Result<crate::extensions::PreparedSessionSnapshot>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    let future = app
        .executable_extensions
        .wait_for_active_session_snapshot_prepared(cancellation.clone());
    match await_with_ctrl_c_and_extensions(
        future,
        shell,
        input,
        Some(&mut app.executable_extensions),
    )
    .await
    {
        Some(result) => result,
        None => {
            cancellation.cancel();
            Err(anyhow::anyhow!("session snapshot readiness interrupted"))
        }
    }
}

// Pi setup writes are synchronous: its factory thread is blocked waiting for
// the native receipt and cannot dispatch snapshot preparation. Return the
// committed, owner-fenced inline facts instead. The async creation/completion
// boundaries still require the peer's matching prepared-snapshot acknowledgement.
fn validate_extension_session_setup_receipt(
    app: &App,
    request: &ExtensionSessionLifecycleRequest,
    parent: u64,
    owner: &octet_agent::extension_process::ExtensionResourceOwner,
) -> Result<(), String> {
    if request.is_cancelled() {
        return Err("session setup snapshot readiness cancelled".into());
    }
    if !app
        .executable_extensions
        .session_setup_is_current(parent, owner)
    {
        return Err("session setup parent/foreground owner retired".into());
    }
    Ok(())
}

async fn create_extension_session_with_options<S>(
    app: &mut App,
    shell: &mut InteractiveShell,
    input: &mut S,
    request: &ExtensionSessionLifecycleRequest,
    session_replaced: &mut bool,
    parent_session: Option<String>,
    setup: Option<(u64, octet_agent::extension_process::ExtensionResourceOwner)>,
) -> anyhow::Result<Option<String>>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    let path = app.sessions.new_path(&crate::modes::timestamp());
    let cwd = app.config.workspace.clone();
    let session = run_blocking_lifecycle(shell, input, "creating session…", move || {
        let mut prepared = None;
        let mut session = open_launch_session(&mut prepared, SessionSelection::CreateNew(path))?;
        session.initialize_header(&cwd, parent_session)?;
        Ok(session)
    })
    .await?;
    if request.is_cancelled() {
        return Ok(None);
    }
    app.executable_extensions
        .revoke_terminal_grant_for_shell(shell, "the foreground session is being replaced");
    let session_id =
        replace_extension_active_session_with_setup(app, session, "new", setup.clone())?;
    *session_replaced = true;
    let cancellation = request.cancellation_token();
    let prepared =
        prepare_active_extension_session_snapshot(app, shell, input, &cancellation).await?;
    if request.is_cancelled() {
        return Ok(None);
    }
    if let Some((parent, previous_owner)) = setup.as_ref() {
        // Creation changes the session identity, not the admitted command's
        // process generation. Validate the new native owner, not the retired
        // session owner that authorized the replacement.
        let owner = octet_agent::extension_process::ExtensionResourceOwner {
            session_id: app.agent.session().resource_owner_key(),
            ..previous_owner.clone()
        };
        if !app
            .executable_extensions
            .session_setup_is_current(*parent, &owner)
        {
            return Err(anyhow::anyhow!(
                "session setup parent/foreground owner retired"
            ));
        }
        drop(prepared);
    } else {
        app.executable_extensions
            .start_session_lifecycle_after_snapshot(prepared, &cancellation)?;
    }
    Ok(Some(session_id))
}

async fn mutate_extension_session_setup<S>(
    app: &mut App,
    shell: &mut InteractiveShell,
    input: &mut S,
    request: &ExtensionSessionLifecycleRequest,
    setup: (u64, octet_agent::extension_process::ExtensionResourceOwner),
    namespace: String,
    mutation: serde_json::Value,
) -> Result<serde_json::Value, String>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    let (parent, owner) = setup;
    if request.is_cancelled() {
        return Err("session setup request cancelled".into());
    }
    if !app
        .executable_extensions
        .session_setup_is_current(parent, &owner)
    {
        return Err("session setup parent/foreground owner retired".into());
    }
    match mutation.get("kind").and_then(serde_json::Value::as_str) {
        Some("append") => {
            let entry = mutation
                .get("entry")
                .cloned()
                .ok_or("session setup entry missing")?;
            let name = (entry["type"] == "session_info")
                .then(|| entry["name"].as_str().map(str::to_owned))
                .flatten();
            let id = app
                .agent
                .session_mut()
                .append_pi_setup_entry(&namespace, owner.process_generation, entry)
                .map_err(|e| e.to_string())?;
            if let Some(name) = name {
                app.sessions
                    .rename(&app.goal_session_id, &name)
                    .map_err(|e| e.to_string())?;
            }
            app.executable_extensions.refresh_host_state(
                app.agent.session(),
                &app.model,
                &app.reasoning,
                &app.sessions,
            );
            shell
                .hydrate(app.agent.session())
                .map_err(|e| e.to_string())?;
            validate_extension_session_setup_receipt(app, request, parent, &owner)?;
            Ok(
                serde_json::json!({"entry_id":id.0, "context":app.executable_extensions.session_setup_context(&owner).map_err(|e| e.to_string())?}),
            )
        }
        Some("branch") => {
            if let Some(id) = mutation["entry_id"].as_str() {
                app.agent
                    .session_mut()
                    .checkout(octet_agent::EntryId(id.into()))
            } else {
                app.agent.session_mut().checkout_root()
            }
            .map_err(|e| e.to_string())?;
            app.executable_extensions.refresh_host_state(
                app.agent.session(),
                &app.model,
                &app.reasoning,
                &app.sessions,
            );
            shell
                .hydrate(app.agent.session())
                .map_err(|e| e.to_string())?;
            validate_extension_session_setup_receipt(app, request, parent, &owner)?;
            Ok(
                serde_json::json!({"context":app.executable_extensions.session_setup_context(&owner).map_err(|e| e.to_string())?}),
            )
        }
        Some("complete") => {
            app.executable_extensions.refresh_host_state(
                app.agent.session(),
                &app.model,
                &app.reasoning,
                &app.sessions,
            );
            let cancellation = request.cancellation_token();
            let prepared =
                prepare_active_extension_session_snapshot(app, shell, input, &cancellation)
                    .await
                    .map_err(|error| error.to_string())?;
            let starts = app
                .executable_extensions
                .complete_session_setup_after_snapshot(parent, &owner, prepared, &cancellation)
                .map_err(|error| error.to_string())?;
            let mut future = Box::pin(async move {
                for (process, session, reason) in starts {
                    process
                        .start_session_hook_binding_with_reason(session, reason)
                        .await
                        .map_err(|e| e.to_string())?;
                }
                Ok::<_, String>(())
            });
            match await_with_ctrl_c_and_extensions(
                future.as_mut(),
                shell,
                input,
                Some(&mut app.executable_extensions),
            )
            .await
            {
                Some(result) => result?,
                None => {
                    cancellation.cancel();
                    return Err("session setup completion interrupted".into());
                }
            }
            Ok(
                serde_json::json!({"context":app.executable_extensions.session_setup_context(&owner).map_err(|e| e.to_string())?}),
            )
        }
        _ => Err("invalid session setup mutation".into()),
    }
}

async fn switch_extension_session<S>(
    app: &mut App,
    shell: &mut InteractiveShell,
    input: &mut S,
    request: &ExtensionSessionLifecycleRequest,
    session_replaced: &mut bool,
    session_id: String,
    reason: &'static str,
) -> anyhow::Result<Option<String>>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    let path = app.sessions.path_by_id(&session_id)?;
    let session = open_extension_session(path, shell, input, "switching session…").await?;
    if request.is_cancelled() {
        return Ok(None);
    }
    app.executable_extensions
        .revoke_terminal_grant_for_shell(shell, "the foreground session is being replaced");
    let session_id = replace_extension_active_session(app, session, reason)?;
    *session_replaced = true;
    let cancellation = request.cancellation_token();
    let prepared =
        prepare_active_extension_session_snapshot(app, shell, input, &cancellation).await?;
    if request.is_cancelled() {
        return Ok(None);
    }
    app.executable_extensions
        .start_session_lifecycle_after_snapshot(prepared, &cancellation)?;
    Ok(Some(session_id))
}

/// The same sole idle owner used by create/fork/switch. Keep the native future
/// alive through cancellation so provider accounting and after-hooks settle.
async fn compact_extension_session<S>(
    app: &mut App,
    shell: &mut InteractiveShell,
    input: &mut S,
    instructions: Option<&str>,
    cancellation: octet_agent::CancellationToken,
) -> Result<octet_agent::extension_process::ExtensionSessionCompactionResult, String>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    if let Some(message) = cost_limit_message(app) {
        return Err(message);
    }
    let before = app.agent.session().entries().len();
    shell.set_run_label("compacting…");
    shell.render();
    app.executable_extensions.notify_compaction_started_all();
    let result = {
        let mut compaction = Box::pin(app.agent.compact_session_with_instructions(
            instructions,
            cancellation.clone(),
            |_| {},
        ));
        match await_with_ctrl_c_and_extensions(
            compaction.as_mut(),
            shell,
            input,
            Some(&mut app.executable_extensions),
        )
        .await
        {
            Some(result) => result,
            None => {
                cancellation.cancel();
                compaction.await
            }
        }
    };
    shell.set_run_label("idle");
    let result = result.map_err(|error| error.to_string()).and_then(|_| {
        // A session_compact hook may append private metadata. The head then is
        // not the committed checkpoint; use the new native Compaction entry.
        app.agent.session().entries()[before..]
            .iter()
            .find_map(|entry| {
                if let octet_agent::EntryValue::Compaction {
                    summary,
                    first_kept,
                    ..
                } = &entry.value
                {
                    Some(
                        octet_agent::extension_process::ExtensionSessionCompactionResult {
                            entry_id: entry.id.0.clone(),
                            summary: summary.clone(),
                            first_kept: first_kept.0.clone(),
                        },
                    )
                } else {
                    None
                }
            })
            .ok_or_else(|| {
                "native compaction returned without a committed entry; do not retry".to_owned()
            })
    });
    match &result {
        Ok(_) => {
            app.executable_extensions.notify_compaction_settled_all();
            shell.notice("extension session compact completed");
        }
        Err(error) => {
            app.executable_extensions
                .notify_compaction_failed_all(error);
            shell.error(format!("extension session compact failed: {error}"));
        }
    }
    update_status(shell, app);
    shell.render();
    result
}

/// Ask the extensions whether the user may leave this session. `None` keeps it:
/// one of them refused, or the user stopped waiting for the answer. Otherwise it
/// is what they said meanwhile, to be shown once the next session's transcript
/// is in place.
async fn leave_session<S>(
    app: &mut App,
    shell: &mut InteractiveShell,
    input: &mut S,
    hook: octet_agent::extension_process::ExtensionHook,
    payload: serde_json::Value,
) -> Option<Vec<String>>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    let snapshot = app.executable_extensions.lifecycle_snapshot();
    let owner = app.agent.session().resource_owner_key();
    let mut future = Box::pin(snapshot.before_session_change(&owner, hook, payload));
    let refused = await_with_ctrl_c_and_extensions(
        future.as_mut(),
        shell,
        input,
        Some(&mut app.executable_extensions),
    )
    .await;
    match refused {
        Some(false) => Some(app.executable_extensions.drain_events_for_shell(shell)),
        Some(true) => {
            shell.notice("An extension kept the current session");
            None
        }
        None => {
            shell.notice("Kept the current session");
            None
        }
    }
}

async fn execute_extension_session_lifecycle<S>(
    app: &mut App,
    shell: &mut InteractiveShell,
    input: &mut S,
    request: ExtensionSessionLifecycleRequest,
) -> bool
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    if request.is_cancelled() {
        return false;
    }
    let operation = request.operation().clone();
    use octet_agent::extension_process::ExtensionHook;
    let before = match &operation {
        ExtensionSessionLifecycleOperation::Create
        | ExtensionSessionLifecycleOperation::CreateWithOptions { .. } => Some((
            ExtensionHook::SessionBeforeSwitch,
            serde_json::json!({"reason":"new"}),
        )),
        ExtensionSessionLifecycleOperation::Switch { session_id } => {
            match app.sessions.path_by_id(session_id) {
                Ok(path) => Some((
                    ExtensionHook::SessionBeforeSwitch,
                    serde_json::json!({"reason":"resume","targetSessionFile":path}),
                )),
                Err(error) => {
                    request.respond_replacement(Err(ExtensionSessionLifecycleError::Failed));
                    shell.error(error.to_string());
                    return false;
                }
            }
        }
        ExtensionSessionLifecycleOperation::Fork { entry_id, at } => Some((
            ExtensionHook::SessionBeforeFork,
            serde_json::json!({"entryId":entry_id.clone().or_else(|| app.agent.session().head().map(|id| id.0)),"position":if *at { "at" } else { "before" }}),
        )),
        _ => None,
    };
    let mut notices = Vec::new();
    if let Some((hook, payload)) = before {
        match leave_session(app, shell, input, hook, payload).await {
            Some(said) => notices = said,
            None => {
                request.respond_replacement(Err(ExtensionSessionLifecycleError::Cancelled));
                return false;
            }
        }
    }
    let active_session_operation = matches!(
        &operation,
        ExtensionSessionLifecycleOperation::Create
            | ExtensionSessionLifecycleOperation::CreateWithOptions { .. }
            | ExtensionSessionLifecycleOperation::Fork { .. }
            | ExtensionSessionLifecycleOperation::Switch { .. }
    );
    if active_session_operation {
        // Park before retiring extension ownership or creating a new session.
        // A timeout keeps the outgoing writer and all its services installed.
        if let Err(notice) = park_workers_for_replacement(app, "session replacement").await {
            request
                .respond_replacement(Err(ExtensionSessionLifecycleError::Refused(notice.clone())));
            shell.error(notice);
            return false;
        }
    }
    let mut session_replaced = false;
    let mut result = match operation.clone() {
        ExtensionSessionLifecycleOperation::Setup {
            parent_request_id,
            owner,
            namespace,
            mutation,
        } => {
            let result = mutate_extension_session_setup(
                app,
                shell,
                input,
                &request,
                (parent_request_id, owner),
                namespace,
                mutation,
            )
            .await;
            request.respond_setup(result);
            return false;
        }
        ExtensionSessionLifecycleOperation::CreateWithOptions {
            parent_session,
            setup_parent: Some(parent),
        } => {
            let result = create_extension_session_with_options(
                app,
                shell,
                input,
                &request,
                &mut session_replaced,
                parent_session,
                Some(parent.clone()),
            )
            .await;
            let result = if session_replaced {
                shell.hydrate(app.agent.session()).and(result)
            } else {
                result
            };
            for notice in notices {
                shell.notice(notice);
            }
            let result = result.and_then(|id| {
                let id = id.ok_or_else(|| anyhow::anyhow!("session creation interrupted"))?;
                let owner = octet_agent::extension_process::ExtensionResourceOwner { session_id: app.agent.session().resource_owner_key(), ..parent.1 };
                Ok(serde_json::json!({"session_id":id,"context":app.executable_extensions.session_setup_context(&owner)?}))
            }).map_err(|e| e.to_string());
            if !session_replaced {
                let _ = app.agent.reattach_delegated_workers();
            }
            request.respond_setup(result);
            request_extension_ui(shell, app);
            update_status(shell, app);
            return session_replaced;
        }
        ExtensionSessionLifecycleOperation::CreateWithOptions {
            parent_session,
            setup_parent: None,
        } => {
            create_extension_session_with_options(
                app,
                shell,
                input,
                &request,
                &mut session_replaced,
                parent_session,
                None,
            )
            .await
        }
        ExtensionSessionLifecycleOperation::ModelControl(_) => {
            let result = model_controls::apply_idle_request(app, &request);
            // Publish the native snapshot before waking the synchronous caller.
            request_extension_ui(shell, app);
            update_status(shell, app);
            request.respond_model_control(result);
            return false; // same Session and executable-extension binding
        }
        ExtensionSessionLifecycleOperation::Compact { instructions } => {
            let result = if request
                .resource_owner()
                .is_some_and(|owner| owner.session_id == app.agent.session().resource_owner_key())
            {
                compact_extension_session(
                    app,
                    shell,
                    input,
                    instructions.as_deref(),
                    request.cancellation_token(),
                )
                .await
            } else {
                Err("session compaction owner is not the current foreground session".into())
            };
            if let (Some(parent), Some(owner)) = (
                request.compaction_callback_parent(),
                request.resource_owner(),
            ) {
                if !request.is_cancelled() {
                    if let Some(process) =
                        app.executable_extensions.compaction_callback_process(owner)
                    {
                        let callback = process.run_compaction_callback(
                            app.agent.session_mut(),
                            owner,
                            parent,
                            &result,
                            request.cancellation_token(),
                        );
                        match await_with_ctrl_c_and_extensions(
                            callback,
                            shell,
                            input,
                            Some(&mut app.executable_extensions),
                        )
                        .await
                        {
                            Some(Ok(())) => {}
                            Some(Err(error)) => shell.error(error),
                            None => shell.error("compaction callback interrupted".into()),
                        }
                    }
                }
            }
            // Even post-commit errors settle as failures. Never rebuild, roll
            // back, or retry the durable session to turn them into success.
            request.respond_compaction(result);
            return false;
        }
        ExtensionSessionLifecycleOperation::WaitForIdle => app
            .agent
            .session()
            .path()
            .file_stem()
            .and_then(|value| value.to_str())
            .map(|id| Some(id.to_owned()))
            .ok_or_else(|| anyhow::anyhow!("active session has no durable identifier")),
        // Pi `newSession` and `fork` replace the active session.
        ExtensionSessionLifecycleOperation::Create => {
            match create_extension_session(app, shell, input).await {
                Ok(session_id) => {
                    switch_extension_session(
                        app,
                        shell,
                        input,
                        &request,
                        &mut session_replaced,
                        session_id,
                        "new",
                    )
                    .await
                }
                Err(error) => Err(error),
            }
        }
        ExtensionSessionLifecycleOperation::Fork { entry_id, at } => {
            match fork_extension_session(app, shell, input, entry_id, at).await {
                Ok(session_id) => {
                    switch_extension_session(
                        app,
                        shell,
                        input,
                        &request,
                        &mut session_replaced,
                        session_id,
                        "fork",
                    )
                    .await
                }
                Err(error) => Err(error),
            }
        }
        ExtensionSessionLifecycleOperation::Switch { session_id } => {
            switch_extension_session(
                app,
                shell,
                input,
                &request,
                &mut session_replaced,
                session_id,
                "resume",
            )
            .await
        }
        // Pi `reload` reloads extensions and resources; the idle loop already
        // marked them stale and applies the reload at its next boundary. The
        // session itself stays as it is.
        ExtensionSessionLifecycleOperation::Reload => Ok(Some(app.goal_session_id.clone())),
    };
    if active_session_operation && !session_replaced {
        let _ = app.agent.reattach_delegated_workers();
    }
    let active_session_replaced = session_replaced
        || (active_session_operation
            && result.as_ref().is_ok_and(|session_id| session_id.is_some()));
    if active_session_replaced {
        // A cancelled response must not leave the visible transcript bound to
        // the discarded session, so hydrate before observing cancellation.
        if let Err(error) = shell.hydrate(app.agent.session()) {
            result = Err(error);
        }
    }
    for notice in notices {
        shell.notice(notice);
    }
    if request.is_cancelled() {
        return active_session_replaced;
    }
    let method = match operation {
        ExtensionSessionLifecycleOperation::ModelControl(_) => "model_control",
        ExtensionSessionLifecycleOperation::WaitForIdle => "wait_for_idle",
        ExtensionSessionLifecycleOperation::Create
        | ExtensionSessionLifecycleOperation::CreateWithOptions { .. } => "create",
        ExtensionSessionLifecycleOperation::Setup { .. } => "setup",
        ExtensionSessionLifecycleOperation::Fork { .. } => "fork",
        ExtensionSessionLifecycleOperation::Switch { .. } => "switch",
        ExtensionSessionLifecycleOperation::Reload => "reload",
        ExtensionSessionLifecycleOperation::Compact { .. } => "compact",
    };
    match result {
        Ok(Some(session_id)) => {
            request.respond_replacement(Ok(session_id));
            request_extension_ui(shell, app);
            update_status(shell, app);
            if method != "wait_for_idle" {
                shell.notice(format!("extension session {method} completed"));
            }
        }
        Ok(None) => return false,
        Err(error) => {
            request.respond_replacement(Err(ExtensionSessionLifecycleError::Failed));
            shell.error(format!("extension session {method} failed: {error:#}"));
        }
    }
    shell.render();
    active_session_replaced
}

async fn pick_session_path(
    shell: &mut InteractiveShell,
    input: &mut EventStream,
    store: &crate::session_store::SessionStore,
    current_session_path: Option<&std::path::Path>,
) -> anyhow::Result<Option<std::path::PathBuf>> {
    let store_for_listing = store.clone();
    let sessions = run_blocking_lifecycle(shell, input, "discovering sessions…", move || {
        Ok(store_for_listing.list())
    })
    .await?;
    session_picker(shell, input, &sessions, store, current_session_path).await
}

pub(super) fn active_fork_messages(session: &Session) -> Vec<crate::tui::view::ForkMessage> {
    // Pi offers user boundaries from the entire durable tree, not just the
    // active ancestry. Forking an abandoned prompt still creates a new file.
    let mut messages = session
        .entries()
        .iter()
        .filter_map(|entry| {
            let octet_agent::EntryValue::Message(octet_ai::Message::User(user)) = &entry.value
            else {
                return None;
            };
            if entry
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.custom_message.as_ref())
                .is_some()
                || user
                    .content
                    .iter()
                    .any(|part| matches!(part, octet_ai::UserPart::ToolResult(_)))
            {
                return None;
            }
            let text = user
                .content
                .iter()
                .filter_map(|part| match part {
                    octet_ai::UserPart::Text(text) => Some(text.as_str()),
                    octet_ai::UserPart::Media(_) | octet_ai::UserPart::ToolResult(_) => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            (!text.trim().is_empty()).then(|| crate::tui::view::ForkMessage {
                entry_id: entry.id.0.clone(),
                text,
                whole_conversation: false,
            })
        })
        .collect::<Vec<_>>();

    if !messages.is_empty() {
        if let Some(head) = session.head_ref() {
            messages.push(crate::tui::view::ForkMessage {
                entry_id: head.0.clone(),
                text: String::new(),
                whole_conversation: true,
            });
        }
    }
    messages
}

pub(super) fn fork_active_session(
    sessions: &crate::session_store::SessionStore,
    source_path: &std::path::Path,
    destination: std::path::PathBuf,
    checkpoint: Option<&EntryId>,
) -> anyhow::Result<std::path::PathBuf> {
    let source = Session::open_read_only(source_path).with_context(|| {
        format!(
            "could not open current session for forking: {}",
            source_path.display()
        )
    })?;
    let source_id = source
        .path()
        .file_stem()
        .and_then(|stem| stem.to_str())
        .ok_or_else(|| anyhow::anyhow!("current session has no valid id"))?;
    let forked = source.fork_to(destination.clone(), checkpoint)?;
    drop(forked);
    if let Some(checkpoint) = checkpoint {
        let destination_id = destination
            .file_stem()
            .and_then(|stem| stem.to_str())
            .ok_or_else(|| anyhow::anyhow!("forked session has no valid id"))?;
        if let Err(error) =
            sessions.set_fork_provenance(destination_id, source_id, checkpoint.0.as_str())
        {
            let _ = std::fs::remove_file(&destination);
            return Err(error);
        }
    }
    Ok(destination)
}

async fn fork_active_session_lifecycle(
    app: &App,
    checkpoint: EntryId,
    shell: &mut InteractiveShell,
    input: &mut EventStream,
) -> anyhow::Result<std::path::PathBuf> {
    let sessions = app.sessions.clone();
    let source_path = app.agent.session().path().to_owned();
    let destination = sessions.new_path(&crate::modes::timestamp());
    run_blocking_lifecycle(shell, input, "forking session…", move || {
        fork_active_session(&sessions, &source_path, destination, Some(&checkpoint))
    })
    .await
}

async fn fork_session(
    mut app: App,
    shell: &mut InteractiveShell,
    input: &mut EventStream,
) -> anyhow::Result<App> {
    let messages = active_fork_messages(app.agent.session());
    if messages.is_empty() {
        shell.notice("No messages to fork from");
        return Ok(app);
    }
    let whole_conversation_head = messages
        .iter()
        .find(|message| message.whole_conversation)
        .map(|message| message.entry_id.clone());
    let Some((entry_id, text)) = message_picker(shell, input, messages).await? else {
        return Ok(app);
    };
    let at = text.is_empty() && whole_conversation_head.as_ref() == Some(&entry_id);
    let Some(notices) = leave_session(
        &mut app,
        shell,
        input,
        octet_agent::extension_process::ExtensionHook::SessionBeforeFork,
        serde_json::json!({"entryId":entry_id,"position":if at { "at" } else { "before" }}),
    )
    .await
    else {
        return Ok(app);
    };
    let session_id = fork_extension_session(&app, shell, input, Some(entry_id), at).await?;
    let destination = app.sessions.path_by_id(&session_id)?;
    app = transition_after_before(app, shell, input, Reconfig::Fork(destination)).await?;
    shell.prefill_editor(text);
    for notice in notices {
        shell.notice(notice);
    }
    shell.notice("Forked to new session");
    Ok(app)
}

async fn clone_session(
    mut app: App,
    shell: &mut InteractiveShell,
    input: &mut EventStream,
) -> anyhow::Result<App> {
    let Some(head) = app.agent.session().head() else {
        shell.notice("Nothing to clone yet");
        return Ok(app);
    };
    let Some(notices) = leave_session(
        &mut app,
        shell,
        input,
        octet_agent::extension_process::ExtensionHook::SessionBeforeFork,
        serde_json::json!({"entryId":head.0,"position":"at"}),
    )
    .await
    else {
        return Ok(app);
    };
    let destination = fork_active_session_lifecycle(&app, head, shell, input).await?;
    app = transition_after_before(app, shell, input, Reconfig::Fork(destination)).await?;
    shell.clear_editor();
    for notice in notices {
        shell.notice(notice);
    }
    shell.notice("Cloned to new session");
    Ok(app)
}

#[allow(clippy::too_many_arguments)]
async fn apply_pending_actions(
    mut app: App,
    shell: &mut InteractiveShell,
    input: &mut EventStream,
    pending_actions: &mut VecDeque<PendingIdleAction>,
    goal_deadline: &mut Option<Instant>,
    // Reborrowed once per idle pass: the request must survive the loop without
    // handing the controller away.
    mut reexec: Option<&mut crate::reexec::ReexecController>,
    pending_reexec: &mut Option<crate::reexec::ReexecPlan>,
    reload: &mut crate::reload::ReloadSupervisor,
) -> anyhow::Result<App> {
    while !shell.close_requested() {
        // Display choices made by the foreground owner must survive resource
        // synchronization and unrelated queued model/session transitions.
        if let Some(config) = shell.runtime_config() {
            app.config.theme = config.theme.clone();
            app.config.theme_explicit = config.theme_explicit;
            app.config.show_images = config.show_images;
            app.config.show_durations = config.show_durations;
        }
        // Commands already ran during streaming. Only their remaining callbacks
        // cross this boundary: Run held the sole mutable Agent/session writer,
        // so session replacement and synchronous append must wait for settlement.
        while !app.executable_extensions.active_commands.is_empty() {
            let (name, command) = app.executable_extensions.active_commands.remove(0);
            let extension = command.extension_name().to_owned();
            let dialogs = app.executable_extensions.lifecycle_snapshot();
            let mut frontend = InteractiveExtensionConfirmations {
                shell,
                input,
                dialogs: &dialogs,
                input_retired: false,
            };
            let result =
                finish_interactive_extension_command(&mut app, &mut frontend, command).await;
            show_live_extension_result(shell, &extension, &name, result);
            *goal_deadline = recovered_goal_deadline(&app)?;
        }
        refresh_resource_paths(&mut app, shell, input).await?;
        let Some(action) = pending_actions.pop_front() else {
            shell.set_pending_controls(Vec::new());
            break;
        };
        shell.set_pending_controls(model_controls::queue_labels(pending_actions));
        match action {
            PendingIdleAction::ExtensionModelControl { owner, selection } => {
                model_controls::apply_queued_control(&mut app, shell, &owner, &selection);
            }
            PendingIdleAction::ExtensionActiveThinking { .. } => {
                unreachable!("run settlement converts active controls")
            }
            PendingIdleAction::Login(provider) => match validate_provider(provider.as_deref()) {
                Ok("codex") => login_codex(&mut app, shell, input).await?,
                Ok("custom") => login_custom(shell)?,
                Ok(_) => unreachable!(),
                Err(e) => shell.error(e.to_string()),
            },
            PendingIdleAction::Setup => {
                app = setup_provider(app, shell, input).await?;
            }
            PendingIdleAction::Logout(provider) => match validate_provider(provider.as_deref()) {
                Ok("codex") => {
                    app = logout_codex(app, shell, input).await?;
                }
                Ok("custom") => {
                    app = logout_custom(app, shell, input).await?;
                }
                Ok(_) => unreachable!(),
                Err(e) => shell.error(e.to_string()),
            },
            PendingIdleAction::Fast(enabled) => {
                apply_fast_command(&mut app, shell, Some(enabled));
            }
            PendingIdleAction::CacheWarming(mode) => {
                if let Err(error) = commands::set_cache_warming(&mut app, mode) {
                    shell.error(format!("failed to save cache warming: {error}"));
                } else {
                    shell.notice(format!(
                        "Cache warming: {} (saved to user config)",
                        crate::config::cache_warming_label(mode)
                    ));
                }
            }
            PendingIdleAction::SyncCacheWarming(mode) => {
                app.config.cache_warming = mode;
                if app.agent.cache_warming_mode() != mode {
                    if let Err(error) = app.agent.set_cache_warming_mode(mode) {
                        shell.error(error.to_string());
                    }
                }
            }
            PendingIdleAction::ChangeModel(term) => {
                let Some(id) = model_for_term(&mut app, shell, input, term.0).await? else {
                    continue;
                };
                let applied;
                (app, applied) = switch_and_save_model(app, shell, input, id, reload).await?;
                if applied {
                    shell.notice("model change applied at the idle boundary");
                } else {
                    shell.notice("queued model change was not applied");
                }
            }
            PendingIdleAction::ActiveThinkingSelection(reasoning)
            | PendingIdleAction::ChangeThinking(reasoning) => {
                app = select_thinking(app, shell, input, reasoning, None, reload).await?;
            }
            PendingIdleAction::ChangeThinkingLevel(level) => {
                match requested_thinking_to_reasoning(level, &app.model, app.subagents_available())
                {
                    Ok(reasoning) => {
                        app = select_thinking(app, shell, input, reasoning, None, reload).await?;
                    }
                    Err(error) => {
                        shell.error(format!("thinking unchanged: {error}"));
                        update_status(shell, &app);
                        shell.render();
                    }
                }
            }
            PendingIdleAction::PersistThinkingPreference(preference) => {
                if let Err(error) =
                    persist_configuration(Some(&mut app.executable_extensions), || {
                        crate::cli::persist_reasoning(&preference)
                    })
                    .await
                {
                    shell.error(format!("failed to save thinking preference: {error}"));
                }
            }
            PendingIdleAction::NewSession => {
                app = change_session(
                    app,
                    shell,
                    input,
                    Reconfig::NewSession,
                    Some("queued new session created"),
                )
                .await?;
            }
            PendingIdleAction::ResumeSession(Some(id)) => match app.sessions.path_by_id(&id) {
                Ok(path) => {
                    app = change_session(
                        app,
                        shell,
                        input,
                        Reconfig::Resume(path),
                        Some("queued session resumed"),
                    )
                    .await?;
                }
                Err(error) => shell.error(error.to_string()),
            },
            PendingIdleAction::ResumeSession(None) => {
                if let Some(path) = pick_session_path(
                    shell,
                    input,
                    &app.sessions,
                    Some(app.agent.session().path()),
                )
                .await?
                {
                    app = change_session(
                        app,
                        shell,
                        input,
                        Reconfig::Resume(path),
                        Some("queued session resumed"),
                    )
                    .await?;
                }
            }
            PendingIdleAction::Import(path) => {
                if let Some(destination) =
                    session_tree_menu::import(&mut app, shell, input, path).await?
                {
                    app = change_session(
                        app,
                        shell,
                        input,
                        Reconfig::Resume(destination),
                        Some("resumed the new imported session"),
                    )
                    .await?;
                }
            }
            PendingIdleAction::Share => {
                session_tree_menu::share(&mut app, shell, input).await?;
            }
            PendingIdleAction::Tree => {
                session_tree_menu::navigate(&mut app, shell, input).await?;
            }
            PendingIdleAction::Fork => {
                app = fork_session(app, shell, input).await?;
            }
            PendingIdleAction::Clone => {
                app = clone_session(app, shell, input).await?;
            }
            PendingIdleAction::Compact => {
                compact_interactively(&mut app, shell, input, false, None).await;
            }
            PendingIdleAction::CompactWithInstructions(instructions) => {
                compact_interactively(&mut app, shell, input, false, Some(&instructions)).await;
            }
            PendingIdleAction::AutoCompact(setting) => {
                configure_auto_compaction(&mut app, shell, setting)?;
                update_status(shell, &app);
            }
            PendingIdleAction::ShowContext => {
                shell.show_context_report(crate::tui::context::ContextReport::capture(&app, &[]));
            }
            PendingIdleAction::ReloadResources => {
                let (next, plan, _applied) = reload_resources_with_reexec(
                    app,
                    shell,
                    input,
                    reexec.as_deref_mut(),
                    HostPass::ResourcesOnly,
                    reload,
                )
                .await?;
                app = next;
                if let Some(plan) = plan {
                    *pending_reexec = Some(plan);
                    break;
                }
            }
            PendingIdleAction::PickModel => {
                if let Some(model) = open_model_picker(&mut app, shell, input, "").await? {
                    (app, _) = switch_and_save_model(app, shell, input, model, reload).await?;
                }
            }
            PendingIdleAction::PickThinking => {
                if let Some((mode, level)) =
                    thinking_configuration_picker(&app, shell, input).await?
                {
                    let reasoning = requested_thinking_to_reasoning(
                        level,
                        &app.model,
                        app.subagents_available(),
                    )?;
                    app =
                        select_thinking(app, shell, input, reasoning, Some((mode, level)), reload)
                            .await?;
                }
            }
            PendingIdleAction::Skills(sub) => {
                if sub == commands::SkillsSubcommand::Reload {
                    let (next, applied) = reload_resources(app, shell, input).await?;
                    app = next;
                    if applied {
                        shell.notice("queued skills and prompt templates reload applied");
                    }
                } else {
                    execute_skills_command(&mut app, shell, sub).await?;
                }
            }
            PendingIdleAction::Subagents(arguments) => {
                run_subagents_command(&mut app, shell, input, arguments).await?;
                *goal_deadline = recovered_goal_deadline(&app)?;
            }
            PendingIdleAction::ExtensionMenuEffect(effect) => {
                app = (*effect).apply(app, shell, input).await?;
                *goal_deadline = recovered_goal_deadline(&app)?;
            }
            PendingIdleAction::Extensions(sub) => {
                // Reuse the idle dispatcher verbatim so the menu, reload, and
                // action semantics never diverge from `/extensions` at idle.
                match run_idle_command(
                    app,
                    shell,
                    input,
                    Command::Extensions(sub),
                    goal_deadline,
                    None,
                    reload,
                )
                .await?
                {
                    IdleCommandOutcome::Continue(next)
                    | IdleCommandOutcome::Quit(next)
                    | IdleCommandOutcome::Submit { app: next, .. }
                    // `/extensions` dispatch never plans a re-exec; the arm
                    // only keeps the match exhaustive.
                    | IdleCommandOutcome::Reexec { app: next, .. } => app = *next,
                }
            }
            PendingIdleAction::SyncTheme(selector) => {
                app.config.theme = Some(selector.clone());
                app.config.theme_explicit = true;
                if let Err(error) =
                    persist_configuration(Some(&mut app.executable_extensions), || {
                        let receipt = crate::cli::persist_theme_selection(&selector)?;
                        if let Some(receipt) = receipt {
                            reload.acknowledge_applied_write(&receipt);
                        }
                        Ok(())
                    })
                    .await
                {
                    shell.error(format!(
                        "display changed, but theme preference was not saved: {error}"
                    ));
                } else {
                    shell.notice("theme preference saved at the idle boundary");
                }
            }
            PendingIdleAction::AcknowledgeTuiPreference(write) => {
                reload.acknowledge_applied_write(&write);
            }
            PendingIdleAction::SyncImages(enabled) => {
                app.config.show_images = enabled;
                if let Err(error) =
                    persist_configuration(Some(&mut app.executable_extensions), || {
                        crate::cli::persist_show_images(enabled)
                    })
                    .await
                {
                    shell.error(format!(
                        "display changed, but image preference was not saved: {error}"
                    ));
                } else {
                    shell.notice("image display preference saved at the idle boundary");
                }
            }
            PendingIdleAction::SyncDurations(enabled) => {
                if let Err(error) =
                    save_duration_preference(&mut app.executable_extensions, enabled).await
                {
                    shell.error(format!(
                        "duration display changed, but the preference was not saved: {error}"
                    ));
                }
            }
            PendingIdleAction::Pi(sub) => {
                app = apply_pi_command(app, shell, input, sub).await?;
            }
            PendingIdleAction::ScopedModels(sub) => {
                apply_scoped_models_command(&mut app, shell, sub).await;
                shell.notice("model scope change applied at the idle boundary");
            }
            PendingIdleAction::RecordShellEscape(record) => {
                if let Err(error) = record_shell_escape(&mut app, &record) {
                    shell.error(format!("shell result could not be recorded: {error}"));
                } else {
                    shell.notice(if record.excluded() {
                        "shell result recorded; excluded from model context".to_owned()
                    } else {
                        "shell result recorded; added to model context".to_owned()
                    });
                }
            }
        }
        request_extension_ui(shell, &mut app);
        shell.render();
    }
    Ok(app)
}

async fn execute_skills_command(
    app: &mut App,
    shell: &mut InteractiveShell,
    sub: commands::SkillsSubcommand,
) -> anyhow::Result<()> {
    match sub {
        commands::SkillsSubcommand::List => {
            let mut text = String::from("Discovered skills:\n");
            let descriptors = app.skills.descriptors();
            if descriptors.is_empty() {
                text.push_str("  (none found)");
            } else {
                for desc in descriptors.iter() {
                    text.push_str(&format!(
                        "  - {} (v{}) [trust: {:?}]\n    {}\n",
                        desc.id,
                        desc.version.as_deref().unwrap_or("1.0"),
                        desc.trust,
                        desc.description
                    ));
                }
            }
            let diagnostics = app.skills.diagnostics();
            if !diagnostics.is_empty() {
                const SHOWN_DIAGNOSTICS: usize = 20;
                text.push_str("\nDiagnostics:\n");
                for diagnostic in diagnostics.iter().take(SHOWN_DIAGNOSTICS) {
                    text.push_str(&format!(
                        "  - {}\n    {}\n",
                        diagnostic.path.display(),
                        diagnostic.message
                    ));
                }
                if diagnostics.len() > SHOWN_DIAGNOSTICS {
                    text.push_str(&format!(
                        "  ... and {} more; narrow the configured skill directories\n",
                        diagnostics.len() - SHOWN_DIAGNOSTICS
                    ));
                }
            }
            shell.show_overlay_text(text);
        }
        commands::SkillsSubcommand::Show(id) => {
            let descriptors = app.skills.descriptors();
            if let Some(desc) = descriptors.iter().find(|d| d.id == id) {
                let text = format!(
                    "Skill: {}\nName: {}\nVersion: {}\nTrust Level: {:?}\nRequired Tools: {:?}\nTags: {:?}\n\nDescription:\n{}",
                    desc.id,
                    desc.name,
                    desc.version.as_deref().unwrap_or("1.0"),
                    desc.trust,
                    desc.required_tools,
                    desc.tags,
                    desc.description
                );
                shell.show_overlay_text(text);
            } else {
                shell.error(format!("Skill '{}' not found", id));
            }
        }
        commands::SkillsSubcommand::Active => {
            let mut text = String::from("Active skills:\n");
            if let Some(head_id) = app.agent.session().head() {
                match app.agent.session().resolve_active_skills(&head_id) {
                    Ok(state) => {
                        if state.active_skills.is_empty() {
                            text.push_str("  (none active)");
                        } else {
                            for skill in state.active_skills {
                                text.push_str(&format!(
                                    "  - {} (activation: {})\n",
                                    skill.descriptor.id, skill.activation_id.0
                                ));
                            }
                        }
                    }
                    Err(e) => {
                        text.push_str(&format!("  (failed to resolve: {e})"));
                    }
                }
            } else {
                text.push_str("  (empty session)");
            }
            shell.show_overlay_text(text);
        }
        commands::SkillsSubcommand::Search(query) => {
            let results = app.skills.find(&octet_agent::skills::SkillQuery {
                text: query.clone(),
            });
            let mut text = format!("Skills matching {query:?}:\n");
            if results.is_empty() {
                text.push_str("  (none found)");
            } else {
                for result in results {
                    text.push_str(&format!(
                        "  - {} · {}\n    {}\n",
                        result.descriptor.id, result.descriptor.name, result.descriptor.description
                    ));
                }
            }
            shell.show_overlay_text(text);
        }
        commands::SkillsSubcommand::Load(id) => match app.skills.load(&id) {
            Ok(_) => {
                shell.restore_composed(ComposedInput::from_text(format!("/skill:{id}")));
                shell.notice(format!("skill invocation /skill:{id} is ready to submit"));
            }
            Err(error) => shell.error(format!("Failed to invoke skill '{id}': {error}")),
        },
        commands::SkillsSubcommand::Reload => {
            shell.error("skill reload must run at an idle resource boundary".into());
        }
        commands::SkillsSubcommand::Off(id) => {
            let mut act_id_opt = None;
            if let Some(head_id) = app.agent.session().head() {
                if let Ok(state) = app.agent.session().resolve_active_skills(&head_id) {
                    if let Some(skill) = state.active_skills.iter().find(|s| s.descriptor.id == id)
                    {
                        act_id_opt = Some(skill.activation_id.clone());
                    }
                }
            }
            if let Some(act_id) = act_id_opt {
                let event = octet_agent::session::EntryValue::SkillDeactivated {
                    activation_id: act_id.clone(),
                    skill_id: id.clone(),
                };
                match app.agent.session_mut().append(event) {
                    Ok(_) => {
                        shell.notice(format!(
                            "Skill '{}' deactivated (unloaded activation: {})",
                            id, act_id.0
                        ));
                    }
                    Err(e) => {
                        shell.error(format!("Failed to record skill deactivation: {e}"));
                    }
                }
            } else {
                shell.error(format!(
                    "Skill '{}' is not currently active on this branch",
                    id
                ));
            }
        }
    }
    Ok(())
}

enum IdleCommandOutcome {
    Continue(Box<App>),
    Submit {
        app: Box<App>,
        input: ComposedInput,
    },
    Quit(Box<App>),
    /// A validated re-exec: the caller leaves the TUI, then `plan.exec()`.
    Reexec {
        app: Box<App>,
        plan: crate::reexec::ReexecPlan,
    },
}

/// How one interactive process lifetime ended.
enum InteractiveExit {
    /// No process replacement was requested.
    Finished,
    /// The terminal was left and the wrapper above must `exec` the plan.
    Reexec(Box<crate::reexec::ReexecPlan>),
}

fn prompt_templates_text(app: &App) -> String {
    let descriptors = app.prompts.descriptors();
    let mut text = String::from("Prompt templates:\n");
    if descriptors.is_empty() {
        text.push_str("  (none found under ~/.octet/prompts, .octet/prompts, or explicit paths)");
    } else {
        for descriptor in descriptors.iter() {
            let hint = descriptor
                .argument_hint
                .as_deref()
                .map(|hint| format!(" {hint}"))
                .unwrap_or_default();
            text.push_str(&format!(
                "  /{}{hint}\n    {} · {:?}\n",
                descriptor.name, descriptor.description, descriptor.trust
            ));
        }
    }
    let diagnostics = app.prompts.diagnostics();
    if !diagnostics.is_empty() {
        text.push_str("\nDiagnostics:\n");
        for diagnostic in diagnostics.iter() {
            text.push_str(&format!(
                "  - {}: {}\n",
                diagnostic.path.display(),
                diagnostic.message
            ));
        }
    }
    text
}

fn split_prompt_invocation(invocation: &str) -> Option<(&str, &str)> {
    let invocation = invocation.trim().trim_start_matches('/');
    let end = invocation
        .find(char::is_whitespace)
        .unwrap_or(invocation.len());
    let name = &invocation[..end];
    (!name.is_empty()).then(|| (name, invocation[end..].trim_start()))
}

fn expand_prompt_invocation(
    app: &mut App,
    invocation: &str,
    require_match: bool,
    selection: Option<&str>,
) -> anyhow::Result<Option<RenderedPrompt>> {
    let Some((name, arguments)) = split_prompt_invocation(invocation) else {
        return Ok(None);
    };
    if require_match && !app.prompts.contains(name) {
        return Ok(None);
    }
    let prompts = app.prompts.clone();
    let workspace = app.config.workspace.clone();
    render_and_record(
        &prompts,
        app.agent.session_mut(),
        &workspace,
        name,
        arguments,
        selection,
    )
    .map(Some)
    .map_err(Into::into)
}

/// Prepare the model-picker surface for a launch whose readiness plan was
/// narrowed to the selected route.
///
/// Startup latency defers the other configured providers, so a surface that
/// enumerates every route must complete the catalog first: the `/model` picker
/// would otherwise list only the launch's own provider even though other
/// credentials are present. Completion is idempotent, and a failure keeps the
/// narrowed catalog and reports it instead of hiding the missing providers.
/// Write the hidden `/debug` report and report the owner-private destination.
///
/// The frame is asked of the renderer; the messages come from the active branch
/// so the log matches exactly what the provider receives. A failure is surfaced,
/// never swallowed: a diagnostics surface that silently does nothing is useless.
async fn write_debug_report(
    shell: &mut InteractiveShell,
    session: &Session,
    terminal: Option<(u16, u16)>,
    rendered: Option<Vec<String>>,
) {
    let Some(path) = crate::cli::debug_log_path() else {
        shell.error("/debug unavailable: user home directory is unavailable".to_owned());
        return;
    };
    write_debug_report_at(shell, &path, session, terminal, rendered).await;
}

/// The same report against an explicit destination, so the writer is testable
/// without touching the operator's real `~/.octet` directory.
async fn write_debug_report_at(
    shell: &mut InteractiveShell,
    path: &std::path::Path,
    session: &Session,
    terminal: Option<(u16, u16)>,
    rendered: Option<Vec<String>>,
) {
    let messages = session.context().unwrap_or_default();
    let report = commands::debug_report_text(terminal, rendered.as_deref(), &messages);
    if let Err(error) = crate::auth::write_private_atomic(path, report.as_bytes(), ".octet-debug-")
    {
        shell.error(format!(
            "/debug could not write {}: {error}",
            path.display()
        ));
        return;
    }
    shell.notice(format!("debug log written: {}", path.display()));
}

async fn open_model_picker<S>(
    app: &mut App,
    shell: &mut InteractiveShell,
    input: &mut S,
    filter: &str,
) -> anyhow::Result<Option<ModelId>>
where
    S: futures_util::Stream<Item = std::io::Result<Event>> + Unpin,
{
    // The launch catalog is already usable. Only the deferred fleet inventory
    // belongs on a worker; App, its extension projection, and the terminal
    // remain owned by this idle event loop.
    let pending = (!app.readiness.is_fleet()).then(|| {
        let offline = app.config.offline;
        tokio::task::spawn_blocking(move || {
            crate::app::bootstrap::model_catalog_for_readiness(
                offline,
                &crate::app::bootstrap::CatalogReadiness::Fleet,
            )
        })
    });
    pickers::optional_model_picker_live(shell, input, app, pending, filter).await
}

/// `/model <term>`: the model the term names exactly, or the picker filtered by
/// it. Pi 1.0.2 interactive-mode.js handleModelCommand does the same; an exact
/// match is a catalog id, `provider/model` as shown, or a unique API name.
async fn model_for_term<S>(
    app: &mut App,
    shell: &mut InteractiveShell,
    input: &mut S,
    term: String,
) -> anyhow::Result<Option<ModelId>>
where
    S: futures_util::Stream<Item = std::io::Result<Event>> + Unpin,
{
    if let Some(id) = exact_model_for_term(&app.catalog, &term) {
        return Ok(Some(id));
    }
    open_model_picker(app, shell, input, &term).await
}

fn exact_model_for_term(catalog: &octet_ai::ModelCatalog, term: &str) -> Option<ModelId> {
    let id = ModelId(term.to_owned());
    if catalog.resolve(&id).is_ok() {
        return Some(id);
    }
    let mut named = catalog.models().filter_map(|spec| {
        let model = catalog.resolve(&spec.id).ok()?;
        (crate::app::qualified_model_reference(catalog, &model) == term || spec.api_name == term)
            .then(|| spec.id.clone())
    });
    let first = named.next()?;
    named.next().is_none().then_some(first)
}

/// Whether the active branch ends in an assistant tool call that has no
/// durable result yet. Appending a user message in that state would place text
/// between a tool call and its required result, so the shell record stays
/// non-model-visible until the call is settled at the next run boundary.
fn session_has_unresolved_tool_calls(session: &Session) -> bool {
    let mut settled = std::collections::HashSet::new();
    let mut cursor = session.head();
    while let Some(id) = cursor {
        let Some(entry) = session.entry(&id) else {
            break;
        };
        match &entry.value {
            octet_agent::EntryValue::Message(octet_ai::Message::Assistant(assistant)) => {
                if assistant.content.iter().any(|part| {
                    matches!(part, octet_ai::AssistantPart::ToolCall(call) if !settled.contains(&call.id))
                }) {
                    return true;
                }
            }
            octet_agent::EntryValue::Message(octet_ai::Message::User(user)) => {
                for part in &user.content {
                    if let octet_ai::UserPart::ToolResult(result) = part {
                        settled.insert(result.tool_call_id.clone());
                    }
                }
            }
            _ => {}
        }
        cursor = entry.parent.clone();
    }
    false
}

/// Append one finished shell escape to the durable session.
///
/// `!command` results become ordinary user messages (model-visible).
/// `!!command` results use a non-model-visible config envelope whose
/// presentation metadata still retains the exact command, exit status, and
/// output, so the execution is accounted for without entering model context.
/// An unresolved tool call forces the excluded form even for `!command`, so a
/// pending call can never be split from its result.
fn record_shell_escape(app: &mut App, record: &commands::ShellEscapeRecord) -> anyhow::Result<()> {
    let session = app.agent.session_mut();
    if record.excluded() || session_has_unresolved_tool_calls(session) {
        session.append_with_metadata(
            octet_agent::EntryValue::Config {
                model: None,
                reasoning: None,
                reasoning_mode: None,
            },
            Some(octet_agent::EntryMetadata {
                display_text: Some(record.transcript_text()),
                ..octet_agent::EntryMetadata::default()
            }),
        )?;
    } else {
        session.append(octet_agent::EntryValue::Message(octet_ai::Message::User(
            octet_ai::UserMessage {
                content: vec![octet_ai::UserPart::Text(record.context_text())],
            },
        )))?;
    }
    Ok(())
}

/// Ordinary process admission for one local shell escape.
///
/// This builds the same canonical `bash` intent the model tool would produce
/// and lets the shared [`EffectBroker`] decide: `unsafe_host` admits it,
/// both `controlled` and `controlled_bash_approval` ask for every command.
/// The confirmation is the
/// same picker the model run uses; a denial is reported, never swallowed.
enum ShellEscapeApproval {
    Approved,
    Denied,
}

async fn approve_shell_escape<S>(
    shell: &mut InteractiveShell,
    input: &mut S,
    policy: octet_agent::EffectPolicy,
    command: &str,
) -> anyhow::Result<ShellEscapeApproval>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    let arguments = serde_json::json!({ "command": command });
    let intent = match EffectIntent::new(
        "local-shell",
        "local-shell-escape",
        0,
        "local-shell-escape",
        "bash",
        ToolEffect::HostProcess,
        &arguments,
    ) {
        Ok(intent) => intent,
        Err(_) => return Ok(ShellEscapeApproval::Denied),
    };
    let broker = EffectBroker::new(policy);
    let (sink, mut progress) = ToolProgressSink::bounded_channel();
    let mut authorization = Box::pin(broker.authorize(&intent, Some(&sink)));
    let result = loop {
        tokio::select! {
            biased;
            _ = crate::tui::terminal::wait_for_shutdown_signal() => {
                shell.request_close();
                return Ok(ShellEscapeApproval::Denied);
            }
            result = &mut authorization => break result,
            update = progress.recv() => match update {
                Some(ToolProgress::Confirmation(request)) => {
                    let confirmed = confirmation_picker(shell, input, &request).await?;
                    request.respond(confirmed);
                }
                Some(_) => {}
                None => {}
            },
        }
    };
    match result {
        Ok(_receipt) => Ok(ShellEscapeApproval::Approved),
        Err(_) => Ok(ShellEscapeApproval::Denied),
    }
}

/// One finished local shell invocation.
struct ShellEscapeOutcome {
    /// Combined bounded stdout/stderr as rendered in the live transcript.
    output: String,
    exit_code: i32,
    /// Set when the command never executed (spawn/prepare failure).
    refusal: Option<String>,
    /// The user interrupted it or it exceeded the product deadline.
    stopped: bool,
    /// The product is shutting down; the caller owns the exit.
    shutting_down: bool,
}

/// Run one local shell escape with the product's bounded capture, deadline,
/// interrupt handling, and process-group cleanup.
///
/// The approval decision is the caller's (it owns the picker); this function
/// only executes an approved command under the launch sandbox limits.
async fn run_local_shell<S>(
    shell: &mut InteractiveShell,
    input: &mut S,
    workspace: &Path,
    sandbox: &SandboxPolicy,
    command: &str,
) -> anyhow::Result<ShellEscapeOutcome>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    let shell_id = shell.append_shell_in_progress(command.to_owned());
    shell.render();

    // Windows has no `sh` on PATH by default (Git for Windows adds only its
    // `cmd` directory); use the bash tool's Bash-compatible resolution.
    #[cfg(windows)]
    let program = match octet_agent::tools::resolve_windows_shell(sandbox.shell_path.as_deref()) {
        Ok(program) => program,
        Err(error) => {
            let message = error.message;
            shell.finalize_shell(&shell_id, message.clone(), -1);
            return Ok(ShellEscapeOutcome {
                output: message.clone(),
                exit_code: -1,
                refusal: Some(message),
                stopped: false,
                shutting_down: false,
            });
        }
    };
    #[cfg(not(windows))]
    let program = std::path::PathBuf::from("sh");

    // Spawn the child process with piped output.
    let mut process = tokio::process::Command::new(&program);
    process
        .current_dir(workspace)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(unix)]
    octet_agent::extension_process::start_in_own_session(&mut process);
    #[cfg(unix)]
    let launch = match BashProcessLaunch::prepare(&mut process, command) {
        Ok(launch) => launch,
        Err(error) => {
            let message = format!("failed to prepare lifecycle supervision: {error}");
            shell.finalize_shell(&shell_id, message.clone(), -1);
            return Ok(ShellEscapeOutcome {
                output: message.clone(),
                exit_code: -1,
                refusal: Some(message),
                stopped: false,
                shutting_down: false,
            });
        }
    };
    // The child starts suspended and runs only after it is assigned to a
    // private Job Object, so cancellation reaches its whole process tree.
    #[cfg(windows)]
    let launch = match WindowsProcessLaunch::bash(&mut process) {
        Ok(launch) => launch,
        Err(error) => {
            let message = format!("failed to prepare lifecycle supervision: {error}");
            shell.finalize_shell(&shell_id, message.clone(), -1);
            return Ok(ShellEscapeOutcome {
                output: message.clone(),
                exit_code: -1,
                refusal: Some(message),
                stopped: false,
                shutting_down: false,
            });
        }
    };
    #[cfg(unix)]
    process.arg("-c").arg(launch.source());
    #[cfg(not(unix))]
    process.arg("-c").arg(command);
    let mut child = match process.spawn() {
        Ok(child) => child,
        Err(error) => {
            let message = format!("failed to spawn: {error}");
            shell.finalize_shell(&shell_id, message.clone(), -1);
            return Ok(ShellEscapeOutcome {
                output: message.clone(),
                exit_code: -1,
                refusal: Some(message),
                stopped: false,
                shutting_down: false,
            });
        }
    };
    #[cfg(windows)]
    let group_guard = match launch.register(&child) {
        Ok(guard) => guard,
        Err(error) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            let message = format!("failed to register lifecycle supervision: {error}");
            shell.finalize_shell(&shell_id, message.clone(), -1);
            return Ok(ShellEscapeOutcome {
                output: message.clone(),
                exit_code: -1,
                refusal: Some(message),
                stopped: false,
                shutting_down: false,
            });
        }
    };
    #[cfg(unix)]
    let (group_guard, handoff) = match launch.register(child.id()).await {
        Ok(registered) => registered,
        Err(error) => {
            let _ = child.wait().await;
            let message = format!("failed to register lifecycle supervision: {error}");
            shell.finalize_shell(&shell_id, message.clone(), -1);
            return Ok(ShellEscapeOutcome {
                output: message.clone(),
                exit_code: -1,
                refusal: Some(message),
                stopped: false,
                shutting_down: false,
            });
        }
    };

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let output_budget = sandbox.max_output_bytes;
    let stdout_budget = output_budget / 2;
    let stderr_budget = output_budget.saturating_sub(stdout_budget);
    let stdout = Arc::new(Mutex::new(BoundedShellOutput::new(stdout_budget)));
    let stderr = Arc::new(Mutex::new(BoundedShellOutput::new(stderr_budget)));
    let (output_tx, mut output_rx) = tokio::sync::mpsc::unbounded_channel();
    let command_timeout = sandbox.bash_timeout_secs.map(Duration::from_secs);
    #[cfg(unix)]
    let command_started = tokio::time::Instant::now();
    let stdout_capture = stdout.clone();
    let stderr_capture = stderr.clone();
    let stdout_updates = output_tx.clone();
    let stderr_updates = output_tx;
    let work = async {
        #[cfg(unix)]
        let (_, _, status) = tokio::join!(
            drain_shell_pipe(&mut stdout_pipe, &stdout_capture, &stdout_updates,),
            drain_shell_pipe(&mut stderr_pipe, &stderr_capture, &stderr_updates,),
            wait_for_bash_process(&mut child, handoff),
        );
        #[cfg(not(unix))]
        let (_, _, status) = tokio::join!(
            drain_shell_pipe(&mut stdout_pipe, &stdout_capture, &stdout_updates,),
            drain_shell_pipe(&mut stderr_pipe, &stderr_capture, &stderr_updates,),
            child.wait(),
        );
        status
    };
    let mut work = Box::pin(work);
    let deadline = async {
        match command_timeout {
            Some(timeout) => tokio::time::sleep(timeout).await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(deadline);
    let mut input_open = true;
    let mut interrupted = false;
    let mut timed_out = false;
    let mut shutting_down = false;

    let exit = loop {
        tokio::select! {
            biased;
            _ = crate::tui::terminal::wait_for_shutdown_signal() => {
                interrupted = true;
                shutting_down = true;
                break Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "command stopped during shutdown",
                ));
            }
            status = &mut work => {
                break status;
            }
            event = input.next(), if input_open => match event {
                Some(Ok(Event::Key(key))) if keymap::is_close_key(&key) => {
                    shell.request_close();
                    interrupted = true;
                    shutting_down = true;
                    break Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "command stopped during close",
                    ));
                }
                Some(Ok(Event::Key(key)))
                    if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat)
                        && key.code == KeyCode::Char('c')
                        && key.modifiers == KeyModifiers::CONTROL =>
                {
                    interrupted = true;
                    break Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "command cancelled",
                    ));
                }
                Some(Ok(Event::Key(key)))
                    if key.kind == KeyEventKind::Press
                        && key.code == KeyCode::Char('o')
                        && key.modifiers == KeyModifiers::CONTROL =>
                {
                    shell.toggle_disclosure();
                    shell.render();
                }
                Some(Ok(Event::Resize(columns, rows))) => {
                    shell.set_size(columns, rows);
                    shell.render();
                }
                Some(Ok(_)) => {}
                Some(Err(_)) | None => input_open = false,
            },
            _ = &mut deadline => {
                timed_out = true;
                break Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "command timed out",
                ));
            }
            update = output_rx.recv() => {
                if update.is_some() {
                    // Collapse a burst into one bounded tail update. This keeps
                    // the latest process lines visible without repainting once
                    // per read syscall.
                    while output_rx.try_recv().is_ok() {}
                    shell.update_shell_output(
                        &shell_id,
                        rendered_shell_captures(&stdout, &stderr),
                    );
                    shell.render();
                }
            }
        }
    };

    if shutting_down {
        #[cfg(unix)]
        {
            let process_cleanup = octet_agent::extension_process::terminate_bash_process_groups(
                Duration::from_millis(400),
            );
            let _ = tokio::time::timeout(Duration::from_millis(500), async {
                tokio::join!(&mut work, process_cleanup)
            })
            .await;
            group_guard.terminate_now();
        }
        drop(work);
        #[cfg(windows)]
        group_guard.terminate_now();
        #[cfg(not(unix))]
        {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
        let mut combined = rendered_shell_captures(&stdout, &stderr);
        if !combined.is_empty() {
            combined.push('\n');
        }
        combined.push_str("command stopped during shutdown");
        shell.finalize_shell(&shell_id, combined.clone(), -1);
        shell.cancel_terminal_operation();
        shell.render();
        return Ok(ShellEscapeOutcome {
            output: combined,
            exit_code: -1,
            refusal: None,
            stopped: true,
            shutting_down: true,
        });
    }

    if interrupted || timed_out {
        #[cfg(unix)]
        {
            group_guard.terminate_now();
            // Retain output already in the pipes when ordinary descendants
            // close promptly, but an escaped child must not defeat the
            // execution deadline forever.
            let _ = tokio::time::timeout(Duration::from_millis(500), &mut work).await;
        }
    } else {
        #[cfg(unix)]
        group_guard.supervise_bash_descendants(
            command_timeout.map(|timeout| timeout.saturating_sub(command_started.elapsed())),
            Default::default(),
        );
    }
    // Releasing the concurrent wait/drain future closes any descriptors
    // retained by an escaped descendant.
    drop(work);
    #[cfg(windows)]
    if interrupted || timed_out {
        group_guard.terminate_now();
    }
    #[cfg(not(unix))]
    if interrupted || timed_out {
        let _ = child.kill().await;
    }

    let exit_code = match exit {
        Ok(status) => status.code().unwrap_or(-1),
        Err(error) => {
            let mut combined = rendered_shell_captures(&stdout, &stderr);
            if !combined.is_empty() {
                combined.push('\n');
            }
            if interrupted {
                combined.push_str("command cancelled");
            } else if timed_out {
                combined.push_str(&format!(
                    "command exceeded the {}s execution limit (bash_timeout_secs)",
                    command_timeout.unwrap().as_secs()
                ));
            } else {
                combined.push_str(&format!("process error: {error}"));
            }
            shell.finalize_shell(&shell_id, combined.clone(), -1);
            if interrupted {
                shell.cancel_terminal_operation();
            }
            shell.render();
            return Ok(ShellEscapeOutcome {
                output: combined,
                exit_code: -1,
                refusal: None,
                stopped: interrupted || timed_out,
                shutting_down: false,
            });
        }
    };

    let combined = rendered_shell_captures(&stdout, &stderr);
    shell.finalize_shell(&shell_id, combined.clone(), exit_code);
    shell.render();
    Ok(ShellEscapeOutcome {
        output: combined,
        exit_code,
        refusal: None,
        stopped: false,
        shutting_down: false,
    })
}

fn tui_mode_report() -> String {
    format!(
        "interactive terminal mode: {}{}",
        crate::cli::tui_mode().as_str(),
        if crate::cli::tui_mode_is_explicit() {
            " (overridden by --tui-mode for this invocation; saved preference unchanged)"
        } else {
            " (saved preference or fullscreen default)"
        }
    )
}

fn queue_mode_report(kind: crate::cli::QueueKind) -> String {
    format!(
        "{} mode: {} (saved preference or Pi's one-at-a-time default; applies from the next run)",
        kind.label(),
        crate::config::queue_delivery_mode_label(crate::cli::queue_mode(kind)),
    )
}

/// Menu destinations are navigation only. Explicit slash-command None forms
/// retain their existing report/toggle semantics outside this selection path.
fn open_settings_destination(
    shell: &mut InteractiveShell,
    sub: &commands::SettingsCommand,
    catalog: &octet_ai::ModelCatalog,
    model: &Model,
    subagents_available: bool,
    show_images: bool,
    tui_mode: crate::config::TuiMode,
) -> bool {
    use commands::SettingsCommand as Sub;
    let panel = match sub {
        Sub::Menu => settings_menu::root_panel(
            show_images,
            shell.shows_durations(),
            tui_mode,
            settings_menu::QueueModes::saved(),
        ),
        Sub::TuiMode(None) => settings_menu::tui_mode_panel(tui_mode),
        Sub::QueueMode(kind, None) => {
            settings_menu::queue_mode_panel(*kind, crate::cli::queue_mode(*kind))
        }
        Sub::Images(None) => settings_menu::images_panel(show_images),
        Sub::Durations(None) => settings_menu::durations_panel(shell.shows_durations()),
        Sub::DefaultModel(None) => {
            let presentation = pickers::model_picker_presentation(catalog);
            let choices = presentation
                .labels
                .into_iter()
                .zip(presentation.ids)
                .collect::<Vec<_>>();
            settings_menu::default_model_panel(&choices)
        }
        Sub::DefaultReasoning(None) => settings_menu::default_reasoning_panel(
            &supported_levels_with_subagents(model, subagents_available),
        ),
        _ => return false,
    };
    shell.open_panel(panel);
    true
}

fn duration_report(shell: &InteractiveShell) -> String {
    format!(
        "Tool call and thinking durations: {}",
        if shell.shows_durations() { "on" } else { "off" }
    )
}

async fn save_duration_preference(
    extensions: &mut crate::extensions::ExecutableExtensions,
    enabled: bool,
) -> anyhow::Result<()> {
    persist_configuration(Some(extensions), || {
        crate::cli::persist_show_durations(enabled)
    })
    .await
}

async fn settings_menu_interactively(
    app: &mut App,
    shell: &mut InteractiveShell,
    input: &mut EventStream,
) -> anyhow::Result<Option<commands::SettingsCommand>> {
    let mut destination = commands::SettingsCommand::Menu;
    loop {
        if !open_settings_destination(
            shell,
            &destination,
            &app.catalog,
            &app.model,
            app.subagents_available(),
            app.config.show_images,
            crate::cli::tui_mode(),
        ) {
            return Ok(Some(destination));
        }
        shell.render();
        loop {
            let next = tokio::select! {
                biased;
                _ = crate::tui::terminal::wait_for_shutdown_signal() => {
                    shell.close_panel();
                    shell.request_close();
                    return Ok(None);
                }
                next = input.next() => next,
            };
            let Some(event) = next else {
                shell.close_panel();
                shell.request_close();
                return Ok(None);
            };
            let event = event?;
            if matches!(&event, Event::Key(key) if keymap::is_close_key(key)) {
                shell.close_panel();
                shell.request_close();
                return Ok(None);
            }
            if let Some((result, PanelAction::SelectSettings(commands))) = shell.panel_input(&event)
            {
                shell.render();
                match result {
                    PanelResult::Confirm(index) => {
                        if let Some(selected) = commands.get(index) {
                            destination = selected.clone();
                            break;
                        }
                    }
                    PanelResult::Cancel | PanelResult::Select(_) => return Ok(None),
                }
            }
            shell.render();
        }
    }
}

/// Truthful native inventory for `/pi status`. The bridge manifest is not
/// evidence of the installed Pi release; setup remains explicitly unaudited
/// until its safe native invocation boundary is available.
fn pi_compat_status(
    enabled: Option<bool>,
    summary: Option<crate::extensions::ExtensionSummary>,
) -> String {
    let mut text = format!(
        "Pi compatibility: {}\n",
        match enabled {
            Some(true) => "enabled",
            Some(false) => "disabled",
            None => "unknown in the active extension snapshot",
        }
    );
    if let Some(summary) = summary {
        text.push_str(&format!(
            "Bridge: {} · {} · source {:?} · manifest {}\n",
            if summary.running {
                "running"
            } else {
                "not running"
            },
            summary.compatibility,
            summary.source,
            summary.manifest_path.display(),
        ));
        text.push_str(&format!(
            "Bridge manifest version: {} · extension API {} (neither identifies the installed Pi release)\n",
            summary.version, summary.api_version,
        ));
    } else {
        text.push_str("Bridge: not discovered; no bridge source or version is available.\n");
    }
    text.push_str(
        "Pi setup audit: not performed; installed Pi source/version and missing entries are unknown. /pi setup is unavailable until a safe native review and output-installation boundary is provided.\n",
    );
    text.push_str("Pi configuration is not written by /pi commands.");
    text
}

/// Apply `/pi` only while the application is idle-owned. Lifecycle changes may
/// rebuild the App, so active-run requests are represented as pending intents.
async fn apply_pi_command(
    mut app: App,
    shell: &mut InteractiveShell,
    input: &mut EventStream,
    sub: commands::PiSubcommand,
) -> anyhow::Result<App> {
    match sub {
        commands::PiSubcommand::Status => {
            let enabled = app
                .config
                .enabled_extensions
                .iter()
                .any(|name| name == PI_COMPAT_EXTENSION_NAME);
            let summary = app
                .executable_extensions
                .summaries()
                .into_iter()
                .find(|summary| summary.name == PI_COMPAT_EXTENSION_NAME);
            shell.show_overlay_text(pi_compat_status(Some(enabled), summary));
        }
        commands::PiSubcommand::On | commands::PiSubcommand::Off => {
            let enable = matches!(sub, commands::PiSubcommand::On);
            let currently_enabled = app
                .config
                .enabled_extensions
                .iter()
                .any(|name| name == PI_COMPAT_EXTENSION_NAME);
            if currently_enabled == enable {
                shell.notice(format!(
                    "Pi compatibility is already {}",
                    if enable { "enabled" } else { "disabled" }
                ));
            } else if enable
                && !app
                    .executable_extensions
                    .summaries()
                    .iter()
                    .any(|summary| summary.name == PI_COMPAT_EXTENSION_NAME)
            {
                shell.error(format!(
                    "Pi compatibility cannot be enabled: {PI_COMPAT_EXTENSION_NAME} was not discovered; use /extensions to inspect configured sources"
                ));
            } else {
                let (next, changed) = set_extension_enabled(
                    app,
                    shell,
                    input,
                    PI_COMPAT_EXTENSION_NAME,
                    currently_enabled,
                )
                .await?;
                app = next;
                if !changed {
                    shell.error(format!(
                        "Pi compatibility was not {}",
                        if enable { "enabled" } else { "disabled" }
                    ));
                }
            }
        }
        commands::PiSubcommand::Setup => shell.show_overlay_text(
            "Pi setup review is unavailable: this build has no native safe invocation and output-installation boundary for the read-only audit and separately reviewed factory execution. No Pi factory was run and no Pi configuration was changed. Use /pi status for the current bridge state; retry setup after the safe integration is available.".into(),
        ),
    }
    Ok(app)
}

/// `/settings` at the idle boundary. Reports render immediately; mutations
/// persist through the shared configuration writer and apply in-session.
/// Persist one steering or follow-up delivery mode. During a run the mode also
/// reaches that run's control handle, so its next delivery decision uses it.
async fn save_queue_mode(
    shell: &mut InteractiveShell,
    extensions: &mut crate::extensions::ExecutableExtensions,
    live: Option<&RunControl>,
    kind: crate::cli::QueueKind,
    mode: octet_agent::QueueDeliveryMode,
) {
    save_queue_mode_with(shell, extensions, live, kind, mode, || {
        crate::cli::persist_queue_mode(kind, mode)
    })
    .await;
}

/// [`save_queue_mode`] with the preference writer supplied by the caller, so the
/// live-delivery decision is testable without touching the user's configuration.
async fn save_queue_mode_with(
    shell: &mut InteractiveShell,
    extensions: &mut crate::extensions::ExecutableExtensions,
    live: Option<&RunControl>,
    kind: crate::cli::QueueKind,
    mode: octet_agent::QueueDeliveryMode,
    persist: impl FnOnce() -> anyhow::Result<()>,
) {
    if let Err(error) = persist_configuration(Some(extensions), persist).await {
        shell.error(format!("failed to save the {} mode: {error}", kind.label()));
        return;
    }
    let applied = match live {
        Some(control) => match kind {
            crate::cli::QueueKind::Steering => control.set_steering_mode(mode).await,
            crate::cli::QueueKind::FollowUp => control.set_follow_up_mode(mode).await,
        }
        .is_ok(),
        None => false,
    };
    shell.notice(format!(
        "{} mode saved as {}; {}",
        kind.label(),
        crate::config::queue_delivery_mode_label(mode),
        if applied {
            "the running turn uses it from its next delivery"
        } else {
            "it applies from the next run"
        },
    ));
}

/// Persist the interactive screen policy and switch the live renderer.
async fn save_tui_mode(
    shell: &mut InteractiveShell,
    extensions: &mut crate::extensions::ExecutableExtensions,
    mode: crate::config::TuiMode,
) -> Option<crate::reload::AppliedConfigWrite> {
    save_tui_mode_with(shell, extensions, mode, |shell| {
        shell.set_tui_fullscreen(mode == crate::config::TuiMode::Fullscreen)
    })
    .await
}

async fn save_tui_mode_with(
    shell: &mut InteractiveShell,
    extensions: &mut crate::extensions::ExecutableExtensions,
    mode: crate::config::TuiMode,
    switch_renderer: impl FnOnce(&mut InteractiveShell) -> anyhow::Result<()>,
) -> Option<crate::reload::AppliedConfigWrite> {
    if crate::cli::tui_mode_is_explicit() {
        shell.error(
            "TUI preference unchanged: --tui-mode overrides saved settings for this invocation"
                .to_owned(),
        );
        return None;
    }
    let write = match persist_configuration(Some(extensions), || crate::cli::persist_tui_mode(mode))
        .await
    {
        Ok(write) => write,
        Err(error) => {
            shell.error(format!("failed to save the TUI mode preference: {error}"));
            return None;
        }
    };
    if let Err(error) = switch_renderer(shell) {
        shell.error(format!("TUI mode was saved for the next launch, but the live renderer could not switch: {error}"));
        return None;
    }
    shell.notice(format!(
        "interactive terminal mode saved as {}",
        mode.as_str()
    ));
    // A failed live switch must remain visible to normal resource reload.
    write
}

/// Save the default model for new sessions. It never switches the live session.
async fn save_default_model(
    shell: &mut InteractiveShell,
    extensions: &mut crate::extensions::ExecutableExtensions,
    catalog: &octet_ai::ModelCatalog,
    id: String,
) {
    let model = ModelId(id);
    if catalog.resolve(&model).is_err() {
        shell.error(format!(
            "unknown or unavailable model {:?}; /model lists the credential-scoped catalog",
            model.0
        ));
        return;
    }
    if let Err(error) =
        persist_configuration(Some(extensions), || crate::cli::persist_model(&model.0)).await
    {
        shell.error(format!("failed to save the default model: {error}"));
        return;
    }
    shell.notice(format!(
        "default model for new sessions: {} (use /model to switch this session now)",
        model.0
    ));
}

/// Save the default reasoning level for new sessions. It never changes the
/// live session's thinking level.
async fn save_default_reasoning(
    shell: &mut InteractiveShell,
    extensions: &mut crate::extensions::ExecutableExtensions,
    level: String,
) {
    match crate::config::parse_reasoning(&level) {
        Ok(reasoning) => {
            let label = reasoning_label(&reasoning);
            if let Err(error) =
                persist_configuration(Some(extensions), || crate::cli::persist_reasoning(&label))
                    .await
            {
                shell.error(format!("failed to save the default reasoning: {error}"));
                return;
            }
            shell.notice(format!(
                "default reasoning for new sessions: {label} (use /thinking to change this session now)"
            ));
        }
        Err(error) => shell.error(format!("invalid reasoning level {level:?}: {error}")),
    }
}

async fn apply_settings_command(
    app: &mut App,
    shell: &mut InteractiveShell,
    input: &mut EventStream,
    sub: commands::SettingsCommand,
    reload: &mut crate::reload::ReloadSupervisor,
) -> anyhow::Result<()> {
    use commands::SettingsCommand as Sub;
    let sub = if sub == Sub::Menu {
        let Some(selected) = settings_menu_interactively(app, shell, input).await? else {
            return Ok(());
        };
        selected
    } else {
        sub
    };
    match sub {
        Sub::Menu => unreachable!("menu navigation returns only a selected effect or report"),
        Sub::Show => {
            let mut text = commands::settings_text(&commands::SettingsSurface::capture(app));
            text.push('\n');
            text.push_str(&tui_mode_report());
            text.push('\n');
            text.push_str(&duration_report(shell));
            shell.show_report_facts(
                "Settings",
                "Effective display, launch, and session settings",
                text,
            );
        }
        Sub::Transport => shell.notice(format!(
            "transport {} (declared by the {} route; not a user preference)",
            commands::transport_label(&app.model),
            app.model.endpoint.id.0,
        )),
        Sub::Padding => shell.notice(
            "editor padding is compiled into the active theme layout; octet persists no padding override"
                .to_owned(),
        ),
        Sub::QueueMode(kind, None) => shell.notice(queue_mode_report(kind)),
        Sub::QueueMode(kind, Some(mode)) => {
            save_queue_mode(shell, &mut app.executable_extensions, None, kind, mode).await;
        }
        Sub::TuiMode(None) => shell.notice(tui_mode_report()),
        Sub::TuiMode(Some(mode)) => {
            if let Some(write) = save_tui_mode(shell, &mut app.executable_extensions, mode).await {
                reload.acknowledge_applied_write(&write);
            }
        }
        Sub::Theme(requested) => {
            configure_terminal_theme(
                shell,
                input,
                &mut app.config,
                requested,
                false,
                Some(&mut app.executable_extensions),
                Some(reload),
            )
            .await?;
        }
        Sub::Images(requested) => {
            let enabled = requested.unwrap_or(!app.config.show_images);
            if let Err(error) = persist_configuration(Some(&mut app.executable_extensions), || {
                crate::cli::persist_show_images(enabled)
            })
            .await
            {
                shell.error(format!("failed to save the image display preference: {error}"));
                return Ok(());
            }
            app.config.show_images = enabled;
            shell.set_runtime_config(app.config.clone());
            shell.notice(format!(
                "inline tool-result images {}",
                if enabled { "enabled" } else { "disabled" }
            ));
        }
        Sub::Durations(None) => shell.notice(duration_report(shell)),
        Sub::Durations(Some(enabled)) => {
            if let Err(error) = save_duration_preference(&mut app.executable_extensions, enabled).await {
                shell.error(format!("failed to save the duration display preference: {error}"));
                return Ok(());
            }
            app.config.show_durations = Some(enabled);
            shell.set_runtime_config(app.config.clone());
        }
        Sub::DefaultModel(id) => match id {
            None => shell.notice(format!(
                "default model for new sessions: {}",
                app.config
                    .model
                    .as_ref()
                    .map(|model| model.0.as_str())
                    .unwrap_or("(chosen at startup or by the session)")
            )),
            Some(id) => save_default_model(shell, &mut app.executable_extensions, &app.catalog, id).await,
        },
        Sub::DefaultReasoning(level) => match level {
            None => shell.notice(format!(
                "default reasoning: {}",
                reasoning_label(&app.reasoning)
            )),
            Some(level) => save_default_reasoning(shell, &mut app.executable_extensions, level).await,
        },
    }
    Ok(())
}

/// One `/scoped-models` mutation against the App's ordered scope.
///
/// Returns the persistence decision (`None` = remove the key, `Some(patterns)`
/// = write them) or a reportable error. Deliberately free of the shell and the
/// config writer so the ordering rules are unit-testable without touching the
/// user's real configuration.
fn apply_scope_mutation(
    app: &mut App,
    sub: &commands::ScopedModelsCommand,
) -> Result<Option<Option<String>>, String> {
    use crate::cli::parity::ScopedModel;
    use commands::ScopedModelsCommand as Sub;
    let mut available = app
        .catalog
        .models()
        .map(|spec| (spec.id.0.clone(), spec.endpoint.0.clone()))
        .collect::<Vec<_>>();
    // The catalog is a map, so sort before turning it into an order the user
    // sees, cycles through, or persists; the result is stable across runs.
    available.sort();
    let materialized = || {
        available
            .iter()
            .map(|(id, _)| ScopedModel {
                id: ModelId(id.clone()),
                pattern: id.clone(),
                reasoning: None,
            })
            .collect::<Vec<_>>()
    };
    // Every mutation operates on an explicit ordered scope. An unrestricted
    // scope is materialized from the current catalog first, so toggling one
    // provider never silently changes every other model's membership.
    if app.model_scope.is_none() && !matches!(sub, Sub::All | Sub::Clear) {
        app.model_scope = Some(materialized());
    }
    match sub {
        Sub::Show => Ok(None),
        Sub::All => {
            app.model_scope = Some(materialized());
            // `*` re-selects every currently available model on the next
            // interactive launch without pinning today's catalog contents.
            Ok(Some(Some("*".to_owned())))
        }
        Sub::Clear => {
            app.model_scope = None;
            Ok(Some(None))
        }
        Sub::Enable(target) | Sub::Disable(target) => {
            let enable = matches!(sub, Sub::Enable(_));
            let scope = app
                .model_scope
                .as_mut()
                .expect("a mutation scope is always materialized above");
            commands::set_scope_target(scope, &available, target, enable)?;
            Ok(Some(commands::scope_patterns_string(scope)))
        }
        Sub::Toggle(target) => {
            let scope = app
                .model_scope
                .as_mut()
                .expect("a mutation scope is always materialized above");
            commands::toggle_scope_target(scope, &available, target)?;
            Ok(Some(commands::scope_patterns_string(scope)))
        }
        Sub::Move { model, direction } => {
            let scope = app
                .model_scope
                .as_mut()
                .expect("a mutation scope is always materialized above");
            commands::move_scope_model(scope, model, *direction)?;
            Ok(Some(commands::scope_patterns_string(scope)))
        }
    }
}

/// `/scoped-models` at the idle boundary. The ordered scope applies to the
/// live shell's cycling bindings immediately and persists as the exact ordered
/// pattern list the next interactive launch reads back.
async fn apply_scoped_models_command(
    app: &mut App,
    shell: &mut InteractiveShell,
    sub: commands::ScopedModelsCommand,
) {
    if matches!(sub, commands::ScopedModelsCommand::Show) {
        let mut available = app
            .catalog
            .models()
            .map(|spec| (spec.id.0.clone(), spec.endpoint.0.clone()))
            .collect::<Vec<_>>();
        available.sort();
        shell.show_report_facts(
            "Scoped models",
            "Ordered model cycling scope",
            commands::scoped_models_text(app.model_scope.as_deref(), &available),
        );
        return;
    }
    let persistence = match apply_scope_mutation(app, &sub) {
        Ok(persistence) => persistence,
        Err(error) => {
            shell.error(error);
            return;
        }
    };
    // Report the decision from the resulting scope, so the notice can never
    // disagree with what cycling actually follows. An unrestricted scope
    // covers the whole catalog.
    let count = app
        .model_scope
        .as_ref()
        .map_or_else(|| app.catalog.models().count(), Vec::len);
    shell.notice(format!(
        "model scope now covers {count} model(s); /scoped-models lists the order"
    ));
    if let Some(patterns) = persistence {
        if let Err(error) = persist_configuration(Some(&mut app.executable_extensions), || {
            crate::cli::persist_scoped_models(patterns.as_deref())
        })
        .await
        {
            shell.error(format!("failed to save the model scope: {error}"));
        }
    }
    update_status(shell, app);
}

/// Idle dispatch for one local shell escape. The command keeps the ordinary
/// process gates, the ordinary approval decision, the ordinary bounded
/// capture/cleanup, and an explicit context decision.
async fn run_idle_shell_escape(
    mut app: App,
    shell: &mut InteractiveShell,
    input: &mut EventStream,
    escape: commands::BashEscape,
) -> anyhow::Result<IdleCommandOutcome> {
    if !app.config.sandbox.process_execution_allowed() {
        shell.error("shell commands are disabled by --no-process/--no-shell".to_owned());
        return Ok(IdleCommandOutcome::Continue(Box::new(app)));
    }
    let prefix = if escape.excluded { "!!" } else { "!" };
    if escape.command.trim().is_empty() {
        shell.notice(format!("usage: {prefix}<shell command>"));
        return Ok(IdleCommandOutcome::Continue(Box::new(app)));
    }
    if !matches!(
        approve_shell_escape(shell, input, app.config.effect_policy, &escape.command).await?,
        ShellEscapeApproval::Approved
    ) {
        shell.error(format!("{prefix} command was not approved"));
        return Ok(IdleCommandOutcome::Continue(Box::new(app)));
    }
    app.executable_extensions
        .notify_user_bash_all(&escape.command);
    shell.on_local_command_submitted(&format!("{prefix}{}", escape.command));
    let outcome = run_local_shell(
        shell,
        input,
        &app.config.workspace,
        &app.config.sandbox,
        &escape.command,
    )
    .await?;
    if outcome.shutting_down {
        return Ok(IdleCommandOutcome::Quit(Box::new(app)));
    }
    if let Some(refusal) = outcome.refusal {
        shell.error(refusal);
        return Ok(IdleCommandOutcome::Continue(Box::new(app)));
    }
    let record = commands::ShellEscapeRecord::new(
        escape.command.clone(),
        outcome.output,
        outcome.exit_code,
        escape.excluded,
    );
    if let Err(error) = record_shell_escape(&mut app, &record) {
        shell.error(format!("shell result could not be recorded: {error}"));
        return Ok(IdleCommandOutcome::Continue(Box::new(app)));
    }
    let context_note = if escape.excluded {
        "excluded from model context"
    } else {
        "added to model context"
    };
    shell.notice(if outcome.stopped {
        format!("shell result recorded ({context_note}); the command was stopped")
    } else {
        format!("shell result {context_note}")
    });
    Ok(IdleCommandOutcome::Continue(Box::new(app)))
}

fn run_idle_command<'a>(
    app: App,
    shell: &'a mut InteractiveShell,
    input: &'a mut EventStream,
    command: Command,
    goal_deadline: &'a mut Option<Instant>,
    reexec: Option<&'a mut crate::reexec::ReexecController>,
    reload: &'a mut crate::reload::ReloadSupervisor,
) -> Pin<Box<dyn Future<Output = anyhow::Result<IdleCommandOutcome>> + 'a>> {
    // Keep both the dispatcher future and its large App owner off callers'
    // stacks. Boxing only the future still leaves a separate by-value App
    // temporary in each command branch's unoptimized poll frame.
    Box::pin(run_idle_command_inner(
        Box::new(app),
        shell,
        input,
        command,
        goal_deadline,
        reexec,
        reload,
    ))
}

// Lazily construct large by-value lifecycle futures in their own boxed poll
// frame. Boxing only the dispatcher (or only App) still reserves stack slots
// for every branch's App/future/result temporaries in unoptimized builds.
fn boxed_idle_app_action<'a, F>(
    app: Box<App>,
    action: impl FnOnce(App) -> F + 'a,
) -> Pin<Box<dyn Future<Output = anyhow::Result<Box<App>>> + 'a>>
where
    F: Future<Output = anyhow::Result<App>> + 'a,
{
    Box::pin(async move { action(*app).await.map(Box::new) })
}

async fn run_idle_command_inner(
    mut app: Box<App>,
    shell: &mut InteractiveShell,
    input: &mut EventStream,
    command: Command,
    goal_deadline: &mut Option<Instant>,
    reexec: Option<&mut crate::reexec::ReexecController>,
    reload: &mut crate::reload::ReloadSupervisor,
) -> anyhow::Result<IdleCommandOutcome> {
    refresh_resource_paths(&mut app, shell, input).await?;
    match command {
        Command::Changelog => shell.show_changelog(),
        Command::Hotkeys => show_hotkeys(shell),
        Command::Copy => copy_last_assistant(shell),
        Command::Session => shell.show_report_facts(
            "Session",
            "Durable session facts",
            format!(
                "{}\n\n{}",
                commands::session_text(app.agent.session(), &shell.model_labels()),
                commands::app_cache_warming_text(&app)
            ),
        ),
        Command::Help(topic) => {
            shell.show_report_facts(
                "Help",
                "Browse commands and keyboard shortcuts",
                commands::help_text(&app.config.workspace, topic.as_deref()),
            );
        }
        Command::Status => {
            shell.show_status_text_with_telemetry(commands::status_text(&app, None));
        }
        Command::Context => {
            shell.show_context_report(crate::tui::context::ContextReport::capture(&app, &[]));
        }
        Command::Cost => shell.show_report_facts(
            "Cost",
            "Review session token usage and estimated cost",
            commands::cost_text(app.agent.session(), &app.model),
        ),
        Command::Cache => shell.show_report_facts(
            "Cache",
            "Review session cache accounting",
            format!(
                "{}\n\n{}",
                commands::cache_text(app.agent.session()),
                commands::app_cache_warming_text(&app)
            ),
        ),
        Command::CacheWarming(mode) => {
            if let Some(mode) = mode {
                if let Err(error) = commands::set_cache_warming(&mut app, mode) {
                    shell.error(format!("failed to save cache warming: {error}"));
                } else {
                    shell.notice(format!(
                        "Cache warming: {} (saved to user config)",
                        crate::config::cache_warming_label(mode)
                    ));
                }
            } else {
                shell.show_report_facts(
                    "Cache warming",
                    "Billable refresh policy",
                    commands::app_cache_warming_text(&app),
                );
            }
        }
        Command::Update => {
            match await_lifecycle(shell, input, "checking for updates…", async {
                crate::update::check().await
            })
            .await
            {
                Ok(status) => shell.show_overlay_text(match status {
                    crate::update::UpdateStatus::Available { .. } => {
                        format!("{}\n\nRun `octet update` to install.", status)
                    }
                    status => status.to_string(),
                }),
                Err(error) => shell.error(format!("update check failed: {error}")),
            }
        }
        Command::Name(name) => {
            let id = app
                .agent
                .session()
                .path()
                .file_stem()
                .and_then(|value| value.to_str())
                .ok_or_else(|| anyhow::anyhow!("current session has no valid id"))?
                .to_owned();
            match name {
                Some(name) => match app.sessions.rename(&id, &name) {
                    Ok(metadata) => {
                        shell.set_session_name(metadata.name.as_deref());
                        shell.notice(format!(
                            "session named {}",
                            metadata.name.as_deref().unwrap_or("(unnamed)")
                        ));
                        request_extension_ui(shell, &mut app);
                    }
                    Err(error) => shell.error(error.to_string()),
                },
                None => {
                    let metadata = app.sessions.load_metadata(&id)?;
                    shell.notice(format!(
                        "session name: {}",
                        metadata
                            .name
                            .as_deref()
                            .unwrap_or("(derived from first prompt)")
                    ));
                }
            }
        }
        Command::Export(output) => {
            // A refused export (for example an empty session) is a report,
            // never a reason to end the interactive session.
            let Some(id) = app
                .agent
                .session()
                .path()
                .file_stem()
                .and_then(|value| value.to_str())
            else {
                shell.error("current session has no valid id".into());
                return Ok(IdleCommandOutcome::Continue(app));
            };
            match commands::export_for_frontend(
                &app.sessions,
                id,
                output,
                &app.config.invocation_cwd,
                if shell.theme().background() == TerminalBackground::Light {
                    "light"
                } else {
                    "dark"
                },
            ) {
                Ok(report) => shell.show_overlay_text(format!(
                    "Exported {}\nRedacted {} potentially sensitive values{}",
                    report.destination.display(),
                    report.redaction_count,
                    if report.ignored_torn_tail {
                        "\nIgnored an interrupted final append; use `octet sessions repair`."
                    } else {
                        ""
                    }
                )),
                Err(error) => shell.error(error.to_string()),
            }
        }
        Command::Prompt(None) => shell.show_overlay_text(prompt_templates_text(&app)),
        Command::Answer(instruction) => {
            return Ok(IdleCommandOutcome::Submit {
                app,
                input: answer_now_input(instruction),
            });
        }
        Command::Prompt(Some(invocation)) => {
            let selection = shell.selected_plain_text();
            match expand_prompt_invocation(&mut app, &invocation, false, selection.as_deref()) {
                Ok(Some(rendered)) => {
                    if app.config.debug_prompt {
                        shell.show_overlay_text(crate::prompts::debug_expansion(&rendered));
                    }
                    return Ok(IdleCommandOutcome::Submit {
                        app,
                        input: ComposedInput::from_text(rendered.text),
                    });
                }
                Ok(None) => shell.error("usage: /prompt <name> [arguments]".into()),
                Err(error) => shell.error(error.to_string()),
            }
        }
        Command::Extensions(commands::ExtensionsSubcommand::Menu) => {
            app = boxed_idle_app_action(app, |app| extension_management_menu(app, shell, input))
                .await?;
            *goal_deadline = recovered_goal_deadline(&app)?;
        }
        Command::Extensions(commands::ExtensionsSubcommand::Status) => {
            request_extension_ui(shell, &mut app);
            shell.show_overlay_text(app.executable_extensions.inspect_text());
        }
        Command::Extensions(commands::ExtensionsSubcommand::Install) => {
            install_official_extensions(&mut app, shell, input).await?;
        }
        Command::Extensions(commands::ExtensionsSubcommand::Setup { extension }) => {
            setup_python_runtime(&mut app, shell, input, &extension).await?;
            *goal_deadline = recovered_goal_deadline(&app)?;
        }
        Command::Extensions(commands::ExtensionsSubcommand::Reload) => {
            app.executable_extensions
                .revoke_terminal_grant_for_shell(shell, "the extensions are being reloaded");
            let report = reload_resource_processes(&mut app, shell, input).await?;
            let mut messages = extension_reload_notices(reload, report, true);
            let catalog = {
                let app = &mut *app;
                app.executable_extensions
                    .synchronize_provider_catalog_report(&mut app.catalog, &app.client)
            };
            messages.extend(provider_reload_notices(reload, catalog, true));
            if messages.is_empty() {
                shell.notice("no running executable extensions to reload");
            } else {
                shell.show_overlay_text(messages.join("\n"));
            }
            request_extension_ui(shell, &mut app);
        }
        Command::Extensions(commands::ExtensionsSubcommand::Inspect { reference }) => {
            let _ = app.executable_extensions.drain_events();
            app.synchronize_extension_provider_catalog();
            let principal = app
                .executable_extensions
                .presentation_session_reference_principal(&reference);
            if let Some(principal) = principal {
                match app
                    .agent
                    .open_delegated_session_reference(&principal, &reference)
                {
                    Ok(Some(session)) => {
                        let theme = shell.theme();
                        let width = shell.read_only_document_width();
                        let verbose_tools = shell.verbose_tools();
                        match delegated_session_text(&session, &theme, width, verbose_tools) {
                            Ok(text) => shell.show_styled_overlay_text(
                                delegated_session_overlay_text(&text, &theme),
                            ),
                            Err(error) => {
                                shell.error(format!("failed to inspect delegated session: {error}"))
                            }
                        }
                    }
                    Ok(None) => shell
                        .error("delegated session reference is unavailable for this parent".into()),
                    Err(error) => {
                        shell.error(format!("failed to inspect delegated session: {error}"))
                    }
                }
            } else {
                shell.error(
                    "delegated session reference is unavailable, stale, or owned by another extension"
                        .into(),
                );
            }
        }
        Command::Extensions(commands::ExtensionsSubcommand::Action { extension, action }) => {
            let result = {
                let dialogs = app.executable_extensions.lifecycle_snapshot();
                let mut confirmations = InteractiveExtensionConfirmations {
                    shell,
                    input,
                    dialogs: &dialogs,
                    input_retired: false,
                };
                run_interactive_presentation_action(
                    &mut app,
                    &mut confirmations,
                    &extension,
                    &action,
                )
                .await
            };
            match result {
                Ok(output) if output.trim().is_empty() => {
                    shell.notice(format!("{extension} action {action} completed"));
                }
                Ok(output) => shell.show_overlay_text(output),
                Err(error) => shell.error(format!("extension action failed: {error}")),
            }
            *goal_deadline = recovered_goal_deadline(&app)?;
            request_extension_ui(shell, &mut app);
        }
        Command::Exit => return Ok(IdleCommandOutcome::Quit(app)),
        Command::Login(provider) => match validate_provider(provider.as_deref()) {
            Ok("codex") => login_codex(&mut app, shell, input).await?,
            Ok("custom") => login_custom(shell)?,
            Ok(_) => unreachable!(),
            Err(e) => shell.error(e.to_string()),
        },
        Command::Setup => {
            app = boxed_idle_app_action(app, |app| setup_provider(app, shell, input)).await?;
        }
        Command::Logout(provider) => match validate_provider(provider.as_deref()) {
            Ok("codex") => {
                app = boxed_idle_app_action(app, |app| logout_codex(app, shell, input)).await?;
            }
            Ok("custom") => {
                app = boxed_idle_app_action(app, |app| logout_custom(app, shell, input)).await?;
            }
            Ok(_) => unreachable!(),
            Err(e) => shell.error(e.to_string()),
        },
        Command::New => {
            app = boxed_idle_app_action(app, |app| {
                change_session(
                    app,
                    shell,
                    input,
                    Reconfig::NewSession,
                    Some("created a new session"),
                )
            })
            .await?;
        }
        // A refused argument is a report, never a reason to end the session.
        Command::Resume(Some(id)) => match app.sessions.path_by_id(&id) {
            Ok(path) => {
                app = boxed_idle_app_action(app, |app| {
                    change_session(
                        app,
                        shell,
                        input,
                        Reconfig::Resume(path),
                        Some("resumed session"),
                    )
                })
                .await?;
            }
            Err(error) => shell.error(error.to_string()),
        },
        Command::Resume(None) => {
            if let Some(path) = pick_session_path(
                shell,
                input,
                &app.sessions,
                Some(app.agent.session().path()),
            )
            .await?
            {
                app = boxed_idle_app_action(app, |app| {
                    change_session(
                        app,
                        shell,
                        input,
                        Reconfig::Resume(path),
                        Some("resumed session"),
                    )
                })
                .await?;
            }
        }
        Command::Import(path) => {
            if let Some(destination) =
                session_tree_menu::import(&mut app, shell, input, path).await?
            {
                app = boxed_idle_app_action(app, |app| {
                    change_session(
                        app,
                        shell,
                        input,
                        Reconfig::Resume(destination),
                        Some("resumed the new imported session"),
                    )
                })
                .await?;
            }
        }
        Command::Share => {
            session_tree_menu::share(&mut app, shell, input).await?;
        }
        Command::Tree => {
            session_tree_menu::navigate(&mut app, shell, input).await?;
        }
        Command::Fork => {
            app = boxed_idle_app_action(app, |app| fork_session(app, shell, input)).await?;
        }
        Command::Clone => {
            app = boxed_idle_app_action(app, |app| clone_session(app, shell, input)).await?;
        }
        Command::Fast(requested) => apply_fast_command(&mut app, shell, requested),
        Command::Model(Some(term)) => {
            if let Some(model) = model_for_term(&mut app, shell, input, term).await? {
                let (shell, input, reload) = (&mut *shell, &mut *input, &mut *reload);
                app = boxed_idle_app_action(app, |app| async move {
                    let (app, _) = switch_and_save_model(app, shell, input, model, reload).await?;
                    Ok(app)
                })
                .await?;
            }
        }
        Command::Theme(requested) => {
            let app = &mut *app;
            configure_terminal_theme(
                shell,
                input,
                &mut app.config,
                requested,
                false,
                Some(&mut app.executable_extensions),
                Some(reload),
            )
            .await?;
        }
        Command::Thinking(Some(level)) => {
            let reasoning = ThinkingLevel::parse(&level).and_then(|level| {
                requested_thinking_to_reasoning(level, &app.model, app.subagents_available())
            });
            match reasoning {
                Ok(reasoning) => {
                    app = boxed_idle_app_action(app, |app| {
                        select_thinking(app, shell, input, reasoning, None, reload)
                    })
                    .await?;
                }
                Err(error) => shell.error(format!("thinking unchanged: {error}")),
            }
        }
        Command::Debug => {
            let rendered = shell.dump_rendered_frame().await;
            write_debug_report(shell, app.agent.session(), None, rendered).await;
        }
        Command::Model(None) => {
            if let Some(model) = open_model_picker(&mut app, shell, input, "").await? {
                let (shell, input, reload) = (&mut *shell, &mut *input, &mut *reload);
                app = boxed_idle_app_action(app, |app| async move {
                    let (app, _) = switch_and_save_model(app, shell, input, model, reload).await?;
                    Ok(app)
                })
                .await?;
            }
        }
        Command::Thinking(None) => {
            if let Some((mode, level)) = thinking_configuration_picker(&app, shell, input).await? {
                let reasoning =
                    requested_thinking_to_reasoning(level, &app.model, app.subagents_available())?;
                app = boxed_idle_app_action(app, |app| {
                    select_thinking(app, shell, input, reasoning, Some((mode, level)), reload)
                })
                .await?;
            }
        }
        Command::Verbose(value) => {
            let enabled = value.unwrap_or(!shell.verbose_tools());
            shell.set_verbose_tools(enabled);
            // `/verbose` remains the one command for the whole transcript, so it
            // steers thinking too. Ctrl+O and Ctrl+T stay independent.
            shell.set_thinking_expanded(enabled);
            shell.notice(format!(
                "verbose transcript {}",
                if enabled { "enabled" } else { "disabled" }
            ));
        }
        Command::Compact => {
            compact_interactively(&mut app, shell, input, true, None).await;
        }
        Command::CompactWithInstructions(instructions) => {
            compact_interactively(&mut app, shell, input, true, Some(&instructions)).await;
        }
        Command::AutoCompact(setting) => {
            configure_auto_compaction(&mut app, shell, setting)?;
            update_status(shell, &app);
        }
        Command::Reload => {
            // Plain `/reload` is resources-only: it never probes or replaces
            // the process image. `/reload --force` is handled before
            // `commands::parse` and is the explicit host path.
            let (next, plan, _applied) = reload_resources_with_reexec(
                *app,
                shell,
                input,
                reexec,
                HostPass::ResourcesOnly,
                reload,
            )
            .await?;
            app = Box::new(next);
            if let Some(plan) = plan {
                return Ok(IdleCommandOutcome::Reexec { app, plan });
            }
        }
        Command::Skills(commands::SkillsSubcommand::Load(id)) => {
            if let Err(error) = app.skills.load(&id) {
                shell.error(format!("Failed to invoke skill '{id}': {error}"));
            } else {
                return Ok(IdleCommandOutcome::Submit {
                    app,
                    input: ComposedInput::from_text(format!("/skill:{id}")),
                });
            }
        }
        Command::Skills(commands::SkillsSubcommand::Reload) => {
            let (next, applied) = reload_resources(*app, shell, input).await?;
            app = Box::new(next);
            if applied {
                request_extension_ui(shell, &mut app);
            }
        }
        Command::Skills(sub) => {
            execute_skills_command(&mut app, shell, sub).await?;
        }
        Command::Goal(goal) => {
            apply_idle_goal_command(&app, shell, goal, goal_deadline)?;
        }
        Command::Settings(sub) => {
            apply_settings_command(&mut app, shell, input, sub, reload).await?;
        }
        Command::Pi(sub) => {
            app = Box::new(apply_pi_command(*app, shell, input, sub).await?);
        }
        Command::ScopedModels(sub) => {
            apply_scoped_models_command(&mut app, shell, sub).await;
        }
        Command::Bash(escape) => {
            return run_idle_shell_escape(*app, shell, input, escape).await;
        }
        Command::Unknown(text) => {
            if let Some(arguments) = subagents_command_arguments(&text, &app.executable_extensions)
            {
                run_subagents_command(&mut app, shell, input, arguments).await?;
                *goal_deadline = recovered_goal_deadline(&app)?;
            } else {
                let name = split_prompt_invocation(&text)
                    .map(|(name, _)| name.to_owned())
                    .unwrap_or_default();
                if name == "subagents" {
                    shell.error(
                        if app.executable_extensions.command_owner(&name).is_some() {
                            "first-party subagent command is unavailable".into()
                        } else {
                            format!("unknown command: {text}")
                        },
                    );
                } else if commands::is_reserved_slash_command_name(&name)
                    && !app.executable_extensions.shadows_native_command(&name)
                {
                    shell.error(format!("invalid syntax for built-in command: {text}"));
                } else if let Some(owner) = app.executable_extensions.command_owner(&name) {
                    let arguments = split_prompt_invocation(&text)
                        .map_or("", |(_, arguments)| arguments)
                        .split_whitespace()
                        .map(str::to_owned)
                        .collect();
                    run_typed_extension_command(&mut app, shell, input, owner, name, arguments)
                        .await?;
                    *goal_deadline = recovered_goal_deadline(&app)?;
                } else {
                    let selection = shell.selected_plain_text();
                    match expand_prompt_invocation(&mut app, &text, true, selection.as_deref()) {
                        Ok(Some(rendered)) => {
                            if app.config.debug_prompt {
                                shell.show_overlay_text(crate::prompts::debug_expansion(&rendered));
                            }
                            return Ok(IdleCommandOutcome::Submit {
                                app,
                                input: ComposedInput::from_text(rendered.text),
                            });
                        }
                        Ok(None) => {
                            // A slash command may still name an extension that
                            // is starting, degraded, or parked. Say so instead of
                            // a bare unknown.
                            let not_ready: Vec<String> =
                                app.executable_extensions
                                    .summaries()
                                    .into_iter()
                                    .filter(|summary| {
                                        summary.enabled
                                    && (!summary.running
                                        || summary.health.as_ref().is_some_and(|health| {
                                            health.state != octet_agent::ExtensionHealthState::Ready
                                        }))
                                    })
                                    .map(|summary| summary.name)
                                    .collect();
                            if text.starts_with('/') && !not_ready.is_empty() {
                                shell.error(format!(
                                    "unknown command: {text} (extensions not ready: {} — see /extensions status)",
                                    not_ready.join(", ")
                                ));
                            } else {
                                shell.error(format!("unknown command: {text}"));
                            }
                        }
                        Err(error) => shell.error(error.to_string()),
                    }
                }
            }
        }
    }
    shell.render();
    Ok(IdleCommandOutcome::Continue(app))
}

#[derive(Default)]
struct BoundedShellOutput {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    total_bytes: usize,
    budget: usize,
}

impl BoundedShellOutput {
    fn new(budget: usize) -> Self {
        Self {
            budget,
            ..Self::default()
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        self.total_bytes = self.total_bytes.saturating_add(bytes.len());
        let head_capacity = self.budget / 2;
        let tail_capacity = self.budget.saturating_sub(head_capacity);
        let mut remaining = bytes;
        if self.head.len() < head_capacity {
            let keep = remaining.len().min(head_capacity - self.head.len());
            self.head.extend_from_slice(&remaining[..keep]);
            remaining = &remaining[keep..];
        }
        if remaining.is_empty() || tail_capacity == 0 {
            return;
        }
        if remaining.len() >= tail_capacity {
            self.tail.clear();
            self.tail
                .extend(remaining[remaining.len() - tail_capacity..].iter().copied());
            return;
        }
        let overflow = self
            .tail
            .len()
            .saturating_add(remaining.len())
            .saturating_sub(tail_capacity);
        if overflow > 0 {
            self.tail.drain(..overflow);
        }
        self.tail.extend(remaining.iter().copied());
    }

    fn render(&self, stream: &str) -> String {
        if self.total_bytes <= self.budget {
            let mut complete = Vec::with_capacity(self.total_bytes);
            complete.extend_from_slice(&self.head);
            complete.extend(self.tail.iter().copied());
            return String::from_utf8_lossy(&complete).into_owned();
        }
        let omitted = self
            .total_bytes
            .saturating_sub(self.head.len())
            .saturating_sub(self.tail.len());
        let tail = self.tail.iter().copied().collect::<Vec<_>>();
        format!(
            "{}\n[… {stream} truncated; {omitted} bytes omitted …]\n{}",
            String::from_utf8_lossy(&self.head),
            String::from_utf8_lossy(&tail)
        )
    }
}

async fn drain_shell_pipe<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut Option<R>,
    capture: &std::sync::Arc<std::sync::Mutex<BoundedShellOutput>>,
    updates: &tokio::sync::mpsc::UnboundedSender<()>,
) {
    use tokio::io::AsyncReadExt as _;

    let Some(reader) = reader.as_mut() else {
        return;
    };
    let mut buffer = [0u8; 8192];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => return,
            Ok(read) => {
                capture
                    .lock()
                    .expect("shell output mutex poisoned")
                    .push(&buffer[..read]);
                let _ = updates.send(());
            }
        }
    }
}

fn rendered_shell_captures(
    stdout: &std::sync::Arc<std::sync::Mutex<BoundedShellOutput>>,
    stderr: &std::sync::Arc<std::sync::Mutex<BoundedShellOutput>>,
) -> String {
    let out = stdout
        .lock()
        .expect("shell stdout mutex poisoned")
        .render("stdout");
    let err = stderr
        .lock()
        .expect("shell stderr mutex poisoned")
        .render("stderr");
    let mut combined = String::new();
    if !out.is_empty() {
        combined.push_str(out.trim_end());
    }
    if !err.is_empty() {
        if !combined.is_empty() {
            combined.push('\n');
        }
        combined.push_str(err.trim_end());
    }
    combined
}

fn resume_command_for_session(session: &Session, config: &crate::config::Config) -> Option<String> {
    let id = resumable_session_id(session, &config.session_dir)?;
    let mut command = format!("octet --resume {}", posix_shell_quote(&id));

    let session_dir = absolute_resume_path(&config.session_dir, &config.invocation_cwd);
    let default_session_dir = absolute_resume_path(
        &crate::config::default_session_dir(),
        &config.invocation_cwd,
    );
    if session_dir != default_session_dir {
        command.push_str(" --session-dir ");
        command.push_str(&resume_scope_path(&session_dir, &config.invocation_cwd)?);
    }
    if config.workspace != config.invocation_cwd {
        command.push_str(" --workspace ");
        command.push_str(&resume_scope_path(
            &config.workspace,
            &config.invocation_cwd,
        )?);
    }
    Some(command)
}

/// Quote one argument for interpretation by a POSIX shell.
///
/// Single quotes preserve every character except an embedded single quote. At
/// each embedded quote, close the quoted section, emit the quote through an
/// unquoted backslash escape, and reopen the quoted section.
fn posix_shell_quote(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('\'');
    for character in value.chars() {
        if character == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(character);
        }
    }
    quoted.push('\'');
    quoted
}

fn absolute_resume_path(path: &Path, cwd: &Path) -> PathBuf {
    let path = if path.is_absolute() {
        path.to_owned()
    } else {
        cwd.join(path)
    };
    let mut absolute = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => absolute.push(prefix.as_os_str()),
            Component::RootDir => absolute.push(Path::new("/")),
            Component::CurDir => {}
            Component::ParentDir => {
                absolute.pop();
            }
            Component::Normal(component) => absolute.push(component),
        }
    }
    absolute
}

fn resume_scope_path(path: &Path, cwd: &Path) -> Option<String> {
    // Keep private absolute paths out of the notice. Resolve parent components
    // inside the user's shell before passing the path to SessionStore, which
    // deliberately rejects traversal components.
    let relative = relative_resume_path(cwd, path)?;
    let mut parents = Vec::new();
    let mut suffix = PathBuf::new();
    for component in relative.components() {
        match component {
            Component::ParentDir if suffix.as_os_str().is_empty() => parents.push(".."),
            Component::Normal(component) => suffix.push(component),
            Component::CurDir => {}
            _ => return None,
        }
    }

    let base = if parents.is_empty() {
        "\"$(pwd -P)/\"".to_owned()
    } else {
        let parents = parents.join("/");
        format!("\"$(cd \"$(pwd -P)/{parents}\" && pwd -P)/\"")
    };
    let suffix = suffix.to_str()?;
    if suffix.is_empty() {
        return Some(base);
    }
    let suffix = suffix.replace('\'', "'\\''");
    Some(format!("{base}'{suffix}'"))
}

fn relative_resume_path(from: &Path, to: &Path) -> Option<PathBuf> {
    let from = absolute_resume_path(from, from);
    let to = absolute_resume_path(to, from.as_path());
    let from = from.components().collect::<Vec<_>>();
    let to = to.components().collect::<Vec<_>>();
    let common = from
        .iter()
        .zip(to.iter())
        .take_while(|(left, right)| left == right)
        .count();
    if common == 0 {
        return None;
    }

    let mut relative = PathBuf::new();
    for component in &from[common..] {
        match component {
            Component::Normal(_) => relative.push(".."),
            Component::CurDir => {}
            _ => return None,
        }
    }
    for component in &to[common..] {
        match component {
            Component::Normal(component) => relative.push(component),
            Component::CurDir => {}
            _ => return None,
        }
    }
    if relative.as_os_str().is_empty() {
        relative.push(".");
    }
    Some(relative)
}

fn print_resume_command(command: Option<&str>) {
    // A coordinated signal is still a forced termination for the courtesy-line
    // contract. The signal owner will apply the conventional exit status after
    // frontend cleanup, so do not add output to that path.
    if crate::tui::terminal::received_shutdown_signal().is_none() {
        if let Some(command) = command {
            // Pi packages/coding-agent/src/modes/interactive/interactive-mode.ts:4515-4516:
            // the complete command is selectable independently of its label.
            crate::output::stdout_line("To resume this session:");
            crate::output::stdout_line(command);
        }
    }
}

/// How long exit may block before the cleanup is worth reporting on screen.
/// Deliberately below one human-perceptible pause: a fast exit never disturbs
/// the final frame with a notice the user will not read.
const SHUTDOWN_NOTICE_DELAY: Duration = Duration::from_millis(150);

/// Stop the agent's children and release the terminal.
///
/// Cleanup is reported rather than hidden: a user who pressed Ctrl+D and sees
/// nothing for a second cannot tell a working exit from a hang. The notice is
/// painted only once the wait is long enough to be noticeable, and it stays
/// visible for as long as the wait actually lasts -- the bound below is a
/// safety limit against a wedged child, not a guess at how long cleanup
/// normally takes. A signal-driven exit writes nothing: that path may have no
/// terminal at all.
async fn shutdown_for_exit(app: &mut App, shell: &mut InteractiveShell) {
    shutdown_extensions_for_exit(&mut app.executable_extensions, shell).await;
}

async fn shutdown_extensions_for_exit(
    extensions: &mut crate::extensions::ExecutableExtensions,
    shell: &mut InteractiveShell,
) {
    let signalled = crate::tui::terminal::received_shutdown_signal().is_some();
    let cleanup = async {
        if signalled {
            octet_agent::extension_process::terminate_bash_process_groups(Duration::from_millis(
                400,
            ))
            .await;
            let _ = tokio::time::timeout(Duration::from_millis(1400), extensions.shutdown()).await;
        } else {
            // Bound the idle Ctrl+D path like the signal path so a hung
            // extension child cannot make exit feel stuck. 2s covers normal
            // fleet drain (the inner manager cap is 3s); on timeout fall
            // through to force-kill like the signal path does.
            let _ = tokio::time::timeout(Duration::from_millis(2000), extensions.shutdown()).await;
        }
        octet_agent::extension_process::force_kill_registered_process_groups();
    };
    if signalled {
        cleanup.await;
        return;
    }
    tokio::pin!(cleanup);
    let notice = tokio::time::sleep(SHUTDOWN_NOTICE_DELAY);
    tokio::pin!(notice);
    tokio::select! {
        biased;
        () = &mut cleanup => {}
        () = &mut notice => {
            shell.notice("cleaning up extension processes");
            shell.render();
            cleanup.await;
        }
    }
}

async fn apply_detected_terminal_background<S, E: Into<crate::tui::terminal::InputPacket>>(
    shell: &mut InteractiveShell,
    input: &mut EventStream<S>,
    config: &crate::config::Config,
) -> bool
where
    S: Stream<Item = std::io::Result<E>> + Unpin,
{
    apply_detected_terminal_background_with_timeout(
        shell,
        input,
        config,
        Duration::from_millis(120),
    )
    .await
}

async fn apply_detected_terminal_background_with_timeout<
    S,
    E: Into<crate::tui::terminal::InputPacket>,
>(
    shell: &mut InteractiveShell,
    input: &mut EventStream<S>,
    config: &crate::config::Config,
    timeout: Duration,
) -> bool
where
    S: Stream<Item = std::io::Result<E>> + Unpin,
{
    let theme = shell.theme();
    if theme.capabilities().color == crate::tui::terminal::ColorDepth::None
        || crate::tui::theme::explicit_terminal_background().is_some()
    {
        return false;
    }
    if matches!(theme.source(), crate::tui::theme::ThemeSource::CompiledPi) {
        // The ordinary input owner consumes these replies and repaints via
        // its handler, including replies arriving after readiness.
        let _ = crate::tui::terminal::query_terminal_theme_colors(input, false);
        return false;
    }
    if TerminalThemeChoice::from_config(config)
        .and_then(TerminalThemeChoice::explicit_background)
        .is_some()
        || (theme.background() != TerminalBackground::Unknown
            && (!theme.follows_terminal_background()
                || theme.terminal_colors().background.is_some()))
    {
        return false;
    }
    let Some((red, green, blue)) =
        crate::tui::terminal::query_terminal_background_color(input, timeout).await
    else {
        return false;
    };
    let background = background_from_terminal_rgb(red, green, blue);
    if shell.theme().background() == background {
        // The ordinary reply handler may already have published this contrast.
        return false;
    }
    shell.set_theme(load_theme_for_background(config, background));
    true
}

fn terminal_theme_picker_data() -> (Vec<String>, Vec<Option<String>>) {
    let items = TerminalThemeChoice::all()
        .into_iter()
        .map(|choice| choice.label().to_owned())
        .collect();
    let descriptions = vec![
        Some(
            "Detect the terminal background; use a readable neutral fallback when unavailable"
                .into(),
        ),
        Some("Use light-terminal contrast without painting the terminal canvas".into()),
        Some("Use dark-terminal contrast without painting the terminal canvas".into()),
    ];
    (items, descriptions)
}

/// The compiled-in file themes, offered after the terminal-appearance choices
/// and before discovered files so they are reachable without copying a theme
/// into a discovery root. A built-in that fails to compile is skipped rather
/// than offered as a broken preview.
fn compiled_file_theme_picker_entries(
    config: &Config,
    background: crate::tui::theme::TerminalBackground,
) -> Vec<(String, Option<String>, String, OctetTheme)> {
    crate::tui::theme::compiled_file_theme_names()
        .filter_map(|selector| {
            let mut preview_config = config.clone();
            preview_config.theme = Some(selector.to_owned());
            let theme = load_theme_for_background(&preview_config, background);
            if theme.is_compiled_default() {
                return None;
            }
            let metadata = theme.metadata();
            let label = if metadata.name.is_empty() {
                selector.to_owned()
            } else {
                metadata.name.clone()
            };
            Some((
                label,
                (!metadata.description.is_empty()).then(|| metadata.description.clone()),
                selector.to_owned(),
                theme,
            ))
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ThemeSelection {
    Builtin(TerminalThemeChoice),
    File(String),
}

impl ThemeSelection {
    fn key(&self) -> &str {
        match self {
            Self::Builtin(choice) => choice.key(),
            Self::File(name) => name,
        }
    }

    fn label(&self) -> &str {
        match self {
            Self::Builtin(choice) => choice.label(),
            Self::File(name) => name,
        }
    }
}

async fn pick_terminal_theme<S>(
    shell: &mut InteractiveShell,
    input: &mut S,
    config: &Config,
    onboarding: bool,
) -> anyhow::Result<Option<ThemeSelection>>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    let (mut items, mut descriptions) = terminal_theme_picker_data();
    let mut choices: Vec<_> = TerminalThemeChoice::all()
        .into_iter()
        .map(ThemeSelection::Builtin)
        .collect();
    let original = shell.theme();
    let mut preview_config = config.clone();
    preview_config.theme = Some(TerminalThemeChoice::Auto.key().to_owned());
    // Preserve an already-resolved Auto background (including OSC 11). For
    // other active themes, resolve Auto from the environmental fallback rather
    // than mistaking a fixed choice for an observation. set_theme carries
    // any real terminal report into the preview.
    let auto = if TerminalThemeChoice::from_config(config) == Some(TerminalThemeChoice::Auto)
        && original.is_compiled_default()
    {
        original.clone()
    } else {
        load_theme(&preview_config)
    };
    let mut previews: Vec<_> = TerminalThemeChoice::all()
        .into_iter()
        .map(|choice| {
            if choice == TerminalThemeChoice::Auto {
                auto.clone()
            } else {
                preview_config.theme = Some(choice.key().to_owned());
                load_theme_for_background(&preview_config, auto.background())
            }
        })
        .collect();
    if !onboarding {
        for (label, description, selector, theme) in
            compiled_file_theme_picker_entries(config, original.background())
        {
            items.push(label);
            descriptions.push(description);
            choices.push(ThemeSelection::File(selector));
            previews.push(theme);
        }
        for (name, theme) in selectable_file_themes(config, original.background()) {
            let metadata = theme.metadata();
            items.push(if metadata.name.is_empty() || metadata.name == name {
                name.clone()
            } else {
                format!("{name} — {}", metadata.name)
            });
            descriptions
                .push((!metadata.description.is_empty()).then(|| metadata.description.clone()));
            choices.push(ThemeSelection::File(name));
            previews.push(theme);
        }
    }
    let current = config
        .theme
        .as_deref()
        .and_then(|key| {
            let key = TerminalThemeChoice::parse(key)
                .map(TerminalThemeChoice::key)
                .or_else(|| compiled_file_theme_name(key))
                .unwrap_or_else(|| key.strip_suffix(".toml").unwrap_or(key));
            choices.iter().position(|choice| choice.key() == key)
        })
        .unwrap_or(0);
    if let Some(ThemeSelection::File(_)) = choices.get(current) {
        if previews[current].source() == original.source() {
            previews[current] = original.clone();
        }
    }
    let title = if onboarding {
        "Choose terminal appearance"
    } else {
        "Terminal appearance"
    };
    let action = PanelAction::ProviderSetup(items.clone());
    let selected = pick_list_with_preview(
        shell,
        input,
        OrdinarySurfaceMetadata::new(title),
        items,
        descriptions,
        current,
        action,
        |shell, index| {
            let theme = index.map_or(&original, |index| &previews[index]);
            shell.preview_theme(theme.clone());
        },
    )
    .await;
    if !matches!(&selected, Ok(Some(_))) {
        // Escape, EOF, shutdown, coordinated close and input errors all leave
        // the original in-memory appearance intact, without saving a preview.
        shell.set_theme(original);
        shell.render();
    }
    selected.map(|index| index.map(|index| choices[index].clone()))
}

/// Resolve an explicit theme name to the same choice the picker offers, so a
/// direct `/theme <name>` and picking the row can never disagree. A compiled-in
/// file theme is matched by its canonical built-in selector (`cards.toml` and
/// `Cards` both mean `Cards`); anything else must be a discovered, valid file.
/// The loaded theme is returned so confirmation installs exactly what was
/// validated instead of re-reading the source.
fn requested_theme_selection(
    name: &str,
    config: &Config,
    background: TerminalBackground,
) -> Option<(ThemeSelection, OctetTheme)> {
    if let Some(canonical) = compiled_file_theme_name(name) {
        let theme = load_named_theme_for_background(canonical, config, background).ok()?;
        return Some((ThemeSelection::File(canonical.to_owned()), theme));
    }
    let theme = load_named_theme_for_background(name, config, background).ok()?;
    let name = theme.source_path()?.file_stem()?.to_str()?;
    if is_reserved_theme_name(name) || name.ends_with(".toml") {
        return None;
    }
    Some((ThemeSelection::File(name.to_owned()), theme))
}

async fn configure_terminal_theme<S, E: Into<crate::tui::terminal::InputPacket>>(
    shell: &mut InteractiveShell,
    input: &mut EventStream<S>,
    config: &mut Config,
    requested: Option<String>,
    onboarding: bool,
    extensions: Option<&mut crate::extensions::ExecutableExtensions>,
    reload: Option<&mut crate::reload::ReloadSupervisor>,
) -> anyhow::Result<Option<ThemeSelection>>
where
    S: Stream<Item = std::io::Result<E>> + Unpin,
{
    let used_picker = requested.is_none();
    let mut requested_theme = None;
    let selected = match requested {
        Some(value) => {
            if let Some(choice) = TerminalThemeChoice::parse(&value) {
                Some(ThemeSelection::Builtin(choice))
            } else if let Some((selection, theme)) =
                requested_theme_selection(&value, config, shell.theme().background())
            {
                requested_theme = Some(theme);
                Some(selection)
            } else {
                shell.error(format!(
                    "invalid theme {value:?}; use auto, light, dark, or a discovered valid theme name"
                ));
                shell.render();
                return Ok(None);
            }
        }
        None => pick_terminal_theme(shell, input, config, onboarding).await?,
    };
    // A first-run dismissal still commits the recommended default, so a user
    // who leaves from the picker is not forced through the same onboarding on
    // every launch. The caller still honors a pending close request.
    let dismissed = selected.is_none();
    let Some(choice) = selected
        .or_else(|| onboarding.then_some(ThemeSelection::Builtin(TerminalThemeChoice::Auto)))
    else {
        return Ok(None);
    };

    config.theme = Some(choice.key().to_owned());
    config.theme_explicit = true;
    shell.set_runtime_config(config.clone());
    // A confirmed picker already installed its preview. Do not discard the
    // resolved background or reread a selected file after confirmation.
    if let Some(theme) = requested_theme {
        shell.set_theme(theme);
    } else if !used_picker || dismissed {
        shell.set_theme(load_theme(config));
    } else {
        shell.commit_theme_preview();
    }
    if matches!(&choice, ThemeSelection::Builtin(TerminalThemeChoice::Auto))
        || matches!(
            shell.theme().source(),
            crate::tui::theme::ThemeSource::CompiledPi
        )
    {
        apply_detected_terminal_background(shell, input, config).await;
    }
    if let Err(error) = persist_configuration(extensions, || {
        let Some(reload) = reload else {
            return crate::cli::persist_theme_choice(choice.key());
        };
        let receipt = crate::cli::persist_theme_selection(choice.key())?;
        if let Some(receipt) = receipt {
            // The live palette is already installed. Acknowledge only this
            // exact atomic write, not unrelated/queued resource changes.
            reload.acknowledge_applied_write(&receipt);
        }
        Ok(())
    })
    .await
    {
        shell.error(format!("failed to save theme: {error}"));
    } else if !onboarding {
        let prefix = if matches!(&choice, ThemeSelection::Builtin(_)) {
            "terminal appearance"
        } else {
            "theme"
        };
        shell.notice(format!("{prefix}: {}", choice.label()));
    }
    shell.render();
    Ok(Some(choice))
}

fn startup_launch_outcome<T>(
    shell: &InteractiveShell,
    result: anyhow::Result<T>,
) -> anyhow::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(_) if shell.close_requested() => Ok(None),
        Err(error) => Err(error),
    }
}

async fn run_interactive_without_model(
    boot: Bootstrap,
    launch: crate::app::bootstrap::LaunchSelection,
    shell: &mut InteractiveShell,
    input: &mut EventStream,
) -> anyhow::Result<Option<String>> {
    let mut boot = boot;
    let workspace = boot.config.workspace.clone();
    let mut prepared = boot.take_prepared_session();
    let launch_reason = launch.session.session_start_reason(true);
    let selection = launch.session;
    let session =
        run_blocking_startup_lifecycle(shell, input, STARTUP_SESSION_OPERATION, move || {
            crate::app::bootstrap::open_launch_session(&mut prepared, selection)
        })
        .await?;

    let resume_command = resume_command_for_session(&session, &boot.config);
    shell.set_identity("", "", "");
    shell.set_status_detail("no configured model · prompts disabled".to_owned());
    shell.set_workspace(workspace.clone());
    shell.set_input_modalities(octet_ai::ModalitySet::none());
    shell.set_session_telemetry(&session, None);
    update_session_title(shell, &boot.sessions, &session);
    shell.hydrate(&session)?;
    shell.notice("No configured model. Use /setup or /model; prompts are disabled.");
    // Keep onboarding and model-less prompt/template behavior unchanged, but
    // honor a positional read-only command once the session is ready.
    if boot.config.prompt_template.is_none()
        && boot
            .config
            .initial_prompt
            .as_deref()
            .is_some_and(|prompt| matches!(commands::parse(prompt), Command::Changelog))
    {
        shell.show_changelog();
    }
    // The same single ready frame as the model path: onboarding text and the
    // optional changelog surface arrive with readiness, never as a partial
    // paint before it.
    crate::app::bootstrap::startup_phase("frame.ready");
    shell.finish_startup();
    shell.render();
    // Late OSC replies are handled by the ordinary input owner. Cosmetic
    // discovery must not add a timeout before the native command boundary.

    let mut extension_tick = tokio::time::interval(Duration::from_millis(50));
    extension_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let reason = launch_reason;
    let operation = startup_app_operation(&boot.config);
    let (mut boot, mut session, mut state) =
        run_blocking_lifecycle(shell, input, operation, move || {
            let runtime = boot.prepare_modeless_extension_runtime();
            let state = modeless::ModelessExtensions::with_runtime(
                &boot.config,
                &session,
                &boot.sessions,
                reason,
                None,
                runtime,
            )?;
            Ok((boot, session, state))
        })
        .await?;
    let mut reload =
        crate::reload::ReloadSupervisor::new(crate::reload::ReloadSettings::disabled());
    let reload_watcher = crate::reload::ReloadWatcher::new(crate::reload::ReloadWatchSet::new());
    let mut reload_tick = tokio::time::interval(reload.settings().tick_interval());
    reload_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let result = async {
    loop {
        shell.set_model_inventory(&boot.catalog);
        state.extensions.refresh_pi_model_catalog_without_selection(&boot.catalog, None);
        state.attach(shell, &session).await;
        state.pump(shell, &mut session, &boot.sessions);
        if let Err(error) = state.refresh_resources(shell, input, &mut session, &boot.sessions, &boot.config).await {
            if shell.close_requested() { return Ok(resume_command); }
            shell.error(format!("extension startup failed: {error}"));
        }
        shell.render();
        match wait_for_prompt(
            shell,
            input,
            &mut extension_tick,
            &mut state.extensions,
            None,
            &mut reload_tick,
            &reload_watcher,
            &mut reload,
            None,
        )
        .await?
        {
            Idle::Quit => return Ok(resume_command),
            Idle::ReloadDue | Idle::ExtensionWake => {}
            Idle::CycleThinking => {
                shell.notice("thinking is unavailable until a model is configured");
                shell.render();
            }
            Idle::GoalContinuation => unreachable!("model-less mode has no goal deadline"),
            Idle::ExternalEditor => external_editor::edit(shell, &boot.config).await?,
            Idle::SessionLifecycle(request) => {
                request.respond(Err(ExtensionSessionLifecycleError::Unavailable));
            }
            Idle::Submit(_) => {
                shell.error(
                    "no configured model; configure a model and restart before submitting prompts"
                        .to_owned(),
                );
                shell.render();
            }
            Idle::Command(raw) => match state.extensions.parse_command(&raw) {
                Command::Exit => return Ok(resume_command),
                Command::Hotkeys => {
                    show_hotkeys(shell);
                    shell.render();
                }
                Command::Copy => {
                    copy_last_assistant(shell);
                    shell.render();
                }
                Command::Session => {
                    shell.show_report_facts(
                        "Session",
                        "Durable session facts",
                        commands::session_text(&session, &shell.model_labels()),
                    );
                    shell.render();
                }
                Command::Changelog => {
                    shell.show_changelog();
                    shell.render();
                }
                Command::Help(topic) => {
                    shell.show_report_facts(
                        "Help",
                        "Browse commands and keyboard shortcuts",
                        commands::help_text(&workspace, topic.as_deref()),
                    );
                    shell.render();
                }
                Command::Status => {
                    shell.show_report_facts(
                        "Status",
                        "Review the session configuration",
                        "No model is configured. Enabled extensions are available; prompts are disabled."
                            .to_owned(),
                    );
                    shell.render();
                }
                Command::Theme(requested) => {
                    configure_terminal_theme(
                        shell,
                        input,
                        &mut state.config,
                        requested,
                        false,
                        Some(&mut state.extensions),
                        None,
                    )
                    .await?;
                    boot.config.theme = state.config.theme.clone();
                }
                Command::Extensions(commands::ExtensionsSubcommand::Status | commands::ExtensionsSubcommand::Menu) => {
                    shell.show_overlay_text(state.extensions.inspect_text());
                    shell.render();
                }
                Command::Extensions(commands::ExtensionsSubcommand::Reload) => {
                    let report = state.reload(shell, input, &mut session, &boot.sessions, &boot.config).await?;
                    for notice in extension_reload_notices(&mut reload, report, true) { shell.notice(notice); }
                    shell.render();
                }
                Command::Unknown(text) => {
                    state.command(shell, input, &mut session, &boot.sessions, &text).await?;
                }
                Command::Setup => {
                    onboarding::run_setup(shell, input, &mut boot).await?;
                    if boot.catalog.models().next().is_some() {
                        shell.notice("Restart octet to start chatting with a configured model");
                        shell.render();
                    }
                }
                Command::Login(provider) => match validate_provider(provider.as_deref()) {
                    Ok("codex") => {
                        if let Some(catalog) = login_codex_catalog(shell, input).await? {
                            boot.catalog = catalog;
                            shell.clear_error();
                            shell.notice(
                                "signed in to ChatGPT; use /model to select a model, then restart octet to chat",
                            );
                            shell.render();
                        }
                    }
                    Ok("custom") => {
                        login_custom(shell)?;
                        shell.render();
                    }
                    Ok(_) => unreachable!(),
                    Err(error) => {
                        shell.error(error.to_string());
                        shell.render();
                    }
                },
                Command::Model(model) => {
                    if boot.catalog.models().next().is_none() {
                        shell.notice(
                            "no configured models are available; use /setup, /login or edit the custom provider, then /reload",
                        );
                    } else {
                        let selected = match model {
                            Some(id) => {
                                let id = ModelId(id);
                                if boot.catalog.resolve(&id).is_err() {
                                    shell.error(format!("model {} is not available", id.0));
                                    None
                                } else {
                                    if let Err(error) = crate::cli::persist_model(&id.0) {
                                        shell.error(format!(
                                            "failed to save model preference: {error}"
                                        ));
                                    }
                                    Some(id)
                                }
                            }
                            None => optional_model_picker(shell, input, &boot.catalog).await?,
                        };
                        if let Some(model) = selected {
                            shell.notice(format!(
                                "model {} selected; restart octet to start chatting",
                                model.0
                            ));
                        }
                    }
                    shell.render();
                }
                Command::Reload => {
                    let catalog = run_blocking_lifecycle(
                        shell,
                        input,
                        "reloading models…",
                        crate::app::bootstrap::model_catalog,
                    )
                    .await?;
                    let has_models = catalog.models().next().is_some();
                    boot.catalog = catalog;
                    let report = state.reload(shell, input, &mut session, &boot.sessions, &boot.config).await?;
                    for notice in extension_reload_notices(&mut reload, report, true) { shell.notice(notice); }
                    if has_models {
                        shell.notice(
                            "models reloaded; use /model to select one, then restart octet to chat",
                        );
                    } else {
                        shell.notice("model reload completed, but no configured models were found");
                    }
                    shell.render();
                }
                _ => {
                    shell.notice("this command is unavailable until a model is configured");
                    shell.render();
                }
            },
        }
    }
    }.await;
    shutdown_extensions_for_exit(&mut state.extensions, shell).await;
    result
}

/// Dispatch positional release notes locally before a startup prompt or prewarm
/// can send context. Template expansions retain their explicit prompt semantics.
/// The small status naming the extensions that are still attaching.
///
/// One pending extension is named directly; several collapse to a count. The
/// label is cleared (`set_run_label("idle")`) once the fleet settles.
fn pending_extension_label(app: &App) -> String {
    let names = app.executable_extensions.pending_startup_names();
    match names.len() {
        0 => "idle".to_owned(),
        1 if names[0] == "octet-pi-compat" => "Loading your Pi setup…".to_owned(),
        1 => format!("{} loading…", names[0]),
        count => format!("extensions loading… ({count})"),
    }
}

/// The status shown while one submission waits for its own `before_prompt`
/// owners. It names the extensions actually being waited for, never the whole
/// pending fleet.
fn prompt_hook_wait_label(app: &App) -> String {
    let names = app.executable_extensions.pending_prompt_hook_names();
    match names.len() {
        0 => "extensions loading…".to_owned(),
        1 => format!("{} loading…", names[0]),
        count => format!("waiting for {count} extensions…"),
    }
}

fn prepare_startup_input(
    app: &App,
    shell: &mut InteractiveShell,
    prompt: Option<String>,
) -> Option<ComposedInput> {
    if app.config.prompt_template.is_none()
        && prompt
            .as_deref()
            .is_some_and(|prompt| matches!(commands::parse(prompt), Command::Changelog))
    {
        shell.show_changelog();
        None
    } else {
        schedule_responses_prewarm(app);
        prompt.map(ComposedInput::from_text)
    }
}

fn schedule_idle_responses_prewarm(app: &App, command: &Command) {
    // Local controls/status must not submit provider requests. The next
    // normal request (including any later prewarm) reads the selected tier.
    if !matches!(
        command,
        Command::Changelog
            | Command::Fast(_)
            | Command::CacheWarming(_)
            | Command::Hotkeys
            | Command::Copy
            | Command::Session
            | Command::Settings(_)
            | Command::ScopedModels(_)
            | Command::Bash(_)
            | Command::Tree
            | Command::Fork
            | Command::Clone
            | Command::Import(_)
            | Command::Share
            | Command::Export(_)
    ) {
        schedule_responses_prewarm(app);
    }
}

fn schedule_responses_prewarm(app: &App) {
    let Ok(Some((client, model, request))) = app.agent.responses_prewarm_request() else {
        return;
    };
    tokio::spawn(async move {
        let _ = client.prewarm_responses(&model, request).await;
    });
}

#[derive(Clone, Copy)]
enum GuidedSetupPreset {
    LmStudio,
    OpenAiCompatible,
    LiteLlm,
}

async fn guided_setup_input<S>(
    shell: &mut InteractiveShell,
    input: &mut S,
    prompt: &str,
    secret: bool,
) -> anyhow::Result<Option<String>>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    // This is the existing bounded temporary-input surface. Secret values are
    // never copied into the ordinary composer or rendered frame.
    extension_input_picker(
        shell,
        input,
        &ExtensionInputRequest {
            parent_request_id: 0,
            prompt: prompt.to_owned(),
            secret,
        },
    )
    .await
}

fn valid_guided_manual_model(value: &str) -> bool {
    let value = value.trim();
    !value.is_empty() && value.len() <= 256 && !value.chars().any(char::is_control)
}

fn setup_authentication_summary(authentication: &SetupCredentialSummary) -> String {
    match authentication {
        SetupCredentialSummary::None => "no authentication".to_owned(),
        SetupCredentialSummary::Environment { variable } => {
            format!("environment variable {variable}")
        }
        SetupCredentialSummary::StoredCredentialConfigured => {
            "stored credential configured (value hidden)".to_owned()
        }
    }
}

fn setup_model_metadata_description(model: &SetupModel) -> String {
    let context = if let Some(context) = model.configured_context_window {
        format!("explicitly configured context: {context}")
    } else if model.context_window_asserted {
        model
            .context_window
            .map(|context| format!("endpoint-asserted effective context: {context}"))
            .unwrap_or_else(|| "endpoint context assertion is unavailable".to_owned())
    } else {
        "effective context unknown; a positive explicit limit is required".to_owned()
    };
    let reasoning = match model.reasoning_supported {
        Some(true) => "Chat reasoning explicitly supported",
        Some(false) => "Chat reasoning explicitly unsupported",
        None => "Chat reasoning support unknown",
    };
    format!("{} · {context} · {reasoning}", model.api_name)
}

async fn guided_context_window(
    shell: &mut InteractiveShell,
    input: &mut EventStream,
) -> anyhow::Result<Option<u64>> {
    loop {
        let Some(value) = guided_setup_input(
            shell,
            input,
            "Effective context window in tokens (positive number):",
            false,
        )
        .await?
        else {
            return Ok(None);
        };
        if let Ok(context) = value.trim().parse::<u64>() {
            if context > 0 {
                return Ok(Some(context));
            }
        }
        shell.error("context window must be a positive token count".to_owned());
        shell.render();
    }
}

async fn guided_existing_provider_draft(
    shell: &mut InteractiveShell,
    input: &mut EventStream,
    providers: &[ExistingProviderSummary],
) -> anyhow::Result<Option<(SetupDraft, ExistingProviderSummary)>> {
    if providers.is_empty() {
        shell.error("no editable custom providers are configured".to_owned());
        shell.render();
        return Ok(None);
    }
    let items = providers
        .iter()
        .map(|provider| format!("{} ({})", provider.label, provider.provider_id))
        .collect();
    let descriptions = providers
        .iter()
        .map(|provider| {
            let unknown_context = provider
                .models
                .iter()
                .filter(|model| model.requires_context_configuration)
                .count();
            Some(format!(
                "endpoint: {}\nauthentication: {}\nmodels: {} ({} need an explicit context limit)",
                provider.endpoint,
                setup_authentication_summary(&provider.authentication),
                provider.models.len(),
                unknown_context,
            ))
        })
        .collect();
    let Some(selected) = provider_setup_picker(
        shell,
        input,
        "Choose a provider to edit",
        items,
        descriptions,
        0,
    )
    .await?
    else {
        return Ok(None);
    };
    let provider = &providers[selected];

    let Some(endpoint_choice) = provider_setup_picker(
        shell,
        input,
        "Provider endpoint",
        vec![
            "Keep the current endpoint".to_owned(),
            "Change the endpoint".to_owned(),
            "Back".to_owned(),
        ],
        vec![
            Some(provider.endpoint.clone()),
            Some("Only the endpoint you enter will be contacted".to_owned()),
            Some("Return to provider selection without writing state".to_owned()),
        ],
        0,
    )
    .await?
    else {
        return Ok(None);
    };
    let endpoint = match endpoint_choice {
        0 => provider.endpoint.clone(),
        1 => {
            let Some(endpoint) = guided_setup_input(shell, input, "Endpoint URL:", false).await?
            else {
                return Ok(None);
            };
            endpoint
        }
        _ => return Ok(None),
    };
    let Some(label_input) = guided_setup_input(
        shell,
        input,
        &format!("Provider label (blank keeps {:?}):", provider.label),
        false,
    )
    .await?
    else {
        return Ok(None);
    };
    let label = if label_input.trim().is_empty() {
        provider.label.clone()
    } else {
        label_input
    };

    let Some(authentication_choice) = provider_setup_picker(
        shell,
        input,
        "Authentication source",
        vec![
            "Preserve current authentication".to_owned(),
            "No authentication".to_owned(),
            "Enter a replacement API key".to_owned(),
            "Use an environment variable".to_owned(),
            "Back".to_owned(),
        ],
        vec![
            Some(setup_authentication_summary(&provider.authentication)),
            Some("Remove the configured credential source".to_owned()),
            Some("The new key is hidden and saved only after final confirmation".to_owned()),
            Some("Read the named environment variable at runtime".to_owned()),
            Some("Return without writing provider state".to_owned()),
        ],
        0,
    )
    .await?
    else {
        return Ok(None);
    };
    let authentication = match authentication_choice {
        0 => SetupAuthentication::preserve_existing(),
        1 => SetupAuthentication::no_authentication(),
        2 => {
            let Some(value) =
                guided_setup_input(shell, input, "Replacement API key:", true).await?
            else {
                return Ok(None);
            };
            SetupAuthentication::api_key(value)
        }
        3 => {
            let Some(variable) =
                guided_setup_input(shell, input, "Environment variable name:", false).await?
            else {
                return Ok(None);
            };
            SetupAuthentication::environment(variable)
        }
        _ => return Ok(None),
    };

    let endpoint_changed = endpoint != provider.endpoint;
    let preserve_existing = matches!(&authentication, SetupAuthentication::PreserveExisting);
    let allow_credential_reuse = if endpoint_changed
        && preserve_existing
        && !matches!(&provider.authentication, SetupCredentialSummary::None)
    {
        matches!(
            provider_setup_picker(
                shell,
                input,
                "Confirm credential reuse",
                vec![
                    "Reuse the existing credential at the new endpoint".to_owned(),
                    "Cancel this edit".to_owned(),
                ],
                vec![
                    Some(
                        "This is a separate consent from saving the reviewed provider change"
                            .to_owned()
                    ),
                    Some("No provider state is written".to_owned()),
                ],
                1,
            )
            .await?,
            Some(0)
        )
    } else {
        false
    };
    if endpoint_changed
        && preserve_existing
        && !matches!(&provider.authentication, SetupCredentialSummary::None)
        && !allow_credential_reuse
    {
        return Ok(None);
    }

    Ok(Some((
        SetupDraft::edit_existing(provider.provider_id.clone(), label, endpoint)
            .with_discovery_profile(provider.discovery_profile)
            .with_authentication(authentication)
            .allow_credential_reuse_at_new_endpoint(allow_credential_reuse),
        provider.clone(),
    )))
}

/// Interactive setup for an explicitly selected compatible endpoint. Every
/// path before `commit_and_rebuild` is in-memory only.
async fn guided_provider_setup(
    shell: &mut InteractiveShell,
    input: &mut EventStream,
    config: &crate::config::Config,
    persist_default_model: bool,
) -> anyhow::Result<Option<CompletedSetup>> {
    let mut replace_existing: Option<String> = None;
    let service = ProviderSetupService::new(
        crate::auth::custom::CredentialStore::new(crate::auth::custom::default_path()),
        config.offline,
    );
    'setup: loop {
        if shell.close_requested() {
            return Ok(None);
        }
        let existing_providers = service.existing_providers()?;
        let edit_index = (!existing_providers.is_empty()).then_some(3);
        let mut items = vec![
            "LM Studio".to_owned(),
            "OpenAI-compatible endpoint".to_owned(),
            "LiteLLM proxy".to_owned(),
        ];
        let mut descriptions = vec![
            Some("Use an explicitly selected local OpenAI-compatible endpoint".to_owned()),
            Some("Use one endpoint you enter; octet will not scan for services".to_owned()),
            Some("Use the limits and prices your LiteLLM proxy reports".to_owned()),
        ];
        if edit_index.is_some() {
            items.push("Edit an existing custom provider".to_owned());
            descriptions.push(Some(
                "Review and edit a provider from the private custom-provider registry".to_owned(),
            ));
        }
        items.push("Cancel setup".to_owned());
        descriptions.push(Some(
            "Cancel local endpoint setup without writing provider data".to_owned(),
        ));
        let cancel_index = items.len() - 1;
        let Some(choice) =
            provider_setup_picker(shell, input, "Set up a provider", items, descriptions, 0)
                .await?
        else {
            return Ok(None);
        };
        if choice == cancel_index {
            return Ok(None);
        }
        let mut edited_provider = None;
        let (draft, draft_provider_id) = if edit_index == Some(choice) {
            replace_existing = None;
            let Some((draft, provider)) =
                guided_existing_provider_draft(shell, input, &existing_providers).await?
            else {
                continue 'setup;
            };
            edited_provider = Some(provider);
            (draft, None)
        } else {
            let preset = match choice {
                0 => GuidedSetupPreset::LmStudio,
                1 => GuidedSetupPreset::OpenAiCompatible,
                2 => GuidedSetupPreset::LiteLlm,
                _ => continue 'setup,
            };

            let endpoint = match preset {
                GuidedSetupPreset::LmStudio => {
                    let Some(choice) = provider_setup_picker(
                        shell,
                        input,
                        "LM Studio endpoint",
                        vec![
                            "Use http://localhost:1234/v1/".to_owned(),
                            "Enter a different endpoint".to_owned(),
                            "Back".to_owned(),
                        ],
                        vec![
                            Some("The default LM Studio OpenAI-compatible server".to_owned()),
                            Some("Only the endpoint you enter will be contacted".to_owned()),
                            Some("Return to provider selection without writing state".to_owned()),
                        ],
                        0,
                    )
                    .await?
                    else {
                        continue 'setup;
                    };
                    match choice {
                        0 => "http://localhost:1234/v1/".to_owned(),
                        1 => {
                            let Some(endpoint) =
                                guided_setup_input(shell, input, "Endpoint URL:", false).await?
                            else {
                                continue 'setup;
                            };
                            endpoint
                        }
                        _ => continue 'setup,
                    }
                }
                GuidedSetupPreset::OpenAiCompatible => {
                    let Some(endpoint) =
                        guided_setup_input(shell, input, "Endpoint URL:", false).await?
                    else {
                        continue 'setup;
                    };
                    endpoint
                }
                GuidedSetupPreset::LiteLlm => {
                    let Some(endpoint) =
                        guided_setup_input(shell, input, "LiteLLM proxy URL:", false).await?
                    else {
                        continue 'setup;
                    };
                    endpoint
                }
            };

            let Some(authentication_choice) = provider_setup_picker(
                shell,
                input,
                "Credential source",
                vec![
                    "No authentication".to_owned(),
                    "Enter an API key".to_owned(),
                    "Read an API key from an environment variable".to_owned(),
                    "Back".to_owned(),
                ],
                vec![
                    Some("Do not send or store a credential".to_owned()),
                    Some("The key is hidden and stored only after final confirmation".to_owned()),
                    Some(
                        "The environment value is read only at runtime and is not stored"
                            .to_owned(),
                    ),
                    Some("Return to provider selection without writing state".to_owned()),
                ],
                // A keyless LiteLLM proxy is the exception.
                usize::from(matches!(preset, GuidedSetupPreset::LiteLlm)),
            )
            .await?
            else {
                continue 'setup;
            };
            let authentication = match authentication_choice {
                0 => SetupAuthentication::no_authentication(),
                1 => {
                    let Some(value) = guided_setup_input(shell, input, "API key:", true).await?
                    else {
                        continue 'setup;
                    };
                    SetupAuthentication::api_key(value)
                }
                2 => {
                    let Some(variable) =
                        guided_setup_input(shell, input, "Environment variable name:", false)
                            .await?
                    else {
                        continue 'setup;
                    };
                    SetupAuthentication::environment(variable)
                }
                _ => continue 'setup,
            };

            let (provider_id, label) = match preset {
                GuidedSetupPreset::LmStudio => ("local", "LM Studio"),
                GuidedSetupPreset::OpenAiCompatible => ("custom", "OpenAI-compatible endpoint"),
                GuidedSetupPreset::LiteLlm => ("litellm", "LiteLLM"),
            };
            let replace_provider = replace_existing.take().as_deref() == Some(provider_id);
            let is_default_lm_studio = matches!(preset, GuidedSetupPreset::LmStudio)
                && endpoint == "http://localhost:1234/v1/"
                && matches!(&authentication, SetupAuthentication::None);
            let draft = if is_default_lm_studio {
                SetupDraft::lm_studio().replace_existing(replace_provider)
            } else if matches!(preset, GuidedSetupPreset::LiteLlm) {
                SetupDraft::new(provider_id, label, endpoint, authentication)
                    .with_discovery_profile(DiscoveryProfile::LiteLlm)
                    .replace_existing(replace_provider)
            } else {
                SetupDraft::new(provider_id, label, endpoint, authentication)
                    .replace_existing(replace_provider)
            };
            (draft, Some(provider_id.to_owned()))
        };
        let transaction = match service.begin(draft) {
            Ok(transaction) => transaction,
            Err(error)
                if matches!(
                    &error,
                    ProviderSetupError::State(ProviderSetupState::ProviderAlreadyConfigured)
                ) =>
            {
                shell.error(error.to_string());
                shell.render();
                match provider_setup_picker(
                    shell,
                    input,
                    "Provider already configured",
                    vec![
                        "Replace the existing provider after review".to_owned(),
                        "Edit setup values".to_owned(),
                        "Cancel setup".to_owned(),
                    ],
                    vec![
                        Some(
                            "The existing provider is changed only after final confirmation"
                                .to_owned(),
                        ),
                        Some("Return to endpoint and credential selection".to_owned()),
                        Some("No provider state is written".to_owned()),
                    ],
                    0,
                )
                .await?
                {
                    Some(0) => {
                        replace_existing = draft_provider_id.clone();
                        continue 'setup;
                    }
                    Some(1) => {
                        replace_existing = None;
                        continue 'setup;
                    }
                    _ => return Ok(None),
                }
            }
            Err(error) => {
                shell.error(error.to_string());
                shell.render();
                match provider_setup_picker(
                    shell,
                    input,
                    "Provider setup needs attention",
                    vec!["Edit setup values".to_owned(), "Cancel setup".to_owned()],
                    vec![
                        Some("Correct the endpoint or credential source and try again".to_owned()),
                        Some("No provider state is written".to_owned()),
                    ],
                    0,
                )
                .await?
                {
                    Some(0) => continue 'setup,
                    _ => return Ok(None),
                }
            }
        };

        let mut transaction = transaction;
        let mut discover = if config.offline {
            false
        } else {
            let Some(choice) =
                provider_setup_picker(
                    shell,
                    input,
                    "Model inventory",
                    vec![
                        "Discover models from this endpoint".to_owned(),
                        "Enter a model ID manually".to_owned(),
                        "Back".to_owned(),
                    ],
                    vec![
                    Some("Send one bounded request only to this selected endpoint's /models path"
                        .to_owned()),
                    Some("Do not contact the endpoint; useful for offline or unsupported discovery"
                        .to_owned()),
                    Some("Return to provider selection without writing state".to_owned()),
                ],
                    0,
                )
                .await?
            else {
                let _ = transaction.cancel();
                continue 'setup;
            };
            match choice {
                0 => true,
                1 => false,
                _ => {
                    let _ = transaction.cancel();
                    continue 'setup;
                }
            }
        };

        let prepared = 'prepare: loop {
            if !discover {
                let Some(model) = guided_setup_input(shell, input, "Model ID:", false).await?
                else {
                    let _ = transaction.cancel();
                    continue 'setup;
                };
                if !valid_guided_manual_model(&model) {
                    shell.error("provider setup configuration is invalid".to_owned());
                    shell.render();
                    continue 'prepare;
                }
                let context_window = edited_provider
                    .as_ref()
                    .and_then(|provider| {
                        provider
                            .models
                            .iter()
                            .find(|candidate| candidate.api_name == model)
                    })
                    .and_then(|model| model.configured_context_window);
                let context_window = if let Some(saved_context) = context_window {
                    match provider_setup_picker(
                        shell,
                        input,
                        "Effective context window",
                        vec![
                            format!("Keep saved explicit limit ({saved_context} tokens)"),
                            "Enter a different positive limit".to_owned(),
                            "Back".to_owned(),
                        ],
                        vec![
                            Some(
                                "Reuse the configured operational limit for this model".to_owned(),
                            ),
                            Some(
                                "Set an explicit operational limit without endpoint discovery"
                                    .to_owned(),
                            ),
                            Some("Return to provider selection without writing state".to_owned()),
                        ],
                        0,
                    )
                    .await?
                    {
                        Some(0) => saved_context,
                        Some(1) => {
                            let Some(context) = guided_context_window(shell, input).await? else {
                                let _ = transaction.cancel();
                                continue 'setup;
                            };
                            context
                        }
                        _ => {
                            let _ = transaction.cancel();
                            continue 'setup;
                        }
                    }
                } else {
                    let Some(context) = guided_context_window(shell, input).await? else {
                        let _ = transaction.cancel();
                        continue 'setup;
                    };
                    context
                };
                break 'prepare service.prepare_manual_with_context(
                    transaction,
                    &model,
                    context_window,
                )?;
            }

            let discovery_service = service.clone();
            let (returned_transaction, discovery) =
                run_blocking_lifecycle(shell, input, "discovering models…", move || {
                    let mut transaction = transaction;
                    let result = discovery_service.discover(&mut transaction);
                    Ok((transaction, result))
                })
                .await?;
            transaction = returned_transaction;
            match discovery {
                Ok(models) => {
                    let items = models
                        .iter()
                        .map(|model| model.display_name.clone())
                        .collect::<Vec<_>>();
                    let descriptions = models
                        .iter()
                        .map(|model| Some(setup_model_metadata_description(model)))
                        .collect::<Vec<_>>();
                    let Some(selected) = provider_setup_picker(
                        shell,
                        input,
                        "Select a discovered model",
                        items,
                        descriptions,
                        0,
                    )
                    .await?
                    else {
                        let _ = transaction.cancel();
                        continue 'setup;
                    };
                    let selected_model = &models[selected];
                    if selected_model.requires_context_configuration {
                        let Some(context_window) = guided_context_window(shell, input).await?
                        else {
                            let _ = transaction.cancel();
                            continue 'setup;
                        };
                        break 'prepare service.prepare_discovered_with_context(
                            transaction,
                            &selected_model.api_name,
                            context_window,
                        )?;
                    }
                    break 'prepare service
                        .prepare_discovered(transaction, &selected_model.api_name)?;
                }
                Err(error) => {
                    let diagnostic = error
                        .state()
                        .map(ToString::to_string)
                        .unwrap_or_else(|| error.to_string());
                    shell.error(diagnostic.clone());
                    shell.render();
                    match provider_setup_picker(
                        shell,
                        input,
                        "Model discovery needs attention",
                        vec![
                            "Retry this endpoint".to_owned(),
                            "Enter a model ID manually".to_owned(),
                            "Edit endpoint or credentials".to_owned(),
                            "Cancel setup".to_owned(),
                        ],
                        vec![
                            Some(diagnostic),
                            Some("Continue without any additional endpoint request".to_owned()),
                            Some("Return to provider selection without writing state".to_owned()),
                            Some("No provider state is written".to_owned()),
                        ],
                        0,
                    )
                    .await?
                    {
                        Some(0) => {
                            discover = true;
                            continue 'prepare;
                        }
                        Some(1) => {
                            discover = false;
                            continue 'prepare;
                        }
                        Some(2) => {
                            let _ = transaction.cancel();
                            continue 'setup;
                        }
                        _ => {
                            let _ = transaction.cancel();
                            return Ok(None);
                        }
                    }
                }
            }
        };

        let receipt = prepared
            .receipt()
            .render(Some(&SetupAuthority::from_config(config)));
        match provider_setup_picker(
            shell,
            input,
            "Review provider setup",
            vec![
                "Confirm and save".to_owned(),
                "Edit setup values".to_owned(),
                "Cancel setup".to_owned(),
            ],
            vec![
                Some(receipt),
                Some("Discard this review and return to provider selection".to_owned()),
                Some("Discard this review; no provider state is written".to_owned()),
            ],
            0,
        )
        .await?
        {
            Some(0) => {
                let commit_service = service.clone();
                match run_blocking_lifecycle(shell, input, "saving provider setup…", move || {
                    commit_service
                        .commit_and_rebuild(prepared)
                        .map_err(Into::into)
                })
                .await
                {
                    Ok(completed) => {
                        if persist_default_model {
                            if let Err(error) = crate::cli::persist_model(&completed.model.0) {
                                shell.error(format!(
                                    "provider saved, but the selected model preference could not be saved: {error}"
                                ));
                                shell.render();
                            }
                        }
                        return Ok(Some(completed));
                    }
                    Err(error) => {
                        shell.error(format!("provider setup could not be finalized: {error}"));
                        shell.render();
                        match provider_setup_picker(
                            shell,
                            input,
                            "Provider setup needs attention",
                            vec!["Start over".to_owned(), "Cancel setup".to_owned()],
                            vec![
                                Some(
                                    "Reload current provider state and review it again".to_owned(),
                                ),
                                Some("Return without making another change".to_owned()),
                            ],
                            0,
                        )
                        .await?
                        {
                            Some(0) => continue 'setup,
                            _ => return Ok(None),
                        }
                    }
                }
            }
            Some(1) => {
                let _ = prepared.cancel();
                continue 'setup;
            }
            _ => {
                let _ = prepared.cancel();
                return Ok(None);
            }
        }
    }
}

/// Own exactly one best-effort startup check. JoinSet's drop aborts it on every
/// exit path; neither input nor renderer work awaits release discovery.
fn startup_update_task(
    offline: bool,
    check: impl std::future::Future<Output = Option<semver::Version>> + Send + 'static,
    notify: impl FnOnce(semver::Version) + Send + 'static,
) -> tokio::task::JoinSet<()> {
    let mut tasks = tokio::task::JoinSet::new();
    if !offline {
        tasks.spawn(async move {
            if let Some(version) = check.await {
                notify(version);
            }
        });
    }
    tasks
}

enum RestartNotice {
    Success(String),
    Failure(String),
}

impl RestartNotice {
    fn show(self, shell: &mut InteractiveShell, session: &octet_agent::Session) {
        match self {
            Self::Success(expected)
                if crate::app::bootstrap::terminal_goal_session_id(session)
                    .ok()
                    .as_deref()
                    == Some(expected.as_str()) =>
            {
                shell.notice_success("reload succeeded: restarted octet and resumed this session");
            }
            Self::Success(_) => {}
            Self::Failure(notice) => shell.notice_error(notice),
        }
    }
}

/// Interactive launch retaining the ordered `--models` patterns, including
/// reasoning suffixes that cannot be recovered from a list of bare ModelIds.
///
/// A host reload unwinds the TUI and re-execs into the installed executable.
/// `exec` returns only on failure, so this wrapper rebuilds the TUI and extension
/// children from the durable session head and reports the failure after hydration.
pub(crate) async fn run_interactive_with_options(
    config: Config,
    mut options: crate::cli::parity::ParityOptions,
) -> anyhow::Result<()> {
    let mut config = config;
    let mut restart_notice = crate::reexec::take_restart_session().map(RestartNotice::Success);
    // Keep the running image's identity across exec-failure recovery. On Unix
    // it may already be unlinked; recapturing it while rebuilding the TUI would
    // disable subsequent retries even after the installation is repaired.
    let mut reexec = crate::reexec::ReexecController::capture().ok();
    loop {
        match run_interactive_once(
            config.clone(),
            options.clone(),
            restart_notice.take(),
            &mut reexec,
        )
        .await?
        {
            InteractiveExit::Finished => return Ok(()),
            InteractiveExit::Reexec(plan) => {
                let session_id = plan.session_id().to_owned();
                let forced = plan.is_forced();
                // `exec` returns only when the image was not replaced: either
                // the platform call failed or the final probe→exec re-check
                // found the binary changed again. Both recover the same way.
                let decision = plan.exec();
                let notice = if forced {
                    decision.restart_failure_notice()
                } else {
                    decision.notice().unwrap().to_owned()
                };
                // The terminal was left before `exec`. Re-entering the loop
                // rebuilds the TUI and extension children from the durable
                // session head and resumes the exact session, so the process
                // stays usable.
                restart_notice = Some(RestartNotice::Failure(notice));
                config.initial_prompt = None;
                config.resume = crate::config::ResumeSelector::Resume(Some(session_id));
                options.session_id = None;
                options.name = None;
            }
        }
    }
}

fn persisted_model_patterns() -> Option<Vec<String>> {
    crate::cli::persisted_scoped_models().and_then(
        |saved| match crate::cli::parity::model_patterns(&saved) {
            Ok(patterns) => Some(patterns),
            Err(error) => {
                crate::output::stderr_line(format!("ignored the persisted model scope: {error}"));
                None
            }
        },
    )
}

/// One interactive process lifetime. Returns after the terminal was left.
async fn run_interactive_once(
    config: Config,
    options: crate::cli::parity::ParityOptions,
    restart_notice: Option<RestartNotice>,
    reexec: &mut Option<crate::reexec::ReexecController>,
) -> anyhow::Result<InteractiveExit> {
    let mut config = config;
    let initial_prompt = config.initial_prompt.clone();
    let theme = load_theme(&config);
    let size = Arc::new(Mutex::new(crossterm::terminal::size().unwrap_or((80, 24))));
    // Published before the frontend starts: the renderer thread and the shared
    // input filter both read the resolved policy, and neither carries Config.
    crate::tui::view::tern::set_policy(config.tern);
    let mut shell = InteractiveShell::enter_with_startup_chrome(
        theme,
        size,
        config.mouse.captures_mouse_on(crate::cli::tui_mode()),
        Some(&config),
    )?;
    shell.reload_config_model_scope = options.models.is_none();
    shell.set_tui_fullscreen(crate::cli::tui_mode() == crate::config::TuiMode::Fullscreen)?;
    shell.set_runtime_config(config.clone());
    let _update_task = startup_update_task(
        config.offline,
        crate::update::startup_available_update(),
        shell.startup_update_notifier(),
    );
    // Live models.dev metadata refreshes off the startup path, at most every
    // six hours; later catalog builds and lookups use it once cached.
    tokio::spawn(crate::models_dev::refresh(config.offline));
    let mut input = EventStream::new()
        .with_interceptors(shell.terminal_input_interceptors())
        .with_cede_flag(shell.terminal_input_parking())
        .with_tern_handler(shell.tern_input_handler())
        .with_theme_color_handler(shell.terminal_theme_handler());
    if crate::cli::should_offer_theme_onboarding(&config)
        && shell.theme().capabilities().interactive
        && !config.plain
    {
        configure_terminal_theme(&mut shell, &mut input, &mut config, None, true, None, None)
            .await?;
        if shell.close_requested() {
            shell.leave();
            return Ok(InteractiveExit::Finished);
        }
    }
    input.enable_auto_background_refresh(shell.auto_background_probe());
    // Start Auto detection without waiting. The existing input owner filters
    // and retains the reply while catalogs, extensions and sessions initialize.
    // Explicit appearances and no-color terminals never issue the query.
    apply_detected_terminal_background_with_timeout(
        &mut shell,
        &mut input,
        &config,
        Duration::ZERO,
    )
    .await;
    // Cold/expired model inventories can require network discovery. Give the
    // terminal an input owner before that work, just as for session/extension
    // startup below. Editing is live; submission still waits for full startup.
    // Startup renders nothing: the phase is named only in diagnostics, and its
    // duration stays attributable through `OCTET_STARTUP_TRACE=1`.
    let (mut boot, model_scope) = run_blocking_startup_lifecycle(
        &mut shell,
        &mut input,
        STARTUP_MODELS_OPERATION,
        move || {
            let mut boot = crate::app::bootstrap::bootstrap(config)?;
            // Pi packages/coding-agent/src/main.ts:877-882 resolves CLI or saved
            // patterns, in that order, against the available model registry.
            let patterns = options
                .models
                .as_deref()
                .map(crate::cli::parity::model_patterns)
                .transpose()?
                .or_else(persisted_model_patterns);
            let scope = if let Some(patterns) = patterns {
                boot.enrich_catalog()?;
                let scope = crate::cli::parity::resolve_catalog_scope(&patterns, &boot.catalog)?;
                // Only the invocation flag selects a default; config scopes cycling alone.
                if options.models.is_some() {
                    options.select_scoped_default(&mut boot.config, &scope)?;
                }
                Some(scope)
            } else {
                None
            };
            options.select_session(&mut boot.config)?;
            Ok((boot, scope))
        },
    )
    .await?;
    if shell.close_requested() {
        shell.leave();
        return Ok(InteractiveExit::Finished);
    }
    // Onboarding keeps explicit selection and resumed provenance authoritative.
    // Cloud authentication refreshes this bootstrap before the ordinary model
    // picker runs; local setup retains its reviewed default model.
    onboarding::run(&mut shell, &mut input, &mut boot).await?;
    if shell.close_requested() {
        shell.leave();
        return Ok(InteractiveExit::Finished);
    }
    let mut extension_tick = tokio::time::interval(Duration::from_millis(50));
    extension_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let launch_result = resolve_launch_interactive(&boot, &mut shell, &mut input).await;
    let Some(launch) = startup_launch_outcome(&shell, launch_result)? else {
        shell.leave();
        return Ok(InteractiveExit::Finished);
    };
    if boot.is_modeless() {
        let result = run_interactive_without_model(boot, launch, &mut shell, &mut input).await;
        shell.leave();
        return match result {
            Ok(resume_command) => {
                print_resume_command(resume_command.as_deref());
                Ok(InteractiveExit::Finished)
            }
            Err(error) => Err(error),
        };
    }
    // Handshakes attach after readiness. Pi's registration capture still runs
    // during the build, so name it while the existing input pump keeps editing
    // and resize responsive, without claiming the setup has already loaded.
    let startup_operation = startup_app_operation(&boot.config);
    let mut app =
        run_blocking_startup_lifecycle(&mut shell, &mut input, startup_operation, move || {
            let system = compose_instructions(&boot.config)?;
            build_app_first_frame_first(boot, launch, system)
        })
        .await?;
    app.model_scope = model_scope;
    refresh_resource_paths(&mut app, &mut shell, &mut input).await?;
    let mut startup_prompt = initial_prompt;
    if let Some(name) = app.config.prompt_template.clone() {
        let arguments = startup_prompt.take().unwrap_or_default();
        let rendered =
            expand_prompt_invocation(&mut app, &format!("{name} {arguments}"), false, None)?
                .ok_or_else(|| anyhow::anyhow!("prompt template name is missing"))?;
        if app.config.debug_prompt {
            shell.show_overlay_text(crate::prompts::debug_expansion(&rendered));
        }
        startup_prompt = Some(rendered.text);
    }
    // Consume an already-arrived Auto reply before layout. Never put a probe
    // deadline on readiness; absent replies keep the neutral fallback and the
    // ordinary bounded post-ready detection below.
    apply_detected_terminal_background_with_timeout(
        &mut shell,
        &mut input,
        &app.config,
        Duration::ZERO,
    )
    .await;
    // One atomic ready frame. History, identity, status, extension UI and the
    // startup prompt are all installed before `finish_startup` opens the
    // branded surface, so the terminal never sees an incremental
    // partial-then-corrected paint. Hydration cost stays attributable
    // off-screen through `OCTET_STARTUP_TRACE=1`.
    crate::app::bootstrap::startup_phase("history.hydrate");
    shell.hydrate(app.agent.session())?;
    if let Some(notice) = restart_notice {
        notice.show(&mut shell, app.agent.session());
    }
    if let Some(notice) = commands::resumed_cache_warming_notice(&app) {
        shell.notice(notice);
    }
    for notice in app.executable_extensions.startup_failure_notices() {
        shell.notice(notice);
    }
    app.executable_extensions
        .activate_session_lifecycle_driver();
    update_status(&mut shell, &app);
    request_extension_ui(&mut shell, &mut app);
    // The pane is ready for input. Reporting here (not earlier) means the
    // session identity is already resolved, and a headless/plain run never
    // reaches this point at all — the equivalent of Pi's TUI-only gate.
    shell.herdr_attach(
        herdr_session_id(&app),
        herdr_startup_source(&app.config.resume),
        herdr_launch_scope(&app),
    );
    let mut startup_input = prepare_startup_input(&app, &mut shell, startup_prompt);
    // A small status names the extensions that are still attaching. It is not
    // a phase label: the composer below it is already usable, and the status
    // clears as soon as the last handshake settles.
    if app.executable_extensions.startup_pending() {
        shell.set_run_label(&pending_extension_label(&app));
        shell.set_extension_loading_status(Some(pending_extension_label(&app)));
    }
    crate::app::bootstrap::startup_phase("frame.ready");
    shell.finish_startup();
    shell.render();
    // The existing input owner applies late Auto replies. Never await the
    // cosmetic probe's 120ms timeout before admitting the first submission.

    let mut pending_actions = VecDeque::new();
    let mut goal_deadline = recovered_goal_deadline(&app)?;
    let mut next_prompt_source = GoalTurnSource::User;
    // A validated re-exec: the loop breaks, the TUI is left, and the wrapper
    // above replaces the process image (or recovers from a failed exec).
    let mut pending_reexec: Option<crate::reexec::ReexecPlan> = None;
    // Live-reload supervisor (`crates/octet-coding-agent/src/reload.rs`).
    //
    // Sampling is metadata-only, gated by the poll interval, and every pass is
    // applied only at this idle boundary: a run owns the session inside the
    // `Idle::Submit` arm below, which never reaches the supervisor. The
    // `reload`, `reload_poll_ms`, `reload_debounce_ms`, and `reload_max_files`
    // keys come from the user-level config layer, and `ReloadWatcher::poll`
    // reads both the interval and the inspection budget from the supervisor, so
    // exactly one `ReloadSettings` value is in play. The supervisor announces
    // itself once, on its first observation.
    let mut reload = crate::reload::ReloadSupervisor::new(crate::cli::live_reload_settings());
    let reload_watcher =
        crate::reload::ReloadWatcher::new(crate::reload::ReloadWatchSet::from_config(&app.config));
    let mut reload_tick = tokio::time::interval(reload.settings().tick_interval());
    reload_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    // Owns the idle "extensions loading" status: cleared only when this loop
    // set it, never over a run or compaction label it did not write.
    let mut extension_status_shown = app.executable_extensions.startup_pending();
    let mut submission_ready_traced = false;
    'interactive: loop {
        if app.executable_extensions.startup_pending() {
            shell.set_run_label(&pending_extension_label(&app));
            shell.set_extension_loading_status(Some(pending_extension_label(&app)));
            extension_status_shown = true;
        }
        if shell.close_requested() {
            shutdown_for_exit(&mut app, &mut shell).await;
            break;
        }
        app = apply_deferred_thinking(app, &mut shell, &mut input, &mut reload).await?;
        refresh_resource_paths(&mut app, &mut shell, &mut input).await?;
        // Attach every extension handshake that settled while the loop was
        // idle. An attach can add tools, commands, skills, prompts, themes and
        // UI, so the projections below are re-derived once it lands. The round
        // waits on extension processes and their provider-registration barrier,
        // so terminal input is pumped for its whole duration: an extension
        // deadline is never the input deadline, and the composer stays live
        // while the fleet (and the theme it contributes) is still attaching.
        let mut starting = app;
        let (restored, progress) = pump_owned(&mut shell, &mut input, async move {
            let progress = starting.pump_extension_startup().await;
            (starting, progress)
        })
        .await?;
        app = restored;
        let startup_progress = progress?;
        if startup_progress.changed {
            refresh_resource_paths(&mut app, &mut shell, &mut input).await?;
            update_status(&mut shell, &app);
            request_extension_ui(&mut shell, &mut app);
            // Commands registered by the settled extension must reach an open
            // `/name` completion menu now, not on the user's next keystroke.
            shell.render();
        }
        for notice in startup_progress.notices {
            shell.notice(notice);
        }
        if app.executable_extensions.startup_pending() {
            shell.set_run_label(&pending_extension_label(&app));
            shell.set_extension_loading_status(Some(pending_extension_label(&app)));
            extension_status_shown = true;
        } else if extension_status_shown {
            // The fleet this loop was reporting on has settled: clear the
            // status. A label written by a run, compaction, or command is not
            // ours to clear.
            shell.set_run_label("idle");
            shell.set_extension_loading_status(None);
            crate::app::bootstrap::startup_phase("extensions.hooks-settled");
            shell.render();
            extension_status_shown = false;
        }
        if !submission_ready_traced && !app.executable_extensions.startup_pending() {
            crate::app::bootstrap::startup_phase("submission.ready");
            submission_ready_traced = true;
        }
        let thinking_input = if startup_input.is_none() {
            shell.take_thinking_submission(&thinking_selection_owner(&app), &app.reasoning)
        } else {
            None
        };
        let thinking_fence = thinking_input
            .as_ref()
            .map(|_| (thinking_selection_owner(&app), app.reasoning.clone()));
        // A command typed once while a wait owned the session runs here, at the
        // same idle boundary and through the same path as a freshly typed one.
        let wait_command = if startup_input.is_none() && thinking_input.is_none() {
            shell.take_wait_command(&thinking_selection_owner(&app))
        } else {
            None
        };
        let queued_input =
            if startup_input.is_none() && thinking_input.is_none() && wait_command.is_none() {
                shell.take_ready_follow_up(
                    crate::cli::queue_mode(crate::cli::QueueKind::FollowUp)
                        == octet_agent::QueueDeliveryMode::All,
                )
            } else {
                None
            };
        let queued_submission = queued_input.is_some();
        let idle = match (
            startup_input.take().or(thinking_input).or(queued_input),
            wait_command,
        ) {
            (Some(input), _) if !input.is_empty() => Idle::Submit(input),
            (_, Some(command)) => Idle::Command(command),
            _ => {
                wait_for_prompt(
                    &mut shell,
                    &mut input,
                    &mut extension_tick,
                    &mut app.executable_extensions,
                    goal_deadline,
                    &mut reload_tick,
                    &reload_watcher,
                    &mut reload,
                    Some(&mut app.agent),
                )
                .await?
            }
        };
        if !matches!(&idle, Idle::Quit) && !shell.close_requested() {
            refresh_resource_paths(&mut app, &mut shell, &mut input).await?;
        }
        match idle {
            Idle::Quit => {
                shutdown_for_exit(&mut app, &mut shell).await;
                break;
            }
            Idle::SessionLifecycle(request) => {
                let active_session_replaced =
                    execute_extension_session_lifecycle(&mut app, &mut shell, &mut input, request)
                        .await;
                if active_session_replaced {
                    // Replacement installs a fresh GoalDriver. Re-arm it from
                    // the current durable session instead of letting a stale
                    // deadline target the discarded driver.
                    goal_deadline = recovered_goal_deadline(&app)?;
                    next_prompt_source = GoalTurnSource::User;
                    // `session/switch` and `session/reload` are the only
                    // lifecycle operations that replace the active durable
                    // session; `create`/`fork` return dormant ids without
                    // switching. Herdr's stored reference follows the active
                    // session, exactly as the Pi integration refreshes it.
                    shell.herdr_session_changed(
                        herdr_session_id(&app),
                        Some("resume"),
                        herdr_launch_scope(&app),
                    );
                }
            }
            // The one place a live-reload pass is applied. Only idle-boundary
            // code reaches this arm, and `begin` refuses anything but `Idle`.
            Idle::ReloadDue => {
                let now = std::time::Instant::now();
                let Some(plan) = reload.begin(now, crate::reload::ReloadBoundary::Idle) else {
                    continue;
                };
                app = apply_live_reload_plan(
                    app,
                    &mut shell,
                    &mut input,
                    &mut reload,
                    plan,
                    reexec.as_mut(),
                    &mut pending_reexec,
                )
                .await?;
                if pending_reexec.is_some() {
                    break 'interactive;
                }
            }
            Idle::GoalContinuation => {
                goal_deadline = None;
                match app.goal_driver.fire_continuation() {
                    Ok(Some(continuation)) => {
                        next_prompt_source = GoalTurnSource::Continuation;
                        startup_input = Some(ComposedInput::from_text(continuation.prompt));
                    }
                    Ok(None) => {}
                    Err(error) => {
                        let _ = app.goal_driver.session_error();
                        shell.error(format!("goal continuation unavailable: {error}"));
                        shell.render();
                    }
                }
            }
            Idle::CycleThinking => {
                let level = next_thinking_level(
                    &app_thinking_levels(&app),
                    Some(&app.reasoning),
                    &app.model,
                )?;
                let reasoning =
                    requested_thinking_to_reasoning(level, &app.model, app.subagents_available())?;
                app = select_thinking(app, &mut shell, &mut input, reasoning, None, &mut reload)
                    .await?;
                schedule_responses_prewarm(&app);
                shell.render();
            }
            Idle::Command(command_input) => {
                if command_input.trim_start().starts_with("/skill:") {
                    startup_input = Some(ComposedInput::from_text(command_input));
                    continue;
                }
                // The supervisor's explicit user actions. Plain `/reload` keeps
                // its existing transactional path (`run_idle_command` below);
                // only these two documented flags hand control to the
                // live-reload supervisor, so a forced pass can never be
                // triggered by the watcher noticing a file change.
                if let Some(action) = crate::reload::ReloadUserAction::parse(&command_input) {
                    let now = std::time::Instant::now();
                    match action {
                        crate::reload::ReloadUserAction::DryRun => {
                            shell.notice(reload_watcher.watches().arming_notice(reload.settings()));
                            let report = reload.dry_run(now, crate::reload::ReloadBoundary::Idle);
                            for notice in reload_interruption_preview(&app) {
                                shell.notice(notice);
                            }
                            for notice in report.notices() {
                                shell.notice(notice);
                            }
                            shell.notice(report.summary());
                            shell.render();
                        }
                        crate::reload::ReloadUserAction::Force => {
                            // Current queued work is a risk, not an actual loss.
                            for notice in reload_interruption_preview(&app) {
                                shell.notice(notice);
                            }
                            let plan = reload.force();
                            app = apply_live_reload_plan(
                                app,
                                &mut shell,
                                &mut input,
                                &mut reload,
                                plan,
                                reexec.as_mut(),
                                &mut pending_reexec,
                            )
                            .await?;
                            if pending_reexec.is_some() {
                                break 'interactive;
                            }
                        }
                    }
                    continue;
                }
                let command = app.executable_extensions.parse_command(&command_input);
                match run_idle_command(
                    app,
                    &mut shell,
                    &mut input,
                    command.clone(),
                    &mut goal_deadline,
                    reexec.as_mut(),
                    &mut reload,
                )
                .await?
                {
                    IdleCommandOutcome::Continue(next) => {
                        app = *next;
                        schedule_idle_responses_prewarm(&app, &command);
                    }
                    IdleCommandOutcome::Submit { app: next, input } => {
                        app = *next;
                        schedule_responses_prewarm(&app);
                        startup_input = Some(input);
                    }
                    IdleCommandOutcome::Reexec { app: next, plan } => {
                        app = *next;
                        pending_reexec = Some(plan);
                        break 'interactive;
                    }
                    IdleCommandOutcome::Quit(next) => {
                        app = *next;
                        shutdown_for_exit(&mut app, &mut shell).await;
                        break;
                    }
                }
            }
            Idle::ExtensionWake => continue 'interactive,
            Idle::ExternalEditor => external_editor::edit(&mut shell, &app.config).await?,
            Idle::Submit(mut composed) => {
                shell.attach_next_turn(&mut composed);
                let prompt_source = next_prompt_source;
                next_prompt_source = GoalTurnSource::User;
                if prompt_source == GoalTurnSource::User {
                    goal_deadline = None;
                    app.goal_driver.user_spoke();
                }
                // Shell escapes have the same authority as the model `bash`
                // tool and executable extensions. Never let this local UX bypass
                // the product-wide process gate, the ordinary process approval,
                // or bounded process cleanup. Active-run follow-ups are model
                // input, never delayed local shell escapes that gain process
                // authority on dispatch.
                if !queued_submission {
                    if let Some(escape) = commands::BashEscape::parse(&composed.display_text) {
                        match run_idle_command(
                            app,
                            &mut shell,
                            &mut input,
                            Command::Bash(escape),
                            &mut goal_deadline,
                            None,
                            &mut reload,
                        )
                        .await?
                        {
                            IdleCommandOutcome::Continue(next) => {
                                app = *next;
                                continue;
                            }
                            IdleCommandOutcome::Quit(next) => {
                                app = *next;
                                shutdown_for_exit(&mut app, &mut shell).await;
                                break 'interactive;
                            }
                            IdleCommandOutcome::Submit { app: next, input } => {
                                app = *next;
                                startup_input = Some(input);
                                continue;
                            }
                            IdleCommandOutcome::Reexec { app: next, .. } => {
                                // A bash escape cannot plan a re-exec; keep the
                                // application and continue instead of dropping it.
                                app = *next;
                                continue;
                            }
                        }
                    }
                }
                if let Some(message) = cost_limit_message(&app) {
                    shell.restore_composed(composed);
                    shell.error(message);
                    shell.render();
                    continue;
                }
                let input_images = composed
                    .parts
                    .iter()
                    .filter_map(|part| match part {
                        octet_agent::InputPart::Media(media) => Some(media.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                // A prompt submitted before the host finished starting still
                // runs every before_prompt hook that owns it: wait for exactly
                // the pending extensions that registered one, never for an
                // unrelated extension.
                if app.executable_extensions.startup_pending() {
                    shell.set_run_label(&prompt_hook_wait_label(&app));
                    shell.render();
                    let waited = await_with_ctrl_c(
                        app.await_extension_prompt_hooks(),
                        &mut shell,
                        &mut input,
                    )
                    .await;
                    if app.executable_extensions.startup_pending() {
                        shell.set_run_label(&pending_extension_label(&app));
                        shell.set_extension_loading_status(Some(pending_extension_label(&app)));
                    } else {
                        shell.set_run_label("idle");
                    }
                    match waited {
                        Some(Ok(notices)) => {
                            for notice in notices {
                                shell.notice(notice);
                            }
                        }
                        Some(Err(error)) => {
                            shell.error(format!("extension startup failed: {error}"));
                        }
                        None => {
                            // Ctrl-C during the wait cancels the submission and
                            // keeps the draft, exactly like a cancelled run.
                            shell.restore_composed(composed);
                            shell.render();
                            continue;
                        }
                    }
                    // Prompt-hook admission may attach the first resource consumer
                    // before the ordinary idle pump has observed it.
                    refresh_resource_paths(&mut app, &mut shell, &mut input).await?;
                }
                let transformed = {
                    let mut frontend = ShellPromptFrontend::new(&mut shell, &mut input);
                    prompt_wait_result(
                        app.executable_extensions
                            .process_input_with_frontend(
                                composed.model_text.clone(),
                                (!input_images.is_empty()).then_some(input_images),
                                if queued_submission {
                                    "extension"
                                } else {
                                    "interactive"
                                },
                                None,
                                Some(&mut frontend),
                            )
                            .await,
                    )
                };
                let transformed = match transformed {
                    Some(Ok(Some(transformed))) => transformed,
                    Some(Ok(None)) => {
                        shell.render();
                        continue;
                    }
                    Some(Err(error)) => {
                        shell.restore_composed(composed);
                        shell.error(format!("extension input processing failed: {error}"));
                        shell.render();
                        continue;
                    }
                    None => {
                        shell.restore_composed(composed);
                        shell.render();
                        continue;
                    }
                };
                if transformed.transformed {
                    composed.set_text(transformed.text.clone());
                    composed.parts = vec![octet_agent::InputPart::Text(transformed.text)];
                    composed.parts.extend(
                        transformed
                            .images
                            .unwrap_or_default()
                            .into_iter()
                            .map(octet_agent::InputPart::Media),
                    );
                }
                let model_prompt = match expand_skill_command(
                    app.skills.as_ref(),
                    &composed.model_text,
                    &app.agent.registered_tool_names(),
                ) {
                    Ok(Some(expanded)) => expanded,
                    Ok(None) => composed.model_text.clone(),
                    Err(error) => {
                        shell.restore_composed(composed);
                        shell.error(format!("skill invocation failed: {error}"));
                        shell.render();
                        continue;
                    }
                };
                app = apply_deferred_thinking(app, &mut shell, &mut input, &mut reload).await?;
                app.executable_extensions.refresh_host_state(
                    app.agent.session(),
                    &app.model,
                    &app.reasoning,
                    &app.sessions,
                );
                // Pi's `before_agent_start` user event names the images attached
                // to the run, so the peer that negotiated the state payload must
                // see the same media this submission will carry.
                let attached_media = composed
                    .parts
                    .iter()
                    .filter_map(|part| match part {
                        octet_agent::InputPart::Media(media) => Some(media.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                let composition = tokio::select! {
                    biased;
                    _ = crate::tui::terminal::wait_for_shutdown_signal() => {
                        shell.restore_composed(composed);
                        shutdown_for_exit(&mut app, &mut shell).await;
                        break 'interactive;
                    }
                    result = async {
                        let mut frontend = ShellPromptFrontend::new(&mut shell, &mut input);
                        prompt_wait_result(
                            app.executable_extensions
                                .compose_prompt_images_with_frontend(
                                    &app.system,
                                    model_prompt,
                                    attached_media,
                                    Some(&mut frontend),
                                )
                                .await,
                        )
                    } => result,
                };
                let Some(composition) = composition else {
                    shell.restore_composed(composed);
                    shell.notice("extension prompt composition cancelled");
                    shell.render();
                    continue;
                };
                let composition = match composition {
                    Ok(composition) => composition,
                    Err(error) => {
                        shell.restore_composed(composed);
                        shell.error(format!("extension prompt composition failed: {error}"));
                        shell.render();
                        continue;
                    }
                };
                // Prompt composition is another App-borrowing input wait. Drain
                // its latest selection before admitting the request, not after a
                // subsequent active-run selection has already been made.
                app = apply_deferred_thinking(app, &mut shell, &mut input, &mut reload).await?;
                let pending_context_count = composition.pending_context_count;
                for notification in composition.notifications {
                    shell.notice(notification);
                }
                let answer_only = composed.answer_only;
                let retry_composed = composed.clone();
                if !composed.parts.is_empty() {
                    composed.replace_model_text(composition.prompt);
                }
                composed.custom_messages.extend(composition.custom_messages);
                // Keep extension context in the replayable model message, but
                // persist the exact user-facing draft separately for title and
                // transcript reconstruction.
                let prompt_display_text = composed.transcript_text.clone();
                // Capacity checks and autonomous compaction live inside the
                // cancellable Agent run. Frontends must not start an
                // unabortable provider request before RunControl exists.
                shell.set_context_estimate(
                    estimate_next_request_tokens(&app, &composed.parts),
                    context_window(&app.model),
                );
                // Do this directly at the request boundary. A provider update
                // can remove the old host-stream transport; never let an Agent
                // retaining its inert endpoint fall through to localhost.
                let (submission, provider_diagnostics) =
                    match app.prepare_submission(composed.into_user_input()) {
                        Ok(prepared) => prepared,
                        Err(error) => {
                            app.agent.set_system_prompt(app.system.clone());
                            shell.restore_composed(retry_composed);
                            shell.error(format!("prompt was not saved: {error}"));
                            shell.render();
                            continue;
                        }
                    };
                for diagnostic in provider_diagnostics {
                    shell.notice(diagnostic);
                }

                // Prompt hooks may yield input and apply another thinking
                // choice. Recheck the captured Enter at the actual admission
                // boundary, not merely when removing it from its pending slot.
                if thinking_fence.as_ref().is_some_and(|(owner, reasoning)| {
                    owner != &thinking_selection_owner(&app) || reasoning != &app.reasoning
                }) {
                    app.agent.set_system_prompt(app.system.clone());
                    shell.restore_composed(retry_composed);
                    shell.error(
                        "thinking selection or session changed · prompt not sent; draft restored"
                            .into(),
                    );
                    shell.render();
                    continue;
                }

                // Capture the pane's session identity before the run borrows
                // the agent mutably: Herdr must learn the session reference at
                // the same moment the prompt is accepted.
                app.agent.set_system_prompt(composition.system);
                app.agent.set_owner_tool_images_enabled(true);
                app.agent.set_prompt_display_text(Some(prompt_display_text));
                let pane_session_id = herdr_session_id(&app);
                // Snapshot the read-only application facts the run cannot lend
                // out (it owns `&mut Agent`), so inspection commands still work.
                let prior_cache_misses = commands::cache_miss_count(&app);
                let mut inspection = ActiveRunInspection::capture(&app);
                let mut run = {
                    let mode = if answer_only {
                        octet_agent::PreparedPromptMode::WithoutTools
                    } else {
                        octet_agent::PreparedPromptMode::Normal
                    };
                    let run_result = submission.start(&mut app.agent, mode).await;
                    match run_result {
                        Ok(run) => run,
                        Err(error) => {
                            // No context commit occurred. The restored draft's next
                            // attempt recomposes from `app.system` and overwrites
                            // this transient composed Agent system before append.
                            shell.restore_composed(retry_composed);
                            let error = octet_agent::public_error_diagnostic(
                                &error,
                                crate::app::provider_label(&app.catalog, &app.model),
                                crate::app::model_reference(&app.catalog, &app.model),
                            );
                            shell.error(format!("prompt was not saved: {error}"));
                            shell.render();
                            continue;
                        }
                    }
                };
                let extension_turn = app.executable_extensions.begin_turn().await;
                app.executable_extensions
                    .commit_prompt_context(pending_context_count);
                prepare_prompt(&mut shell);
                shell.on_composed_prompt_submitted(&retry_composed);
                let run_id = shell.begin_run(crate::app::provider_label(&app.catalog, &app.model));
                // Working from the moment the prompt is accepted, before any
                // provider event: Pi reports `working` on `agent_start`.
                shell.herdr_run_started(pane_session_id);
                shell.mark_prompt_persisted();
                shell.set_awaiting_provider(run_id);
                shell.render();
                let control = run.control();
                // Pi's saved delivery modes; a fresh run has room for both sends.
                control
                    .set_steering_mode(crate::cli::queue_mode(crate::cli::QueueKind::Steering))
                    .await?;
                control
                    .set_follow_up_mode(crate::cli::queue_mode(crate::cli::QueueKind::FollowUp))
                    .await?;
                inspection.cache_warming_control = Some(control.clone());
                let mut quit_requested = false;
                let mut made_tool_call = false;
                let ended = drive_active_run(
                    &mut run,
                    &control,
                    &mut shell,
                    &mut input,
                    &mut pending_actions,
                    &mut quit_requested,
                    app.config.max_cost_microdollars,
                    app.config.cost_warning_microdollars,
                    &mut app.executable_extensions,
                    &mut made_tool_call,
                    &inspection,
                    &mut goal_deadline,
                )
                .await?;
                drop(run);
                if let Some(notice) = commands::cache_miss_notice(&app, prior_cache_misses) {
                    shell.notice(notice);
                }
                if app.model.responses_features().reasoning_effort_updates {
                    app.reasoning = app.agent.reasoning().clone();
                    update_status(&mut shell, &app);
                    app.executable_extensions.notify_reasoning_selected_all();
                }
                app.executable_extensions
                    .settle_turn(extension_turn, &ended)
                    .await;
                app.agent.set_system_prompt(app.system.clone());
                if crate::tui::terminal::received_shutdown_signal().is_some() {
                    shutdown_for_exit(&mut app, &mut shell).await;
                    break 'interactive;
                }
                let goal_decision = if ended.allows_after_response() {
                    let response = crate::extensions::latest_assistant_text(app.agent.session());
                    let notifications = tokio::select! {
                        biased;
                        _ = crate::tui::terminal::wait_for_shutdown_signal() => {
                            shutdown_for_exit(&mut app, &mut shell).await;
                            break 'interactive;
                        }
                        result = after_response_with_frontend(
                            &mut app.executable_extensions,
                            &mut shell,
                            &mut input,
                            &response,
                        ) => result,
                    };
                    if let Some(notifications) = notifications {
                        for notification in notifications {
                            shell.notice(notification);
                        }
                    } else {
                        shell.notice("extension after_response hooks cancelled");
                    }
                    settle_goal(
                        &app,
                        &mut shell,
                        prompt_source,
                        &response,
                        made_tool_call,
                        true,
                    )
                } else {
                    settle_goal(&app, &mut shell, prompt_source, "", made_tool_call, false)
                };
                goal_deadline = match goal_decision {
                    Some(GoalDecision::Wait { delay, .. }) => Some(Instant::now() + delay),
                    Some(GoalDecision::Complete) => {
                        shell.notice("goal completed");
                        None
                    }
                    Some(GoalDecision::Blocked) => {
                        shell.notice("goal blocked");
                        None
                    }
                    Some(GoalDecision::BudgetLimited) => {
                        shell.notice("goal continuation budget exhausted");
                        None
                    }
                    Some(GoalDecision::Suppressed) => None,
                    Some(GoalDecision::Paused) | Some(GoalDecision::Inactive) | None => None,
                };
                // The run's tools may have created files; refresh mention
                // completion lazily on the next `@`.
                shell.invalidate_file_index();
                update_status(&mut shell, &app);
                request_extension_ui(&mut shell, &mut app);
                // `drive_active_run` settles the semantic outcome, while these
                // idle-boundary refreshes settle the final composer/footer.
                // Always publish that complete frame even when no queued idle
                // action follows to trigger another render.
                shell.render();
                if shell.close_requested() {
                    shutdown_for_exit(&mut app, &mut shell).await;
                    break 'interactive;
                }
                if quit_requested {
                    shutdown_for_exit(&mut app, &mut shell).await;
                    break;
                }
                app = apply_pending_actions(
                    app,
                    &mut shell,
                    &mut input,
                    &mut pending_actions,
                    &mut goal_deadline,
                    reexec.as_mut(),
                    &mut pending_reexec,
                    &mut reload,
                )
                .await?;
                if pending_reexec.is_some() {
                    break 'interactive;
                }
            }
        }
    }
    let resume_command = resume_command_for_session(app.agent.session(), &app.config);
    shell.leave();
    print_resume_command(resume_command.as_deref());
    match pending_reexec {
        Some(plan) => Ok(InteractiveExit::Reexec(Box::new(plan))),
        None => Ok(InteractiveExit::Finished),
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
#[path = "interactive/tests/active_tool_input_tests.rs"]
mod active_tool_input_tests;
