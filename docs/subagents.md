# Subagents

octet's `octet-subagents` extension delegates a bounded task to a named
background worker while the parent session keeps working. octet owns the child
conversations, permissions, persistence, limits, and shutdown; the extension owns
only decomposition and completion policy. It is not an agent team, swarm, graph
runtime, or a second model loop.

Bundle documentation: [extension README](../extensions/octet-subagents/README.md)
· [runtime reference](../extensions/octet-subagents/REFERENCE.md).

## What a worker is

- **Depth one.** A worker cannot spawn another worker; a descendant observed at
  depth two is interrupted immediately.
- **Bounded.** At most sixteen active children and thirty-two retained workers per
  parent owner. Wall-time, turn, cost, and output ceilings are optional per spawn
  and default to the parent session's settings (an unlimited parent stays
  unlimited).
- **Scoped.** The default tool grant is the parent's full standard scope
  (`read`, `edit`, `write`, `bash`); `tools: ["read"]`
  narrows a worker to hard read-only. Any other name must be a tool the parent
  publishes whose owner declared it child-delegable (`tool_delegation_v1`), for
  example an indexed search tool; the host refuses names it does not admit.
  Workers inherit cwd, environment, sandbox,
  approval policy, and extension policy — a shared filesystem is **not**
  isolation.
- **Owned by the session, run by a host run.** The host creates the child
  conversation and detaches, rather than discards, its record when the owning
  run ends. See
  [session-scoped delegation](#session-scoped-delegation) for what that means
  when a worker outlives the turn that spawned it.

## Resource context and provider hooks

Deferred startup binds each extension's child-session service when that process
attaches, even if another extension already supplies subagent services. Model
lookup and spawning are ready after that extension's startup completes. A binding
refusal names the `agent_sessions` dispatch stage: wait for startup, then retry.

Workers receive a frozen copy of the parent's published system/resource context
and their own restricted tool snapshot. A parent frontend's live resource-discovery
guard stays on the parent: workers have separate session owners and no frontend
discovery phase. Spawn and continuation therefore work with resource-contributing
extensions, including the Pi adapter, without borrowing the parent's resource lease.
Parent resource retirement still blocks parent inference until discovery settles.

Other provider-context hooks remain inherited and use the child's own session
context; authority refusals remain fail-closed. Rust embedders can mark a
frontend-only guard with `ProviderContextHook::inherit_in_child_session() = false`
when children use the already-authorized frozen snapshot. The default is `true`.
Refusal diagnostics identify the context hook's registration number and declared
hook or extension name, without exposing callback error text. Check that hook's
configuration and session binding before retrying.

Pi tool-call permission hooks stay enabled on workers. Each live worker uses its
own host-issued session owner, history and session ID, without taking the lead's
terminal or composer. Starting a worker does not switch the frontend lifecycle;
only a root session replacement sends the adapter's `session_start` binding.
Session-dependent tool hooks use ordered native dispatch so their real session
writer remains available, including for batched read/bash requests. Other hooks
retain normal parallel tool scheduling. Rust hooks can declare that dependency
with `ToolCallHook::requires_session_driver()`.

Compaction preserves the lead owner. An adapter restart rebinds that owner even
when a read-only history publication is temporarily unavailable; refreshing the
history restores reads without granting stale contexts authority. Worker status
and targeted waits remain usable afterward, and a targeted `subagent_wait`
returns the worker's final summary. Retired owners still cannot act, and workers
never borrow the parent's frontend resource-discovery guard.

## Per-worker provider, model, and reasoning

`subagent_spawn` accepts optional `provider`, `model`, and `reasoning` identifiers.
Omitted values (or `inherit`) inherit the parent's selection. Explicit selections
require negotiated `agent_model_selection_v1`; older hosts fail closed before
creating a worker. The host resolves configured, credential-available routes and
never substitutes the parent model for an unknown or unavailable route.
Workers retain the selected catalog entry's pricing and long-context tiers,
including Codex `gpt-6.1-sol`, just as a normal session selecting that model does.

Use `subagent_models` first to discover exact identifiers and supported reasoning:

```json
{"query": "haiku", "limit": 10}
```

`query` is optional plain text (at most 128 UTF-8 bytes); `limit` defaults to 50
and is bounded to 1–100. Results contain `models` and `truncated`; rows expose
provider/model identifiers, display name, reasoning levels, context window and
maximum output tokens, never credentials. Narrow the query when truncated.
Discovery is owner-bound and read-only; it does not authenticate or start workers.

Reasoning identifiers are `inherit`, `off`, `on`, `minimal`, `low`, `medium`,
`high`, `xhigh`, `max`, and `ultra`; use the choices returned for the target model.
`on` supports binary/always-on models; the host remains authoritative.

Supply an explicit model with an explicit provider. Unknown routes and unsupported
reasoning fail with `unsupported_model` / `unsupported_reasoning`. The host alone
normalizes reasoning against configured model metadata. The legacy
`reasoning_capability` input is only a compatibility hint and cannot affect
execution. Requested and host-confirmed effective selections stay separate in
the inspector, survive restoration, and are preserved by continuation. Host
`policy.resolved_model` carries effective provider/model and serialized
`ReasoningConfig`; the extension does not guess an effective route or clamp effort.

## Drive the fleet

Use `/extensions` to enable, disable or configure the extension. Runtime worker
inspection and control belong to `/subagents`, which appears in slash completion
when the first-party extension is ready:

| Command | Use |
| --- | --- |
| `/subagents`, `/subagents list`, `/subagents status` | Host-owned live roster, including during a run; Up/Down selects, Enter opens a read-only transcript, Ctrl+X stops the selected worker. |
| `/subagents inspect <name-or-id>` | Cached read-only worker detail. |
| `/subagents wait [name-or-id]` | Explicit parent wait; also the owner-bound reattach pass. |
| `/subagents reattach [name-or-id]` | Force the owner-bound reattachment pass. |
| `/subagents stop <name-or-id\|all>` | Request owner-bound interruption of one worker or every running worker. |
| `/subagents open-all <tmux\|herdr>` | Plan one pane per worker; opening them is blocked for now. |

To stop every worker owned by this session, enter `/subagents stop all`; to stop
one, enter `/subagents stop <name-or-id>` or select it in the roster and press
Ctrl+X. Roster and stop controls stay available while the parent is running;
other commands queue until idle. The live roster points at `/subagents`.
Acceptance requests interruption, not immediate settlement: a worker may briefly
remain `stopping`. Cancelling a wait does not stop its worker.

Live roster token counts use rounded `K`, `M`, `B`, and `T` suffixes (for example,
`284K`, `1.2M`, and `1.5B`). A `~` still marks an output estimate; compact labels
do not change exact usage, budgets, or costs.

Live text and reasoning output estimates publish at a coalesced cadence of about
30 updates per second per worker (33 ms), including the last delta of a burst
when the provider pauses. The bounded host watch stream replaces old snapshots;
no `/subagents` command or keypress is needed to refresh the inline counts.
The transcript accepts host revisions in order and reserves only the peak number
of worker-detail rows used by the live wave, bounded by its current child count.
Finishing siblings do not bounce earlier rows; settlement releases those slots.
Repeated waits and status checks keep one history entry for unchanged work,
including across compaction. Identical settled summaries for the same workers
are omitted, and consecutive roster bands share one spacing row.
`~` means a UTF-8-byte estimate, not provider-reported or billed usage. Reported
totals replace estimates on settlement; retries discard their provisional counts.
No estimate enters token/cost budgets or the exactly-once delegated ledger.
This is a scheduling cadence, not a provider or terminal latency guarantee.

The parent ledger carries the child's latest provider-operation endpoint/model
and sums the child's originally settled costs across model changes. Repeated
snapshots and resumed sessions count each child's increments exactly once.

The model-facing equivalents are `subagent_models`, `subagent_spawn`, `subagent_status`,
`subagent_wait`, `subagent_stop`, and `subagent_continue`.

When `octet-subagents` is enabled and admitted, these names stay owned by octet,
including when the Pi adapter loads `pi-subagents` or another package with the
same tool names. Conflicting Pi tools are withheld from the model and a warning
names the package and tools once per adapter process. The package's unrelated
tools and commands still work. Native `subagent_wait` uses `target` and
`timeout_seconds`, not the Pi package's async-run schema. With `octet-subagents`
disabled, the Pi tools remain available under their original names.

## Open the fleet in panes

`/subagents open-all tmux` or `/subagents open-all herdr` is the escape hatch: it plans to pluck the parent session and every
**running** worker out of the read-only parent-controlled panel and reopen each
as its own interactive octet session, one pane or window per session. Pane
execution is **Partial**: every pane stays blocked until the host can hand a
session over atomically, so today it reports the plan
([details](../extensions/octet-subagents/README.md#open-the-fleet-in-panes)). That is the doorway to orchestrating a worker — and a multimodel fleet —
independently of the parent.

- **Fail closed when the multiplexer is absent.** `tmux`/`herdr` (and the `octet`
  binary) are found with a read-only `PATH` lookup; if one is missing, the command
  refuses with an actionable message. octet never downloads or installs a
  multiplexer.
- **Host-launchable workers only.** A pane is planned for the parent plus each
  worker the host reports as launchable (`launchable` / `launch_blocked` on every
  `agent/list` row: settled, detached, or reattached work). A worker that is still
  live in the owning process, parked at the host approval boundary, or whose
  transcript is gone is not launchable — one session has one writer, and opening a
  parked worker would be unattended mutation — so it gets no pane, and is **named
  in the report** with the approve/reattach step: a detached worker is alive and
  reattachable, so dropping its row silently would be wrong, and opening a stale
  pane for it would target the wrong session.
- **Bounded.** At most seventeen panes (the sixteen-worker fleet cap plus the parent);
  above that the whole request is refused before anything is created.
- **Shell-safe.** Every session id, path, and flag is a separate `argv` element,
  the multiplexer is always invoked with an argv list and never through a shell,
  and a session id or worker handle carrying a shell metacharacter is rejected
  before a command line exists.
- **No secrets.** Only the opaque, path-free `agent-session:<sha256>` reference
  and the host session id ever reach a command line or a notice. Credentials,
  tokens, and transcript paths are never read, printed, or passed.
- **Clean failure.** Panes are created one at a time; the first failure stops the
  run, reports exactly what exists, destroys nothing, and is safe to re-run.
- **Ownership.** herdr's documented agent guardrail requires `HERDR_ENV=1`, so
  open-all refuses to drive a herdr session it does not own.

The parent pane resumes the host session id directly. A worker pane resumes the
opaque, path-free `agent-session:<sha256>` handle the host publishes on each
`agent/list` row (`octet_agent::delegated_session_reference`), and
`octet --resume agent-session:<sha256>` resolves it end to end:

- `SessionStore::path_by_id` recognizes the handle
  (`crates/octet-coding-agent/src/session_store.rs`) and resolves it through
  `octet_agent::delegation::resolve_launchable_child_session(session_directory,
  reference)` — no live agent, no credential, no network. The resolved host-only
  transcript path is handed to the launcher, so the pane opens **that child's own
  session**: its own history is replayed and appended, never the parent's and never
  a stale transcript.
- The `agent-session:` prefix is reserved in the `--resume` namespace. A handle is
  either a strict `agent-session:` + 64 lowercase hex token that resolves to a
  launchable child, or a refusal; it is never reinterpreted as an ordinary session
  id, and an unlaunchable handle never falls back to another session.
- The token is validated **before any filesystem work**, so a shell
  metacharacter, a control byte, or a path component (`..`, `/`) can never reach a
  path join. The resolved path is then confined to the session store's private
  `.delegation/team-*/` directory, so a forged or copied roster entry that hashes
  to the same handle cannot escape it.
- Every refusal is typed (`DelegatedHandleRefusal`), bounded, actionable, and
  free of credentials, paths, and session secrets:
  `malformed_worker_handle`, `delegation_roster_unavailable`, `unknown_worker_handle`,
  `worker_awaiting_approval`, `worker_live_in_owning_process`,
  `worker_transcript_missing`, `worker_handle_outside_delegation`. Nothing panics,
  and nothing silently opens a different session. A worker parked at the approval
  boundary is specifically not openable for unattended mutation.
- Ordinary `--resume <session-id>` and the session picker are unchanged: an
  ordinary id keeps exactly its previous `<session-dir>/<id>.jsonl` resolution, and
  the picker remains a flat, non-recursive view that never offers a delegated
  child.

The extension half of the pane plan still needs its one-line policy flip, and it
lives in the `octet-subagents` bundle (recorded here because that bundle is
versioned separately): `launcher.py::resolve_worker_pane` currently hardcodes
`resolvable=False` with `WORKER_PANE_BLOCKED_REASON`, and `plan_open_all` plans
only `active` workers. With the handle resolved, it should instead read the host's
`launchable` / `launch_blocked` from the `agent/list` row (today the extension's
`Worker` model drops both), set `resolvable=True` for a launchable worker, carry
`launch_blocked` as the bounded blocked reason otherwise, and plan a pane for every
host-launchable worker rather than only for a running one. Until that flip lands,
the worker pane is reported **blocked**, naming that exact reason, rather than
fabricating a resume. The normal read-only parent-controlled mode is unaffected.

## Session-scoped delegation

A worker is not a detached OS process. Its record is owned by the **session**,
not by the run that spawned it: the end of the owning run (including an aborted
or dropped turn) records an explicit `run_detached` boundary and leaves the
worker discoverable. Owner teardown parks the worker for reattachment while
retaining any settled status, output/error, and completion time; explicit stop
or team shutdown still stops execution. Each root has a separate durable roster
(`fleet-<owner hash>.json`) beside its root-scoped lease in the delegation
session directory. It carries each worker's id, name, task, child-session
reference, status, and consumed budget, so the owning session can reattach it on
a later turn and a restarted process can reconstruct it without losing it
silently. Matching legacy `fleet.json` snapshots are read-only migration sources;
new scoped snapshots take precedence. An observer denied the fleet lease can
inspect but cannot admit mutations or start a worker. On later takeover it
reloads the current authoritative roster under its new claim before any
admission or roster write; an absent or stale claim refuses new work rather
than acknowledging a worker without a durable record. Execution caps do not
drift up across that boundary: reattachment takes a slot per runnable record
and leaves the excess visibly detached. Records with no undelivered task settle
without reserving execution slots, so they cannot starve runnable siblings.
A follow-up to a recovered, settled worker needs a free slot before acceptance;
if capacity is full it is rejected without queuing or extending its deadline.

`/reload` replaces the root agent, so it is an owner teardown. A settled worker
(done, limit reached, failed, timed out or interrupted) only waits for a later
follow-up, so a reload parks it with its outcome and child session retained and
never refuses because of it; `subagent_continue` resumes it under the new owner,
including after a host binary reload. A worker that is still running, or holds
accepted work it has not started, blocks plain and automatic reloads. `/reload
--force` is the explicit decision to detach it: the worker stops through its
cancellation path, its durable record is written before the reload proceeds,
undelivered tasks reattach on the next turn and delivered work is never
replayed. If the forced reload does not replace the owner after all, the kept
App reattaches the parked workers immediately.

The restart roster remains bounded to 256 KiB. When completed/limit-reached
output would exceed that budget, the roster retains explicitly marked output
prefixes; complete committed responses remain in the referenced child sessions.
Approval reasons and failure diagnostics are not shortened by this output budget,
and oversized metadata still fails closed.

Initial tasks and accepted follow-ups persist their payload, random delivery
identity, and failed-delivery count before acknowledgement. Accepted direct
steering also keeps its payload and delivery identity in the durable FIFO until
the child session confirms delivery, including while a channel notification or
an uncommitted prompt holds a process-local attempt. Restart reconciliation
uses delivery identities on the child session's active ancestry, not matching
text: identical requests remain distinct work. Explicit resume drains older
accepted work before the new follow-up; process-local commands only wake that
durable queue. Undelivered startup or prompt failures are retained for explicit
retry and dead-lettered after three failed attempts, with durable diagnostics.
Unreadable child-session authority retains accepted payloads and retry counts
without executing them. After repair, both automatic reattachment and explicit
resume reconcile delivery identities before replaying only undelivered inputs.
If reattachment finds no undelivered task, the worker settles as `interrupted`
with an explicit continuation hint rather than waiting forever as `pending`.
Its session, usage, and buffered messages remain available to `subagent_continue`.
A delivered prompt or checkpoint alone is not proof of successful completion;
reattachment neither invents success nor automatically replays delivered work.
Worker panics are supervised and wake parent waiters; neither an old supervisor
nor an old worker's cleanup can settle a newer worker incarnation. The standard
release build retains panic unwinding so this isolation also works in installed
binaries; an embedder choosing `panic = "abort"` instead terminates the process.

The extension models the gap as **detached, not dead**:

- A worker whose host record is no longer reported becomes `detached` (the wire
  state stays `orphaned`) instead of a terminal row: `detached` is true,
  `reattachable` reports whether its durable session reference was already
  observed, `detached_at_ms` records when detachment was first seen, and its
  summaries, errors, usage, and the complete sibling roster are retained.
- When the owning session republishes the live record, the extension **reattaches**
  automatically: `detached` clears, `reattach_count` increments,
  `last_reattached_at_ms` is recorded, and the bounded detachment note is cleared
  (a real host error is preserved). `/subagents wait` forces that pass.
- A targeted wait result carries
  `reattachment: {state: "detached"|"reattached"}` so the caller always knows
  which one happened. The cached/narrow fallback states plainly that it performed
  no wait — never a silent stall and never a fake success.
- If the host parks a detached worker at the approval boundary, the extension
  renders the bounded `awaiting approval` state. `subagent_continue` refuses it
  with `worker_awaiting_approval`, because queueing work into a parked worker
  would be unattended mutation; `subagent_stop` still stops it explicitly.
- `open-all` composes with the same contract: only workers whose host row is
  `launchable` are planned, each through the host's opaque `agent-session:<sha256>`
  handle, so a pane never targets a stale session and `octet --resume` refuses the
  same rows the host does. A detached or parked worker is excluded **and named** in
  the report with its reattach/approve step, and a worker reattached by
  `/subagents wait` is planned again on the next run.

## Where the rest lives

- [Extension README](../extensions/octet-subagents/README.md): install, enable,
  and the quick start.
- [Runtime reference](../extensions/octet-subagents/REFERENCE.md): exact tool
  contracts, safety model, states, presentation, and release smoke recipe.
- [Sessions](sessions.md) · [Models, providers and reasoning](providers.md) ·
  [tmux setup](tmux.md).
