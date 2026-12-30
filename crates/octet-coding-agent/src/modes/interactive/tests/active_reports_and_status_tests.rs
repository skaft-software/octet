//! Read-only reports and status transitions while a run is active: changelog, session
//! inspection, foreground title, and the model/thinking status notices.
//! Separate because these all assert that an active run is never suspended or
//! interrupted by a host-owned surface.

use super::*;

use super::support::*;

#[tokio::test]
async fn active_changelog_is_read_only_and_does_not_queue_or_interrupt() {
    let mut shell = InteractiveShell::test_shell();
    shell.begin_run("test");
    let before = shell.debug_snapshot();
    let (queue, quit_requested) =
        run_active_command(&mut shell, Command::Changelog, test_run_inspection()).await;
    assert!(shell.has_overlay());
    assert!(queue.is_empty());
    assert!(!quit_requested);
    assert_eq!(
        shell.debug_snapshot(),
        before,
        "release notes are not conversation"
    );
    assert_eq!(
        shell.overlay_input(&Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Esc,
            crossterm::event::KeyModifiers::NONE,
        ))),
        OverlayInputResult::Closed
    );
    assert_eq!(
        shell.debug_snapshot(),
        before,
        "escape closes the report, not the run"
    );
}

#[tokio::test]
async fn active_pi_status_is_read_only_and_does_not_wait_for_idle() {
    let mut shell = InteractiveShell::test_shell();
    shell.begin_run("test");
    shell.prefill_editor("keep this draft".into());

    let (queue, quit_requested) = run_active_command(
        &mut shell,
        Command::Pi(commands::PiSubcommand::Status),
        test_run_inspection(),
    )
    .await;

    assert!(
        queue.is_empty(),
        "/pi status must render during an active run"
    );
    assert!(!quit_requested);
    assert_eq!(shell.pending(), "keep this draft");
    assert!(shell.has_overlay());
    assert!(shell
        .dump_rendered_frame()
        .await
        .unwrap()
        .join("\n")
        .contains("Pi compatibility: unknown in the active extension snapshot"));
}

#[tokio::test]
async fn active_inspection_reports_render_without_waiting_for_the_idle_boundary() {
    let session_dir = tempfile::tempdir().expect("inspection fixture");
    let inspection = test_run_inspection_with_session(session_dir.path());
    for command in [
        Command::Help(None),
        Command::Context,
        Command::Cost,
        Command::Cache,
    ] {
        let mut shell = InteractiveShell::test_shell();
        shell.begin_run("test");
        let (queue, quit_requested) =
            run_active_command(&mut shell, command.clone(), &inspection).await;

        assert!(shell.has_overlay(), "{command:?} did not render a report");
        assert!(queue.is_empty(), "{command:?} must not wait for idle");
        assert!(!quit_requested);
        assert_eq!(shell.debug_error(), None, "{command:?} reported an error");
    }
}

#[tokio::test]
async fn active_session_commands_report_through_the_read_only_session() {
    let session_dir = tempfile::tempdir().expect("inspection fixture");
    let inspection = test_run_inspection_with_session(session_dir.path());
    let mut shell = InteractiveShell::test_shell();
    shell.begin_run("test");

    // `/name` without an argument reports the name stored beside the live
    // session file; `/export` writes a portable copy of the same records.
    let (queue, quit_requested) =
        run_active_command(&mut shell, Command::Name(None), &inspection).await;
    assert!(queue.is_empty());
    assert!(!quit_requested);
    assert!(
        shell.debug_snapshot().contains("session name:"),
        "transcript: {}",
        shell.debug_snapshot()
    );

    let output = session_dir.path().join("exported.json");
    let (queue, quit_requested) = run_active_command(
        &mut shell,
        Command::Export(Some(output.display().to_string())),
        &inspection,
    )
    .await;
    assert!(queue.is_empty());
    assert!(!quit_requested);
    assert!(shell.has_overlay(), "export did not render a report");
    assert!(output.exists(), "export did not write {}", output.display());
    assert_eq!(shell.debug_error(), None);
}

#[tokio::test]
async fn active_context_renders_the_rich_usage_grid_like_idle() {
    let session_dir = tempfile::tempdir().expect("inspection fixture");
    let inspection = test_run_inspection_with_session(session_dir.path());
    let mut shell = InteractiveShell::test_shell();
    shell.set_size(80, 24);
    shell.begin_run("test");

    let mut snapshot = octet_agent::ContextSnapshot::default();
    snapshot.context.context_limit = 128_000;
    snapshot.context.total_tokens = 3_800;
    snapshot.context.system_tokens = 1_100;
    snapshot.context.instruction_tokens = 2_700;
    let mut queue = VecDeque::new();
    let mut quit_requested = false;
    let mut goal_deadline = None;
    let mut extensions = crate::extensions::ExecutableExtensions::default();
    let mut input = futures_util::stream::pending::<std::io::Result<Event>>();
    handle_active_command(
        &mut shell,
        Command::Context,
        &inspection,
        &mut extensions,
        &snapshot,
        &mut goal_deadline,
        |_, _| Ok(None),
        &mut input,
        &mut queue,
        &mut quit_requested,
        &mut extension_menu::State::default(),
    )
    .await
    .expect("active context");
    assert!(shell.has_overlay());
    assert!(queue.is_empty());
    assert!(!quit_requested);
    shell.render();
    let frame = shell.dump_rendered_frame().await.unwrap().join("\n");
    assert!(
        frame.contains("Estimated usage by category"),
        "mid-run context lost the usage grid: {frame}"
    );
    assert!(
        frame.contains("Runtime framing and tools"),
        "mid-run context lost its categories: {frame}"
    );
    assert!(
        frame.contains("System instructions"),
        "mid-run context lost its categories: {frame}"
    );
    assert!(
        !frame.contains("Estimated next request"),
        "flat fallback leaked into the mid-run report: {frame}"
    );
    assert!(
        !frame.contains("Context window:"),
        "flat fallback leaked into the mid-run report: {frame}"
    );
    let model_display =
        crate::presentation::ModelDisplayMetadata::resolve(&inspection.model.spec).name;
    assert!(
        frame.contains(&model_display),
        "mid-run context lost the model display: {frame}"
    );
}

#[tokio::test]
async fn active_name_updates_the_foreground_title_without_waiting_for_run_settlement() {
    let session_dir = tempfile::tempdir().unwrap();
    let inspection = test_run_inspection_with_session(session_dir.path());
    let mut shell = InteractiveShell::test_shell();
    shell.begin_run("test");
    let (queue, quit_requested) = run_active_command(
        &mut shell,
        Command::Name(Some("Release audit".into())),
        &inspection,
    )
    .await;
    assert!(queue.is_empty());
    assert!(!quit_requested);
    assert_eq!(shell.debug_session_name().as_deref(), Some("Release audit"));

    // Read-only `/name` does not rename, and a refused rename cannot
    // replace the title already shown for the current session.
    run_active_command(&mut shell, Command::Name(None), &inspection).await;
    assert_eq!(shell.debug_session_name().as_deref(), Some("Release audit"));
    run_active_command(&mut shell, Command::Name(Some("\x07".into())), &inspection).await;
    assert_eq!(shell.debug_session_name().as_deref(), Some("Release audit"));
    assert_eq!(
        inspection
            .sessions
            .load_metadata("session")
            .unwrap()
            .name
            .as_deref(),
        Some("Release audit")
    );
}

#[tokio::test]
async fn idle_export_of_an_empty_session_reports_instead_of_ending_the_session() {
    let (_workspace, app) = crate::compaction::tests::app_for_estimate();
    let mut shell = InteractiveShell::test_shell();
    let mut input = EventStream::from_stream(futures_util::stream::pending());
    let app = transition(app, &mut shell, &mut input, Reconfig::NewSession)
        .await
        .unwrap();
    let output = tempfile::tempdir().unwrap();
    let destination = output.path().join("empty.json");
    let mut goal_deadline = None;
    let mut idle_input = EventStream::new();
    let mut reload =
        crate::reload::ReloadSupervisor::new(crate::reload::ReloadSettings::disabled());
    let outcome = run_idle_command(
        app,
        &mut shell,
        &mut idle_input,
        Command::Export(Some(destination.display().to_string())),
        &mut goal_deadline,
        None,
        &mut reload,
    )
    .await
    .expect("a refused export must not end the interactive session");
    assert!(matches!(outcome, IdleCommandOutcome::Continue(_)));
    assert!(
        shell
            .debug_error()
            .is_some_and(|error| error.contains("no resumable conversation")),
        "error: {:?}",
        shell.debug_error()
    );
    assert!(!destination.exists());
}

#[tokio::test]
async fn a_refused_idle_command_reports_instead_of_ending_the_session() {
    let (_workspace, app) = crate::compaction::tests::app_for_estimate();
    let mut shell = InteractiveShell::test_shell();
    let mut app = Box::new(app);
    for (command, expected) in [
        (Command::Resume(Some("missing".into())), "was not found"),
        (Command::Thinking(Some("nope".into())), "invalid thinking"),
        (Command::Thinking(Some("high".into())), "is not supported"),
        (Command::Name(Some("n".repeat(200))), "at most 120"),
    ] {
        let mut goal_deadline = None;
        let mut idle_input = EventStream::new();
        let mut reload =
            crate::reload::ReloadSupervisor::new(crate::reload::ReloadSettings::disabled());
        let label = format!("{command:?}");
        shell.clear_error();
        let outcome = run_idle_command(
            *app,
            &mut shell,
            &mut idle_input,
            command,
            &mut goal_deadline,
            None,
            &mut reload,
        )
        .await;
        app = match outcome {
            Ok(IdleCommandOutcome::Continue(app)) => app,
            Ok(_) => panic!("{label} did not return to the composer"),
            Err(error) => panic!("{label} would end octet: {error}"),
        };
        assert!(
            shell
                .debug_error()
                .is_some_and(|error| error.contains(expected)),
            "{label}: {:?}",
            shell.debug_error()
        );
    }
}

#[test]
fn a_queued_resume_of_a_missing_session_reports_and_keeps_the_session() {
    async fn resume_missing() {
        let (_workspace, app) = crate::compaction::tests::app_for_estimate();
        let path = app.agent.session().path().to_owned();
        let mut shell = InteractiveShell::test_shell();
        let mut queue = VecDeque::from([PendingIdleAction::ResumeSession(Some("missing".into()))]);
        let mut reload =
            crate::reload::ReloadSupervisor::new(crate::reload::ReloadSettings::disabled());
        let app = Box::pin(apply_pending_actions(
            app,
            &mut shell,
            &mut EventStream::new(),
            &mut queue,
            &mut None,
            None,
            &mut None,
            &mut reload,
        ))
        .await;
        let app = match app {
            Ok(app) => app,
            Err(error) => panic!("octet would exit: {error}"),
        };
        assert_eq!(app.agent.session().path(), path);
        let error = shell.debug_error().unwrap_or_default();
        assert!(error.contains("was not found"), "{error}");
    }
    // Unoptimized, this consumer needs more than a test thread's 2 MiB.
    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(resume_missing());
        })
        .unwrap()
        .join()
        .unwrap();
}

#[tokio::test]
async fn foreground_title_tracks_idle_name_new_resume_fork_and_clear() {
    let (_workspace, app) = crate::compaction::tests::app_for_estimate();
    let mut shell = InteractiveShell::test_shell();
    let mut input = EventStream::from_stream(futures_util::stream::pending());
    let mut app = transition(app, &mut shell, &mut input, Reconfig::NewSession)
        .await
        .unwrap();
    assert_eq!(shell.debug_session_name(), None);
    let named_path = app.agent.session().path().to_owned();
    let named_id = named_path.file_stem().unwrap().to_str().unwrap().to_owned();
    let mut goal_deadline = None;
    let mut idle_input = EventStream::new();
    let mut reload =
        crate::reload::ReloadSupervisor::new(crate::reload::ReloadSettings::disabled());
    let outcome = run_idle_command(
        app,
        &mut shell,
        &mut idle_input,
        Command::Name(Some("Release audit".into())),
        &mut goal_deadline,
        None,
        &mut reload,
    )
    .await
    .unwrap();
    let IdleCommandOutcome::Continue(next) = outcome else {
        panic!("name command must keep the current app");
    };
    app = *next;
    assert_eq!(shell.debug_session_name().as_deref(), Some("Release audit"));

    app = transition(app, &mut shell, &mut input, Reconfig::NewSession)
        .await
        .unwrap();
    assert_eq!(
        shell.debug_session_name(),
        None,
        "a new session must clear the old name"
    );
    app = transition(
        app,
        &mut shell,
        &mut input,
        Reconfig::Resume(named_path.clone()),
    )
    .await
    .unwrap();
    assert_eq!(shell.debug_session_name().as_deref(), Some("Release audit"));

    let head = app.agent.session().head();
    let fork_path = app.sessions.new_path("fork-title");
    fork_active_session(&app.sessions, &named_path, fork_path.clone(), head.as_ref()).unwrap();
    app = transition(app, &mut shell, &mut input, Reconfig::Resume(fork_path))
        .await
        .unwrap();
    assert_eq!(
        shell.debug_session_name(),
        None,
        "forks do not inherit the name"
    );

    app.sessions.rename(&named_id, "").unwrap();
    let _ = transition(app, &mut shell, &mut input, Reconfig::Resume(named_path))
        .await
        .unwrap();
    assert_eq!(
        shell.debug_session_name(),
        None,
        "a cleared name restores the default"
    );
}

#[tokio::test]
async fn model_and_thinking_transitions_update_status_without_success_notices() {
    let (_workspace, mut app) = crate::compaction::tests::app_for_estimate();
    let mut shell = InteractiveShell::test_shell();
    update_status(&mut shell, &app);
    let mut input = futures_util::stream::pending();
    let model = ModelId("claude-sonnet-4-5".into());
    assert_ne!(shell.selected_identity().0, model.0);
    app = transition(app, &mut shell, &mut input, Reconfig::Model(model.clone()))
        .await
        .unwrap();
    assert_eq!(shell.selected_identity().0, model.0);
    assert!(shell.status_detail().contains(&model.0));
    assert!(shell.debug_snapshot().is_empty());

    for level in [ThinkingLevel::High, ThinkingLevel::Low, ThinkingLevel::High] {
        let reasoning =
            requested_thinking_to_reasoning(level, &app.model, app.subagents_available()).unwrap();
        let label = reasoning_label(&reasoning);
        let previous = shell.selected_identity();
        app = transition(app, &mut shell, &mut input, Reconfig::Thinking(reasoning))
            .await
            .unwrap();
        assert_ne!(shell.selected_identity(), previous);
        assert_eq!(shell.selected_identity(), (model.0.clone(), label.clone()));
        assert!(shell.status_detail().contains(&label));
        assert!(
            shell.debug_snapshot().is_empty(),
            "success notices must not accumulate"
        );
        assert_eq!(shell.debug_error(), None);
        assert!(
            app.agent.session().entries().iter().any(|entry| matches!(
                &entry.value,
                EntryValue::Config { reasoning: Some(value), .. } if value == &label
            )),
            "configuration provenance must remain durable"
        );
    }
}

#[tokio::test]
async fn failed_model_transition_returns_diagnostic_without_changing_status() {
    let (_workspace, app) = crate::compaction::tests::app_for_estimate();
    let mut shell = InteractiveShell::test_shell();
    update_status(&mut shell, &app);
    let identity = shell.selected_identity();
    let mut input = futures_util::stream::pending();
    let app = transition(
        app,
        &mut shell,
        &mut input,
        Reconfig::Model(ModelId("missing-release-test-model".into())),
    )
    .await
    .expect("an unresolved model must preserve the usable app");
    let error = shell
        .debug_error()
        .expect("a diagnostic must remain visible");
    assert!(
        error.to_string().contains("missing-release-test-model"),
        "{error}"
    );
    assert_eq!(shell.selected_identity(), identity);
    assert_eq!(
        app.config.model.as_ref().map(|id| id.0.as_str()),
        Some(identity.0.as_str())
    );
    assert!(shell.debug_snapshot().is_empty());
}

#[tokio::test]
async fn queued_setting_changes_retain_acknowledgements_and_invalid_values_retain_errors() {
    for command in [
        Command::Model(Some("gpt-4o-mini".into())),
        Command::Thinking(Some("high".into())),
    ] {
        let mut shell = InteractiveShell::test_shell();
        let (queue, _) = run_active_command(&mut shell, command, test_run_inspection()).await;
        assert_eq!(queue.len(), 1);
        assert!(shell
            .debug_snapshot()
            .contains("command queued for the next idle boundary"));
        assert_eq!(shell.debug_error(), None);
    }
    let mut shell = InteractiveShell::test_shell();
    let (queue, _) = run_active_command(
        &mut shell,
        Command::Thinking(Some("invalid-effort".into())),
        test_run_inspection(),
    )
    .await;
    assert!(queue.is_empty());
    assert!(shell.debug_error().is_some());
    assert!(shell.debug_snapshot().is_empty());
}

#[test]
fn starting_a_new_prompt_clears_the_previous_error() {
    let mut shell = InteractiveShell::test_shell();
    shell.error("old failure".to_string());
    assert_eq!(shell.debug_error().as_deref(), Some("old failure"));

    prepare_prompt(&mut shell);

    assert_eq!(shell.debug_error(), None);
}

#[tokio::test]
async fn an_extension_that_holds_the_prompt_is_named_until_it_finishes() {
    use crate::extensions::PromptFrontend as _;

    let mut shell = InteractiveShell::test_shell();
    shell.set_extension_loading_status(Some("search loading…".into()));
    let mut input = futures_util::stream::pending::<std::io::Result<Event>>();

    let mut frontend = ShellPromptFrontend::new(&mut shell, &mut input);
    frontend.waiting_for(Some("plan-mode"));
    let frame = frontend
        .shell
        .dump_rendered_frame()
        .await
        .unwrap()
        .join("\n");
    assert!(
        frame.contains("waiting for plan-mode · Esc cancels"),
        "{frame}"
    );

    frontend.waiting_for(None);
    let frame = shell.dump_rendered_frame().await.unwrap().join("\n");
    assert!(!frame.contains("plan-mode"), "{frame}");
    assert!(frame.contains("search loading"), "{frame}");
}
