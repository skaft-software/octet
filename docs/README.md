# octet documentation

These docs describe the octet **0.10.11** candidate source; public installs remain on 0.10.10.
The optional [Pi adapter](pi-compatibility.md) targets Pi's public extension API, not its private internals or complete CLI.

The [versioned release page](https://github.com/skaft-software/octet/releases/tag/v0.10.10)
records available downloads; [installation](installation.md) separates source
builds from version-pinned publication channels and their qualification.

## Getting started

- [Installation](installation.md)
- [Getting started](getting-started.md)
- [Basic usage](workflows.md)

<a id="using-octet"></a>

## Usage

- [Terminal, plain and print modes](terminal.md)
- [Commands and keyboard shortcuts](commands.md)
- [CLI options](cli.md)
- [Tools](tools.md)
- [Models, providers and reasoning](providers.md)
- [Inference measurements](inference-metrics.md)
- [Images, audio and PDFs](media.md)
- [Sessions and goals](sessions.md)
- [Session file format](session-format.md)
- [Context and compaction](context.md)

## Configuration

- [Settings](configuration.md)
- [Permissions](../SECURITY.md#permissions)
- [Instructions, prompt templates and skills](instructions.md)
- [Resource discovery](resources.md)
- [Themes](themes.md)
- [Shell aliases](shell-aliases.md)
- [tmux setup](tmux.md)
- [Tern native surfaces](tern.md)
- [Herdr integration](herdr.md)
- [Linux setup (Omarchy/Hyprland)](linux.md)
- [Windows setup](windows.md)
- [Termux (Android)](termux.md)

## Integrations

- [Subagents](../extensions/octet-subagents/README.md)
- [Computer use](../extensions/octet-computer-use/README.md)
- [Web search](../extensions/octet-web-search/README.md)
- [MCP](../extensions/octet-mcp/README.md)
- [Pi import and restore](pi-migration.md)
- [Pi compatibility](pi-compatibility.md)
- [Pi extension compatibility: release status and merge notes](pi-compat-release-status.md)

## Development

- [Extension authoring](extensions.md)
- [Extension event bus (bounded, host-mediated)](extensions/event-bus.md)
- [Extension API 0.4 and retained wire reference](extensions/API-0.4-REFERENCE.md)
- [Remote component UI (API 0.4)](extensions/remote-ui.md)
- [Native embedding — host protocol 1](sdk.md)
- [Provider-only embedding (unreleased)](provider-embedding.md)
- [Examples and their compatibility status](../examples/README.md)
- Architecture: [model clients](design/octet-ai.md), [agent
  runtime](design/octet-agent.md), [application](design/octet-coding-agent.md),
  [terminal renderer](design/octet-tui.md)
- [Performance and measurement contract](design/performance.md)
- [Build profiles](build-profiles.md)
- [Testing lanes](testing/README.md)
- [Distribution](distribution.md)
- [Maintainer prompts, skills and playbooks](maintainers/README.md)
- [Contributing](../CONTRIBUTING.md)

## Project

- [Security](../SECURITY.md)
- [Changelog](../CHANGELOG.md)
- Release notes: [0.10.11 candidate](releases/v0.10.11.md), [0.10.10](releases/v0.10.10.md), [0.10.9](releases/v0.10.9.md), [0.10.8](releases/v0.10.8.md), [0.10.7](releases/v0.10.7.md), [0.10.6](releases/v0.10.6.md), [0.10.5](releases/v0.10.5.md), [0.10.4](releases/v0.10.4.md), [0.10.3](releases/v0.10.3.md), [0.10.2](releases/v0.10.2.md), [0.10.1](releases/v0.10.1.md), [0.10.0](releases/v0.10.0.md), [0.9.6](releases/v0.9.6.md), [0.9.5](releases/v0.9.5.md), [0.9.4](releases/v0.9.4.md), [0.9.3](releases/v0.9.3.md), [0.9.2](releases/v0.9.2.md), [0.9.1](releases/v0.9.1.md), [0.9.0](releases/v0.9.0.md), [0.8.2](releases/v0.8.2.md), [0.8.1](releases/v0.8.1.md),
  [0.8.0](releases/v0.8.0.md), [0.7.6 hotfix](releases/v0.7.6.md),
  [0.7.5](releases/v0.7.5.md), [0.7.4 and its documentation
  correction](releases/v0.7.4.md), [0.7.3](releases/v0.7.3.md),
  [0.7.1](releases/v0.7.1.md)
- [Benchmarks and performance](benchmarks/README.md)
- [Download benchmark results](assets/evidence/README.md)
- [Brand Kit](assets/octet/README.md)
- [License and attribution](../THIRD_PARTY_NOTICES.md)

Looking for an older section name? [Previous reference
headings](current-reference.md) still work as topic links.
