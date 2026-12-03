//! First branded frame is a launch-readiness boundary, not a terminal-entry side effect.

use super::*;
use crate::tui::terminal::{ColorDepth, TerminalCapabilities};
use crate::tui::theme::{test_theme_for, TerminalBackground};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use sexy_tui_rs::{Component, CURSOR_MARKER};

fn pending_shell() -> InteractiveShell {
    let mut shell = InteractiveShell::test_shell();
    shell.set_size(96, 18);
    shell.state.borrow_mut().startup_pending = true;
    shell
}

fn plain(lines: &[String]) -> String {
    strip_terminal_sequences(&lines.join("\n"))
}

fn composer_rules(lines: &[String], width: u16) -> usize {
    let rule = "─".repeat(usize::from(width));
    lines
        .iter()
        .filter(|line| strip_terminal_sequences(line) == rule)
        .count()
}

fn assert_unbranded(lines: &[String]) {
    let text = plain(lines);
    assert!(!text.contains("octet"), "{text}");
    assert!(!text.contains('█'), "{text}");
    assert!(!text.contains("selecting model"), "{text}");
    assert!(!text.contains("workspace unavailable"), "{text}");
}

#[test]
fn first_branded_frame_waits_for_identity_workspace_and_appearance() {
    for application_viewport in [false, true] {
        let mut shell = pending_shell();
        let component = ShellComponent::new(shell.state.clone(), application_viewport);
        let pending = component.render(96);
        assert_unbranded(&pending);
        assert_eq!(composer_rules(&pending, 96), 0);
        shell.set_identity("cerebras", "cerebras/gemma-4-31b", "off");
        let identified = component.render_update(96).unwrap().replacement;
        assert_unbranded(&identified);
        assert_eq!(composer_rules(&identified, 96), 0);
        shell.set_workspace(PathBuf::from("/startup-fixture/workspace"));
        shell.set_theme(test_theme_for(
            TerminalBackground::Dark,
            TerminalCapabilities::test(true, true, ColorDepth::TrueColor),
        ));
        assert_unbranded(&component.render(96));
        {
            let state = shell.state.borrow();
            assert!(state.startup_card_started_at.is_none());
            assert!(state.transcript_cache.borrow().width.is_none());
        }

        let ready = Instant::now();
        shell.finish_startup();
        let update = component.render_update(96).unwrap();
        assert_eq!(
            update.stable_prefix, 0,
            "setup rows are not a retained prefix"
        );
        let text = plain(&update.replacement);
        assert!(text.contains("octet  v"), "{text}");
        assert!(text.contains("full access"), "{text}");
        assert!(text.contains("cerebras/gemma-4-31b"), "{text}");
        assert!(text.contains("/startup-fixture/workspace"), "{text}");
        assert!(!text.contains("selecting model"), "{text}");
        assert!(!text.contains("workspace unavailable"), "{text}");
        let state = shell.state.borrow();
        let started = state.startup_card_started_at.unwrap();
        assert!(started >= ready);
        let welcome = welcome_card::render_welcome_card(&state, 96, 10, started);
        assert_eq!(
            welcome,
            welcome_card::render_welcome_card(&state, 96, 10, started + Duration::from_secs(3)),
            "welcome bytes must be static"
        );
        assert_eq!(state.model_lab, Some(ModelLab::Google));
        let accent = state.theme.model_rgb(state.model_lab).unwrap();
        assert!(accent.1 > accent.0 && accent.1 > accent.2, "Gemma is green");
        let wordmark = state.theme.bold("octet");
        assert!(update
            .replacement
            .iter()
            .any(|line| line.contains(&wordmark)));
        let rule = state.theme.rgb_fg(accent, &"─".repeat(96));
        assert_eq!(
            update
                .replacement
                .iter()
                .filter(|line| **line == rule)
                .count(),
            2
        );
    }
}

#[test]
fn startup_input_owners_render_and_resize_without_releasing_branding() {
    for (width, height) in [(46, 8), (96, 18), (120, 40)] {
        let mut shell = pending_shell();
        shell.set_size(width, height);
        let component = ShellComponent::new(shell.state.clone(), false);
        let items = vec![
            "Auto".into(),
            "Light terminal".into(),
            "Dark terminal".into(),
        ];
        shell.open_panel(Panel::SelectList {
            surface: OrdinarySurfaceMetadata::new("Choose terminal appearance"),
            items: items.clone(),
            descriptions: vec![None; items.len()],
            selected: 0,
            filter: String::new(),
            action: PanelAction::ProviderSetup(items),
        });
        let frame = component.render(width);
        assert_unbranded(&frame);
        assert!(plain(&frame).contains("Choose terminal appearance"));
        assert!(frame.iter().any(|line| line.contains(CURSOR_MARKER)));
        assert_eq!(frame.len(), usize::from(height));
        shell.panel_input(&Event::Key(KeyEvent::new(
            KeyCode::Down,
            KeyModifiers::NONE,
        )));
        shell.set_theme(test_theme_for(
            TerminalBackground::Light,
            TerminalCapabilities::test(true, true, ColorDepth::TrueColor),
        ));
        assert_unbranded(&component.render_update(width).unwrap().replacement);
        let selected = shell.panel_input(&Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert!(matches!(selected, Some((PanelResult::Confirm(1), _))));
        shell.close_panel();
        shell.set_tool_input_prompt(Some("Endpoint URL: http://127.0.0.1:9/v1/".into()));
        let input = component.render(width);
        assert_unbranded(&input);
        assert!(plain(&input).contains("Endpoint URL:"));
        assert!(input.iter().any(|line| line.contains(CURSOR_MARKER)));
        assert!(input
            .iter()
            .all(|line| visible_width(line) <= usize::from(width)));
        shell.set_tool_input_prompt(None);
        shell.set_run_label("signing in…");
        assert!(plain(&component.render(width)).contains("signing in"));
        shell.show_overlay_text("Verification instructions".into());
        assert!(plain(&component.render(width)).contains("Verification instructions"));
        assert!(shell.state.borrow().startup_card_started_at.is_none());
    }
}

#[test]
fn startup_lifecycle_waits_paint_the_draft_without_provisional_model_chrome() {
    for application_viewport in [false, true] {
        let mut shell = pending_shell();
        shell.set_run_label("discovering models…");
        shell.state.borrow_mut().editor.set_text("retained draft");
        let component = ShellComponent::new(shell.state.clone(), application_viewport);
        for (width, height) in [(12, 1), (24, 4), (46, 8), (96, 18), (120, 40)] {
            shell.set_size(width, height);
            let frame = component.render(width);
            assert_unbranded(&frame);
            if application_viewport {
                assert_eq!(frame.len(), usize::from(height));
            } else {
                assert!(frame.len() <= usize::from(height));
            }
            assert!(frame
                .iter()
                .all(|line| visible_width(line) <= usize::from(width)));
            if height >= 4 {
                assert!(plain(&frame).contains("retained draft"));
                assert!(frame.iter().any(|line| line.contains(CURSOR_MARKER)));
            }
        }
        shell.show_overlay_text("Verification instructions".into());
        let overlay = plain(&component.render(120));
        assert!(overlay.contains("Verification instructions"));
        assert!(!overlay.contains("retained draft"));
        shell.close_overlay();
        assert!(plain(&component.render(120)).contains("retained draft"));
        shell.set_identity("custom", "custom/probe", "off");
        shell.set_run_label("idle");
        shell.finish_startup();
        let ready = plain(&component.render(120));
        assert!(ready.contains("retained draft"));
        assert!(ready.contains("custom/probe"));
    }
}

#[test]
fn pi_setup_loading_label_keeps_startup_draft_and_identity_boundary() {
    for application_viewport in [false, true] {
        let mut shell = pending_shell();
        shell.set_run_label("Loading your Pi setup…");
        shell.state.borrow_mut().editor.set_text("retained draft");
        let component = ShellComponent::new(shell.state.clone(), application_viewport);
        for (width, height) in [(24, 4), (46, 8), (96, 18), (120, 40)] {
            shell.set_size(width, height);
            let frame = component.render(width);
            let text = plain(&frame);
            assert_unbranded(&frame);
            assert_eq!(composer_rules(&frame, width), 0);
            assert!(frame.len() <= usize::from(height));
            assert!(frame
                .iter()
                .all(|line| visible_width(line) <= usize::from(width)));
            assert!(text.contains("retained draft"), "{text}");
            if height >= 8 {
                assert!(text.contains("Loading your Pi setup"), "{text}");
            }
            assert!(!text.contains("changelog"), "{text}");
            assert!(!text.contains("full access"), "{text}");
            assert!(frame.iter().any(|line| line.contains(CURSOR_MARKER)));
            assert_eq!(shell.pending(), "retained draft");
            assert!(shell.state.borrow().startup_card_started_at.is_none());
        }
    }
}

#[test]
fn readiness_inserts_one_welcome_prefix_into_a_warm_cache() {
    let mut shell = pending_shell();
    shell.set_workspace(PathBuf::from("/startup-fixture/workspace"));
    shell.notice("retained setup notice");
    let before = shell.state.borrow().rendered_transcript(96).clone();
    assert!(!plain(&before).contains("octet"));
    shell.finish_startup();
    let started = shell.state.borrow().startup_card_started_at;
    shell.finish_startup();
    assert_eq!(shell.state.borrow().startup_card_started_at, started);
    let state = shell.state.borrow();
    let rendered = state.rendered_transcript(96);
    let text = plain(&rendered);
    assert_eq!(text.matches("retained setup notice").count(), 1, "{text}");
    assert_eq!(text.matches("octet  v").count(), 1, "{text}");
    assert!(text.contains("full access · /changelog"), "{text}");
    assert!(!text.contains("selecting model"), "{text}");
    assert_eq!(state.transcript_cache.borrow().last_update_start, 0);
    assert_eq!(state.transcript_cache.borrow().block_starts, [4]);
}

#[test]
fn renderer_reconstruction_preserves_pending_and_ready_startup_state() {
    let mut shell = pending_shell();
    shell.set_run_label("signing in…");
    for application_viewport in [false, true] {
        let component = ShellComponent::new(shell.state.clone(), application_viewport);
        assert_unbranded(&component.render(96));
    }
    shell.set_run_label("idle");
    shell.set_workspace(PathBuf::from("/startup-fixture/workspace"));
    shell.finish_startup();
    let started = shell.state.borrow().startup_card_started_at;
    for application_viewport in [false, true] {
        let component = ShellComponent::new(shell.state.clone(), application_viewport);
        let text = plain(&component.render(96));
        assert_eq!(text.matches("octet  v").count(), 1, "{text}");
        assert!(text.contains("full access · /changelog"), "{text}");
        assert_eq!(shell.state.borrow().startup_card_started_at, started);
    }
}

#[test]
fn startup_draft_geometry_survives_readiness_and_late_update() {
    for application_viewport in [false, true] {
        for (width, height) in [(24, 8), (48, 8), (80, 24), (120, 40)] {
            let mut shell = pending_shell();
            shell.set_size(width, height);
            shell.state.borrow_mut().editor.set_text("early draft");
            let component = ShellComponent::new(shell.state.clone(), application_viewport);
            let pending = component.render(width);
            assert_unbranded(&pending);
            let cursor_row = |rows: &[String]| {
                rows.iter()
                    .position(|row| row.contains(CURSOR_MARKER))
                    .unwrap()
            };
            let initial_row = cursor_row(&pending);
            assert_eq!(
                cursor_row(&component.render_update(width).unwrap().replacement),
                initial_row
            );
            shell.set_identity("custom", "custom/probe", "off");
            shell.finish_startup();
            let ready = component.render(width);
            assert_eq!(
                cursor_row(&ready),
                initial_row,
                "{width}x{height}, app={application_viewport}"
            );
            assert!(plain(&ready).contains("early draft"));
            assert!(plain(&ready).contains("full access"));
            shell.state.borrow_mut().available_update = Some(semver::Version::new(9, 9, 9));
            shell.state.borrow_mut().invalidate_transcript();
            assert_eq!(
                cursor_row(&component.render(width)),
                initial_row,
                "update moved draft"
            );
        }
    }
}

#[test]
fn startup_reserves_a_custom_identity_header_without_moving_the_draft() {
    for application_viewport in [false, true] {
        for (width, height) in [(48, 8), (80, 24)] {
            let mut shell = pending_shell();
            shell.set_theme(crate::tui::theme::test_theme_from_source(
                "[metadata]\nname = \"Header fixture\"\n[layout]\nshow_header = true\n",
            ));
            shell.set_size(width, height);
            shell.state.borrow_mut().editor.set_text("early draft");
            let component = ShellComponent::new(shell.state.clone(), application_viewport);
            let cursor_row = |rows: &[String]| {
                rows.iter()
                    .position(|row| row.contains(CURSOR_MARKER))
                    .unwrap()
            };
            let pending = component.render(width);
            assert_unbranded(&pending);
            let row = cursor_row(&pending);
            shell.state.borrow_mut().run_label = "discovering models".into();
            assert_eq!(cursor_row(&component.render(width)), row);
            shell.set_identity("custom", "custom/probe", "off");
            shell.finish_startup();
            assert_eq!(
                cursor_row(&component.render(width)),
                row,
                "themed header moved draft"
            );
        }
    }
}

#[test]
fn static_welcome_never_reflows_historical_rows_for_a_draft_edit() {
    let mut shell = pending_shell();
    shell.set_identity("custom", "custom/probe", "off");
    shell.finish_startup();
    shell.notice("retained history sentinel");
    let original = shell.state.borrow().rendered_transcript(96).clone();
    {
        let mut state = shell.state.borrow_mut();
        state.editor.set_text("line\n".repeat(40));
        state.invalidate_transcript();
    }
    assert_eq!(*shell.state.borrow().rendered_transcript(96), original);
}

#[test]
fn silent_startup_keeps_an_unframed_editable_composer_in_both_viewport_modes() {
    for application_viewport in [false, true] {
        let mut shell = pending_shell();
        let component = ShellComponent::new(shell.state.clone(), application_viewport);
        for (width, height) in [(24, 4), (46, 8), (96, 18)] {
            shell.set_size(width, height);
            for draft in ["", "startup draft"] {
                shell.state.borrow_mut().editor.set_text(draft);
                let frame = component.render(width);
                assert_unbranded(&frame);
                assert_eq!(composer_rules(&frame, width), 0, "half-loaded composer");
                if application_viewport {
                    assert_eq!(frame.len(), usize::from(height));
                } else {
                    assert!(frame.len() <= usize::from(height));
                }
                assert!(frame.iter().any(|row| row.contains(CURSOR_MARKER)));
                assert!(frame
                    .iter()
                    .all(|row| visible_width(row) <= usize::from(width)));
                assert!(plain(&frame).contains(draft));
                assert!(!plain(&frame).contains("extensions"));
                assert!(!plain(&frame).contains("discovering"));
            }
            shell.clear_editor();
            shell.apply_edit(EditAction::Paste("editable draftX".into()));
            shell.apply_edit(EditAction::Backspace);
            assert_eq!(shell.pending(), "editable draft");
            let edited = component.render_update(width).unwrap().replacement;
            assert_unbranded(&edited);
            assert_eq!(composer_rules(&edited, width), 0);
            assert!(plain(&edited).contains("editable draft"));
            assert!(edited.iter().any(|row| row.contains(CURSOR_MARKER)));
        }
        shell.set_size(96, 18);
        let resized = component.render(96);
        assert_eq!(composer_rules(&resized, 96), 0);
        assert!(plain(&resized).contains("editable draft"));
        shell.set_identity("custom", "custom/probe", "off");
        assert_eq!(composer_rules(&component.render(96), 96), 0);
        shell.finish_startup();
        let ready = component.render_update(96).unwrap();
        assert_eq!(ready.stable_prefix, 0);
        assert_eq!(composer_rules(&ready.replacement, 96), 2);
        for expected in ["octet  v", "full access", "custom/probe", "editable draft"] {
            assert!(plain(&ready.replacement).contains(expected));
        }
    }
}

#[test]
fn late_auto_background_reply_resolves_without_waiting_or_changing_the_draft() {
    use crate::tui::theme::compiled_theme_for_selector;
    use TerminalBackground::{Dark, Light, Unknown};

    let mut shell = pending_shell();
    let capabilities = shell.theme().capabilities();
    let select = |name| {
        compiled_theme_for_selector(name, capabilities, Unknown)
            .unwrap()
            .unwrap()
    };
    shell.set_theme(select("auto"));
    let reply = shell.terminal_theme_handler();
    let draft = shell.extension_set_editor_at("retained 雪 draft".into(), Some(4));
    shell.finish_startup();
    let component = ShellComponent::new(shell.state.clone(), false);
    let before = plain(&component.render(96));
    assert!(before.contains("octet"), "readiness must not wait for Auto");

    let gray = |v| crate::tui::terminal::TerminalThemeColors {
        background: Some((v, v, v)),
        ..Default::default()
    };
    let (light, dark) = (gray(255), gray(0));
    for (colors, background) in [(light, Light), (dark, Dark), (light, Light)] {
        let epoch = shell.state.borrow().theme_epoch;
        assert!(!reply(colors), "only Pi selects full-palette refresh");
        assert_eq!(shell.theme().background(), background);
        assert_eq!(shell.state.borrow().theme_epoch, epoch + 1);
        assert_eq!(
            plain(&component.render(96)),
            before,
            "appearance replies cannot shift geometry or text"
        );
        reply(colors);
        assert_eq!(
            shell.state.borrow().theme_epoch,
            epoch + 1,
            "duplicate report repainted"
        );
        assert_eq!(shell.extension_editor_snapshot(), draft);
    }

    // Switch from observed Auto to the matching fixed contrast. The original
    // callback may still receive a contrasting reply after the switch.
    for (name, background, stale) in [("light", Light, dark), ("dark", Dark, light)] {
        shell.set_theme(select("auto"));
        assert_eq!(shell.theme().background(), background);
        shell.publish_theme(select(name));
        let epoch = shell.state.borrow().theme_epoch;
        reply(stale);
        assert_eq!(shell.theme().background(), background);
        assert_eq!(shell.state.borrow().theme_epoch, epoch);
        assert_eq!(shell.extension_editor_snapshot(), draft);
    }
}
