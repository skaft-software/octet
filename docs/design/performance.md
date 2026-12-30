# Performance and measurement contract

This reference describes implementation boundaries and measurement semantics,
not a published speed ranking.

## Product promise

**Stay responsive as the work grows.** A long conversation, fast model, busy
tool, or optional extension should not make typing, reading, or stopping feel
unpredictable. Prefer a small, explainable critical path over a flattering empty
startup number.

The architectural idea is to preserve knowledge of completed work across
boundaries: provider deltas, committed Markdown, cached layout, stable terminal
rows, and durable session entries. A downstream consumer should not reconstruct
or rescan an unchanged prefix just to discover that it is unchanged.

## Current implementation boundary

The renderer carries append-local scanning/literal-preview work into eligible
plain/open-code row layout and skips unused commit metadata on the default
renderer path. Telemetry distinguishes answer and reasoning deltas, and a
credential-free renderer replay driver measures bounded synthetic workloads.
Tool effects occur only after the required persistence and admission boundaries.

Eligible open-code previews now expand tabs and sanitize character-local controls
incrementally, retaining column state and the last grapheme. Expanded reasoning
uses the assistant suffix-update path; tool-result hydration indexes pending calls
once per batch instead of scanning the transcript for each result. These are
work-reduction changes, not measured end-to-end latency claims.

The same pass polls RPC control admission alongside the run, constructs JSON-mode
deltas without discarded cumulative snapshots, and bounds retained RPC tool
progress to 64 KiB (authoritative results remain unchanged). Provider work removes
repeated argument decoding/prefix copying and adds a 64 MiB serialized-event
queue budget to Responses WebSockets; this is not an exact parsed-JSON heap cap.
Bash spills stop storing after 16 MiB per stream while still draining pipes.
Active and completed spills share a 64 MiB / 32-file owner budget with oldest-first
expiry and lifecycle cleanup; bounded blocking capture workers keep disk work
off the async path. Undo and redo each retain at most 64 snapshots / 4 MiB.
Fleet restart summaries share the existing 256 KiB roster budget, preserving full
committed answers in child sessions.

Responses replay projections and opaque-item capacity estimates advance over
new suffixes and invalidate on route/branch changes; final request encoding still
materializes full input. Accepted run controls hold their 64-input / 64-MiB
reservations through delivery or termination, with explicit admission failure
and independent abort. Those bytes measure retained logical payload, not RSS.
Prospective extension catalogs share a 4-MiB input/output-schema budget and
feature checks no longer clone negotiated catalogs.

Session catalog maintenance uses targeted lookups and 32-summary batches.
Entry reconciliation streams directory entries without sorting and batches up to
32 changed sessions with an 8-MiB projection target. It still enumerates/stats
workspace transcripts on each search: directory mtime alone cannot safely detect
in-place edits, and no cross-process change feed is claimed. Maintained gram
cardinalities select rare postings without query-time posting counts. Each
session has a 524,288-posting quota; overflow sessions retain the complete existing
bounded text projection and use substring-scan fallback. The quota bounds logical
posting rows, not SQLite file bytes or free pages; overflow searches can be slower.
SQLite residency remains bounded.

Search projection consumes JSONL without constructing complete lines or JSON
values. A 64-KiB input buffer and 12-byte scalar staging validate string suffixes
even when discarded; non-ID strings forward at most 512 Unicode scalars to the
projection deserializer. Existing file/record limits and malformed-line recovery
are retained, without new record-size or ID restrictions. Exact entry IDs still
require output-sized memory; this is not a total process-memory bound.

Optional JSONL telemetry uses an ordered off-path writer with 256-record / 1-MiB
admission and observable loss/failure; it is not an accounting authority. See
[telemetry](../telemetry.md) for drain boundaries.

Ephemeral accounting retains its locked, fsynced ledger as authority. A disposable
private SQLite ID/offset index avoids warm whole-ledger parsing on Unix; ledger
identity/size/mtime/ctime changes cause a streaming rebuild. Other platforms use
the conservative streaming path. The cache is published after ledger durability,
and duplicate receipts are checked against the authoritative record. This is
not protection against external mutations with indistinguishable metadata.

Active model/thinking/subagent panels and tool consent are states of the main
run loop, not nested loops that stop caller-driven inference. The renderer uses
shared semantic transcript roots and private layout caches, releasing semantic
ownership before layout and terminal writes. Post-write geometry and approval
receipts are revision-fenced; accepted text is retained even when paints coalesce.

The follow-up cost audit adds narrower bounds, not measured latency claims:

- Ordinary Chat SSE frames decode directly into the typed DTO once; error-bearing
  and malformed frames retain a permissive error fallback. Locked-marker removal
  advances a cursor and compacts once. Responses request construction moves
  already-owned input trees instead of serializing them into extra JSON trees;
  final wire encoding still visits the complete request.
- Small Bash output starts no spill writer or file. Promotion occurs before the
  first lost raw byte, including truncation caused only by the final shared
  stdout/stderr budget; pipe draining and cancellation coverage remain intact.
- Natural runs collect no terminal-gate evidence. TerminalGate retains the first
  12 and latest 12 bounded action receipts, plus the initial/latest request
  evidence within 8 entries / 32 KiB. Omission counts are explicit; authoritative
  inputs, tool results, and accounting are unchanged.
- Reload enumeration stops at its work budget and reports skipped counts as lower
  bounds. Partial layers cannot infer deletions or advance their baseline. Skill
  descriptors share count/payload limits and a separate rendered-catalog bound;
  this is not a total discovery-work or RSS bound. See [resources](../resources.md).
- Serve borrows posting sets, retains only top-K scored candidates, and creates
  snippets only for winners; it still scores every eligible document. Git status
  is aggregated once per listing. Filesystem search stops on the proven 101st
  match, not merely on reaching 100 results.
- Browse bounds DOM body traversal and substring reads before host-side redaction
  and clipping, with explicit truncation notices. Interactive metadata extraction
  retains its separate existing behavior; these are not whole-page work bounds.
- Select-list filtering retains one exact-content-keyed normalization snapshot
  per calling thread, bounded to 4,096 items / 2 MiB. It still compares source
  content and scans candidates; oversized panels use complete uncached filtering.

These changes and their regression fixtures require qualification on the final
candidate. They do not establish real-terminal stability or provider-side speed.

CR/CRLF normalization, general semantic previews, fenced diffs, and some
content-fitting code geometry still use general tail layout. A bounded rich
paragraph prefix followed by append-only literal text retains styled rows and
replays only its wrapping frontier; prefix flattening and copied layout bytes
have separate work counters. Unbounded individual graphemes can also require
unbounded frontier work. Full-document and
full-lines APIs necessarily materialize their requested output. On-demand
session/export/debug helpers and local shell escapes are not all background jobs;
this pass does not claim every command is latency-independent. Complete
five-client interactive replay remains outstanding. Report these boundaries
alongside improvements; no end-to-end constant-time or all-open-code linearity
claim is supported.

## Scroll and resize work boundary

Octet uses the v0.8.1 canonical Pi clear/replay policy, not the generic library's
optional saved-snapshot policy. Dimension changes and canonical changes above
the old viewport emit `ED 2`/`ED 3` and rebuild the complete native document inside
one synchronized frame, including cursor restoration. Ordinary appends and
visible-row diffs are unchanged; overlays and disclosure do not unconditionally
force replay. Terminal-owned resume eagerly materializes the complete branch.
The bounded PageUp/`--mouse app` semantic viewport is a separate ownership mode,
not a substitute for complete canonical native history.

Semantic-stream frame pacing measures its interval from each frame's start, so
terminal-write time is paid out of the frame budget instead of being added after
it. A frame slower than the interval is immediately due again, bursts still
coalesce into the newest frame, and a key press still preempts the slot. This
bounds added idle latency; it is not a claim about terminal paint duration.

Row-to-copy alignment is retained per visible block and fenced by block commit
id, revision, width, surface geometry, theme epoch and disclosure rather than
rebuilt per event. Unchanged identity and coverage checks are constant-time;
source-offset lookup uses binary search over aligned rows, and selection
decoration visits only visible rows. A partial alignment extends when a later
window needs more rows. Revision-only changes validate the reusable prefix;
first alignment, changed text and reflow can still require whole-block work.
These are mapping-work bounds, not constant-time rendering or physical-display
latency guarantees.

Resize notifications settle after 75 ms of quiet with a 150 ms maximum delay;
composer edits/readiness changes bypass settling. Height-only changes keep
wrapped block caches. A changed resize epoch forces replay even after an
away-and-back resize, including final and suspend flushes. Threaded visual
anchors are promoted using the old renderer layout before width reflow.
Production-factory continuous VT regressions check every saved and live marker
after height, width, and away-and-back resize, coalesced output, and historical
insertion; separate tests cover layout reuse and semantic reading positions.

Post-paint animation visibility uses the renderer's actual native seam and sparse
active-heading offsets from revision-fenced completed-frame geometry, not a
monotonic pre-write estimate. A tall-progress → short-result regression checks
visible `Working` self-waking without resize or more semantic notifications. This
closes that reproduced freeze path, not every freeze or physical-terminal journey.

Complete structural rebuilds scale **wire replay and replay-output allocation**
with history and can reset the native reading position. Width reflow, canonical
frame construction, semantic source mapping, image-bearing full-component
fallbacks, and retrospective layout can also depend on history. No constant
live-grid repair bound or saved-snapshot product guarantee is claimed. Keep
physical-terminal reflow, selection, paint smoothness, and long-duration
qualification separate from library and PTY evidence.

### Fullscreen interaction timing

`OCTET_STARTUP_TRACE=latency` extends the opt-in startup trace with payload-free
`octet-latency` records on stderr. Redirect stderr to a local file, not the TUI.
Each record identifies only an event kind and sequence, microseconds from native
input delivery (after protocol/extension interception) to the first subsequent
render publication (`updated_us`), and to a completed terminal write
(`painted_us`). Publication is a state-update fence, not the exact mutation time;
ignored events may be included with the next publication. Input received during
a write cannot be credited to that earlier frame. No text, coordinates, or
command names are recorded. The pending ring holds at most 1,024 events; overflow
increments `dropped`. Tracing itself adds synchronous stderr I/O; use a regular
file and compare identically instrumented builds. Normal sessions retain only an
atomic input/publication clock, not timing samples.

The offline Unix PTY driver uses a disposable home, a 100-model manual catalog,
1,000 synthetic turns with paired long tool cards and inline PNGs, and 4 ms wheel,
selection, slash-filter and arrow bursts. Its synthetic Ghostty capability profile
exercises Kitty image commands (not a physical terminal). Separate settled wheel
probes at 0/1/4 ms gaps report actual rows moved from completed-frame geometry, independently of the button label. It verifies trace counts, the final composer marker, clean exit,
and terminal-mode restoration, retaining raw samples and per-kind p50/p95:

```sh
cargo build -p octet-coding-agent --bin octet
python3 scripts/bench-interaction-latency.py target/debug/octet > interaction.json
python3 -m unittest discover -s scripts/tests -p 'test_bench_interaction_latency.py'
```

Compare the same build profile, host and workload for both runs; run debug and
release separately. These clocks
exclude OS input queueing and physical emulator display. The driver drains real
terminal output but does not qualify physical touchpad smoothness or live-provider
load. Selection/reader-position correctness remains covered by the TUI tests.

The renderer compares the published native input sequence as well as composer
revision and readiness when deciding whether to preempt the stream frame slot.
Non-editing navigation therefore bypasses that timer too. The sequence credited
to a completed frame is captured before rendering; events during a write still
preempt the following slot. Semantic-only updates retain the 16 ms pacing budget.

Idle and active input owners publish each wheel delta before polling another
input event. Only the capacity-one renderer channel coalesces presentation; no
wheel timer or drain-until-pending stage delays notification. Resetting an async
timer to “now” still incurred roughly 1 ms of timer quantization on the measured
host, and a biased stream of ready input could starve that timer entirely.
Paused-clock regressions now exercise actual single-event and 64-event input
bursts, checking publication even when another input event is already ready.

After removing that timer, one matched mixed-transcript run measured publication
p50/p95 of 0.016/0.033 ms in debug and 0.001/0.006 ms in release (previously
1.102/1.211 and 1.072/1.163 ms with one-line reports). Completed-write p50/p95
changed from 3.995/5.813 to 2.994/8.834 ms in debug and 1.585/1.832 to
0.393/0.986 ms in release. The debug tail is noisy, not a demonstrated tail win.

Three further alternating-order baseline/final runs, 513 wheel samples each,
showed baseline → final median within-run p50 write times of 4.014 → 2.779 ms
(debug) and 1.512 → 0.438 ms (release). Within-run p95 ranges were 6.425–12.563 →
5.225–15.985 ms (debug), and 1.687–1.738 → 0.560–1.087 ms (release). Every
0/1/4 ms probe preserved every event; publication p50 stayed below 0.015 ms in
both final profiles. These are shared-host PTY observations, not physical display
measurements or enough independent trials to establish extreme-tail guarantees.

### Long-session scroll qualification

The tables below were measured before the centered Jump to bottom control
landed. Rebase checks preserve that control without requalifying these timings.

The interaction driver accepts `--messages 100`, `1000` or `5000` (multiples of
four). Each four-message turn contains a user prompt, tool call, long tool result
and assistant answer with reasoning, long Markdown and highlighted Rust. Most
cards are collapsed bash output; read cards include inline PNGs, including the
measured tail. `Home` loads all deferred history before measurement; the trace
must confirm the full block count. Resume's small hydrated tail alone is not a
long-history qualification. Kitty command emission is asserted, not placement.

```sh
cargo build -p octet-coding-agent --example interaction-profile
cargo build -p octet-coding-agent --example interaction-profile --release
python3 scripts/bench-interaction-latency.py target/release/examples/interaction-profile --messages 5000 --rounds 40
```

The profiling example runs the real CLI with a System-allocator wrapper counting
Rust allocation/reallocation requests only on the traced render thread. Normal
binaries retain their allocator. `octet-frame` records add frame duration, row
layout/alignment/wrapping, highlighter calls, geometry visits, allocation requests
and requested bytes, plus capture/accept/viewport/geometry stage durations.
Stages are coarse wall-clock attribution, not exclusive CPU sampling. Counters
are thread-local, opt-in, reset each frame, and retain no transcript payloads.

Scaling runs send 1,920 wheel reports at fixed 20/4/1 ms schedules, both ways,
recording event-to-completed-write p50/p95/p99, frame variance, sequence merging,
zero-motion frames and actual rows moved. All raw samples are retained in JSON.
Linux `/proc` RSS is sampled across the run (including hydration), not measured
live allocation bytes or a portable process-tree peak. Physical display, OS
momentum, extensions and live-provider load remain separate owner tests.

One shared-host baseline before tool-projection caching, 120×40, one run/cell:

| Build | Messages | Event → write p50 / p95 / p99 (ms) | Frame variance (ms²) | Peak sampled RSS (KiB) |
| --- | ---: | --- | ---: | ---: |
| Debug | 100 | 3.727 / 26.882 / 34.300 | 21.498 | 113,688 |
| Debug | 1,000 | 4.764 / 30.235 / 51.353 | 25.427 | 195,620 |
| Debug | 5,000 | 5.509 / 43.940 / 72.209 | 54.999 | 536,156 |
| Release | 100 | 0.537 / 2.715 / 4.077 | 0.581 | 64,496 |
| Release | 1,000 | 0.560 / 2.811 / 3.142 | 0.573 | 145,760 |
| Release | 5,000 | 0.600 / 3.114 / 4.528 | 0.622 | 487,912 |

No report loss or zero-motion frame occurred; all runs moved 1,920 rows. Layout
work stayed zero, but frames wrapped up to 2,004 lines, invoked highlighting twice
and requested approximately 2.7 MB in 43,900 allocations. Rebuilding tool copy
projections during geometry capture dominates those periodic spikes. These are
within-run descriptive quantiles, not independent-trial tail guarantees. Linux
`perf` sampling on this host is blocked by `perf_event_paranoid=4`; the follow-up
uses userspace clock sampling instead, as described below.

#### Tool projection cache: measured fix

Native tool layout now retains the exact sanitized/disclosed copy text and source
spans it already produced; styled rows move into the existing row cache and are
not duplicated. Geometry, anchor and selection projection share those spans.
Revision, reflow, theme, disclosure, tail truncation and structural replacement
use existing layout invalidation. Cache misses on the semantic input/copy path
retain the complete presenter fallback. Extra retained space is proportional to
disclosed tool text/rows, not hidden output; history and cold layout remain O(n).

A deterministic failing-then-passing regression crosses tool boundaries, reverses
and re-enters cards with 1,000-line outputs at 100/1,000/5,000 blocks. Peak wrapper
input falls from 4,004 lines to zero; highlighter invocations fall from four to
zero. A separate regression compares cached text/spans with fresh rendering after
revision, width, theme and disclosure changes. Existing copy tests still assert
Unicode, repeated rows, omitted/private text, diffs and offscreen selection.

Two new paired trials per cell alternate before/after order on the same shared
host. The table reports medians of the two within-run quantiles/variances, not
pooled percentiles or independent-trial p99 estimates. Earlier unpaired runs
above had a different host-speed regime and must not be compared directly with
these candidate timings. Each run includes 1,920 wheel reports at 120×40:

| Build | Messages | Event → write before p50/p95/p99 (ms) | After p50/p95/p99 (ms) | Frame variance before → after (ms²) |
| --- | ---: | --- | --- | --- |
| Debug | 100 | 6.355 / 26.845 / 34.845 | 4.405 / 10.206 / 10.704 | 22.798 → 11.453 |
| Debug | 1,000 | 6.355 / 27.121 / 35.178 | 4.430 / 10.225 / 10.777 | 23.245 → 11.351 |
| Debug | 5,000 | 6.586 / 27.221 / 35.582 | 4.467 / 10.252 / 10.875 | 23.502 → 11.534 |
| Release | 100 | 1.428 / 7.073 / 7.249 | 1.327 / 1.629 / 1.685 | 3.019 → 0.166 |
| Release | 1,000 | 1.514 / 6.901 / 7.131 | 1.371 / 1.639 / 1.732 | 2.842 → 0.164 |
| Release | 5,000 | 1.418 / 7.069 / 7.679 | 1.324 / 1.652 / 1.700 | 3.043 → 0.174 |

| Build | Messages | After frame p50/p95/p99 (ms) | Peak sampled RSS before → after (KiB, median of runs) | Merged reports before → after (two runs) |
| --- | ---: | --- | --- | --- |
| Debug | 100 | 3.298 / 10.025 / 10.737 | 117,138 → 113,806 | 573,571 → 407,407 |
| Debug | 1,000 | 3.296 / 10.042 / 10.758 | 199,612 → 196,988 | 576,572 → 411,408 |
| Debug | 5,000 | 3.324 / 10.065 / 10.448 | 541,196 → 538,346 | 575,576 → 413,409 |
| Release | 100 | 1.231 / 1.496 / 1.543 | 63,634 → 64,516 | 49,52 → 0,0 |
| Release | 1,000 | 1.270 / 1.506 / 1.539 | 148,706 → 146,618 | 48,46 → 0,3 |
| Release | 5,000 | 1.245 / 1.518 / 1.559 | 490,338 → 489,004 | 50,50 → 0,0 |

All 24 paired runs preserve all reports, move exactly 1,920 rows, and have zero
zero-motion frames. Merging means multiple deltas presented by one frame, not
lost navigation. Peak frame work at every size is zero relaid-out rows, at most
98 mapped rows and four geometry blocks. Wrapper input/highlighter calls fall
from 2,004/two to zero/zero; allocation requests fall from about 43,900/2.70 MB
to 1,830/0.270 MB. Mapped rows can exceed viewport height on first entry to a long
non-tool block. Its block-local alignment and visible Unicode/ANSI work remain;
no general O(visible rows) mapping claim or constant total-RSS claim follows.
No session-length-dependent steady scroll work is observed in this fixture.

#### Release sampling without kernel perf access

GNU `gprofng collect app` works here using a userspace clock sampler. Build the
profiling example with `CARGO_PROFILE_RELEASE_STRIP=none` to retain symbols. A
local executable wrapper should `exec gprofng collect app -a off -F off -p hi
-y USR2 -o /absolute/path/scroll.er /absolute/path/interaction-profile "$@"`.
Pass that wrapper as the driver's binary and add `--messages 5000 --rounds 40
--profile-signal SIGUSR2`. Collection starts paused; the driver signals the same
process immediately before/after the wheel phase, excluding startup/hydration.
Use `gprofng display text -overview -limit 30 -functions /absolute/path/scroll.er`
for function attribution. Keep the exact executable or archive it with the
experiment. Do not send this signal to a normal uninstrumented binary.

The final 5,000-message release wheel phase sampled 2.290 CPU seconds: grapheme
iteration accounts for 32.39% exclusive; `visible_width` and `slice_with_width`
account for 32.04% and 24.07% inclusive (overlapping). Remaining work is dominated
by viewport Unicode/ANSI handling, not tool wrapping/highlighting. Sampling and
allocation tracing add overhead; that run is not included in the paired tables.

### Terminal wheel granularity

The host preserves one row per terminal line event, matching Pi's
`packages/tui/src/tui-alt-screen.ts:272,719-724`; octet retains its explicit
fifteen-row Alt shortcut. Terminal input is owned by the
native host, not an adapter render callback. SGR 1006 carries integer line events;
the terminal accumulates sub-line trackpad motion before reporting them. Mode
1016 changes pointer coordinates to pixels, not wheel deltas. No app-side pixel
deltas exist to recover or accumulate, and enabling it would break cell hit tests.

One local shared Linux-host run (120×40, 1,000 mixed turns, 20 rounds, 513 wheel
samples including the motion probes) measured:

| Profile | Before: wheel write p50 / p95 | One-line reports: p50 / p95 | Rows / event before → after |
| --- | --- | --- | --- |
| Debug | 4.241 / 8.770 ms | 3.995 / 5.813 ms | 3 → 1 |
| Release | 1.500 / 1.884 ms | 1.585 / 1.832 ms | 3 → 1 |

All four motion probes preserve every report, including a 64-event same-write
burst. This removes overshoot from the extra threefold multiplier, not terminal
acceleration. Counts and hashes are retained in the driver's JSON. These are
within-run descriptive percentiles on a shared host, not display latency or
independent-trial tail guarantees. Image command emission is asserted; image
placement and Ghostty touchpad feel still need physical-terminal qualification.

### Fullscreen navigation and selection audit

For unchanged fullscreen application-owned history, navigation retains the
completed-frame receipt; `InteractiveShell::render` only tries the capacity-one
render notification channel. The async input owner does not wait for private
layout or terminal writes. `RenderModel::capture` publishes shared transcript
roots under the shell mutex, `RenderOwner::accept` compares shared roots, and
`ShellComponent` renders a bounded viewport. Presentation requests coalesce, not
wheel deltas, pointer events, or accepted semantic content. Slow capture/feedback,
copy projection under the input lock, and blocked output can still delay input or
its visible feedback. Stale pointer receipts deliberately cannot guess new cells;
edge-drag focus waits for compatible completed geometry after scrolling.

Let n be cached message slots, v visible rows, k message slots intersecting those
rows, B the bytes/rows in touched blocks, and S the selected projection size:

| Event | Call path after input decoding | Work before → after targeted fix |
| --- | --- | --- |
| Wheel / PageUp / PageDown | `intercept_transcript_input` / `input_dispatch` → `scroll_lines` / `scroll` → `retain_viewport_anchor` → render notification; renderer `upgrade_viewport_anchor` → `render_shell_viewport_update` | Anchor identity lookup O(n) → O(1) when its hint is current; structural identity moves retain the O(n) fallback. Visible-block lookup is O(log n). |
| Drag / Shift-click / selection repaint | `begin_transcript_selection` / `extend_transcript_selection` → `transcript_position_at_screen_cell` → receipt hit test → `selection_position_for_visual_cell`; repaint `decorate_selection` | Selected-message traversal O(n) → O(log n + k), intersecting selection and viewport before projecting text. |
| Edge drag | `extend_transcript_selection` → row-capacity receipt → ±2 row delta → `retain_viewport_anchor` → clamped hit test → same repaint | Same bounded metadata traversal; repeated input never requests synchronous private layout. |
| Copy / displaced release | `end_transcript_selection` → `copy_selected_plain_text` → `semantic_selected_text` → `presented_block_copy_text` → native helper / OSC 52 | Unchanged: O(selected messages + S), plus endpoint-block projection; includes offscreen text and current disclosure. Native helper runs off-thread; semantic projection and stdout-lock acquisition remain synchronous. |

The warm-cache regression `fullscreen_scroll_and_selection_work_is_viewport_bounded`
uses synthetic 100/1,000-message histories at 80×24, exercising wheel in both
directions, page navigation, an offscreen selection anchor, drag and edge scroll.
Counters cover visited anchor/selection slots and copy projections, laid-out
replacement rows, aligned copy rows, viewport cells, cloned layout-row bytes at
viewport/receipt/hit-mapping slices, and materialized semantic copy-text bytes
(not total allocator traffic). A separate
burst regression accepts 64 wheel steps before one paint and checks all 192 rows
of navigation intent. No timing or physical-emulator smoothness claim follows.

| Per event + repaint, 100 / 1,000 messages | Before: visits | After: visits | Laid-out rows | Aligned rows | Viewport cells | Layout-row clone bytes / copy-text bytes |
| --- | --- | --- | --- | --- | --- | --- |
| Wheel up | 19 / 19 | 19 / 19 | 0 / 0 | 6 / 6 | 219 / 219 | 1,541 / 342, both sizes |
| Wheel down | 110 / 1,010 | 20 / 20 | 0 / 0 | 7 / 7 | 219 / 219 | 1,541 / 360, both sizes |
| PageUp | 20 / 20 | 20 / 20 | 0 / 0 | 11 / 11 | 220 / 220 | 1,541 / 360, both sizes |
| Drag with offscreen anchor | 106 / 1,006 | 23 / 23 | 0 / 0 | 5 / 5 | 220 / 220 | 1,407 / 378, both sizes |
| Edge drag | 111 / 1,011 | 29 / 29 | 0 / 0 | 9 / 9 | 220 / 220 | 1,541 / 468, both sizes |

Other listed counters are identical before/after. Copy intentionally still visits
85 / 985 selected messages and materializes 1,530 / 17,730 semantic bytes; its
exact forward/reverse selection output is asserted, not viewport-clipped.

**Remaining boundary:** this is not yet a general O(v + log n) end-to-end bound.
With bounded-size messages and no zero-height runs, k ≤ O(v) and block-local
projection is bounded. For an arbitrarily large individual block,
`presented_block_copy_text` materializes its complete text even on threaded hit
tests. `painted_copy_rows` clones the whole painted block on the private/inline
path. Anchor conversion and selection decoration create fresh alignment memos;
`BlockCopyMemo::reusable_rows` still compares complete text and prior painted
prefixes. Alignment searches can cost O(rows × copy bytes) on decorated rows.
Tool copy projection reuses disclosed text/spans from native layout, but expanded
output mapping can still traverse its block-local prefix.
Completed receipts retain O(v) rows, but constructing them can still cost O(B)
or worse. The nonempty-block index now skips zero-height runs for geometry and
selection painting; k counts only blocks with painted rows. Image cropping
has a fixed 512-row lookbehind, not a whole-history scan. Terminal diff/output
remain viewport-sized, without unconditional full-screen replay on navigation.

Flat `TranscriptCache` row splices and following-offset updates remain O(n)
when a historical block changes height; width/theme/disclosure changes, history
hydration and branch replacement also retain broad work. They are not made cheap
by isolating the renderer. Optional extension presentation maps can add capture
work independent of the visible transcript. Native-scrollback replay is unchanged.
Retained source/layout space remains O(total history); this fix adds O(1) state.
Hint lookup and range intersection use O(1) auxiliary space. Viewport/receipt
projection uses O(visible cells + touched block bytes) temporary space, with
block-sized alignment memos; copy needs O(selected text + endpoint block bytes).

The follow-up is a layout-owned row-to-source index shared by anchor conversion,
highlighting and receipts: emit exact sanitized/disclosed source spans with each
presenter's rows, address rows/commit IDs through indexed nonempty chunks, and
reuse them by block/layout revision without cloning complete block text on input.
Keep cold layout interruptible and publication/feedback bounded; retain the
current canonical native replay and authoritative history. Estimated size is
800–1,200 changed lines including Unicode/decorated/tool/empty-row, reflow,
branch/prepend, stale-receipt and blocked-renderer tests. That redesign is not
part of this targeted fix.

### Hidden-block frame work

`TranscriptCache` maintains sorted nonempty block slots alongside row geometry.
Receipt capture and selection painting binary-search that index, visiting only
blocks with rows in the viewport. With n cached slots, v viewport rows, and k
intersecting nonempty blocks, metadata work changes from O(n) across hidden runs
to O(log n + k), with k <= v + 1. Initial layout and appends build the index in
O(n); the extra retained space is O(nonempty blocks). Historical zero/nonzero
transitions can shift O(n) index slots, just as historical height changes already
shift following row offsets. Width/theme/disclosure changes still reflow affected
content, and large individual blocks retain their block-local mapping costs.

The deterministic `fullscreen_edits_and_frames_skip_zero_height_history` fixture
uses 100/1,000/10,000 completed collapsed reasoning blocks between visible text
at 80×24. It exercises an edit through `apply_edit`, scroll, height-only resize
and selection through the isolated production publication/materialization path.
Before the fix, edit receipts visit 109/1,009/10,009 blocks; afterwards they visit
9/9/9. Resize and selection receipts fall from 111/1,011/10,011 to 11/11/11.
Selection painting plus projections falls from 112/1,012/10,012 visits to 12 at
every size. All work counters (layout, mapped rows, cells and counted copy bytes)
are identical across sizes after warmup; no rows are laid out again. Exact copied
visible text is also checked. These are work measurements, not input-to-PTY or
physical-terminal latency distributions.

The existing `OCTET_STARTUP_TRACE=1` opt-in also records bounded per-renderer
geometry observations: `tui.geometry.frames`, `tui.geometry.max_blocks` and
`tui.geometry.max_us`. Values use the existing `count=` trace field; `max_us` is
elapsed microseconds for completed-frame geometry capture (including chrome and
copy mappings), before acquiring the semantic feedback lock, not total frame or
terminal paint time. Only three counters are retained. The summary emits once
when the renderer retires, including suspension, rather than enqueueing a
self-triggering diagnostic on each paint. No text or source data is recorded;
with tracing disabled no geometry clock is sampled. The fixture's work counters
remain available under `--nocapture` without enabling tracing.

## Visual stability is separate from throughput

Streaming regressions also record actual shell/renderer ANSI/vt100 frames. They
check saved-line erasure (`ED 3`), full redraws, historical sentinel duplication,
and live content—not just final-frame equality or parser timing. Current cases
cover table body growth, rich paragraphs crossing the inline budget, fragmented
closing fences, and huge newline-free prose. Canonical completion is a separate
phase; no-change renders must not repeat it.

The parser keeps ordinary literal previews and interpreted prefixes stable
between meaningful boundaries. A provisional structural-line classifier tracks
new bytes separately (`preview_scanned_bytes`); withheld table-cell bytes do not
invalidate layout. Raw/copy ingestion remains immediate. The compiled default
uses viewport-sized code/table geometry and a stable compact subagent roster.
These tests establish composed frames and protocol output, not actual emulator
paint timing or native wheel-offset preservation. Terminal.app, Ghostty, and
Ghostty-over-SSH journeys on the exact candidate remain separate qualification;
these deterministic checks do not qualify physical terminal behavior.

## Non-negotiable rules

1. **Correctness is part of performance.** Missing output, stale selection,
   reordered effects, incomplete cancellation, and corrupted history are failed
   trials, not fast trials. Keep canonical final Markdown, durable ordering,
   effect admission, and exact text/copy semantics.
2. **Preserve deltas and invalidation boundaries.** Mark what changed at mutation
   time; carry that boundary through layout and diffing. Include metadata scans,
   byte copies, Unicode scans, and allocation traffic in the cost model—not only
   parser calls or bytes written to the terminal.
3. **Bound the common path, name the exceptions.** Ordinary append work should
   depend on new bytes and the mutable display frontier, not settled history.
   Resize, theme/disclosure changes, retrospective Markdown dependencies, branch
   replacement, and canonical finalization may need broader work. Measure those
   separately and keep input/control responsive while they run.
4. **Input and cancellation are control traffic.** They must not wait behind an
   arbitrary amount of transcript layout or tool output. A renderer thread alone
   does not provide this guarantee when it shares a long-held lock with input.
5. **Coalesce presentation, never accepted meaning.** Adjacent render requests
   may collapse into the latest frame. Accepted text, tool outcomes, user input,
   and durable records may not be silently discarded. Use explicit byte budgets
   and backpressure; keep cancellation out of saturated data queues.
6. **Display useful provisional text promptly.** Do not wait for a newline merely
   to reveal already received prose. Provisional styling may simplify while a
   construct is incomplete, but do not substitute animation for actual progress.
7. **Overlap only independently admissible work.** Reuse/prewarm connections and
   execute truly independent, effect-approved calls after their required commit
   boundary. A shell-command-name heuristic is not proof of read-only effects,
   observational independence, or crash safety. Do not speculate side effects
   merely because an exact-argument check is possible later.
8. **Optional features pay explicit costs.** Report bare-core and representative
   extension-enabled profiles separately, including resident descendants. Do not
   claim lazy startup when a resident extension is eagerly activated, or claim a
   cheap agent by excluding its workers/browser/server without saying so.
9. **Measure ownership transitions, not convenient log messages.** The provider,
   agent, renderer, PTY, terminal emulator, and operating system have different
   clocks and observation points. Label every metric with its actual boundary.
10. **Optimize verified bottlenecks.** Require a reproducer, baseline, cost model,
    correctness test, work-budget test, and matched timing experiment. Do not add
    a generic cache, background thread, or compatibility layer without a measured
    or structurally demonstrated problem and an invalidation/ownership contract.

## Distinct latency clocks

| Metric | Start and end | What it must not stand in for |
| --- | --- | --- |
| Version-command wall time | process spawn to successful exit of `--version` | editable UI or provider readiness |
| First editable frame | process spawn to composer accepting and presenting an edit | prompt submission readiness |
| Submission readiness | process spawn to a prompt being accepted for execution | first inference or first answer |
| First model output delta | request attempt start to first nonempty text **or reasoning** delta observed by the agent | first answer text or terminal paint |
| First answer-text delta | request attempt start to first nonempty text delta observed by the agent | first visible rendered text |
| Agent-to-PTY presentation delay | accepted text/input marker to corresponding semantic output in the PTY | emulator/GPU paint latency |
| Input-to-paint | physical/injected input to displayed frame, with terminal-side instrumentation | merely enqueueing a redraw |
| Cancellation admission | cancel input to the owning cancellation signal being set | tools/descendants actually stopped |
| Cancellation settlement | cancel input to authoritative settlement and descendant cleanup | success or a hidden continuing process |
| Tool admission/start | completed valid call plus required durability/approval to actual execution start | a UI `ToolStarted` notification |
| Task latency | accepted task to verified correct outcome, including retries and failures | renderer microbenchmark throughput |

Telemetry retains `ttft_ms` for its established agent-output-delta meaning and
adds `first_text_delta_ms` and `first_reasoning_delta_ms`, with
`output_timing_scope = "agent_delta"`. Empty deltas and tool notifications do not
supply these timings. Missing timings remain missing. These clocks include work
before the observer sees a delta and do not expose exact provider headers or
terminal paint. See [benchmark methods](../benchmarks/README.md).

### TUI output throughput

The completion line prefers a matching native server generation count/duration.
Without that, it shows a separately labeled robust decode estimate or explicit
unavailability, never the E2E average. `/status` keeps request-to-completion E2E
throughput separate from the decode estimate and native server observation.

The receive-side reader runs ahead of terminal/agent polling with bounded event
and byte admission; cancellation aborts it, and saturation suppresses estimates.
A usage-calibrated median long-baseline fit of visible output progress excludes
request/prefill and completion-tail time from the fitted baselines. Calibration
still includes first-burst bytes and tokens; dominant first bursts are suppressed
because their token density cannot be identified from arrivals. Hidden reasoning
usage is excluded, and an unknown reasoning split cannot
be assigned to answer-text time. Burst coalescing and slope dispersion reject
unresolvable timing rather than claiming infinite decode speed.

These are estimates under a token-density/arrival-cadence assumption. A stable
fit cannot identify arbitrary proxy buffering, hidden GPU stages, preemption or
speculative execution. Native generation is not automatically GPU-active time
or post-first-token TPOT. See the unreleased
[inference measurement contract](../inference-metrics.md) for the algorithm,
thresholds, coverage and qualification limits.

## Startup attribution (opt-in)

`OCTET_STARTUP_TRACE=1` emits monotonic phase boundaries to stderr without
putting timing text on the TUI. `process.enter` is after Tokio runtime creation;
`cli.configured` includes CLI/config loading; `selection.resolved` includes
`--models` scope and resume selector resolution. Catalog phases separate base,
selected-route, Codex credential/inventory, and deferred fleet work;
`session.resolve`, `session.replay`, `app.build`, `history.hydrate`, and
`frame.ready` cover later readiness. `app.build` is an entry boundary;
`app.config.persisted`, `app.goal.open`, and `app.complete` separate the effective
configuration's durable append, goal-store preparation, and completed Agent/App
construction. These traces do not defer durability or admission work. Extension
startup additionally brackets
`extensions.digest` (manifest/source hashing) and `extensions.handshake`
(process launch and initialize), with counters for catalog entries, hashed
files/bytes, and eligible handshakes. Disabled or untrusted entries do not
hash their source trees. Inside an extension, the Pi adapter reports `adapter.*`
lines from the start of its Node process, and the Python SDK reports
`sdk.python.*` lines from the moment octet launched the process, so interpreter
start, SDK import, the extension's own imports and the handshake are separate.
`history.hydrate` reports replayed messages and its
configured tail budget. Differences between adjacent phase times
attribute *in-process* work, not process spawn, a physical keypress, or terminal
paint. Measure spawn-to-first-editable-frame and input-to-PTY separately with a
PTY; record cold/warm caches, selected route, resumed route, custom inventory,
terminal, extensions, and executable hash for each run. No latency target is
established by the presence of these traces alone.

A valid positive custom-model cache is now used for the current catalog even
when stale; an online refresh updates the private cache in the background for a
later catalog build and cannot overwrite a newer cache snapshot. Missing or
negative inventories retain their existing discovery behavior. A narrowed
interactive launch opens `/model` using its current routes and loads deferred
fleet inventories while the picker accepts input. A successful refresh keeps the
typed filter and highlighted `ModelId`; cancellation or a failed fetch retains
the current app catalog. Neither step changes the active model without explicit
selection. Provider/route readiness and actual latency still require a matched
startup campaign.

## Compatible idle model switching

An explicit idle model selection reuses the live Agent, session, executable fleet,
resources and interactive shell when tool capability and normalized reasoning
mode remain compatible. Scoped effort, Ultra observation, explicit tool policy,
service tier, native compaction replay/route affinity, output limits and prompt
metadata still follow the selected route. Incompatible cases retain the blocking
rebuild; missing inventory can still require foreground discovery. Model-selection
notifications and foreground terminal-grant revocation remain in place. Resource
edits are applied with `/reload`, not an implicit rescan on a compatible model
selection; already-published resource diagnostics remain visible.

`model.select.begin` / `model.select.complete` bracket the compatible selection,
including its durable configuration append. The path does not rerun factories or
hydrate unchanged history. The [local synthetic probe](../benchmarks/idle-model-switch-2026-10-22/README.md)
records before/after samples and factory counts. It measures consuming in-process
reconfiguration, not picker latency, physical input-to-paint, startup, populated Pi
setup parity, or provider inference. No default fleet prefetch is introduced.

## Startup audit follow-up

The opt-in phase trace now brackets the workspace marker (`session.marker`) and
HTTP-client construction (`catalog.client`) separately before `bootstrap.ready`.
A repeated launch with an unchanged workspace path validates the owner-only,
no-follow marker and skips its atomic replacement. A missing, changed, or
insecure marker still uses the existing descriptor-bound atomic writer (and
still fails closed on a symlink). This removes one staged write/rename and its
permission checks from the common warm launch, not the marker read or first
launch write. No claim about spawn-to-editable-frame or extension-enabled
startup follows from these in-process phase timestamps.

Manifest discovery yielding no extension flag declarations uses the ordinary
static parser directly; discovery/trust still run, but redundant command trees
for collision and subcommand scans are not constructed. Credential migration and
its absent-credential concurrency/marker checks retain their original locked
behavior.

Initialized semantic shells and renderer publications use their resolved theme
without constructing a default theme to discard. Capture clones the retained
theme once and acceptance moves it into private renderer ownership. Pending
startup reserves the exact welcome geometry without materializing its invisible
logo/hints or rendering the composer a second time. These work reductions retain
the complete atomic ready frame; they are not startup wall-time claims.

Catalog registration checks model identity by indexed resolution rather than
scanning every model for each discovered/static registration. Credential pruning
checks each endpoint's authentication once per pass, then retains models by
endpoint membership; endpoints remain available for later registration. These
are work reductions, not measured UI or provider latency improvements.

One local matched release-profile comparison used:

```sh
python3 docs/benchmarks/startup-phase-audit.py \
  /tmp/octet-perf-audit/baseline-octet target/release/octet
```

The baseline executable SHA-256 was `ea6ce41e277a8ea253c8052efa1b9dca2887ebac6a17c92df2baffbe34adfce1`;
the candidate was `6a100e400a3e79ab5bbd635db20b1001d368f5bce134115a147e7128d951d62d`
(built before the separate agent-turn copy change below). On this macOS host,
nine alternating-order warm launches per cell (one cold launch per cell
discarded) gave `catalog.copilot` → `bootstrap.ready` medians of
6,416 µs before and 148 µs after. Within the candidate, marker work was
114 µs and `AiClient::try_new()` 29 µs median. Spawn-to-*offline inference
failure* exit medians were 12,454 and 6,125 µs respectively. This isolates the
unchanged-marker rewrite as the dominant part of that phase on this host, not
HTTP-client construction; it does not show a first-frame speedup or characterize
an extension-enabled/credentialed launch. The script prints the per-trial
samples and uses an intentionally credential-free environment.

## Pi adapter frame intake

The Pi adapter's physical stdio reader scans only newly received bytes for LF.
Complete frames borrow their input chunk; fragmented frames use one geometrically
expanded accumulator, capped at the negotiated frame limit (at most 1 MiB), then
release it. Across one frame, delimiter scanning visits each input byte once and
accumulation copies at most three times the frame bytes, rather than repeatedly
copying and scanning the entire unfinished prefix on each read. The cap bounds
retained accumulator capacity, not peak process memory during growth or decoding.

Fatal UTF-8 decoding, JSON/envelope validation, exact frame limits, ordered delivery,
reverse-request cancellation/receipts and queue budgets are unchanged. This removes
fragmentation-dependent quadratic work, not JSON parsing, history projection or
canonical session serialization. It does not establish startup, input-to-paint,
provider or native-runtime latency improvements.

The deterministic guard covers 64 KiB, 256 KiB and 1 MiB frames, coalesced frames,
byte-split Unicode/CRLF, malformed input and refusal before oversized allocation:

```sh
node --test --test-concurrency=2 extensions/octet-pi-compat/test/transport-input.test.mjs
```

## Complete startup and resume work

Many-model custom override merging indexes the first exact `api_name` and
tracks emitted names without repeated catalog scans. Discovery ordering,
duplicates, configured metadata precedence and authoritative discovered limits
remain unchanged. Model-scope membership is indexed without changing ordered
patterns or the first reasoning suffix. Globs still match and sort candidates.

Finished history uses one canonical Markdown parse per materialized block rather
than provisional streaming stabilization and another final parse. Copy and
colored-surface rendering reuse that committed document. Hydration still visits
every accepted item; it skips replacement tracking for rows that have never been
cached, tracks the moving active subagent summary within a batch, and bulk-builds
initial/reset persistent publication trees. Ordinary publication retains shared
unchanged branches. Native startup still paints the full branch, not a tail-only
shortcut; session decoding, validation, recovery and saved prompt colors are
unchanged.

Already-normalized terminal frames borrow their bytes, and disabled write logging
retains no duplicate diagnostics payload. Auto-background detection begins without
waiting before cold startup work and consumes an arrived reply before ready layout;
explicit appearances remain authoritative and absent replies cannot hold readiness.
The ordinary bounded post-ready probe handling remains.

Deterministic regressions cover canonical render/copy parity, chunked CRLF,
4K-model index work and 1K/10K/100K-block bookkeeping/publication budgets. The
[offline PTY comparison](../benchmarks/startup-resume-2026-10-02/README.md) separately
records complete history-ready frames. `history.hydrate` → `frame.ready` excludes
renderer materialization, layout and terminal writes; do not present its reduction
as an equivalent end-to-end resume speedup. Full native replay still has
history-sized layout and output cost.

Frontend blocking discovery keeps its no-redirect HTTP policy; asynchronous
Codex inventory discovery owns that policy in `octet-ai`, not a frontend client.

## Agent-turn request copy audit

Ordinary provider turns no longer construct an unused native-steering
continuation request. On a native-steering turn, the independent continuation
request still copies settings and tool schemas, but temporarily removes the
full message history before cloning; the canonical request regains that history
before dispatch, and the continuation builder fills only trailing tool results
from the session. The continuation's own later clones remain when required
input is delivered. This removes one full-history clone per turn, without a
measured per-turn latency claim or a change to provider-visible messages.

## Work budgets before wall-clock budgets

Deterministic regression tests run in ordinary CI. Assert the work that should
not grow, rather than brittle millisecond thresholds on a shared runner.

- With a fixed changing tail, scale settled history through 1K, 10K, and 100K
  rows/blocks. Track full renders, inspected rows, **commit-metadata visits**,
  allocation/copy bytes, and emitted historical bytes.
- Scale streamed input through N, 2N, and 4N bytes with fixed chunking. Count
  scanned, copied, parsed, and laid-out bytes separately. A parser-only counter
  cannot prove the whole pipeline is linear.
- Include a long unterminated line, repeated soft newlines in one paragraph,
  a large open code fence, many tiny blocks, Unicode split at byte boundaries,
  tables, and late Markdown resolution. Test canonical final output and copy
  text against the static renderer.
- Exercise width changes, theme changes, shrinking tables, disclosure, removed
  status tails, branch replacement, and scroll/selection away from the live tail.
- Simulate slow layout deterministically. Verify cancellation admission and
  composer editing independently of the renderer's lock and write progress.
- Saturate event/progress queues and test order, byte limits, cancellation,
  terminal outcome, and retained text. A bounded notification count is not a
  bounded semantic byte queue.

Wall-clock qualification belongs on a recorded reference machine. Initial
**engineering targets**, to calibrate against a retained baseline rather than
advertise as achieved, are:

| Scenario | Initial target | Qualification boundary |
| --- | --- | --- |
| Typing while streaming, fixed visible geometry | input-to-PTY p95 <= 16.7 ms; p99 <= 50 ms | 80x24 and 120x40; 100K settled rows; both native and app viewport modes |
| Received text to PTY presentation | p95 <= 33 ms; p99 <= 50 ms | 250 deltas/s, fixed deterministic stream; no deliberate newline holdback |
| Cancellation admission under render/tool load | p99 <= 50 ms | separate test of actual descendant settlement |
| Unchanged idle presentation | no periodic full layout/render | measure process and descendants over a sustained idle window |
| History growth with a fixed tail | no history-dependent parser/row-diff work | inspect metadata separately until its regression is closed |

Do not turn these targets into global promises: terminal-emulator paint, cold
provider discovery, arbitrary shell cleanup, and network outages require their
own measurements. A structural violation blocks the claim even if a fast CPU
hides it in one run.

## Qualification ladder

### 1. Library and shell regression evidence

Run deterministic correctness/work-budget tests and the credential-free render
benchmark. Keep ingestion, layout/update, finalization, and output reconstruction
separate. Allocation counts and cumulative requested allocation bytes are not
RSS or peak live memory. The generic renderer benchmark does not include the
shell's shared-state lock, session, provider, or terminal emulator.

### 2. Real Octet loop with deterministic replay

Drive the actual interactive shell and provider adapter with fixed, synthetic
streams. Reuse the existing PTY and mock-provider infrastructure rather than
creating a second presentation implementation. Record monotonic timestamps for
request receipt, emitted provider chunks, agent deltas, input delivery, PTY
output, and cancellation/settlement. Never call a PTY byte timestamp a GPU paint
timestamp. Preserve raw events and distinguish first text from reasoning and
tool-only events.

### 3. Matched cross-client replay

Pin each executable/package hash, runtime, terminal, viewport dimensions,
configuration, transport, theme/motion mode, tool policy, and enabled extensions.
Use equivalent synthetic text/timing through the protocols each client actually
supports; transport adapters and prewarming are part of the recorded setup.

Run both a common-feature profile and a realistic feature-enabled profile.
Check effective model/reasoning/sandbox settings from each client's actual
request or authoritative state, not just command-line intent. Never compare an
extension-disabled Octet profile with an extension-loaded competitor and call
the difference architecture. Unknown settings make the cell unqualified.

Interleave/randomize client order, record seeds, retain failures, and separate
cold processes/caches from warm sessions/connections. Use enough independent
trials for the reported quantile; frames within one run are not independent
trials. Publish per-case distributions and history-size slopes, not just one
geometric-mean speedup. A nine-trial interpolated p95 is descriptive, not a
well-estimated extreme tail.

### 4. Same-model successful-task throughput

Only after replay qualification, run paid/live task campaigns with explicit
operator authorization and a pinned task manifest. Match model, reasoning,
context/output limits, transport/service tier, permissions, tools, and cache
policy. Report verified success/hour, wall time per correct outcome, failures,
retries, provider input/cache/output buckets, cost, and process-tree resources.
Do not infer a GPU speedup from a UI change. Never optimize against private
verifier data or hide a correctness loss in successful-run-only latency.

## Delivery sequence and exit criteria

1. **Close demonstrated common-path leaks.** Incremental suffix scanning/copying,
   eligible mutable-tail layout, and unused/history-wide commit bookkeeping.
   Exit: adversarial work counters and correctness regressions pass; remaining
   broad-work cases are named rather than hidden.
2. **Make evidence trustworthy.** Repair timing-unit defects, separate delta
   clocks, provide structured repeated replay measurements, and quarantine
   invalid historical comparisons. Exit: unit tests reject missing/mixed metrics;
   raw independent trials reproduce the summary.
3. **Separate control ownership from transcript layout.** Keep input and semantic
   event reduction on the async owner; give the renderer private layout caches
   and one latest immutable, structurally shared render-model root. Publishing
   may replace an unrendered revision, not lose accepted semantic events. Share
   unchanged blocks/segments rather than cloning `ShellState` or the growing
   assistant prefix. Fence geometry feedback by transcript, block, input,
   theme/disclosure, and viewport revisions. Exit: a deliberately blocked
   renderer cannot delay cancellation admission or accepting composer edits;
   recovery preserves every accepted character. Keep polling the caller-driven
   `Run` through cancellation settlement, independent of renderer progress.
4. **Qualify expensive boundaries.** Resize, native-history resume, disclosure,
   image fallback, selection, and finalization get explicit workloads and
   latency budgets. Native terminal scrollback cannot prepend deferred history;
   do not silently change ownership to fake a faster resume.
5. **Publish the matched comparison.** Ship the replay fixture, manifests, raw
   results, failures, and executable analysis with a new release. State exactly
   which responsiveness and resource claims it qualifies. Re-run on material
   renderer/runtime changes and on pinned competitor updates.

The implemented ownership split and complete interactive comparisons still need
qualification on the final candidate; neither is established by a passing generic
renderer test. Track the remaining gates explicitly rather than treating the
ownership implementation as measured input-to-paint performance.

### Ownership implementation and acceptance details

The production threaded renderer captures an immutable `RenderModel` under
`SharedState`'s `Arc<Mutex<ShellState>>`, then releases that lock before private
materialization, layout, diffing and terminal writes. `RenderOwner` retains the
layout caches and shared semantic roots; completed-frame feedback is
revision-fenced before returning to the input owner. Input still takes the shared
lock for semantic mutations, so publication capture and feedback costs remain
part of the control-path audit. Inline test shells can retain the shared-state
render path and do not prove production threaded isolation.

The implementation centers on `tui/view.rs`, `view/renderer_model.rs`,
`view/renderer_runtime.rs`, and revision-fenced geometry. Navigation, semantic
copy, history hydration, panel confirmation visibility, and
`modes/interactive.rs` must continue to respect that ownership contract. This is
not a request to repeat an already implemented ownership refactor or to clone
`AssistantBlock`/`StreamingMarkdown` as a substitute for shared publication.

Use a test-only gate inside the actual threaded layout path, an independent
observer with a finite timeout, and an always-releasing cleanup guard. While
layout is gated, verify edits/paste/backspace, draft-sensitive Ctrl+C,
modal/popup Escape, unconditional close, terminal run settlement, bounded
snapshot retention, and stale geometry rejection. Do not use the inline test
shell as evidence of threaded responsiveness, or a Tokio timeout around a
blocking mutex as the watchdog.

Processing an edit independently still does not guarantee **visible echo** if
the sole renderer is blocked. Budget/interrupt layout and reuse valid transcript
geometry for chrome-only updates to close that separate gap. Synchronous input
parsing, filesystem completion, and blocked terminal writes also need their own
workloads.

### Replay adapter acceptance details

Start with the real PTY fixture at
`crates/octet-coding-agent/tests/startup_frame_pty.rs` and the protocol fixtures
under `crates/octet-ai/tests/fixtures/`. Extend them with scheduled semantic
chunks, timestamped PTY reads, actual server-write timestamps, attempt identity,
and correctness markers; their current deadline assertions are not latency
distributions. Respect synchronized-output frame boundaries and distinguish
application-handled input from terminal line-discipline echo.

The replay fixture speaks Chat Completions SSE or Responses SSE, whichever the
client under test requires. A fair cross-protocol fixture preserves semantic
bytes, fragment boundaries, and
schedule, not identical wire bytes. Qualify another client's selected SDK/base
URL and its Anthropic Messages/onboarding/auxiliary-request behavior before
adding its results. Package strings alone do not verify a working configuration.
Unexpected discovery/title/compaction/retry requests must be classified, never
silently consume the next answer fixture. Inject load by elapsed time, not UI
acknowledgments, so slow consumers are not accidentally given less work. Record
server backpressure and actual emission jitter.

## Historical evidence boundary

The retained Ygg 0.6.3 systems campaign measures named isolated headless modes and
`--version`, not current Octet UI latency. The Terminal-Bench aggregates do not
establish task-speed superiority. Preserve those artifacts unchanged.

The local, ignored `artifacts/ygg-vs-codex` exploratory campaign is **not qualified
for performance or reliability superiority claims**: its analyzer mixes first
content with first answer text and incompatible input-token buckets, and its
recorder applies reasoning and feature/policy configuration asymmetrically.
Correcting an analyzer cannot repair the already-executed configuration cells.
Use a new, pinned campaign; do not overwrite historical evidence with corrected
numbers and imply it was rerun.

## Review checklist

Every performance change should answer:

- Which user-visible delay or resource cost changes, at which boundary?
- What repeated work disappeared? What expensive case remains?
- Who owns the state, invalidates the cache, and enforces the queue byte budget?
- What correctness, permission, durability, or observation-order tradeoff exists?
- Which adversarial regression fails before this change?
- Which matched measurement verifies the effect, and what was not measured?
- Can this improvement be explained without saying another language is slow?
