#![allow(missing_docs)]

use std::io::{IsTerminal, Write};

use crate::app::App;
use crate::modes::rpc::JsonEventStream;
use octet_agent::{AgentEvent, InputPart, OutputChannel, UserInput};
use octet_ai::Media;

use crate::app::bootstrap::{
    build_app_with_resource_consumer as build_app, resolve_launch_print, Bootstrap,
};
use crate::modes::{timestamp, HostRunOutcome};
use crate::resources::{compose_instructions, expand_skill_command};

/// Convert an explicit terminal run result to process success or an actionable
/// nonzero error. A started run must always yield `RunFinished`.
pub fn classify_finish(outcome: HostRunOutcome) -> anyhow::Result<()> {
    match outcome {
        HostRunOutcome::Completed | HostRunOutcome::Shutdown => Ok(()),
        HostRunOutcome::MaxTurns => {
            anyhow::bail!("run hit max turns before completing")
        }
        HostRunOutcome::Aborted => anyhow::bail!("run aborted before completing"),
        HostRunOutcome::Failed(error) => {
            let error = sexy_tui_rs::sanitize_line(&error, true);
            anyhow::bail!("run failed: {error}")
        }
        HostRunOutcome::StreamLost => {
            anyhow::bail!("run stream ended without RunFinished (invariant violation)")
        }
    }
}

fn write_final_answer(answer: &str) -> anyhow::Result<()> {
    if answer.is_empty() {
        return Ok(());
    }
    let terminal = std::io::stdout().is_terminal();
    let mut output = std::io::stdout().lock();
    write!(output, "{}", terminal_safe_output(answer, terminal))?;
    if !answer.ends_with('\n') {
        writeln!(output)?;
    }
    output.flush()?;
    Ok(())
}

fn terminal_safe_output(text: &str, terminal: bool) -> std::borrow::Cow<'_, str> {
    if terminal {
        sexy_tui_rs::sanitize_text(text, sexy_tui_rs::SanitizeOptions::default())
    } else {
        std::borrow::Cow::Borrowed(text)
    }
}

/// Persist durable accounting for an ephemeral (`--no-session`) run and report
/// any unknown usage. A no-op for ordinary sessions.
pub(crate) fn finish_ephemeral_accounting() -> anyhow::Result<()> {
    if let Some(record) = crate::session_store::finish_ephemeral_run()? {
        if record.has_uncertain_usage {
            crate::output::stderr!(
                "warning: this ephemeral run had unknown provider usage; the durable accounting record is marked uncertain and any cost total is a known subtotal"
            );
        }
    }
    Ok(())
}

pub(crate) async fn run_invocation(
    boot: Bootstrap,
    prompt: String,
    remaining: Vec<String>,
    media: Vec<Media>,
    json: bool,
) -> anyhow::Result<()> {
    // Explicit template arguments are data, not local commands.
    if boot.config.prompt_template.is_none() {
        crate::commands::reject_tui_changelog(&prompt)?;
    }
    let launch = resolve_launch_print(&boot, &timestamp())?;
    let system = compose_instructions(&boot.config)?;
    let mut app = build_app(boot, launch, system)?;
    // Stdout carries only the answer or the JSON event stream.
    for notice in app.executable_extensions.startup_failure_notices() {
        crate::output::stderr!("warning: {notice}");
    }
    if json {
        JsonEventStream::header(&app)?;
    }
    // Pi prints the last assistant message once, after every prompt has run
    // (pi-coding-agent 1.5.2 dist/modes/print-mode.js:114-137).
    let result = async {
        let mut answer = run_prompt(&mut app, prompt, media, json).await?;
        for prompt in remaining {
            let next = run_prompt(&mut app, prompt, Vec::new(), json).await?;
            if !next.is_empty() {
                answer = next;
            }
        }
        write_final_answer(&answer)
    }
    .await;
    app.executable_extensions.shutdown().await;
    // An ephemeral run discards its transcript but must still persist accounting,
    // even when the run itself failed.
    let accounting = finish_ephemeral_accounting();
    match result {
        Ok(()) => accounting,
        Err(error) => {
            if let Err(accounting_error) = accounting {
                crate::output::stderr_line(format!(
                    "warning: ephemeral accounting failed: {accounting_error:#}"
                ));
            }
            Err(error)
        }
    }
}

async fn run_prompt(
    app: &mut App,
    prompt: String,
    media: Vec<Media>,
    json: bool,
) -> anyhow::Result<String> {
    app.refresh_resource_paths_headless().await?;
    if app.config.prompt_template.is_none() {
        crate::commands::reject_tui_changelog(&prompt)?;
        if crate::commands::handle_cache_warming_input(app, &prompt)? {
            return Ok(String::new());
        }
    }
    app.executable_extensions.refresh_host_state(
        app.agent.session(),
        &app.model,
        &app.reasoning,
        &app.sessions,
    );
    app.executable_extensions
        .refresh_native_credential_catalog(&app.catalog);
    // Pi's print path reports interactive input too. Raw handlers run before
    // template/skill expansion, composition, persistence and provider admission.
    let Some(input) = app
        .executable_extensions
        .process_input(
            prompt,
            (!media.is_empty()).then_some(media),
            "interactive",
            None,
        )
        .await?
    else {
        return Ok(String::new());
    };
    let prompt = input.text;
    let media = input.images.unwrap_or_default();
    let prompt = match crate::prompts::render_configured(app, &prompt)? {
        Some(rendered) => {
            if app.config.debug_prompt {
                crate::output::stderr_multiline(crate::prompts::debug_expansion(&rendered));
            }
            rendered.text
        }
        None => prompt,
    };
    let display_prompt = prompt.clone();
    let prompt = match expand_skill_command(
        app.skills.as_ref(),
        &prompt,
        &app.agent.registered_tool_names(),
    ) {
        Ok(Some(expanded)) => expanded,
        Ok(None) => prompt,
        Err(error) => {
            eprintln!("warning: failed to expand /skill: command: {error}");
            prompt
        }
    };

    // The Agent owns cancellable capacity checks and compaction. Check spend
    // before creating any billable subrequest.
    if let Some(limit) = app.config.max_cost_microdollars {
        if app.agent.session().total_cost_microdollars() >= limit {
            anyhow::bail!(
                "Session cost limit of {} reached.",
                crate::commands::format_microdollars_cents(limit)
            );
        }
    }
    let show_reasoning = app.config.show_reasoning_in_print;
    let composition = app
        .executable_extensions
        .compose_prompt_with_images(&app.system, prompt.clone(), media.clone())
        .await?;
    let pending_context_count = composition.pending_context_count;
    for notification in composition.notifications {
        crate::output::stderr_multiline(format!("extension: {notification}"));
    }
    let mut parts = vec![InputPart::Text(composition.prompt)];
    parts.extend(media.into_iter().map(InputPart::Media));
    let mut input = UserInput::from(parts);
    input.custom_messages = composition.custom_messages;
    let prior_cache_misses = crate::commands::cache_miss_count(app);
    let (submission, diagnostics) = app.prepare_submission(input.clone())?;
    app.agent.set_system_prompt(composition.system);
    app.agent.set_prompt_display_text(Some(display_prompt));
    let mut events = json.then(|| JsonEventStream::new(app, &input));
    for diagnostic in diagnostics {
        crate::output::stderr_multiline(diagnostic);
    }
    let mut run = match submission
        .start(
            &mut app.agent,
            octet_agent::PreparedPromptMode::ResponsesPrewarm,
        )
        .await
    {
        Ok(run) => run,
        Err(error) => anyhow::bail!(
            "{}",
            octet_agent::public_error_diagnostic(
                &error,
                crate::app::provider_label(&app.catalog, &app.model),
                crate::app::model_reference(&app.catalog, &app.model),
            )
        ),
    };
    if let Some(events) = events.as_mut() {
        events.start(&input)?;
    }
    let extension_turn = app.executable_extensions.begin_turn().await;
    app.executable_extensions
        .commit_prompt_context(pending_context_count);
    let control = run.control();
    let mut pending_output = String::new();
    let mut final_output = String::new();
    let mut limit_reached = false;
    let mut last_run_cost = 0u64;
    let mut response_text = String::new();
    let outcome = loop {
        let event = tokio::select! {
            biased;
            _ = crate::tui::terminal::wait_for_shutdown_signal() => {
                control.abort();
                octet_agent::extension_process::terminate_bash_process_groups(
                    std::time::Duration::from_millis(400),
                )
                .await;
                break HostRunOutcome::shutdown();
            }
            event = run.next() => event,
        };
        let Some(event) = event else {
            break HostRunOutcome::stream_lost();
        };
        if let Some(events) = events.as_mut() {
            if let AgentEvent::TurnFinished {
                message,
                session_cost_microdollars,
                ..
            } = &event
            {
                response_text = crate::extensions::assistant_text(message);
                if let (Some(limit), Some(total)) =
                    (app.config.max_cost_microdollars, *session_cost_microdollars)
                {
                    if total >= limit {
                        limit_reached = true;
                        control.abort();
                    }
                }
            }
            if let Some(outcome) = events.observe(event)? {
                break outcome;
            }
            continue;
        }
        if let Some(outcome) = HostRunOutcome::from_event(
            &event,
            crate::app::provider_label(&app.catalog, &app.model),
            crate::app::model_reference(&app.catalog, &app.model),
        ) {
            break outcome;
        }
        match event {
            AgentEvent::OutputDelta {
                channel: OutputChannel::Text,
                text,
            } => pending_output.push_str(&text),
            AgentEvent::OutputDelta {
                channel: OutputChannel::Reasoning,
                text,
            } if show_reasoning => pending_output.push_str(&text),
            AgentEvent::ProviderInference { .. } => {}
            AgentEvent::ProviderLifecycle { lifecycle } => {
                // `--print` stdout is response-only. Surface opt-in endpoint
                // telemetry only as a separate stderr diagnostic.
                crate::output::stderr!(
                    "provider lifecycle: {}",
                    crate::presentation::provider_lifecycle_label(
                        &app.model.endpoint.id.0,
                        &lifecycle
                    )
                );
            }
            AgentEvent::CacheWarmed {
                cost,
                extension_override,
                ..
            } => {
                if app.config.show_cache_miss_notices {
                    crate::output::stderr_line(crate::commands::cache_warmed_notice(
                        cost,
                        extension_override,
                    ));
                }
            }
            AgentEvent::ExtensionObservationWarning { message }
            | AgentEvent::AudioLeftOut { message, .. } => {
                crate::output::stderr!("warning: {message}");
            }
            AgentEvent::ProviderUsageUncertain => {
                crate::output::stderr!("warning: provider usage and cost are uncertain for this session; all subsequent numeric usage/cost values are known subtotals, not complete totals (including after resume).");
            }
            AgentEvent::ProviderOperationRetry {
                operation,
                attempt,
                max_attempts,
                delay,
                error,
            } => {
                let operation =
                    serde_json::to_value(operation).expect("provider operation serializes");
                let limit = max_attempts
                    .map(|limit| format!("/{limit}"))
                    .unwrap_or_default();
                crate::output::stderr!(
                    "[provider operation retry: {}] attempt {attempt}{limit}; next attempt in at least {}s: {error}",
                    operation.as_str().expect("provider operation is a string"), delay.as_secs_f64()
                );
            }
            AgentEvent::ProviderWaitingForNetwork {
                attempt,
                delay,
                error,
            } => {
                crate::output::stderr!(
                    "waiting for network (attempt {attempt}; next attempt in at least {}s): {error}",
                    delay.as_secs_f64()
                );
            }
            // stdout cannot retract bytes. Keep each provider attempt buffered
            // until `TurnFinished`, then a transient reconnect can discard its
            // provisional output without corrupting print-mode results.
            AgentEvent::ProviderRetry { .. } => pending_output.clear(),
            AgentEvent::CandidateRejected {
                run_cost_microdollars,
                ..
            } => {
                pending_output.clear();
                last_run_cost = run_cost_microdollars;
            }
            AgentEvent::TurnFinished {
                message,
                session_cost_microdollars,
                run_cost_microdollars,
                ..
            } => {
                response_text.clear();
                response_text.push_str(&crate::extensions::assistant_text(&message));
                final_output = std::mem::take(&mut pending_output);
                let turn_cost = run_cost_microdollars.saturating_sub(last_run_cost);
                if app
                    .config
                    .cost_warning_microdollars
                    .is_some_and(|threshold| turn_cost >= threshold)
                {
                    crate::output::stderr!(
                        "turn cost warning: {} reached the {} threshold",
                        crate::commands::format_microdollars(turn_cost),
                        crate::commands::format_microdollars_cents(
                            app.config.cost_warning_microdollars.unwrap_or_default()
                        )
                    );
                }
                last_run_cost = run_cost_microdollars;
                if let (Some(limit), Some(total)) =
                    (app.config.max_cost_microdollars, session_cost_microdollars)
                {
                    if total >= limit {
                        limit_reached = true;
                        control.abort();
                    }
                }
            }
            _ => {}
        }
    };
    drop(run);
    if let Some(notice) = crate::commands::cache_miss_notice(app, prior_cache_misses) {
        crate::output::stderr_line(notice);
    }
    if let Some(events) = events.as_mut() {
        events.finish(&outcome)?;
    }
    app.executable_extensions
        .settle_turn(extension_turn, &outcome)
        .await;
    app.agent.set_system_prompt(app.system.clone());
    let completed = (outcome.allows_after_response() && !limit_reached).then_some(&*response_text);
    for notification in app.executable_extensions.turn_end_notices(completed).await {
        crate::output::stderr_multiline(format!("extension: {notification}"));
    }
    // Pi's print mode binds extensions with a no-op UI context, so status,
    // widgets and other presentation go nowhere (pi
    // packages/coding-agent/src/core/extensions/runner.ts noOpUIContext,
    // bound without a UI by modes/print-mode.ts bindExtensions). Drain pending
    // events without rendering a headless presentation fallback.
    let _ = app.executable_extensions.drain_events();
    if outcome.shutdown_requested() {
        let _ = tokio::time::timeout(
            std::time::Duration::from_millis(1400),
            app.executable_extensions.shutdown(),
        )
        .await;
        octet_agent::extension_process::force_kill_registered_process_groups();
        return Ok(final_output);
    }
    // A tool error is model-visible and may be recovered by a later turn; the
    // final run outcome, not an intermediate attempt, determines exit status.
    if limit_reached {
        Err(anyhow::anyhow!(
            "Session cost limit of {} reached.",
            crate::commands::format_microdollars_cents(
                app.config.max_cost_microdollars.unwrap_or_default()
            )
        ))
    } else {
        classify_finish(outcome).map(|()| final_output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tty_output_neutralizes_terminal_control_sequences_but_pipes_remain_exact() {
        let hostile = "answer\x1b]52;c;secret\x07";
        assert_eq!(terminal_safe_output(hostile, false), hostile);
        let safe = terminal_safe_output(hostile, true);
        assert!(!safe.contains('\x1b'));
        assert!(!safe.contains('\x07'));
    }

    #[test]
    fn classify_finish_has_explicit_success_and_failures() {
        assert!(classify_finish(HostRunOutcome::Completed).is_ok());
        assert!(classify_finish(HostRunOutcome::MaxTurns).is_err());
        assert!(classify_finish(HostRunOutcome::Aborted).is_err());
        assert!(classify_finish(HostRunOutcome::Failed("nope".into())).is_err());
        assert!(classify_finish(HostRunOutcome::StreamLost).is_err());
        assert!(classify_finish(HostRunOutcome::Shutdown).is_ok());
    }

    #[test]
    fn classify_finish_neutralizes_control_sequences_in_errors() {
        let error = classify_finish(HostRunOutcome::Failed(
            "provider\x1b]52;c;YXR0YWNr\x07\nforged".into(),
        ))
        .unwrap_err()
        .to_string();
        assert!(!error.contains('\x1b'), "{error:?}");
        assert!(!error.contains('\x07'), "{error:?}");
        assert!(!error.contains('\n'), "{error:?}");
        assert!(error.contains("^["), "{error:?}");
        assert!(error.contains("<BEL>"), "{error:?}");
    }

    #[test]
    fn intermediate_tool_error_does_not_override_the_final_run_outcome() {
        let events = [
            AgentEvent::ToolFinished {
                id: octet_ai::ToolCallId("failed-tool".into()),
                result: Err(octet_agent::ToolError::new("recoverable tool failure")),
                duration: std::time::Duration::from_millis(10),
            },
            AgentEvent::RunFinished {
                head: octet_agent::EntryId("004".into()),
                reason: octet_agent::FinishReason::Completed,
            },
        ];
        let mut finished = None;
        for event in &events {
            if let Some(outcome) = HostRunOutcome::from_event(event, "test-provider", "test-model")
            {
                finished = Some(outcome);
            }
        }

        assert_eq!(finished, Some(HostRunOutcome::Completed));
        assert!(classify_finish(finished.expect("terminal outcome")).is_ok());
    }
}
