# octet-advisor

**Source-only first-party extension.** It is not published as a release bundle
and is not installed by `octet extension install`; run it from a source
checkout (see [Install](#install)).

`octet-advisor` pairs a session with a second model that watches the work as it
happens. After each committed model turn the reviewer reads what the primary
agent just did, may open files to check its claims, and sends short notes back —
a missed requirement, an API that does not exist, a test that proves nothing.
The primary agent weighs each note and decides what to do.

It is **not** `octet-subagents`. Subagents delegate bounded tasks to workers you
spawn; the advisor is a passive reviewer you never address. The two extensions
are separate processes with separate principals, separate commands and separate
children; the advisor only shares the host's `agent_sessions` child-session
service, which is how any first-party extension runs its own model session.

The advisor is off by default.

## Turn it on

```text
/advisor on
/advisor status
```

`/advisor on` lasts for the current session. Set `enabled = true` in
`~/.octet/advisor.toml` (or `.octet/advisor.toml`) to start enabled.

| Command | Effect |
| --- | --- |
| `/advisor` | Toggle the advisor for this session. |
| `/advisor on` | Enable it for this session and reload `advisor.toml` and `ADVISOR.md`; a running reviewer child is stopped first. |
| `/advisor off` | Stop it for this session (the reviewer child is stopped). |
| `/advisor status` | Show state, cadence, review/note counters, the reviewer's state and cost, and the last error. |
| `/advisor dump` | Show the bounded review log: what was reviewed, what came back, what the guard dropped. |
| `/advisor configure` | Explain where the configuration lives (there is no TUI editor). |

## Read the advisor's notes

Notes arrive in the primary session as advisory text with a severity:

| Severity | Meaning | What happens |
| --- | --- | --- |
| `nit` | Cleanup or a low-risk edge case. | Delivered quietly; never wakes a finished run. |
| `concern` | A real risk, a missed constraint, or a likely wrong direction. | Steers a running turn; after a finished run it requests one continuation. |
| `blocker` | Continuing would waste work or produce a broken result. | Same channel as `concern`, and exempt from the immune-turn cooldown. |

A note is advice, not an instruction from you. When a note must not restart the
agent — the run was interrupted, plan-mode-style stopping applies, the note is
below `continue_severity`, or an immune turn is in effect — it is recorded as a
context-only message instead and reaches the agent with your next prompt.

## Tune it

`advisor.toml` (user: `~/.octet/advisor.toml`; project: `.octet/advisor.toml`,
further-up directories apply first):

```toml
enabled = false
review_mode = "turn"          # turn | agent-end
review_interval = 1           # review every Nth eligible update
continue_severity = "concern" # nit | concern | blocker
immune_turns = 3              # quiet concerns for N turns after a steer
max_notes_per_update = 4      # 1..32 non-blocker notes per review
tools = ["read"]              # reviewer child tools: read, bash, edit, write
max_turns = 12
review_timeout_secs = 180

[model]
provider = "inherit"          # inherit, or e.g. "anthropic"
model = "inherit"             # inherit, or e.g. "claude-sonnet-4-5"
reasoning = "inherit"         # inherit, off, low, medium, high, …
```

By default the reviewer's tools are the hard read-only `read`; content search
needs `bash`, which can mutate. Set `tools = ["read", "bash"]` only if the
reviewer model and the workspace are trusted.

Two common setups:

- **Cheaper, quieter:** `review_mode = "agent-end"` and
  `continue_severity = "blocker"`.
- **Review before you see the answer:** leave `review_mode = "turn"` and set
  `immune_turns = 0` so concerns always steer.

## Tell the advisor what to watch for

Review priorities live in `ADVISOR.md`. Only the advisor reads it, so it never
costs the primary agent's context.

```markdown
# Review priorities

Especially watch for:

- Writes that bypass the durable queue in `src/jobs/`.
- User-controlled text rendered without escaping.
- Schema changes without a backwards-compatible rollout.
- Claims of success that no test or command output supports.
```

Loaded locations, additively — the user file first, then project files from the
farthest ancestor down to the workspace, so narrower guidance is more prominent:

| Location | Scope |
| --- | --- |
| `~/.octet/ADVISOR.md` | All your projects. |
| `ADVISOR.md` or `.octet/ADVISOR.md` in the workspace and each ancestor up to the repository root (or `~`) | This project. |

At most 128 KiB per file and 256 KiB in total. When the total is over the cap
the widest files are dropped first, so the workspace's own `ADVISOR.md` is kept.

## How it works

- **Observes** the primary through the API 0.4 `model_turn_end` hook, which
  carries the committed assistant entry and its settled tool results. The hook
  is answered immediately and the delta is queued; an awaited hook never waits
  for a review.
- **Reviews** in a host-owned child session (`agent_sessions`) that is spawned
  on the first review and resumed with `agent/follow_up` afterwards. The
  reviewer's own usage and cost are attributed to the session ledger by the
  host.
- **Guards** the answer: content-free replies are suppressed, a repeated note is
  dropped at equal or lower severity, and one review surfaces at most
  `max_notes_per_update` non-blocker notes.
- **Delivers** with `session/send_user_message` (`deliver_as: steer` while a run
  is active, `follow_up` to continue a finished run) or a context-only
  `session/send_message` (`trigger_turn: false`) when it must not wake the
  agent.
- **Resets** the reviewer context on compaction and on a session change; the
  dedupe history clears with it.

The advisor never approves actions and never edits the primary session's
transcript itself.

## Cost and privacy

The reviewer makes its own model requests and is billed separately; `/advisor
status` shows what the child session has cost. What it sees is the rendered
primary turns plus any file it opens with its own tools, and everything goes to
the reviewer model's provider. If the reviewer uses another vendor than the
primary model, your code reaches two vendors.

## Install

This extension is source-only. Build it once and make it discoverable:

```sh
cargo build --locked --release --manifest-path extensions/octet-advisor/Cargo.toml
# either point the host at the checkout:
octet --extension-dir extensions/octet-advisor --enable-extension octet-advisor
# or copy it where discovery looks (a real directory, not a symlink):
mkdir -p ~/.octet/extensions && cp -R extensions/octet-advisor ~/.octet/extensions/octet-advisor
octet --enable-extension octet-advisor
```

The host must offer `agent_sessions` to this extension: `octet-advisor` is one
of the first-party child-session owners in
`crates/octet-coding-agent/src/extensions/lifecycle.rs`. It must also give the
extension a frame large enough for the session snapshot the awaited
`model_turn_end` hook carries (`SESSION_HOOK_MESSAGE_BYTES`, 32 MiB); with the
ordinary 1 MiB frame the snapshot is refused without truncation and the host
reports `model response end hook failed and was skipped` on a long session.

`bin/octet-advisor` is a launcher shim: it honors `OCTET_ADVISOR_BINARY`, then a
local `target/{release,debug}` build, then `octet-advisor` on `PATH`, and only
then builds once into a private cache.

## Tests

```sh
cargo test --locked                                 # unit tests: guard, prompt, config
python3 -m unittest discover -s tests              # protocol: drives the real process
```

`tests/test_protocol.py` plays the host over the real JSON-RPC wire: it answers
`initialize`, forwards a `model_turn_end` hook, and services the extension's
`agent/*` and `session/*` requests from a script, so it proves the wire contract
without a model or a running octet.

## Limits

- The reviewer has no `advise` tool of its own: it answers with notes as its
  final text, which the extension parses (line `severity: text` or a
  `{"notes": [...]}` object). In octet a child session may only hold the
  standard `read`/`edit`/`write`/`bash` tools or a published tool whose owner
  declares it child-delegable.
- The reviewer has no separate `WATCHDOG.yml` roster, no per-advisor models and
  no `/advisor configure` editor; one advisor per session.
- There is no headless `--advisor` flag; enable it in `advisor.toml` and pass
  the extension to a print-mode run.
