# CLI reference

[Documentation](README.md) · [Getting started](getting-started.md) · [Slash commands](commands.md)

```sh
octet --safe-mode --model claude-sonnet-4-6
octet -p "Explain the code" --tools read
```

Uppercase words are values you supply, and `[brackets]` are optional. This page
comes from the source, not from captured `--help` output. For exact parser
behavior run `octet --help`, `octet sessions --help` or
`octet migrate pi --help`. Nested-command choices, generated extension flags and
defaults that aren't listed here aren't guessed.

<a id="frontend-model-and-workspace"></a>

## Run options

| Option | What it does |
| --- | --- |
| `-p`, `--print` PROMPT | Print the final answer to stdout. Tools stay available. |
| `--mode rpc` | Pi-compatible JSONL automation. Can't be combined with `--print`. Separate from [native-host protocol 1](sdk.md) and extension API 0.4. [Limits](terminal.md#choose-a-frontend). |
| `--plain` | Chronological output, no cursor control. |
| `--color VALUE` | Color mode, such as `auto`. Terminal capability fallbacks still apply. |
| `--mouse auto\|terminal\|off\|app` | Default `auto`: native scrollback and selection without mouse capture. Explicit `app` opts into in-app wheel scrolling and drag selection. |
| `--tern auto\|on\|off` | Default `auto`: octet draws native Tern surfaces only inside a Tern pane. `on` forces negotiation anywhere, `off` always uses the terminal renderer. |
| `--show-reasoning` | Show reasoning instead of the collapsed default. |
| `--show-images` | Show tool-result images inline on compatible terminals. Off by default. It isn't upload permission or attachment consent. [Behavior](terminal.md#tool-evidence-and-worker-activity). |
| `--theme NAME` | Pick the built-in `auto`, `light` or `dark`, or a discovered TOML theme by file stem. [Theme discovery](themes.md). |
| `--model ID` | Choose the model. Overrides a resumed session's model. |
| `--reasoning LEVEL`, `--thinking LEVEL`, `--reasoning budget=N` | Reasoning effort, or a token budget where supported. [Levels](providers.md#reasoning). |
| `--cache-retention VALUE` | Provider cache retention, such as `short`. |
| `--cache-warming off\|streaming\|idle` | Billable prompt-cache refresh policy; default `streaming`. Overrides `OCTET_CACHE_WARMING` and user configuration. [Details](cache-warming.md). |
| `--max-turns N` | Limit model turns. |
| `--workspace PATH` | Workspace root for relative tool paths and the default bash directory. |
| `--workspace-trusted`, `--trust-workspace` | Load project config, instructions and resources. Can't relax global safety limits or grant extension trust. |
| `--no-context-files` | Don't compose context files. |
| `--offline` | Skip optional discovery and the background models.dev metadata refresh, and turn off remote media reads. Inference can still use the network. |
| `--strict-config` | Unknown config keys are errors, not warnings. Same as `strict_config = true`. |

See also [Terminal](terminal.md), [Models](providers.md) and
[Settings](configuration.md#settings).

RPC assistant messages use the completed response's settled cost, not a fresh
calculation from the current catalog. Their `usage.cost` is `null` when pricing
is unknown, and a known zero is different. Known total-dollar projections
include the sub-microdollar remainder, and the exact integer cost stays in the
session ledger. Aggregate scalar costs are known subtotals whenever usage is
uncertain or an operation is unpriced.

`/cache-warming` reports mode, scheduler/economic decisions and known refresh
spend; `/cache-warming MODE` persists the user setting. The local command never
becomes model input. In print/plain it reports on stderr. RPC `get_state` and
`get_session_stats` expose `cacheWarmingMode` and `cacheWarmingStatus`;
`get_state` also exposes `showCacheMissNotices`. RPC maintenance emits
`cache_warmed` with `usage`, exact integer `cost`, and `extensionOverride`,
without assistant-message or turn events. Its usage is session-only.

## Workspace selection

Without `--workspace`, octet starts from the process's current directory (not
`$PWD`), uses the nearest ancestor with a `.git` directory or worktree `.git`
file, and otherwise keeps the current directory. Discovery stops **before your
home directory**: a dotfiles repository at `~/.git` doesn't make all your home
projects share one workspace. Launching at home still uses home. Paths are
canonicalized, including symlinked home and invocation paths.

`--workspace PATH` always wins, including `--workspace "$HOME"`. The selected
root controls relative tool paths, default shell cwd, trusted project resources
and [workspace-scoped sessions](sessions.md#resume-and-branch). A subdirectory
of an ordinary project still uses that project's Git root by default.

## Tools and limits

| Option | What it does |
| --- | --- |
| `--tools NAMES`, `--exclude-tools NAMES` | Final case-sensitive, comma-separated allowlist or exclusions, such as `read,bash`. Extension names retain their exact spelling, such as `mcpScript`. |
| `--powershell` | Add the Windows `powershell` tool. It is already the default Windows shell; the flag keeps it beside `bash` when `--shell-path` selects Bash. It never removes `bash`, can't be combined with an exclusive `--tools` or `--no-tools` list, and reports itself inert on hosts without PowerShell. |
| `--models PATTERNS` | Ordered, comma-separated model scope for selection and Ctrl+P cycling: `provider/*`, a literal `provider/model`, or a bare-id glob, each with an optional real `:level` suffix. The first requested match is the default for a new session, and a miss warns without discarding the rest. `/scoped-models` saves the same ordered patterns. |
| `--no-tools` | Disable all tools. Can't be combined with `--tools`. |
| `--no-edit` | Disable `edit` and `write`. |
| `--no-write` | Disable whole-file `write`. |
| `--no-process`, `--no-shell` | No commands. The two are equivalent. |
| `--allow-shell` | Turn on the shell capability. It doesn't bypass separate process or effect gates. |
| `--effect-policy controlled_bash_approval\|controlled\|unsafe_host` | Set [effect admission](tools.md#authority-profiles). Default `unsafe_host`. |
| `--safe-mode` | Approval for every bash call and file change. Forces external paths off and removes the implicit authority that starts enabled extensions, so an ungranted extension stays stopped while an explicitly granted one still starts. Can't be combined with `--effect-policy`. |
| `--shell-path PATH` | Use this Bash-compatible shell. `$SHELL` isn't read. On Windows it also selects `bash` instead of the default `powershell` tool. |
| `--bash-timeout-secs N`, `--exec-timeout-secs N` | Optional command-timeout ceiling in seconds. No deadline by default; cancellation still applies. |
| `--max-output-bytes N` | Output capture limit. The example config uses `1048576`. |
| `--allow-remote-read` | Allow HTTPS image and audio reads. Off by default. Can't be combined with `--offline`. |
| `--telemetry PATH` | Opt in to owner-only telemetry, kept apart from sessions, with no raw prompts or tool payloads. |

[Tools and permissions](tools.md) explains why full access isn't a sandbox.

Hard token and cost ceilings also need an enforceable provider output limit.
Routes that omit that bound (including Codex Responses, presets that explicitly
omit `max_output_tokens`, and native Responses compaction) refuse hard-ceiling
admission before dispatch. A catalog output maximum doesn't substitute for a
wire-enforced bound. Without those ceilings the ordinary uncapped route stays
available, and that doesn't clear historical usage uncertainty.

## Provider setup

In the interactive first-run flow, an empty catalog with no explicit model
selection opens **Add an API key** first, then **Sign in with ChatGPT / other
supported OAuth subscriptions**, **Local/self-hosted models** and **Continue
without a provider**. Use `/setup` in an existing TUI session to open that
wizard on demand. Your current model, session and default stay in place until
you switch with `/model`. API-key entry is masked and saved only after review,
to owner-private, recoverable storage. It's never a command-line secret
argument. The subscription choices are ChatGPT (Codex), GitHub Copilot, Grok, Kimi Code, Meta and OpenRouter. See
[first-run behavior and credential
privacy](providers.md#first-run-setup-unreleased). The `octet setup` subcommand
below still configures explicit custom endpoints, and print and RPC modes never
open onboarding. With no provider, headless startup recommends `octet --safe-mode`
in a terminal for that first-run flow, or `octet setup --help` for endpoint options;
it omits an empty availability list.

```text
octet --login codex
octet --logout PROVIDER

octet setup --preset lm-studio --manual-model ID [--yes]
octet setup --preset litellm --endpoint URL [--api-key-env VAR] [--yes]
octet setup --endpoint URL [--api-key-env VAR] [--model ID|--manual-model ID] [--offline] [--yes]
```

`--headless` prints the device verification URL/code without opening a browser.
`--login`/`--logout` accept `codex` (`openai-codex`, `openai`), `copilot`
(`github-copilot`), `grok` (`xai-subscription`, `supergrok`), `kimi`
(`kimi-code`), `meta` (`muse`), `openrouter`, and `custom` (`openai-custom`). An
unknown provider is rejected with the full list. Each subscription provider
stores one owner-private credential and never reads another provider's.
`--logout` removes only the named provider's credential and makes no network
call. Grok, Kimi, and Meta use a device code, so `--headless` applies to them;
OpenRouter's browser login prints the URL either way. See
[subscription OAuth logins](providers.md#subscription-oauth-logins).

For Codex, `--login codex` offers browser sign-in (PKCE on `127.0.0.1:1455`, or
the registered fallback port `1457`) and device-code sign-in. `--headless` picks
the device flow and prints its verification URL and code without opening a
browser. SSH, no browser opener, or both callback ports being busy also default
or fall back to device code.

The Copilot integration takes `--login copilot [--headless]` and
`--logout copilot`, also under the alias `github-copilot`. It uses only its
private OAuth store, not environment or editor credentials. Online shared
catalogs can then discover eligible `github-copilot/<id>` models, and offline
adds none. First-run subscription setup also offers this device flow through
`/setup`, but TUI `/login copilot` isn't integrated. Native-host protocol 1
gains no auth command or credential field. [Limits and unrun live
qualification](providers.md#github-copilot-unreleased-candidate).

Setup shows a review and writes nothing until you pass `--yes`.
`--preset lm-studio` allows LM Studio's default endpoint, otherwise pass
`--endpoint URL`. `--preset litellm` needs `--endpoint URL` and reads limits
and prices from the proxy's `/model/info`. `--offline --manual-model ID` sets up
without probing anything. How it works: [Local and custom
endpoints](providers.md#local-and-custom-endpoints).

| Option | What it does |
| --- | --- |
| `--model ID` | Pick from discovered models. Without it, setup takes the first one whose context window is known. |
| `--manual-model ID` | Supply a model when discovery doesn't work. Conflicts with `--model`. |
| `--api-key-env VAR` | Point at a credential in the environment instead of embedding one. |
| `--no-auth` | Use no authentication. Conflicts with `--api-key-env`. |
| `--provider ID` | Custom registry provider ID. Not a display label or a model transport ID. |
| `--label LABEL` | Provider display label. |
| `--replace` | Allow replacing an existing provider entry. Doesn't skip confirmation or the stale-snapshot check. |
| `--yes` | Commit the reviewed change. Rejected if the registry changed since the snapshot. |
| `--cancel` | Cancel without writing. Conflicts with `--yes`. It isn't an offline switch. |

## Sessions and diagnostics

`extension list`, `--list-models`, `sessions list` and `sessions search` align
columns by display width on terminals. Descriptive text is ellipsized to fit;
long identifiers wrap without losing their values. Redirected output keeps the
full tab-separated rows and the same headers.

```text
octet --continue  # -c also continues
octet -r "prompt after choosing a session"  # boolean resume picker
octet --resume [SESSION_ID]
octet --fork [ID|PATH]
octet --session FILE.jsonl
octet --session-dir PATH
octet --no-session  # also with -p, --mode json or --mode rpc

octet sessions list [--query TEXT]
octet sessions inspect ID
octet sessions rename ID "NAME"
octet sessions tag ID TAG...
octet sessions export ID [--format json|jsonl|html] [--output PATH] [--force] [--include-secrets]
octet sessions import PATH
octet sessions share ID [--yes]
octet sessions delete ID
octet sessions repair ID
octet doctor
```

`--continue` picks the latest session in this workspace. A bare `--resume` or
`--fork` opens a picker. `--continue`, `--resume` and `--fork` can't be
combined. Fork creates a new session before startup. Pi-style `-r` is a boolean
picker flag and does not consume the following prompt; native `--resume ID`
retains explicit-ID selection. `--session FILE.jsonl` addresses a session by its
file: the first run creates it there (and any missing parent directories) and
later runs resume it, outside the workspace store. A Pi v3 session file is never
modified: each launch imports it as a new session in this workspace (as `octet
sessions import` does) and resumes that copy.
`--no-session` keeps the conversation out of the session store in any frontend,
including the TUI: octet records only accounting and discards the transcript on exit.

`list` and `inspect` are read-only. `delete` moves to a recoverable trash.
`repair` backs up first, then removes only a torn final append. `export` redacts
by default, refuses an existing destination without `--force` and warns on
`--include-secrets`. Both formats always leave out private extension metadata,
so opting out of credential scrubbing doesn't widen that boundary. JSONL is
Octet's whole durable graph, **not Pi output**; HTML is view-only. Import creates
a new private session from supported Octet or Pi v3 data, refusing unsupported
semantics and never granting imported extension/effect authority. Sharing requires
review and explicit confirmation of an exact redacted snapshot. The review path,
SHA-256 and redaction count each print on their own control-safe line in both
terminals and pipes; `--yes` authorizes
an **unlisted**, not private, GitHub gist. Anyone with its link can read it.
No upload is attempted before approval, and cancellation cannot undo an accepted
publication. `doctor` runs
read-mostly checks without starting an agent or an extension. Models that an
extension adds are therefore missing from its count, and it names the extensions
that can add some. `--list-models` does start those extensions, if you enabled and
trust them, and lists their models under the names `--model` accepts. If one of
them fails, octet warns and lists the rest. A Pi extension that was left out of
your Pi setup is named when a session starts, not here. See [Sessions](sessions.md).

## Local evaluation

```text
octet eval run SUITE [--artifact-dir DIR] [--baseline REPORT.json]
octet eval run SUITE --model-profile /absolute/private-model.json
```

The console report prints its summary, backend, cases and totals on separate
lines in both terminals and pipes, with untrusted controls neutralized.

The default is a harness-owned scripted fixture, **not** a model benchmark.
`--model-profile` explicitly selects an independently running local model
server. The profile is an owner-private regular JSON file (at most 16 KiB, no
symlinks or hardlinks) shaped like this:

```json
{
  "schema": "octet-eval-model-1",
  "base_url": "http://127.0.0.1:8000/v1/",
  "model": "operator-selected-model",
  "api_key": "",
  "context_window": 32768,
  "max_output_tokens": 1024,
  "pricing": {"input": 0, "output": 0, "cache_read": 0, "cache_write_5m": 0}
}
```

The endpoint must be literal-loopback HTTP with an explicit non-default port and
a `/v1/` path: no DNS names, remote destinations, redirects, query strings,
custom headers or ambient credentials. `api_key` is required, and empty means
none. Pricing is optional, but when present all four integer rates are required,
in microdollars per million tokens, and explicit zeros declare a free server.
Missing pricing stays **unknown**, not free. Local routing doesn't prove the
server itself avoids downstream paid inference. Model mode rejects scripted
fixture replies in the suite.

<details>
<summary>Limits and reports</summary>

Each case uses a new private HOME, workspace and session, a cleared environment,
no tools or context files, one model turn, and the literal prompt on stdin. The
profile's token limit and any known-price case cost ceiling constrain admission.
Unknown pricing with a cost ceiling refuses before inference, and there's no
aggregate run-wide cost ceiling.

`--case-timeout-ms N` defaults to 60000 (range 1–120000), and
`--max-output-bytes N` defaults to 262144 per stdout or stderr stream (range
1–1048576). Exceeding either bound terminates and reaps the case. A suite is
bounded to 1 MiB, 64 cases and 32 KiB per prompt. Private reports record the
backend, selected model, pass, latency, token and cost measurements, and
baseline deltas. Failed or interrupted calls keep their available durable
accounting, and missing usage or pricing is uncertain, never a made-up exact
zero. Failed cases are observations in the report, not necessarily a nonzero
harness exit.

</details>

## Instructions and resources

| Option | What it does |
| --- | --- |
| `--system-prompt [TEXT]` | Replace the whole composed instruction set. No argument means empty text. AGENTS, context and skills are ignored. |
| `--prompt NAME` | Use a named startup or print prompt. |
| `--debug-prompt` | Show the exact final expansion and template hash before sending. It can reveal sensitive included content. |
| `--prompt-template FILE-OR-DIR` | Explicit prompt source. Repeatable, applied in order. |
| `--theme-dir FILE-OR-DIR` | Extra theme directory or TOML file. Repeated paths use normal resource precedence. [Themes](themes.md). |
| `--skill-dir PATH` | Explicit skill root. |
| `--no-skills` | Skip automatic skill discovery, including resources contributed by packages and extensions. Explicit `--skill-dir` paths still load. |
| `--extension-dir PATH` | Explicit extension source. |
| `--enable-extension NAME` | Enable and save to user config, like Enable in `/extensions`. Not trust. |
| `--trust-extension NAME` | Trust the exact selected source for one run. Not activation. |

Each activation or trust flag takes one comma-separated list; repeat the flag for additional lists. A following word is a prompt or subcommand.

[Instructions](instructions.md) and [resource discovery](resources.md) cover
precedence, file limits, trust and reload.

## Packages

Reviewed local archives:

```text
octet extension install --path ARCHIVE
octet extension update --path ARCHIVE
octet extension list
```

Each bundle names the octet versions it runs on: 0.10.10 bundles require
`=0.10.10`, and later ones [accept newer releases too](extensions.md#compatibility). See the
[0.10.10 release notes](releases/v0.10.10.md) and the version-pinned GitHub release
for published assets. Catalog installs need verified published assets that
match the running host version:

```text
octet extension install NAME
octet extension install --all
octet extension update NAME
octet extension update --all
octet extension remove NAME
```

`octet extensions` is another name for `octet extension`.

The executable catalog is `octet-codemode`, `octet-computer-use`, `octet-mcp`,
`octet-pi-compat`, `octet-subagents` and `octet-web-search`. See
[Pi compatibility](pi-compatibility.md) for adapter setup. Checksummed bundles are validated in staging
before publication under `~/.octet/extensions/<id>`, and a local update must match
the managed package ID. Linux/macOS updates use atomic directory exchange;
Windows uses locked, recoverable replacement, not an atomic swap. Close programs
using a Windows bundle before updating; after an interruption, `octet extension
list` or global managed discovery recovers the pending update. See
[Windows update recovery](windows.md#managed-extension-updates-unreleased).
`install --all` (or `/extensions install` in the TUI) installs every catalog bundle
that is not installed yet and leaves installed ones untouched. `update --all`
updates the official bundles you installed from a release; one you installed with
`--path` stays as it is until you run `octet extension update NAME`.
Nothing runs at install: no hook, dependency setup, activation,
trust or launch. Packaged skills must be loaded explicitly. See
[Extensions](extensions.md).

`--experimental-streamable-http-mcp` is a one-shot opt-in, by the process owner,
to remote MCP that's otherwise blocked. Local stdio MCP doesn't need it. Read
the [MCP gate and
defects](../extensions/octet-mcp/README.md#experimental-streamable-http-gate)
first. It isn't stable.

<a id="pi-interoperability"></a>

## Pi import

```text
octet migrate pi [--dry-run | --yes | --undo | --details | --json] [--pi-home PATH] [--project PATH] [--npm-root PATH]
```

Without flags it shows a short overview and asks before turning your Pi setup on
(installing and enabling the Pi adapter, with octet's config backed up first).
`--dry-run` shows the overview and changes nothing; `--yes` skips the question;
`--undo` turns the adapter off. The overview uses styling only on a terminal;
`NO_COLOR`, `--color never` and redirected output keep it plain. Untrusted paths
remain control-safe in either form. The scan uses no model tokens and runs no
package code, and Pi's settings are never written. `--json` gives versioned machine output, and `--npm-root` adds
an explicit legacy `node_modules` search root. `octet migrate import pi` and
`octet migrate restore` are separate, explicit steps that never copy credentials
or modify Pi sources. Inventory classifications aren't runtime compatibility
claims. The optional [Pi extension adapter](pi-compatibility.md) is a separate
adapter with its own acceptance ledger and explicit
[`--from-pi` setup](pi-compatibility.md#bring-your-pi-extensions). The import and restore bounds are in [Pi
import and restore](pi-migration.md), and [native provider
support](providers.md) is independent of Pi extensions.

<a id="updates-and-legacy-inputs"></a>

## Updates and old flags

`/changelog` opens this binary's **current-version** release notes in the
interactive TUI, including without a configured model. The read-only report uses
rich Markdown, starts at the first row, and supports Up and Down, PageUp and
PageDown, Home and End. Escape or Left closes it. It's available during active
work without interrupting the run or adding notes to the conversation.

<details>
<summary>Where the changelog hint appears</summary>

The muted `/changelog` hint sits beside the access label below the splash
version. In application mouse mode, clicking the byte mark gives a finite blink
and highlight; rapid clicks blend a bounded rainbow. Historical marks stay
static and consume clicks without starting text selection. Double-clicking
splash text selects only the word on that row, keeping the prompt below separate.
Narrow terminals stack the details. When startup finds a newer stable
release, an accent update hint replaces the changelog hint, and `octet update` uses rich Markdown
inline-code styling rather than visible backticks. A late result appears once as
a UI-only notice with the same rich action, instead of repainting historical
splash rows. Release notes are compiled into the binary, so no network fetch,
workspace file or model request is used. Plain and print modes reject the
command with guidance to open the interactive TUI. RPC returns its existing
error response for prompt, steer or follow-up invocations. None of these paths
sends release-note requests to a provider or changes an API version.

</details>

`/update` checks for a newer release and points you to `octet update`. That's
the command, not a verified octet channel, and it isn't a path for source
builds. See [availability](installation.md#binary-availability) and [historical
Ygg update behavior](reference/historical-installation.md#updating).

`--safe` is a hidden alias for `--safe-mode`, and `--yolo` is rejected.
`--reasoning-mode pro` only loads old state. Built-in and file theme selection
are in [Themes](themes.md). See [compatibility
inputs](configuration.md#compatibility-inputs).
