use std::cell::Ref;
use std::ops::Range;
use std::time::Instant;

use sexy_tui_rs::{wrap_text_with_ansi, FrameUpdate};

use super::renderer_runtime::ShellFrameState;
use super::shell_chrome::{append_viewport_chrome, shell_chrome, ShellChrome};
use super::transcript_selection::{
    selection_position_for_visual_cell, visual_line_for_transcript_position, TranscriptPosition,
};
use super::{
    fit_line, render_ordinary_status, sanitize_ordinary_surface_cell, subdued_text,
    OrdinarySurfaceLifecycle, ReportBody, ReportOverlay, ShellOverlay, ShellState, TranscriptBlock,
    ViewportAnchor,
};
use crate::tui::layout::PresentationLayout;

pub(super) fn transcript_lines(state: &ShellState, width: u16) -> Ref<'_, Vec<String>> {
    state.rendered_transcript(width)
}

pub(super) fn transcript_viewport_capacity(available: usize, _scrolled: bool) -> usize {
    // Reuse the breathing row for the scroll hint so entering or leaving
    // scrollback never changes the transcript capacity or consumes a scroll step.
    available.saturating_sub(1)
}

pub(super) fn max_scroll_for_available(transcript_len: usize, available: usize) -> usize {
    let live_capacity = transcript_viewport_capacity(available, false);
    if live_capacity == 0 || transcript_len <= live_capacity {
        0
    } else {
        let scrolled_capacity = transcript_viewport_capacity(available, true).max(1);
        transcript_len.saturating_sub(scrolled_capacity)
    }
}

/// The application viewport can scroll through the live activity after the
/// retained history. That suffix has no transcript block or copy coordinates.
#[derive(Clone, Copy)]
pub(super) struct TranscriptViewport {
    pub(super) available: usize,
    pub(super) total_rows: usize,
    history_rows: usize,
    activity_start: usize,
}

impl TranscriptViewport {
    pub(super) fn new(chrome: &ShellChrome, history: &[String], scroll_activity: bool) -> Self {
        let activity_rows = if scroll_activity {
            chrome.working.len()
        } else {
            0
        };
        // The viewport's navigation row supplies the final bottom padding row.
        // Keep the event's own separator in scroll coordinates, not copyable history.
        let padded = scroll_activity && chrome.working_bottom_padding;
        // A single-line activity such as compaction has no bottom padding,
        // but needs the same separator above it as Working and Thinking.
        let activity_start = history.len()
            + if activity_rows > 0 {
                ShellChrome::separator_rows(history.last())
            } else {
                0
            };
        Self {
            available: chrome.transcript_rows + activity_rows,
            total_rows: activity_start + activity_rows - usize::from(padded),
            history_rows: history.len(),
            activity_start,
        }
    }

    pub(super) fn resolve_scroll(self, state: &ShellState) -> usize {
        resolved_scroll_from_bottom(state, self.total_rows, self.available)
    }

    pub(super) fn window(self, scroll: usize) -> Range<usize> {
        let capacity = transcript_viewport_capacity(self.available, scroll > 0);
        let end = self.total_rows.saturating_sub(scroll);
        end.saturating_sub(capacity)..end
    }

    pub(super) fn history_window(self, scroll: usize) -> Range<usize> {
        let window = self.window(scroll);
        window.start.min(self.history_rows)..window.end.min(self.history_rows)
    }
}

pub(super) fn max_scroll_from_bottom(state: &ShellState, width: u16) -> usize {
    if state.overlay.is_some() {
        return 0;
    }
    if state.render_threaded {
        // A draft edit or prior scroll invalidates painted pointer positions,
        // but not the transcript's row count. Keep rapid navigation bounded
        // while the renderer catches up; changed layout still waits for paint.
        return state
            .retained_navigation_geometry()
            .map_or(usize::MAX, |geometry| {
                max_scroll_for_available(geometry.total_rows, geometry.viewport_available)
            });
    }
    let chrome = shell_chrome(state, width, Instant::now());
    let viewport = TranscriptViewport::new(&chrome, &transcript_lines(state, width), true);
    max_scroll_for_available(viewport.total_rows, viewport.available)
}

pub(super) fn transcript_viewport_capacity_for_state(state: &ShellState, width: u16) -> usize {
    if state.render_threaded {
        return state
            .retained_render_geometry()
            .map_or(0, |geometry| geometry.viewport_rows);
    }
    if state.overlay.is_some() {
        return 0;
    }
    let chrome = shell_chrome(state, width, Instant::now());
    transcript_viewport_capacity(chrome.transcript_rows + chrome.working.len(), false)
}

/// Capacity for a pointer gesture that is already captured.
///
/// Scrolling is what the gesture is doing, so its own scroll cannot empty the
/// edge it re-checks before the next paint; any other layout change still does.
pub(super) fn transcript_gesture_viewport_capacity(state: &ShellState) -> usize {
    if state.render_threaded {
        return state
            .gesture_render_geometry()
            .map_or(0, |geometry| geometry.viewport_rows);
    }
    transcript_viewport_capacity_for_state(state, state.size.0)
}

/// Wrap each logical overlay row independently and terminate its SGR state.
/// Picker rows use the legacy closure-styled compatibility API, so each row is
/// explicitly closed even though sexy-tui 0.2 now preserves extended colors
/// safely across wraps.
pub(super) fn wrap_overlay_text(text: &str, width: usize) -> Vec<String> {
    let mut wrapped = Vec::new();
    for source_line in text.split('\n') {
        if source_line.contains('\x1b') {
            let terminated = format!("{source_line}\x1b[0m");
            for line in wrap_text_with_ansi(&terminated, width.max(1)) {
                wrapped.push(format!("{line}\x1b[0m"));
            }
        } else {
            wrapped.extend(wrap_text_with_ansi(source_line, width.max(1)));
        }
    }
    wrapped
}

fn report_body_lines(report: &ReportOverlay, state: &ShellState, width: u16) -> Vec<String> {
    let plan = PresentationLayout::new(&state.theme, width);
    match &report.body {
        ReportBody::Text { text, styled } => {
            super::panel_render::document_visual_lines_styled(text, &state.theme, width, *styled)
        }
        ReportBody::Markdown(document, _) => {
            let inset = " ".repeat(usize::from(plan.inset));
            let mut renderer = state.rich_renderer.borrow_mut();
            let renderer = renderer.get_or_insert_with(|| state.theme.rich_renderer());
            let plain = state.theme.capabilities().color == crate::tui::terminal::ColorDepth::None;
            renderer
                .render(document, plan.content_width.max(1))
                .lines
                .into_iter()
                .map(|line| {
                    let line = if plain { line.plain } else { line.styled };
                    fit_line(&format!("{inset}{line}"), width)
                })
                .collect()
        }
        ReportBody::Context(context) => {
            let inset = " ".repeat(usize::from(plan.inset));
            context
                .render_body(&state.theme, plan.content_width)
                .into_iter()
                .map(|line| fit_line(&format!("{inset}{line}"), width))
                .collect()
        }
    }
}

#[derive(Clone, Copy)]
struct ReportGeometry {
    purpose: bool,
    status: bool,
    footer: bool,
    body_rows: usize,
}

fn report_geometry(
    report: &ReportOverlay,
    status_visible: bool,
    max_rows: usize,
) -> ReportGeometry {
    if max_rows == 0 {
        return ReportGeometry {
            purpose: false,
            status: false,
            footer: false,
            body_rows: 0,
        };
    }

    // Title and one semantic body row win at emergency heights. Purpose,
    // lifecycle, and actions yield in that order rather than creating a blank
    // report frame with no inspectable data.
    let purpose = report.surface.purpose.is_some() && max_rows >= 3;
    let status = status_visible && max_rows >= 3 + usize::from(purpose);
    let chrome = 1 + usize::from(purpose) + usize::from(status);
    let footer = max_rows >= chrome.saturating_add(2);
    ReportGeometry {
        purpose,
        status,
        footer,
        body_rows: max_rows
            .saturating_sub(chrome + usize::from(footer))
            .max(usize::from(max_rows > chrome)),
    }
}

fn report_range(start: usize, end: usize, total: usize) -> String {
    if total == 0 {
        "0/0".to_owned()
    } else if start.saturating_add(1) == end {
        format!("{end}/{total}")
    } else {
        format!("{}-{end}/{total}", start + 1)
    }
}

fn report_header(state: &ShellState, report: &ReportOverlay, width: u16) -> String {
    let plan = PresentationLayout::new(&state.theme, width);
    let inset = " ".repeat(usize::from(plan.inset));
    let title = sanitize_ordinary_surface_cell(&report.surface.title, state.theme.unicode());
    let title = sexy_tui_rs::truncate_to_width(
        &title,
        usize::from(plan.content_width).max(1),
        Some(state.theme.glyph("ellipsis")),
    );
    fit_line(&format!("{inset}{}", state.theme.bold(&title)), width)
}

fn report_status(report: &ReportOverlay, state: &ShellState) -> Option<String> {
    render_ordinary_status(&state.theme, &report.surface.lifecycle, Instant::now())
}

fn render_report_overlay(
    report: &ReportOverlay,
    state: &ShellState,
    width: u16,
    max_rows: usize,
) -> Vec<String> {
    if max_rows == 0 {
        return Vec::new();
    }

    let body = report_body_lines(report, state, width);
    let status = report_status(report, state);
    let geometry = report_geometry(report, status.is_some(), max_rows);
    let maximum = body.len().saturating_sub(geometry.body_rows);
    let start = report.scroll_from_top.min(maximum);
    let end = start.saturating_add(geometry.body_rows).min(body.len());
    let range = report_range(start, end, body.len());
    let plan = PresentationLayout::new(&state.theme, width);
    let inset = " ".repeat(usize::from(plan.inset));
    let mut lines = Vec::with_capacity(max_rows);
    lines.push(report_header(state, report, width));
    if geometry.purpose {
        if let Some(purpose) = report.surface.purpose.as_deref() {
            lines.push(fit_line(
                &format!(
                    "{inset}{}",
                    subdued_text(
                        &state.theme,
                        &sanitize_ordinary_surface_cell(purpose, state.theme.unicode()),
                    )
                ),
                width,
            ));
        }
    }
    if geometry.status {
        if let Some(status) = status {
            lines.push(fit_line(&format!("{inset}{status}"), width));
        }
    }
    if geometry.body_rows > 0 {
        if body.is_empty() && matches!(report.surface.lifecycle, OrdinarySurfaceLifecycle::Ready) {
            let empty = OrdinarySurfaceLifecycle::empty("report data");
            if let Some(status) = render_ordinary_status(&state.theme, &empty, Instant::now()) {
                lines.push(fit_line(&format!("{inset}{status}"), width));
            }
        } else {
            lines.extend(body[start..end].iter().map(|line| fit_line(line, width)));
        }
    }
    if geometry.footer {
        let navigation = "Up/Down";
        let page = "PageUp/PageDown";
        let close = "Esc/Left";
        lines.push(super::panel_render::panel_action_footer(
            state,
            width,
            &inset,
            Some(&range),
            (navigation, "scroll"),
            &[(page, "page"), (close, "close")],
        ));
    }
    lines.truncate(max_rows);
    lines
}

/// Return report navigation limits for the current terminal frame. The shell
/// uses this before mutating overlay state so repeated navigation remains
/// bounded by actual wrapped report rows, not a stale source-line count.
pub(super) fn report_scroll_metrics_for_state(state: &ShellState) -> Option<(usize, usize)> {
    let ShellOverlay::Report(report) = state.overlay.as_ref()? else {
        return None;
    };
    let width = state.size.0;
    let chrome = shell_chrome(state, width, Instant::now());
    let body = report_body_lines(report, state, width);
    let status = report_status(report, state);
    let geometry = report_geometry(report, status.is_some(), chrome.transcript_rows);
    Some((
        body.len().saturating_sub(geometry.body_rows),
        geometry.body_rows.max(1),
    ))
}

pub(super) fn overlay_lines(state: &ShellState, width: u16, max_rows: usize) -> Vec<String> {
    let Some(overlay) = &state.overlay else {
        return Vec::new();
    };
    match overlay {
        ShellOverlay::Text(text) => wrap_overlay_text(text, usize::from(width).max(1)),
        ShellOverlay::Report(report) => render_report_overlay(report, state, width, max_rows),
    }
}

fn viewport_anchor_for_visual_row(
    state: &ShellState,
    visual_row: usize,
    desired_screen_row: usize,
) -> Option<ViewportAnchor> {
    let (block, block_start, block_length, visual_width) = {
        let cache = state.transcript_cache.borrow();
        let block = cache
            .block_starts
            .partition_point(|start| *start <= visual_row)
            .checked_sub(1)?;
        (
            block,
            *cache.block_starts.get(block)?,
            *cache.block_lengths.get(block)?,
            cache.width?,
        )
    };
    let fallback_block_row = visual_row.checked_sub(block_start)?;
    if fallback_block_row >= block_length {
        return None;
    }
    let commit_id = *state.transcript_commit_ids.get(block)?;
    let position = selection_position_for_visual_cell(state, visual_row, 0);
    // Tool and local-shell copy intentionally excludes disclosed output. A
    // visual row is the only honest fallback for those non-copy surfaces.
    let semantic = position.is_some()
        && !matches!(
            state.transcript.get(block),
            Some(TranscriptBlock::Tool(_) | TranscriptBlock::Shell(_))
        );
    // Clean Markdown copy can omit visual spacing, so its coordinate mapping
    // need not round-trip to the selected row. Retain that difference at this
    // width so resolving an anchor cannot undo navigation on an unchanged
    // layout. Width reflow still follows the semantic text coordinate.
    let semantic_row_correction = position
        .and_then(|position| visual_line_for_transcript_position(state, position))
        .map_or(0, |row| visual_row as isize - row as isize);
    let position = position.unwrap_or(TranscriptPosition {
        block,
        offset: 0,
        trailing_affinity: false,
    });
    Some(ViewportAnchor {
        commit_id,
        block_hint: block,
        text_offset: position.offset,
        source_offset: state
            .assistant_source_map(block)
            .and_then(|map| map.source_at(position.offset)),
        trailing_affinity: position.trailing_affinity,
        visual_width,
        semantic_row_correction,
        fallback_block_row,
        fallback_visual_row: visual_row,
        desired_screen_row,
        semantic,
    })
}

fn capture_viewport_anchor(state: &ShellState, start: usize, end: usize) {
    if state
        .viewport_anchor
        .get()
        .is_some_and(|anchor| anchor.block_hint != usize::MAX)
        || start >= end
    {
        return;
    }
    // Keep a visible tool's visual row instead of preferring a later text row.
    // Choosing a later Working row instead would follow its moving tail and
    // undo a small user scroll. Native terminal ownership keeps this in the
    // host. Pi compatibility: packages/tui/src/tui-alt-screen.ts:1007-1018 routes
    // wheel deltas to packages/tui/src/components/scroll-view.ts:148-160, leaving
    // follow-end as soon as the user scrolls away from the exact bottom.
    let mut fallback = None;
    for (desired_screen_row, visual_row) in (start..end).enumerate() {
        let Some(anchor) = viewport_anchor_for_visual_row(state, visual_row, desired_screen_row)
        else {
            continue;
        };
        if anchor.semantic
            || matches!(
                state.transcript.get(anchor.block_hint),
                Some(TranscriptBlock::Tool(_) | TranscriptBlock::Shell(_))
            )
        {
            state.viewport_anchor.set(Some(anchor));
            return;
        }
        fallback.get_or_insert(anchor);
    }
    state.viewport_anchor.set(fallback);
}

/// Resolve pending layout changes before navigation discards the old anchor,
/// and retain the new position before a coalesced renderer can receive more
/// tool/model events. A bottom-relative row delta alone cannot distinguish
/// growth above the reader from growth below it.
pub(super) fn retain_viewport_anchor(state: &ShellState) {
    if state.follow_tail || state.overlay.is_some() {
        return;
    }
    if state.render_threaded {
        if state.viewport_anchor.get().is_some() {
            return;
        }
        let Some(geometry) = state.retained_navigation_geometry() else {
            return;
        };
        let row = geometry
            .total_rows
            .saturating_sub(state.scroll_from_bottom.get())
            .saturating_sub(transcript_viewport_capacity(
                geometry.viewport_available,
                true,
            ));
        if let Some(block) = geometry
            .blocks
            .iter()
            .find(|block| row >= block.start && row < block.start + block.rows)
        {
            state.viewport_anchor.set(Some(ViewportAnchor {
                commit_id: block.id,
                block_hint: block.index,
                text_offset: 0,
                source_offset: None,
                trailing_affinity: false,
                visual_width: state.transcript_content_width(state.size.0),
                semantic_row_correction: 0,
                fallback_block_row: row - block.start,
                fallback_visual_row: row,
                desired_screen_row: 0,
                semantic: false,
            }));
        } else {
            // The receipt only keeps visible block identities. A fast PageUp
            // may leave that window before the next paint; pin its absolute
            // visual row until the renderer can resolve a semantic identity.
            state.viewport_anchor.set(Some(ViewportAnchor {
                commit_id: 0,
                block_hint: usize::MAX,
                text_offset: 0,
                source_offset: None,
                trailing_affinity: false,
                visual_width: state.transcript_content_width(state.size.0),
                semantic_row_correction: 0,
                fallback_block_row: 0,
                fallback_visual_row: row,
                desired_screen_row: 0,
                semantic: false,
            }));
        }
        return;
    }
    let chrome = shell_chrome(state, state.size.0, Instant::now());
    let viewport = TranscriptViewport::new(&chrome, &transcript_lines(state, state.size.0), true);
    let scroll = viewport.resolve_scroll(state);
    if scroll > 0 {
        let history = viewport.history_window(scroll);
        capture_viewport_anchor(state, history.start, history.end);
    }
}

/// Convert an input owner's cheap visual receipt into a text coordinate while
/// the renderer still has the layout that produced it. Doing this after reflow
/// would reinterpret an old physical row at the new width and jump the reader.
pub(super) fn upgrade_viewport_anchor(state: &ShellState) {
    let Some(anchor) = state
        .viewport_anchor
        .get()
        .filter(|anchor| !anchor.semantic)
    else {
        return;
    };
    let cache = state.transcript_cache.borrow();
    if cache.width != Some(anchor.visual_width) {
        return;
    }
    let row = if anchor.block_hint == usize::MAX {
        anchor.fallback_visual_row
    } else {
        // Ordinary navigation retains an exact block hint. Search only after
        // structural history changes have moved that identity.
        let block = if state.transcript_commit_ids.get(anchor.block_hint) == Some(&anchor.commit_id)
        {
            Some(anchor.block_hint)
        } else {
            state.transcript_commit_ids.iter().position(|id| {
                #[cfg(test)]
                super::fullscreen_work_tests::record(|work| work.messages_visited += 1);
                *id == anchor.commit_id
            })
        };
        let Some(start) = block.and_then(|block| cache.block_starts.get(block)) else {
            return;
        };
        start.saturating_add(anchor.fallback_block_row)
    };
    drop(cache);
    let chrome = shell_chrome(state, state.size.0, Instant::now());
    let capacity =
        transcript_viewport_capacity(chrome.transcript_rows + chrome.working.len(), true);
    let mut fallback = None;
    // Promotion must keep tool rows just like capture. Looking
    // below the viewport can pick a hidden tail row whose screen offset is then
    // clamped, snapping the reader down by one or two rows on the next paint.
    for offset in 0..capacity.saturating_sub(anchor.desired_screen_row) {
        let Some(upgraded) = viewport_anchor_for_visual_row(
            state,
            row.saturating_add(offset),
            anchor.desired_screen_row.saturating_add(offset),
        ) else {
            break;
        };
        if upgraded.semantic
            || matches!(
                state.transcript.get(upgraded.block_hint),
                Some(TranscriptBlock::Tool(_) | TranscriptBlock::Shell(_))
            )
        {
            state.viewport_anchor.set(Some(upgraded));
            return;
        }
        fallback.get_or_insert(upgraded);
    }
    if let Some(fallback) = fallback {
        state.viewport_anchor.set(Some(fallback));
    }
}

fn resolve_viewport_anchor(state: &ShellState, mut anchor: ViewportAnchor) -> usize {
    if anchor.block_hint == usize::MAX {
        return anchor.fallback_visual_row;
    }
    let block = if state.transcript_commit_ids.get(anchor.block_hint) == Some(&anchor.commit_id) {
        Some(anchor.block_hint)
    } else {
        state
            .transcript_commit_ids
            .iter()
            .position(|commit_id| *commit_id == anchor.commit_id)
    };
    let Some(block) = block else {
        return anchor.fallback_visual_row;
    };
    anchor.block_hint = block;
    state.viewport_anchor.set(Some(anchor));

    let (start, length, width) = {
        let cache = state.transcript_cache.borrow();
        let Some(start) = cache.block_starts.get(block).copied() else {
            return anchor.fallback_visual_row;
        };
        let Some(length) = cache.block_lengths.get(block).copied() else {
            return anchor.fallback_visual_row;
        };
        (start, length, cache.width)
    };
    if length == 0 {
        return start;
    }
    if anchor.semantic {
        let position = TranscriptPosition {
            block,
            offset: anchor.text_offset,
            trailing_affinity: anchor.trailing_affinity,
        };
        if let Some(mut row) = visual_line_for_transcript_position(state, position) {
            // A late `[ref]: url` turns every earlier `[text][ref]` into
            // `text (url)`, so the same text offset now names an earlier row.
            let moved = anchor.source_offset.and_then(|source| {
                let map = state.assistant_source_map(block)?;
                (map.source_at(anchor.text_offset) != Some(source))
                    .then(|| map.plain_at(source))
                    .flatten()
            });
            if let Some(offset) = moved {
                anchor.text_offset = offset;
                state.viewport_anchor.set(Some(anchor));
                let position = TranscriptPosition { offset, ..position };
                row = visual_line_for_transcript_position(state, position).unwrap_or(row);
            }
            let row = if width == Some(anchor.visual_width) {
                row.saturating_add_signed(anchor.semantic_row_correction)
            } else {
                row
            };
            return row.clamp(start, start.saturating_add(length - 1));
        }
    }
    start.saturating_add(anchor.fallback_block_row.min(length - 1))
}

fn anchored_scroll_from_bottom(
    state: &ShellState,
    transcript_len: usize,
    available: usize,
    maximum: usize,
) -> Option<usize> {
    let anchor = state.viewport_anchor.get()?;
    let capacity = transcript_viewport_capacity(available, true).max(1);
    let desired = anchor.desired_screen_row.min(capacity - 1);
    let anchor_row = resolve_viewport_anchor(state, anchor).min(transcript_len);
    let start = anchor_row.saturating_sub(desired);
    let end = start.saturating_add(capacity).min(transcript_len);
    Some(transcript_len.saturating_sub(end).min(maximum))
}

pub(super) fn resolved_scroll_from_bottom(
    state: &ShellState,
    transcript_len: usize,
    available: usize,
) -> usize {
    let maximum = max_scroll_for_available(transcript_len, available);
    let requested = state.scroll_from_bottom.get().min(maximum);
    let scroll = if state.follow_tail {
        0
    } else {
        anchored_scroll_from_bottom(state, transcript_len, available, maximum).unwrap_or(requested)
    };
    state.scroll_from_bottom.set(scroll);
    scroll
}

fn transcript_viewport_lines(
    state: &ShellState,
    width: u16,
    chrome: &ShellChrome,
) -> (Vec<String>, TranscriptViewport) {
    state.refresh_transcript_search(width);
    let transcript = transcript_lines(state, width);
    let viewport = TranscriptViewport::new(chrome, &transcript, true);
    state.reveal_transcript_search(viewport.total_rows, viewport.available);
    let scroll = viewport.resolve_scroll(state);
    let window = viewport.window(scroll);
    let Range { start, end } = viewport.history_window(scroll);
    // An image cut by either edge of the viewport is placed only for its
    // visible rows. Kitty-protocol terminals (Ghostty, Kitty, WezTerm) draw a
    // placement over text at full height, so an uncropped one covered the
    // scroll notice, composer and status bar below the transcript.
    #[cfg(test)]
    super::fullscreen_work_tests::record(|work| {
        work.bytes_cloned += transcript[start..end]
            .iter()
            .map(String::len)
            .sum::<usize>();
    });
    let mut lines = sexy_tui_rs::images::crop_anchors_to_window(&transcript, start, end);
    state.decorate_transcript_search(&mut lines, start);
    super::transcript_selection::decorate_selection(state, &mut lines, start);
    if !state.follow_tail {
        capture_viewport_anchor(state, start, end);
    } else {
        state.viewport_anchor.set(None);
    }
    if viewport.activity_start > transcript.len() && window.contains(&transcript.len()) {
        lines.push(String::new());
    }
    lines.extend_from_slice(
        &chrome.working[window.start.saturating_sub(viewport.activity_start)
            ..window.end.saturating_sub(viewport.activity_start)],
    );
    (lines, viewport)
}

pub(super) fn render_shell_viewport_at(
    state: &ShellState,
    width: u16,
    now: Instant,
) -> Vec<String> {
    let _stage = sexy_tui_rs::render_metrics::Span::new(2);
    let mut chrome = shell_chrome(state, width, now);
    let (mut lines, viewport) = if state.overlay.is_some() {
        (
            overlay_lines(state, width, chrome.transcript_rows),
            TranscriptViewport::new(&chrome, &[], false),
        )
    } else {
        let (lines, viewport) = transcript_viewport_lines(state, width, &chrome);
        // Keep the dock's allocation intact; only change which rows can scroll.
        chrome.transcript_rows = viewport.available;
        chrome.working.clear();
        (lines, viewport)
    };
    state.decorate_transcript_navigation(&mut lines, width, &chrome, viewport, now);
    #[cfg(test)]
    super::fullscreen_work_tests::record(|work| {
        work.cells_rendered += lines
            .iter()
            .map(|line| sexy_tui_rs::visible_width(line))
            .sum::<usize>();
    });
    let transcript_rows = chrome.transcript_rows;
    append_viewport_chrome(&mut lines, chrome);
    state.decorate_copy_notice(&mut lines, transcript_rows, width, now);
    lines
}

pub(super) fn render_shell_viewport_update(
    state: &ShellState,
    width: u16,
    now: Instant,
    frame: &mut ShellFrameState,
) -> FrameUpdate {
    let repaint_theme = frame.initialized && frame.theme_epoch != state.theme_epoch;
    let resized = frame.initialized
        && (frame.width != width
            || frame.height != state.size.1
            || frame.resize_epoch != state.resize_epoch);
    let entering_application_viewport = frame.initialized && !frame.application_viewport;
    frame.initialized = true;
    frame.width = width;
    frame.height = state.size.1;
    frame.resize_epoch = state.resize_epoch;
    frame.theme_epoch = state.theme_epoch;
    frame.transcript_epoch = state.transcript_epoch;
    frame.verbose_tools = state.verbose_tools;
    frame.application_viewport = true;
    FrameUpdate {
        stable_prefix: 0,
        replacement: render_shell_viewport_at(state, width, now),
        pinned: None,
        resize_replay: None,
        reanchor_viewport: repaint_theme || resized || entering_application_viewport,
        rebuild_scrollback: false,
    }
}

#[cfg(test)]
mod tests {
    use super::wrap_overlay_text;

    #[test]
    fn scroll_hint_keeps_transcript_capacity_and_first_row_motion_stable() {
        for available in [0, 1, 2, 3, 20] {
            let live = super::transcript_viewport_capacity(available, false);
            let scrolled = super::transcript_viewport_capacity(available, true);
            assert_eq!(live, available.saturating_sub(1));
            assert_eq!(scrolled, live, "scroll hint must reuse the breathing row");
            if live > 0 {
                let total = 100usize;
                let live_start = total - live;
                let scrolled_start = total - 1 - scrolled;
                assert_eq!(scrolled_start + 1, live_start);
                assert_eq!(
                    super::max_scroll_for_available(total, available),
                    total - live
                );
            }
        }
    }

    #[test]
    fn overlay_truecolor_does_not_leak_a_background_to_following_rows() {
        let theme = crate::tui::theme::test_theme();
        let selected = theme.rgb_fg((22, 135, 107), "selected");
        // A truecolor channel can share the number of an SGR code. It must remain an
        // RGB component rather than becoming a bright-white background SGR.
        assert!(selected.contains(";107m"));

        let wrapped = wrap_overlay_text(&format!("{selected}\nnext row"), 80);
        assert_eq!(wrapped.len(), 2);
        assert!(wrapped[0].contains("selected"));
        assert!(wrapped[1].contains("next row"));
        assert!(!wrapped[1].contains("\x1b[107m"));
    }
}
