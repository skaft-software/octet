# octet TUI architecture

**Status:** Current implementation contract.

The interactive frontend owns terminal setup/restoration and presentation only;
`Agent` remains the sole model/tool runtime. The companion
[presentation contract](octet-presentation.md) defines the visual hierarchy,
approval, and terminal-outcome semantics shared by these mechanics. The
[ordinary command and picker surface contract](octet-command-picker-surfaces.md)
defines the transient discovery, selection, read-only report, status, and action
vocabulary that uses that hierarchy without adding a second TUI.

## Terminal guarantees

- The interactive frontend defaults to fullscreen (alternate screen), with
  `auto` mouse capture and a bounded semantic viewport. Inline is an explicit
  primary-screen surface: uncaptured inline sessions use the complete logical-frame
  renderer, whose first frame writes every materialized row and whose pure appends
  flow naturally into terminal scrollback. Dimension changes and canonical mutations
  above that viewport clear and replay the complete canonical frame. PageUp transfers
  inline rendering to the bounded application-owned viewport; explicit `--mouse app`
  selects it from startup. That viewport is separate from complete native history.
- Auto, Light, and Dark use the compiled default layout. Auto adapts to the
  detected terminal background; Light and Dark explicitly select contrast. All
  retain model-aware accents and semantic status colours. Named file loading
  follows the bounded [theme loader](../themes.md).
- Raw mode, bracketed paste, keyboard enhancements, and mouse reporting are
  enabled only when supported and restored idempotently. Every
  interactive frame is bracketed by CSI 2026 synchronized-output markers;
  terminals that do not implement the private mode ignore it, while octet's
  backend still uses the markers to batch each frame into one flush. octet's
  composer uses a positioned hardware cursor; every renderer construction
  explicitly keeps that cursor visible.
- `auto` captures fullscreen wheel navigation and selection, but leaves inline
  gestures terminal-owned. `terminal` and `off` never capture; `app` always does.
  Live screen switches reapply that policy and revoke old pointer geometry and
  gestures. Native Tern keeps ANSI capture off. Keyboard viewport ownership does
  not depend on capture. Capture resets inherited 1016 pixel and 1007 alternate-scroll modes
  before enabling 1000/1002/1003/1006 cell reports. Touchpad bursts retain every
  decoded event; no second mouse parser or per-frame wheel replacement exists.
  Portable protocols do not report a user's native scrollback offset, so
  uncaptured wheel history remains terminal-owned.
- Redirected, unknown, or explicitly plain terminals use the chronological
  fallback without cursor-control sequences.
- Unix foreground input has one synchronous byte reader and one decoder in
  `terminal_input/{raw,codec,parse}.rs`; the parser is vendored from crossterm.
  Windows retains crossterm's console reader. An optional Unix readiness
  descriptor wakes input without reading: tty stdin is duplicated close-on-exec
  without changing shared file-status flags; redirected stdin uses a separate
  `/dev/tty` open. Cede and cancellation retain byte ownership. A 10 ms fallback
  still handles signals, internal events and unsupported notifiers.
- Provider, tool, and user text is sanitized before terminal output.
- Rendering never relies on color alone; no-color and ANSI-16 paths preserve
  structure.
- The generic renderer crate enforces `#![forbid(unsafe_code)]`; OS-specific
  terminal setup remains isolated in octet's terminal boundary.
- Raw ANSI diagnostics are disabled by default. `OCTET_TUI_WRITE_LOG` enables an
  exact backend-byte capture to an explicit file or a unique file in an existing
  directory; these traces are sensitive because they include displayed content.

## Startup identity

Routine startup phases are silent, including session lookup, replay, and fork
preparation on fresh, continued, resumed, and forked launches. Saved-session I/O
uses the silent lifecycle input owner; a fresh launch resolves configuration
inline without cloning the full config or dispatching a replay worker. The
composer remains editable until the atomic ready frame installs history and
identity. Setup/selection panels and actionable errors keep their normal owners;
quiet startup does not suppress cancellation or shutdown diagnostics. Scoped
`--models` discovery and explicit session selection also use that input owner.
An existing `--session-id` keeps its saved model unless a model is explicitly
selected; scope order alone does not overwrite it.

The working directory appears only in the footer, not again in the splash.
The compiled-default splash places `octet  v<version>` beside the canonical
8×2 byte mark, with `<access> · /changelog` directly below. It omits exit help
and duplicate “what's new” copy. Narrow layouts stack bounded details below the
mark; very short panes retain identity and permission state without a logo.
Custom themes retain their geometry and styling; a custom header replaces the
entire splash, including its click target. Placeholder and painted rows share
the same width and height decisions.
The footer, not the splash, owns the current model/reasoning row. Full access is a
warning-class permission mode, not an ordinary failure.

The eight-bar byte mark retains its model-blended static gradient on true-colour
terminals. ANSI256 and ANSI16 instead use one
background-balanced model accent uniformly across all bars, without brightening
animation. With no model accent, the theme's model accent is used. Explicit
custom splash colours keep precedence; no-colour output uses terminal-default
foreground. Pane-height budgeting reserves the composer and gap; very short
cards prioritize identity, setup, and permission state. The budget changes on
resize, not draft edits. The terminal background remains unchanged.
User-customized ANSI16 palettes can still affect actual contrast.

The compact native mark stays static until clicked, with its canonical glyphs,
colours and footprint unchanged at rest. A single click raises only the two short
bars: a quick eased squeeze, then a softer second blink, each holding closed for
80 ms and reopening more slowly. The right eye trails the left by 80 ms.
Partial-height blocks soften the motion within the existing upper eye cells;
the baseline and other six bars never move. Quicker clicks turn the pair of blinks
into a flutter without restarting either eye mid-blink. As clicks slow or stop,
the eyes ease back to their normal tempo and finish the current pair. There are
no idle blinks.
The existing 2.2-second highlight sweep accompanies it. Faster clicks also spin
a left-to-right rainbow faster (at most three revolutions per second). The
rainbow blends in without jumping in hue or intensity at a click, then slows and
fades back to the normal palette; explicitly themed splash colours keep their hue. This is
truecolor, animation-enabled decoration only. The existing scheduler owns the click reaction
clock; there is no idle animation timer. Painted-frame geometry fences clicks; hidden,
replaced, resized or historical marks stop animating. Terminal-owned uncaptured
inline output and native Tern retain static marks. No extension animation API
is introduced.

Interactive startup performs one best-effort newer-stable-release check outside
the input and renderer loops, skipped in offline mode and cancelled on exit.
A newer release replaces the changelog hint beside the access label in the
compiled-default splash, without adding a row:
`↑ v<VERSION> available · run` followed by `octet update` rendered as Markdown
inline code. Both hints use bounded compact/ASCII fallbacks; neither occupies a
full-width footer beneath the logo. If conversation history has already frozen
that prefix, the result becomes one UI-only rich live-tail notice instead of
forcing historical replay. Its action retains inline-code styling, while
semantic copy contains plain command text. Ordinary notices remain literal.
No update is installed automatically. The bundled current-version changelog
uses the same rich Markdown renderer in a scrollable report.

## Transcript and input

The transcript is semantic blocks rather than a terminal framebuffer. Wrapped
layouts are cached per block and width, and streaming invalidates only changed
blocks, but the root component presents the complete materialized logical frame
to `sexy-tui-rs` on every interactive render. Removing a transient tail
status truncates only that block's cached rows and metadata when rendered, or
keeps the existing cache prefix when the status has not received a frame, so
admitting the next tool does not reconstruct historical Markdown while holding
the shared shell state. The terminal renderer retains
`previousLines`, logical cursor, hardware cursor, maximum working height, and
previous viewport-top state. It finds the first and last changed physical rows,
repaints only that range when it remains addressable, and uses bottom-row CRLF
appends to let new rows enter native scrollback.

An ordinary trailing pending tool now has a height-bounded **live preview**:
its intent and newest progress remain on the addressable screen, with an explicit
`result pending` omission marker when space permits. This projection does not
truncate the semantic/source cache. On completion it is replaced by the canonical
result under the normal disclosure policy, which can then enter saved history
exactly once. Octet disables shrink-triggered clearing for its renderer; the generic
renderer retains its own shrink policy. Optional dot/shimmer/timer ticks do not invalidate
headings already above the native live-screen seam.

An active roster never clips subsequent unrelated conversation: only an ordinary
trailing pending tool may use the bounded preview. Genuine historical roster
updates change the canonical transcript; changes above the old viewport rebuild
native history rather than leaving stale snapshots.

The deterministic shell/renderer/VT matrix tests fragmented table rows through
narrow/wide width and height changes and late-reference finalization. Continuous
VT regressions use the production renderer factory and check every saved and live
marker after height, width, and away-and-back resize, including coalesced output
and historical insertion. Height-only layout reuse and threaded semantic anchors
retain separate coverage. Repeated no-change frames remain quiet; source/copy
remain authoritative. Generic renderer replay and optional preservation tests
are library evidence, not product preservation guarantees. These tests model
emitted VT, not physical emulator reflow, paint, or native selection.

Concurrent tools, aggregate outcomes, retrospective Markdown, and retry rollback
can revise content already in saved history. Portable cursor addressing cannot
replace those saved rows, so octet restores the v0.8.1 canonical clear/replay
policy. Structural repairs emit `ED 2` and `ED 3`, replay the complete frame, and
restore Kitty placements and the composer cursor inside one synchronized frame.
Overlays and disclosure use the same changed-row rules; visible changes alone do
not force replay. The generic renderer still offers
`TUI::set_preserve_scrollback(true)` for emitted snapshots, but octet does not
enable it. Complete replay scales wire bytes and replay-output allocation with
history and can reset a native reader's position; no constant live-grid repair
bound is claimed. Initial paint and normal append still emit the complete native
document; terminal-owned resume does not become tail-only.

Maintainer-reported Terminal.app, Ghostty and Ghostty → SSH acceptance preceded
0.7.4 publication, but later regressions showed that acceptance of one journey
does not qualify every reader/selection path.

Resize requests settle after 75 ms of quiet, with a 150 ms maximum delay. Composer
edits and readiness changes bypass that delay. A changed resize epoch forces
canonical replay, including away-and-back geometry when final dimensions match
the old frame, and fences stale receipts. Final and suspend flushes also honor
pending resize epochs. Height-only changes reuse wrapped transcript rows; width
changes still reflow canonical layout. No total-history-independent CPU or memory bound is
claimed for width reflow or canonical frame materialization.

Clear-and-replay applies only once an inline renderer has painted the primary
screen. Before that, including `--tui-mode inline` replacing the default
fullscreen renderer at launch, saved lines are the user's shell history and stay.

Default terminal-owned resume materializes the complete active branch before it
is rendered, because terminal scrollback cannot prepend a deferred prefix later.
Explicit application-owned mode may retain the bounded tail-first hydration
optimization: semantic PageUp, selection, or copy can materialize older rows in
that mode without claiming they already exist in native history.
Application-owned mode—selected at startup by `--mouse app` or claimed by
PageUp—uses `follow_tail` plus a monotonic transcript commit ID, semantic copy
text offset/affinity, visual fallback, and desired screen row to select one
bounded viewport. A threaded visual receipt is promoted to a text position using
the renderer's old content width before accepting the next model or reflowing;
padding/separator rows search within the old viewport for semantic text.
For Markdown answers the anchor also keeps the source offset: source only grows
while streaming, but a late link definition lengthens displayed text above the
reader, so a displayed-text offset alone would move them.
`scroll_from_bottom` remains only the cheap navigation delta;
the semantic anchor rebases it after growth, contraction, deferred-history
prepends, and width/height changes. Scrolling above the tail keeps semantic rows
fixed while one Markdown block continues to grow, increments the new-output
state, and exposes one centered `[ ↓ Jump · M new ]` control on the
reserved breathing row, immediately above the pinned chrome. Its row and the
transcript capacity stay fixed, including at the oldest history row; at the live
tail that row is blank. The noun-free `1 new` / `2 new` counter appears only when
nonzero and fits; it drops before the primary label clips in tiny panes. No
keyboard instruction competes with the button label. PageDown and the existing
Ctrl+End/configured bottom binding keep their normal behavior.

The control uses the theme's accented, bold `scroll_hint` role, with underline
on reported hover; explicit role overrides remain authoritative. Brackets and
Unicode/ASCII arrow/separator fallbacks keep it recognizable without color.
Only the painted button cells (including brackets and inner padding) are clickable,
using the last completed frame's button rectangle for both hover and left press.
The button, scrollbar and search controls share the painted pointer receipt.
Transcript generations may advance before input or during a terminal write without
invalidating their hit targets; genuine layout changes and exclusive input owners
still revoke them. Surrounding blank cells and transcript text retain ordinary
selection behavior.
Transcript count nouns use singular at one (`1 queued row hidden`, `1 output row
hidden`) and plural at zero or multiple.

Terminal-owned modes retain native selection and ordinary append scrollback,
but octet cannot observe or freeze a reader's native position. Complete canonical
rebuilds can reset that position; the terminal still owns native reflow,
selection, and wheel-offset behavior. Semantic copy retains stable coordinates
in either renderer;
application-owned drag selection is available only while mouse capture is
enabled. Terminal-owned resume eagerly loads the complete active branch;
application-owned resume loads a bounded tail and materializes older blocks when
semantic navigation or selection reaches them.

Threaded pointer hit-testing consumes the completed renderer's bounded visible
copy-row receipt, never the frontend's layout cache. The receipt fences source,
size, disclosure, chrome and viewport intent, not visual-to-semantic anchor
representation; anchor promotion without input feedback cannot invalidate the
same painted cells. The scroll-delta fence is rebased only when semantic feedback
is accepted, so unrelated input cannot discard a valid receipt after tail growth.
Scrollbar, search-button and Jump hit targets travel with that
completed-frame receipt, never a current transcript-cache generation. Pending
output does not disable hover, presses or drag capture. Search visibility also
fences the layout. Search-result feedback retains the full input/render revision
fence so newer query or navigation intent cannot flow backwards.
A captured scrollbar drag owns its own scrolling: it keeps
the bar's captured geometry across frames that differ only in scroll offset, and
releases it on the button release or on a genuine layout change (size, resize
epoch, theme, content width, disclosure, overlay, search, panel). A fresh press
still waits for the frame that names its cell. The same rule lets a selection
dragged past either edge keep scrolling, and keep extending its focus, between
paints instead of stalling at the first step.
Row-to-copy alignment is renderer-private as well. The renderer keeps one
alignment per block it laid out, fenced by the block's commit id and revision plus
width, surface geometry, theme epoch and disclosure. An unchanged block reuses it
in O(1), a block whose revision moved revalidates only the prefix that still
aligns, and a full layout invalidation drops the index. Pointer input in the
threaded mode still reads only the bounded per-frame receipt, so a whole-block
mapping never crosses to the input owner.
Interactive rich rows retain zero-width link metadata independently of terminal
OSC 8 support. The output adapter suppresses only unsupported OSC 8 envelopes,
including fragmented writes; capability reporting, painted geometry, HTTP(S)-only
activation and native Tern ownership remain unchanged. Plain rendering stays
escape-free.
Selection highlighting is a renderer-only inverse-video
projection over those source offsets. A release copies only a transcript-owned
press/drag, so chrome cannot recopy a stale selection. OSC 52 encodes once after
bounding the UTF-8 source to 49,152 bytes, writes a BEL-terminated 64 KiB maximum
base64 payload under the stdout lock, and leaves semantic/native copy complete.
Fullscreen selection painting intersects the selected block range with the visible
row window before projecting copy text. Ordinary anchor promotion checks its
retained block hint before searching identities. These avoid history-wide scans
on unchanged navigation; large individual block mappings and historical layout
mutations retain the boundaries described in the performance contract.

Held-key repeats are accepted only for text editing and navigation. One-shot
actions such as submit, panel confirmation, close, abort, and reasoning/summary expansion
require a fresh key press.

The composer supports multiline editing, bracketed paste, large-paste chips,
media attachments, dropped paths, gitignore-aware `@` completion, and Tab
completion for relative, parent, home-relative, and absolute path tokens.
Up/Down selects from a visible path or mention menu, whose bounded window follows
the selection; Tab inserts that result. With no visible menu or a cursor inside
the draft, arrows retain visual editor navigation.
Paste and attachment chips are ordinary text. The cursor moves through them and
every editing key (Backspace, Delete, word deletion, typing) changes their
characters one at a time, exactly like the surrounding text, in both the
terminal composer and the native Tern editor. A chip that is still intact when the
draft is submitted resolves to its payload; one that has been edited is plain
text and its payload is dropped. Undo restores an edited chip and its payload.
Ordinary bracketed text is not a chip.
Slash-command discovery, file mentions, and filesystem completion render inline
directly below the composer. While matches are visible, the suggestion surface
temporarily replaces the model and token status row; the status returns as soon
as completion closes. Matches use compact rows with action hints in a footer;
the active match and hint keys use the active model's adaptive accent, matching
picker focus and the composer without treating the focused item as provider
provenance.
Executable-extension status/header/footer contributions never occupy that row.
The default footer groups model, reasoning, context percentage/limit and cumulative
session cost on the left with semantic dot separators (ASCII fallback supported),
and right-aligns the workspace path. It abbreviates home to `~` and shortens or
omits the path first on narrow terminals. Active-run identity, estimated-context
markers, unavailable pricing and uncertain-cost subtotals retain their authority.
Read-only `/help`, `/status`, `/context`, `/cost`, and `/cache` reports use the
same title/purpose/status/footer vocabulary as ordinary pickers. They occupy a
temporary viewport surface rather than transcript history, start at their first
semantic body row, and support Up/Down, PageUp/PageDown, Home, and End scrolling;
Escape or Left returns to the composer.
Read-only reports and document panels can consume current renderer-prepared
navigation bounds before the completed-write receipt: terminal output can become
visible before the renderer publishes that receipt. The prepared-to-written
handoff is atomic with input, and refreshed-document anchoring cannot overwrite
newer navigation. Neither input path performs layout. Approval confirmation and
pointer hit-testing still require completed-frame receipts.
Generic presentation snapshots do not create persistent chrome. First-party
subagent activity occupies one mutable tool-like **Subagents** transcript block,
including between root turns. Its bold heading counts worker states and points
to `/subagents`; up to four active child lines show task and `↑input ↓output`
tokens, compacted with `K`/`M`/`B`/`T` suffixes. An inline
`/subagents stop all` heading hint is shown only for live activity. Input includes
uncached, cache-read, and cache-write usage; streamed
output estimates carry `~` until provider usage settles. Later parent output
is placed above this tail. Detail slots retain the live wave's peak used rows
(up to four child lines plus overflow), bounded by its current child count;
serial arrivals do not reserve unused membership slots. Settlement releases the
reservation and omits a summary identical to the previous roster for the same
workers. Replayed waits observe existing activity rather than opening another
wave. Consecutive padded roster bands share one spacing row. Active-event and
idle-watch deliveries share one host-revision watermark; cached extension
inspector projections cannot overwrite
native telemetry. Session hydration resets that ownership. Settlement fixes the
summary in place without per-worker notices. Ctrl+O retains disclosure; the
worker list exposes the complete roster, exact outcomes/reasons, model, tools,
cost, and read-only child
transcripts. Neither estimates nor UI refresh change billed usage or budgets.
Raw first-party orchestration calls/results, including errors, stay out of the
interactive transcript and semantic copy, live and on replay. This does not
change model-visible errors, durable results, accounting, ordinary tool/run
failures, or approval prompts. Native `DelegationUpdated` events feed the view;
no slash-command polling is needed. [Presentation contract](octet-presentation.md#information-layers).

Live child cost is added to the host-owned cumulative footer only until root
settlement persists matching `delegated_agent` usage records; idle rendering
therefore cannot count it twice.

Accepted steering waiting for the next model boundary and local queued
follow-ups share a compact pending-state hint above the composer. Each steering prompt previews only its first display row, with an ellipsis
for omitted text. Steering appears before follow-ups, in delivery order. The recall affordance is advertised only while at least one
queued entry is genuinely editable, so the hint never promises a recall that the
agent-side claim would refuse.

`/extensions` opens an interactive installed-bundle panel instead: Enter opens
the selected extension's options menu (its `menu/collect` answer, or one entry
per declared command), where setup and configuration actions live. Other typed
extension commands are not accepted; `/subagents` remains a separate runtime
surface and completion follows its first-party owner's live registration.
Actions run with live progress and in-place confirmation and input dialogs.
Bare `/subagents`, `list` and `status`, including during a run, open a
frontend-owned worker list; Up/Down moves
focus, Enter opens the selected bounded read-only transcript, Ctrl+X stops the
selected worker, and Escape or Left returns from the transcript to the list. While open, the same owner-bound status command reconciles the host's
authoritative worker state and publishes complete presentation revisions; the
frontend preserves focus by stable node ID and revalidates the latest typed
session reference immediately before opening. Transcript panels start at the
live tail and support arrow, PageUp/PageDown, Home, and End scrolling.
Directory completions retain their trailing separator so completion can continue
one level at a time, and whitespace in completed names is backslash-escaped.
Media is capability-gated at attachment time and remains ordered with text when
submitted. PDFs are not decoded or sent as multimodal
payloads: a dropped PDF receives a composer chip, but submission resolves that
chip to the file path as text so the model can inspect it with file tools.

The compiled default composer, transcript, and overlays share one horizontal
grid. Full-width rules and cards begin at terminal column 0, as do event and
prompt markers; primary text begins at column 2 and nested detail at column 4.
The composer leaves the terminal canvas unfilled and uses stable top and bottom
rules in the exact model-lab colour selected for the next prompt. Starting work
or changing draft content never recolours or animates them. Content rows carry
no side borders, so copied prompt text cannot include frame characters. Composer
height starts at one row and scales proportionally within a terminal-height cap.

Each submitted prompt persists its model-lab colour. The compiled default
uses it for the marker and content-hugging highlights on each wrapped text line,
including attachment labels; inline Markdown emphasis, code and links retain
their own styling within the highlight. The gutter, blank spacing, and
trailing cells keep the terminal canvas. Switching models cannot recolour historical prompts: it
only recolours the composer and future prompts. Custom cards/rails retain their
configured full-cell treatment. Fenced Markdown
code is borderless and uses the compiled default's terminal-adaptive shading.
Default tool/shell surfaces reserve a two-cell right gutter, reduced in tiny
panes, before wrapping headers and nested output. Their source and copy text are
unchanged; custom surfaces retain their configured geometry.
The unknown-profile fallback remains unpainted. Assistant prose and submitted
prompts use the available width after the gutter, including list/quote
indentation; technical blocks retain viewport width. Static and streaming
layouts share the same policy.

## Streaming presentation stability

Newlines are interpretation boundaries, not a blanket visibility gate. Ordinary
prose stays visible immediately. Ambiguous fence/info strings, closing fences,
structural delimiter lines, and incomplete table rows wait for classification;
raw input stays exact and semantic copy retains the withheld decoded text.
Completed inline code can disambiguate a possible backtick fence without LF.

Parser scheduling does not grant permission to replace a rich preview with raw
Markdown. Geometric discovery passes do not briefly collapse literal source
lines into soft-wrapped paragraphs. A rich paragraph exceeding its inline parse
budget keeps its interpreted prefix and appends a literal continuation until a
proven block boundary or canonical finalization. The compiled default sizes code
surfaces and table columns from the viewport, so a later longer cell/line does
not reshape earlier rows. Static and streaming rendering use the same geometry.

Complete source lines, stable semantic blocks, unchanged visual prefixes, and
native-history commits remain different boundaries. Finalization still produces
canonical Markdown; it can require a retrospective repaint. Very large tables
can fall back to literal complete rows beyond the mutable parser budget. These
policies reduce live churn, not establish that every Markdown boundary or native
reader journey is qualified. See [the performance contract](performance.md).

## Approval panels

Confirmation panels retain the request title, two immutable actions, and one
shared bounded consequence detail. The detail is rendered once, terminal-safe,
and capped at three rows. Short terminals reserve space for the selected action
before detail: when no action row is visible, Enter is ignored and the panel
stays open. Confirmation panels have no filter input or synthetic item count, so
arbitrary text cannot alter the decision set.

## Reasoning presentation

Every accepted run opens a `Working` row immediately. After the provider emits
an actual reasoning delta, collapsed reasoning uses a bold `Thinking` activity
label with a quieter model-adaptive shimmer than `Working`. A real semantic ATX
or standalone-bold heading occupies the aligned detail row with a subdued
`Ctrl+T` hint. In the default ANSI layout the hint stays on the detail row
when there is no heading; Working reserves that row without painting text.
The latest event's separator is the only blank row above the label. One blank
row follows the summary before the composer when space permits. Ordinary
body prose is never inferred as a label, and provider text is sanitized before
display. The shimmer uses a monotonic 80 ms clock on the renderer thread,
independent of semantic-event frequency. Late frames select the current phase
without replaying missed frames; coalescing has a fixed deadline so incoming
notifications cannot postpone painting indefinitely. Animation changes style
rather than text or geometry and invalidates only the active status block.
Native animation addressability is accepted after painting, not predicted from
pre-write transcript height. `TUI::rendered_viewport_top()` supplies the physical
seam; completed-frame geometry carries sparse active-heading offsets, and
`frame_written_at` applies them only after the current-geometry fence passes.
Differential shrink retains its physical seam; complete replay can move it
backwards. This prevents tall tool progress contracting to a short result from
misclassifying visible `Working` as offscreen and suppressing shimmer/timer wakes.
A production-factory regression checks self-waking animation without resize or
further semantic notifications.
The `Working` and `Thinking` labels share a foreground-only moving sweep, with
`Thinking` travelling a shallower luminance range. They also share one
monotonic status clock, so the sweep phase continues across the transition
instead of restarting or stalling: the two labels can neither shimmer
differently nor freeze mid-row. Retry, compaction, and the provider lifecycle
labels keep their timer without a sweep. The `Working` activity dot shares the
label sweep while the `Thinking` dot keeps its model colour. Both keep a solid
glyph. The known
Dark/Light TrueColor and ANSI256 physical field parks briefly after crossing
the label. Elapsed and countdown text update independently; grapheme clusters
stay intact. ANSI16, unknown-background, reduced-motion, and no-color paths
retain their compatibility/static behavior.
Before any model delta, an opted-in endpoint readiness update may temporarily
replace `Working` with `Provider queued`, `Loading Provider`, or `Provider
ready`, plus bounded sanitized detail. It reuses the active status block rather
than creating reasoning or transcript content. The first real model delta,
retry, compaction, and authoritative terminal outcome remove that endpoint
label; a completed provider turn restores generic `Working` while the run stays
active.

Visible assistant text does not prove that the owning run has settled. Exactly
one trailing `Working (<elapsed> · Esc to interrupt)` row remains while the run
is active, including after public text; its timer is measured from the latest
non-steering user prompt and refreshes every second. Tool admission replaces
that row with the tool lifecycle, and authoritative run settlement removes the
final activity row. Inline metadata uses the theme's ` · ` separator (` - `
in ASCII); `•` is reserved for event/list markers. Compaction uses `Compacting context`, while tool execution
retains its tool-specific lifecycle row. Expanded reasoning keeps the same grid
without an event-margin dot or a synthetic first-row bullet.

## Run outcomes

Both normal completion and completion with warnings use the success glyph
and `completed`; per-call failures remain in their own tool blocks.
An interruption remains warning-class; it is not painted as success or failure.

A failed run keeps the compact `failed · <duration>` lifecycle row and follows it
with the actionable error reason even while other disclosure remains collapsed.
The reason is credential-redacted at the inference request boundary, then
terminal-sanitized and capped at 4 KiB on a UTF-8 boundary by the TUI. It is
included in semantic transcript copy so it can be reported without recovering
raw provider envelopes or headers.

## Tool presentation

Tool calls expose deterministic intent and lifecycle rows. Default tool cards
with recorded timing end in a subdued `└ Took <duration>` row aligned with the
result elbow, after output/diff/media/error evidence and outside output preview
budgets. The theme's `tool_duration` template can restyle or hide it; unfinished
cards and older results without recorded timing never invent a duration.
Duration decoration is not copied as tool output. Live shell-tool cards use their
active event marker and the shared Working indicator without an extra status row.
Live ellipsis-only placeholders are hidden; completed literal ellipses remain
output. Local
`!` shell headings use `[running]`. No additional animation or clock is created. Event-margin dots
identify active collapsed reasoning, assistant responses, and tool or shell
execution, and every dot uses the same glyph footprint. The collapsed-reasoning
and activity dots keep a solid, fixed-size glyph. The `Working` dot shares its
label's phase and blinks as the sweep crosses it; the `Thinking` dot keeps its
model colour. `Working` and `Thinking` shimmer in the foreground where supported,
from that one shared clock; reduced-motion and no-color paths remain static.
Assistant-response dots remain steady; active tool and shell dots may pulse
through foreground and muted tones rather than changing size.
Successful completed event dots use green,
and failed tools use red. Raw protocol arguments and envelopes, unsanitized
failure evidence, and extension-rendered payloads remain internal
accountability/provenance data
and are excluded from transcript copy. For operational feedback, the TUI renders
bounded sanitized projections: search results use a muted tail, while retained
Bash/local-shell output uses a secondary readable foreground and edit/write
results use a bounded unified diff. A collapsed
failure retains one bounded actionable reason or explicit hidden-output count;
complete captured failure output stays available through global disclosure.
Omission metadata distinguishes a collapsible UI tail from bytes already
discarded by the tool capture.

Tool labels use the available header width while reserving a readable value
column (up to 16 cells, or half the inner width in small panes). Truncation stays
cell/grapheme-aware; selected-value, private-argument disclosure, and semantic
copy rules do not change. Tool values begin two cells after their labels (with a
six-cell minimum for short names), avoiding a wide dead column while keeping
each wrapped header's value column fixed. Computer-use labels continue to omit
their shared `computer_use_` prefix to preserve the action name. A muted vertical `│` joins
each wrapped header row to the single `└` that begins its nested output, making
the output's ownership visible without adding another indentation level. The
`└` attaches to the first visibly nonblank result row, never a whitespace-only
or ANSI-style-only spacer under the command preview. Blank result rows retain
their height without a connector; later result rows keep the same text column.
The default stays at column 2 for the connector and column 4 for result text.

Bash and PowerShell headers wrap at whitespace where possible and hard-wrap
oversized words by terminal cell width without splitting graphemes. Collapsed
headers show up to twelve rendered command rows with an exact hidden-row count;
Ctrl+O reveals the complete retained command. All retained command/input and
output omissions use `hidden` and advertise `Ctrl+O`; compact widths use
`+N Ctrl+O`. Capture loss instead says `unavailable to expand` without promising
that discarded bytes can be recovered. Generic tool headers retain their
selected argument with newlines intact and use the same twelve-row preview, rather
than truncating at a fixed character count. Semantic copy preserves the full
sanitized input, never the raw argument envelope. Collapsed native tool output uses a deterministic head/marker/tail window after
sanitization and wrapping: Bash, exec, PowerShell and Codemode keep the first two
and last two nonblank visual rows in a five-row budget, with the omitted-middle
count and Ctrl+O on the middle row. Blank-only output rows do not consume that
preview; expanded Codemode retains them. No test-runner-specific summary is
inferred, so arbitrary literal output uses the same rule. Structured diffs retain
ten leading visual rows plus an omission hint: a head/tail split can detach a
wrapped addition/removal from its sign or hunk. This keeps changed-line styling
and capture-loss accounting coherent; Ctrl+O reveals the complete retained diff. Short output is not padded. Local-shell
output remains tail-only. The command is independent of the output budget.

Ctrl+O toggles the global disclosure mode for compaction, retained tool output,
Bash/local-shell output, and edit/write diffs. Retained reasoning keeps its own
Ctrl+T toggle, stored per block and carried to later traces, so neither key
overrides the other. `/verbose [on|off]` steers both. Expansion cannot recover capture bytes that the tool
already discarded.

Codemode renders its documented JavaScript `code` field with literal syntax
highlighting instead of flattening it into an extension-argument summary. ANSI
terse mode shows three wrapped source rows and an explicit hidden-row hint;
Ctrl+O reveals the complete source. Literal ANSI output uses the shared five-visual-row head/tail window and full
disclosure through the same toggle. The semantic Tern preview retains its five
source-line / 600-character cap and its existing full-output hint. Output is not interpreted as Markdown or an edit diff. Semantic copy
includes the complete sanitized script, not argument envelopes, output or preview
hints. Disclosure-sensitive Codemode blocks remain atomic at history commits.
Native Tern uses its own semantic code/queued-input chrome; see [Tern](../tern.md).

Final structured tool results remain provider-visible and persisted when the
agent protocol requires them to continue a tool turn. This is operational
model context, not a TUI disclosure channel. Live `ToolProgress` is ephemeral
and is not persisted or sent to the model. Replaceable progress decorations
occupy one cell-width-clipped row regardless of phase-label length; append-only
status/output retains its normal wrapped preview. Terminal-gate action receipts
are bounded accountability input to the gate checker only, not ordinary model
context.

## Sessions and resources

The session resume panel opens with current-workspace sessions and can lazily
switch to all workspace directories. It supports fuzzy, quoted-phrase, and
`re:` regular-expression filtering; recent, title, and message-count ordering;
named-only filtering; optional path details; pinned/fork/current markers;
recoverable trash; and in-place renaming. Cross-workspace rows are browseable
but cannot be resumed into a differently scoped live App. Responsive picker
geometry uses the same column-0 marker, column-2 primary text, and column-4
detail grid as the composer and transcript: narrow terminals use compact rows,
regular widths stack title and subdued metadata, and widths of at least 112
columns may return to side-by-side columns. Selection and active scope controls
use the active model's adaptive accent and preserve focus by semantic item index
across filtering and resize.

`/fork` opens a bounded active-branch user-message picker, including a
whole-conversation head row, and restores the selected prompt into the new
composer. `/clone` copies the active head without opening a picker. Both create
provenance metadata before the ordinary idle-boundary session rebuild.

The durable connector tree presents entry IDs and kinds deterministically (`sessions
inspect` on the command line; the withdrawn `/tree` overlay used the same renderer).
It marks every ancestor on the selected branch with `+`, the exact durable head
with `*`, and keeps abandoned forks visible. `/reload` recomposes AGENTS
instructions, rescans skills and prompts, and rebuilds the Agent only at an idle
boundary.

Model selection is available through a picker or direct `/model <id>`. Each
model-picker opening starts at the first selectable result; `(current)` remains
an annotation, not an instruction to scroll into the middle of the catalog.
Successful model/thinking changes update stable status without an extra transcript
success notice. Queued acknowledgements and failure diagnostics remain visible.
The picker groups providers alphabetically, then models alphabetically within each
provider. Provider names appear once as non-selectable headings; aligned model
metadata is limited to input/output price, context window, and vision/audio
support. Tool and reasoning support are omitted from these rows. Thinking
choices preserve the active model's exact supported set and are ordered from
lowest to highest; Shift+Tab wraps from the last choice to the first.

The context composition bar is ordered left-to-right by semantic model-input
order: earliest framing at the left, chronological conversation and pending
adjustments in the middle, and output reserve/remaining capacity at the right.
Every displayed component owns a distinct colour, and a category already
accounted for by its actual owner is not duplicated as a decorative slice.

`/extensions` lists managed executable bundles only. Enter updates only the
selected name in the user config's `enabled_extensions`, never trust, then
rebuilds the Agent and extension host at the idle boundary so enable and disable
take effect immediately. A project or explicit definition shadowing the managed
global bundle is visible but not toggleable from this menu. If project,
environment, or command-line activation participates in the effective list, the
menu is read-only rather than claiming a user-config edit will survive the next
launch; project precedence is rechecked at action time. Enabled-but-unavailable
bundles remain disable-only, while source-changing trust, tool collisions, and
explicit required-tool removal fail closed.

## Presentation verification

Focused frame tests render the durable prompt, terminal outcome, composer, and
shared geometry at short (`46×8`), regular (`80×24`), and wide (`120×40`)
sizes, asserting that every row remains within the terminal width. Separate
regressions prove that an invisible approval action cannot be confirmed,
approval detail remains retained and rendered, and collapsed failures keep a
bounded actionable reason.

## One terminal owner and composer slot

Octet/sexy-tui-rs alone owns terminal IO, the frame, transcript, chrome, status,
queue indicators and slash popup. `view/composer_slot.rs` describes the single
slot occupied by either the native editor or an extension editor projection.
A Pi component computes lines extension-side; those cached lines replace only
composer rows, never the whole screen. The surrounding native suggestions and
footer remain independently laid out. Explicit fullscreen views retain their
separate fullscreen placement and Ctrl+G rescue; editor mounts never do.

The input policy resolves native reserved actions and user keybinding precedence,
then the open native slash popup, before the slot editor receives editing input.
Terminal consumers run between host policy and the editor, not ahead of
submit/cancel/close. The one raw-input stream probes the same read-only grammar
against current shell state and resolved bindings, including session overrides
and reloads; it never performs action dispatch. Native transcript search owns its
query while open. Ctrl+G is reserved only for fullscreen rescue, not while an
editor occupies the composer slot. Command registration combines native commands and executable
extension contributions (including Pi); native names retain precedence and
later collisions receive the owner's namespace. Public names are translated back
to registered names only at the owner-fenced command dispatcher.

The extension editor acknowledges completed keys/pastes using the existing
`composer/set` mount/input/checkpoint fence. Native admission reads the expanded
checkpoint draft, so slash commands, busy steering and follow-ups use the ordinary
idle/active input path. Draft-sensitive actions wait for all issued editor input
and any accepted clear to be acknowledged; later keys/pastes retain terminal
order in a mount-fenced queue (128 events, 256 KiB paste bytes). Clear, cancel and
close remain immediate, and retirement discards the buffered events rather than
replaying them into the replacement. No separate reverse submission RPC remains. Host text
decisions (completion, accepted clear, restore, clipboard paste) use
`ui/editor-text`; unchanged refused drafts do not reset paste payloads or undo.
An empty clear receipt can finish after an admitted command opens a panel, without
authorizing unrelated panel writes. Closing/crashing/reloading the component
reveals the last acknowledged native recovery draft without replaying raw keys.

pi-tui remains an extension-side library for Text, Box, Markdown, SelectList,
width helpers and other components. Its public `Editor` export is instead the
adapter's synchronous native facade, shared with `CustomEditor`; it inherits no
Pi editing model. Each admitted surface owns a bounded Rust `EditorService`
using sexy-tui-rs `TextEditor`. Rust owns text, caret, undo/redo, history, paste
recovery and autocomplete query/menu selection; JS retains styles, component
hooks and provider callback handles. Rendering still consumes cached lines,
never synchronous JS calls from the native renderer.

The mounted facade binds its opaque primary editor handle. Recovery checkpoints
read that native model's actual caret, rather than moving the mirror to the end
of every draft. Registry argument queries, display and acceptance additionally
fence the mount, editor handle and native revision. The native popup owns Up/Down
and Tab before component hooks/terminal consumers; its accepted edit reaches the
same native model and preserves text after the caret. Component-local command
menus are suppressed, while symbol/attachment providers retain their library
role. A clear, caret change or retirement invalidates outstanding results.

The immutable Pi 1.0.2 Editor/history corpus runs the actual facade against the
compiled production service, with separate real App/adapter ownership and
registry acceptance. See [the corpus fixture](../../extensions/octet-pi-compat/test/pi-v1.0.2/README.md)
and [the wire contract](../extensions/remote-ui.md) for reproduction, ownership
and bounds; this does not qualify every Pi API or arbitrary editor override.

## Active-run controls

- Ctrl+S queues a local, typed follow-up. Normal completion arms exactly one FIFO
  dispatch through the idle prompt owner after the old Run and children settle.
  Session switches park local follow-ups by session path. Returning restores the
  drafts without carrying over dispatch authorization.
- Enter admits live steering to RunControl at the next model boundary. Its
  pending display is removed only by the durable delivery acknowledgement;
  undelivered steering is restored on settlement.
- Option+Up/Alt+Up recalls the newest editable pending message — an
  Enter-submitted follow-up or a Ctrl+S steering entry — into an empty composer,
  preserving attachment/paste payloads. Recall of steering is arbitrated by the
  submission's own receipt, not by the delayed delivery event: it succeeds only
  before the agent claims that input for persistence, and releases the reserved
  control budget when it wins. A refused recall leaves the entry queued for its
  FIFO delivery projection. Sticky `/answer` input is deliberately not
  retractable because it changes the run's tool policy. The chord neither
  interrupts nor submits, and never overwrites a draft.
- Shift+Tab advances immediately from the displayed reasoning selection through
  the active model's exact supported levels in canonical low-to-high order and
  wraps. During a qualified active Responses run, each press advances from the
  latest local selection and repaints the footer immediately; superseded unsent
  control updates and adjacent preference writes coalesce. Preference I/O waits
  for the idle boundary. The queued label is local state, not provider
  acknowledgement. Routes without live reasoning updates retain the presses as
  ordered idle actions.
- Escape closes the current panel/overlay/slash popup first. At the active
  composer it interrupts and arms queued dispatch only after authoritative
  aborted settlement; it never sends the unqueued draft. Repeated Escape while
  settling cannot arm dispatch after a plain cancellation.
- Ctrl+C first clears a nonempty draft; with an empty draft it interrupts without
  dispatch, and requests a coordinated close while idle. An abort revokes any
  earlier Escape dispatch.
  Failure, max-turn limits, stream loss, and
  close do not automatically retry queued prompts; local entries remain editable.
- Auto-dispatched prompts use normal composition and persistence, but are never
  reinterpreted as delayed `!` shell commands. A failed submission restores its
  chips alongside any newer draft instead of overwriting that draft.
- Ctrl+D requests a coordinated close from every input owner, including
  pickers, tool prompts, lifecycle waits, and local shell commands. Active work
  is aborted and settled before the process exits.
- Safe presentation commands execute immediately. During an active run,
  `/subagents`, `list` and `status` open the live worker list; Ctrl+X there and
  `/subagents stop <name-or-id|all>` use the registered, owner-bound first-party
  stop queue. Other worker operations and extension management queue until idle;
  arbitrary extension commands do not gain active-run admission. Input and run events remain responsive, and
  a stop acknowledgement does not claim terminal worker settlement.
- Model, reasoning, session, compaction, and reload work is queued in
  order and applied after the active `Run` releases its Agent borrow.

## Interrupted inference presentation

`RecoveredOutput` text is displayed as a separate notice saying that octet
stopped before the last answer finished, not as this answer. Recovered reasoning
is not displayed. A failed turn resumes as "This turn failed before it finished.";
the note stored for the model is never shown as a reply. Recovered output does not
feed current output deltas, token-speed counters, provider replay, or accounting.

`ProviderRetry` invalidates every model block owned by the unfinished attempt,
including reasoning already closed when public text began. Ownership uses stable
transcript identities, not a suffix boundary: independently arriving notices and
worker activity survive removal, with selection, active indices, and layout
caches rebased through the ordinary removal path. `TurnFinished` releases that
ownership at the accepted assistant boundary. Generated media is not inserted
provisionally by the interactive event consumer, so a rejected media payload
cannot enter disclosure or copy.

`ProviderWaitingForNetwork` updates that activity without rolling back output:
a definitely pre-send failure has no new provisional answer to discard. It shows
`Waiting for network` and an attempt count without inventing a finite denominator.

Retry activity is one typed, presentation-only record on the mutable `Working`
row. Repeated retries replace it rather than appending causes to the transcript.
Its countdown derives from the observed backoff; once the delay elapses it says
`Retrying`, not an invented provider deadline. While retry state is present, the interrupt hint
remains but the run-elapsed suffix is omitted, even after the countdown expires.
The countdown still uses the existing one-second refresh cadence.
`TurnStarted`, meaningful output,
compaction/tool transitions, cancellation admission, and settlement end that
backoff presentation. Raw causes remain with the event/diagnostic consumers;
print, plain, and RPC output retain their existing contracts. Removing rejected
output already above the native viewport clears and replays the canonical
transcript. Quiet notices do not promise an undisturbed native scrollback
position.

API waiting is independently scheduled from animation: the real renderer thread
wakes for status shimmer at 80 ms, elapsed time at one-second boundaries, and
resize polling at 100 ms, without a busy frame loop. The gated-loopback PTY
regression (`real_octet_held_api_wait_pty_contract`) exercises held ordinary and
manual-compaction requests, actual ANSI style changes, keyboard echo and resize,
500 ms input/cancellation budgets, static no-color motion, and bounded idle and
active frame counts. The interactive driver fixtures separately cover delayed
success, timeout, transport failure, and cancellation. These deterministic
fixtures do not establish the cause of every reported freeze. The production
threaded renderer releases semantic shell ownership before private layout and
terminal writes, but publication capture still uses the shared shell mutex.
Independent control admission does not guarantee visible echo while the renderer
or terminal is blocked; real-terminal/live-provider and long-duration soak
qualification remain separate.
