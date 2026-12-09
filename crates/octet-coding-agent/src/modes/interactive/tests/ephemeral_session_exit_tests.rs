//! A `--no-session` transcript is deleted when octet exits, so nothing may offer
//! to resume it: not the exit line, not a Herdr pane restore.

use super::*;

#[test]
fn an_ephemeral_session_offers_no_resume_command_or_restore_id() {
    let _exclusive_ephemeral = crate::session_store::EPHEMERAL_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (_directory, app) = crate::compaction::tests::app_for_estimate();
    assert!(
        resume_command_for_session(app.agent.session(), &app.config).is_some(),
        "a durable session offers its resume command"
    );
    assert!(herdr_session_id(&app).is_some());

    let accounting = tempfile::tempdir().unwrap();
    crate::session_store::begin_ephemeral_run(
        app.config.session_dir.clone(),
        accounting.path().to_path_buf(),
        app.config.workspace.clone(),
    );
    let command = resume_command_for_session(app.agent.session(), &app.config);
    let restore = herdr_session_id(&app);
    // Release the process-wide run before asserting, so a failure cannot leak it.
    let _ = crate::session_store::finish_ephemeral_run();
    assert_eq!(command, None, "the exit line offered a deleted session");
    assert_eq!(
        restore, None,
        "Herdr was given a deleted session to restore"
    );
}

#[test]
fn a_forced_restart_of_an_ephemeral_session_is_refused_with_a_reason() {
    let _exclusive_ephemeral = crate::session_store::EPHEMERAL_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (_directory, app) = crate::compaction::tests::app_for_estimate();
    assert!(restart_session_id(&app).is_ok());

    let accounting = tempfile::tempdir().unwrap();
    crate::session_store::begin_ephemeral_run(
        app.config.session_dir.clone(),
        accounting.path().to_path_buf(),
        app.config.workspace.clone(),
    );
    let restart = restart_session_id(&app);
    let _ = crate::session_store::finish_ephemeral_run();
    let reason = restart.expect_err("a restart would resume a deleted transcript");
    assert!(reason.contains("--no-session"), "{reason}");
}
