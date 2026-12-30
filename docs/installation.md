# Installation

[Documentation](README.md) · [Getting started](getting-started.md)

<a id="binary-availability"></a>

## octet 0.10.10

The commands below install the published octet **0.10.10** release. The **0.10.11 release candidate** is source only.

Install the native agent below, then
[enable the optional Pi adapter](pi-compatibility.md). The
[release notes](releases/v0.10.10.md) describe changes and known boundaries.

## Install native binaries

Native v0.10.10 packages target macOS Apple silicon and Intel, GNU/Linux x86-64,
and Windows x86-64 (MSVC, preview). Use the version-pinned
[GitHub release](https://github.com/skaft-software/octet/releases/tag/v0.10.10)
for signed assets, exact-source CI and public-install receipts. Use only channels
recorded as available there; unsigned development artifacts are not a release.

Windows support is a preview. On Windows x86-64, download the version-matched `install-octet.ps1` from that
release and run it in PowerShell. It checks the ZIP against the checksum manifest,
but does not independently verify its Sigstore signature. Native MSVC artifact
qualification is separate from GNU test builds.

```powershell
irm https://github.com/skaft-software/octet/releases/download/v0.10.10/install-octet.ps1 | iex
octet --version   # octet 0.10.10
```

On macOS and GNU/Linux:

```sh
curl --proto '=https' --tlsv1.2 -LsSf \
  https://github.com/skaft-software/octet/releases/download/v0.10.10/install-octet.sh | sh
octet --version   # octet 0.10.10
```

On macOS and Linux, the updated installer keeps the verified signature checker in
`${XDG_CACHE_HOME:-$HOME/.cache}/octet/verifiers`. On later installs and updates,
it checks the pinned SHA-256 before reuse and checks the working copy again before
running it. Set `OCTET_INSTALL_NO_CACHE=1` to skip both reading and writing the cache.

When moving from Ygg, install octet afresh. Older installations and data stay
untouched, and there's no automatic migration. Homebrew, crates.io and SDK
registries remain separate, unpublished channels. CLI installation with Bun is unqualified.

<a id="npm-availability"></a>

## Install from npm

**v0.10.10 is published to npm.** Pin the release rather than following a mutable dist-tag:

```sh
npm install -g @skaft/octet@0.10.10
octet --version
```

The npm launcher installs the matching optional platform package on macOS
Apple silicon and Intel, GNU/Linux x86-64, and Windows x86-64
(`@skaft/octet-darwin-arm64`, `@skaft/octet-darwin-x64`,
`@skaft/octet-linux-x64-gnu`, or `@skaft/octet-win32-x64`). It has no install-time
lifecycle scripts and never downloads a missing runtime itself. If npm has not
installed the selected platform runtime, uninstall and retry after registry
propagation, or use the [native installer](#install-native-binaries).

npm publication and platform qualification are separate from native publication;
consult the version-pinned release's integrity, provenance and public-install
receipts. [Distribution channels](distribution.md) has the exact boundaries.
See [Windows](windows.md) for native versus unsigned test-build boundaries. The
[historical Ygg instructions](reference/historical-installation.md) describe older
releases, not a way to install or migrate to octet.

The repository is now `skaft-software/octet`, and the existing v0.7.0 signatures
and assets are unchanged. For a source install, use a checkout or the Git-tag
Cargo command in [distribution](distribution.md). The immutable v0.7.0
installer's `--from-source` mode expects the old repository archive directory
name and isn't supported after the rename. Its default native mode is unchanged.

## Installer progress

On an interactive terminal, the installer and `octet update` show the monochrome
octet byte mark and the target version, with progress on stderr. The mark uses
your terminal's default foreground, with an ASCII fallback outside UTF-8 locales
and a compact layout on narrow terminals. Redirected output and a missing or
`dumb` `TERM` get plain stage messages without animated terminal controls.

<details>
<summary>How progress is measured</summary>

The native installer uses curl's measured, per-download progress bar when stderr
width is known and at least 22 columns, and otherwise keeps plain stage
messages. The width is sampled before each download, not continuously. A
transfer reaching 100% means **downloaded**, not verified or installed:
signature and checksum verification, archive validation, executable checks and
installation stay separate named stages. Transfers of unknown size get no
invented percentage. Unmeasured updater checks and package-manager work use an
indeterminate activity bar, with command output streamed live. There's no
simulated overall percentage or ETA. The installed executable must report the
requested version before the final success message, and the existing signature,
archive, path and trust checks are still required.

</details>

## Update and release notes

Run `octet update` to update through the channel that installed the binary, then
restart octet. The update also brings installed official extensions up to date,
except those you installed from a local archive with `--path`. If that part fails, the old bundles stay in place and `octet extension update --all`
tries again; until then, bundles from 0.10.11 on [keep working through the next
minor series](extensions.md#compatibility). On Windows, an `install-octet.ps1` installation in its default
`%LOCALAPPDATA%\Programs\octet\bin` directory is updated by re-running the
version-pinned PowerShell installer; a release ZIP unpacked into another folder is updated in
that folder the same way. `octet update --check` checks without installing. Starting an
interactive session also makes one quiet, bounded release check unless
`--offline` is set. A newer stable release adds an `octet update` hint to the
splash, or a single notice at the live tail if the splash is already in history.
Failures don't block startup or show an error. There's no automatic
installation, provider request, credentials, periodic polling or persistent
update cache. Proxy-only networks don't get this optional direct-HTTPS startup
notice.

The check reads the stable tag from GitHub's latest-release redirect without downloading the release page or asset list.

octet 0.10.1 and older can't read the current release metadata; reinstall once with the installer from the [release page](https://github.com/skaft-software/octet/releases/latest).

From 0.7.5 onward, `/changelog` opens the current binary's bundled release notes
in the TUI as rich Markdown. Up and Down, PageUp and PageDown, Home and End
scroll, and Escape or Left returns to the input. It works offline and doesn't
send the notes or the command to the model.

## Build from a checkout

This checkout targets the octet 0.10.11 release candidate. Check `octet --version`,
and use matching source extension manifests from this checkout. A source build isn't a signed
release artifact and doesn't replace an installed binary.

On macOS or GNU/Linux, install Rust 1.89+.
[ripgrep](https://github.com/BurntSushi/ripgrep) is optional: content search
prefers `rg` when available and falls back to `grep`. From the source checkout:

```sh
cargo build --release --locked -p octet-coding-agent --bins
./target/release/octet --safe-mode
```

This builds `octet` and `octet-host` under `target/release` without replacing an
installed copy. For only the terminal binary, use
`cargo build --release --locked -p octet-coding-agent --bin octet`. Normal
builds use the checked-in model metadata and never refresh the catalog over the
network. Next, [connect a model](providers.md).

On Windows, build the `x86_64-pc-windows-gnu` target with a MinGW-w64 toolchain
as described in [Windows](windows.md#target-and-toolchain). Bash commands there
need Git for Windows or another Bash-compatible shell.

## Optional packages

Each extension bundle names the octet versions it runs on. The 0.10.10 catalog
includes six optional bundles, including Pi. Bundles up to 0.10.10 run only on
the octet they shipped with; later ones [also run on newer
releases](extensions.md#compatibility).

```sh
octet extension install octet-web-search
octet extension list
```

For a reviewed local archive instead, use
`octet extension install --path ./bundle.tar.gz`. Installing is inert: it
doesn't enable a package, save a trust grant, start code or set up dependencies.
Full access implicitly trusts selected executable extensions, but enabling stays
explicit. Safe mode starts only enabled extensions with host authority for their
selected source; ungranted sources stay stopped. `--trust-extension`, an explicit
`--extension-dir`, or a source-bound `trusted_extensions` grant can supply that
authority, but never enables a bundle. `--no-process`/`--no-shell`, workspace trust,
and compatibility/integrity checks still apply. Granted code runs with your OS
permissions outside the tool-effect broker: safe mode is not an OS sandbox.
Executable bundles are separate from the terminal binary. [Resource
discovery](resources.md) covers source selection, and
[extensions](extensions.md) covers packaging, trust, atomic update and removal.
Catalog install and update select the package that matches the running octet
version. The command forms are in the [CLI
reference](cli.md#packages).

| Package | What it adds |
| --- | --- |
| `octet-web-search` | Public web search and fetch, via [Brave Search (recommended) or SearXNG](../extensions/octet-web-search/README.md). Not a browser. |
| `octet-computer-use` | [Native desktop control](../extensions/octet-computer-use/README.md) (macOS, Windows, Linux) through a locally installed, MIT-licensed Cua Driver. Provisioning is explicit, and the OS permissions are yours to grant. |
| `octet-codemode` | [Pi's offline JavaScript tool composition](../extensions/octet-codemode/README.md), one Rust executable with the embedded QuickJS/WASM engine; no Node.js or Python is required. Explicitly enabled tools retain normal host policy and budgets. |
| `octet-mcp` | An [MCP bridge](../extensions/octet-mcp/README.md). Local stdio works. Remote Streamable HTTP is blocked by default. |
| `octet-subagents` | [Bounded workers](../extensions/octet-subagents/README.md). Enabling is explicit, and full-access trust follows host policy. |
| `octet-pi-compat` | [Pi 1.0.2 compatibility adapter](pi-compatibility.md). Enabling the stock bridge automatically mirrors and executes enabled Pi factories with OS permissions; not blanket parity. |

The six source executable-bundle manifests declare API `0.4`, distribution
version `0.10.11`, and require octet `>=0.10.11, <0.12.0`.
Distribution and host versions are independent boundaries, and an API number
doesn't bypass `requires_octet`. See [current authoring](extensions.md) for
the Python API 0.4 process recipe and the retained API 0.3 conformance example.
Generated contract bindings alone aren't a process runtime. Pi installation
and discovery are inert; separate enablement of the stock bridge automatically
mirrors/runs enabled Pi factories. It does not silently opt into native provider
credential disclosure. Native TOML appearance remains independent; the
[27-row ledger](pi-extension-api.md) retains partial contracts. Previously
installed experimental copies are not automatically removed.

Python-script adapters need Python >=3.11 with `venv` and `ensurepip`, or explicit
private-runtime setup; this is not a prerequisite for every native Octet launch.
Pi needs Node >=22.19.0; Codemode needs neither Python nor Node at runtime.

## Container

The included **linux/amd64** image is a source-build route, not evidence of a
published image. These local-only commands label the source checkout and don't
pull a published image:

```sh
scripts/build-octet-image.sh octet:local
docker run --rm -it \
  -e ANTHROPIC_API_KEY \
  -v "$PWD:/workspace" \
  octet:local --model claude-sonnet-4-6
```

The script builds a clean copy of your tracked Git files, refuses tracked
changes and leaves out untracked workstation content. It uses digest-pinned base
images and Debian package snapshots, runs unprivileged, and needs an explicit
workspace mount. Pass only the credentials and paths you need. The packaged docs
are read-only at `/usr/local/share/octet`, exposed through `OCTET_PACKAGE_DIR`.
Read [Security](../SECURITY.md) before granting access to sensitive files.
