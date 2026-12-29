#![allow(missing_docs)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use octet_agent::{
    CacheWarmMode, EffectPolicy, EffectiveToolPolicy, SandboxConfig, ToolPolicyProvenance,
    DEFAULT_KEEP_RECENT_TOKENS, DEFAULT_MAX_OUTPUT_BYTES,
};

pub use crate::tui::terminal::ColorMode;
use octet_ai::{CacheRetention, ModelId, ReasoningConfig, ReasoningEffort, ReasoningMode};

/// Resolve the workspace root: an explicit path, the nearest `.git` ancestor
/// (stopping before home), or the current directory. The result is canonical.
/// Home is an implicit discovery boundary, not a project root for its children.
pub fn resolve_workspace(explicit: Option<&Path>, cwd: &Path) -> std::io::Result<PathBuf> {
    resolve_workspace_with_home(explicit, cwd, dirs::home_dir().as_deref())
}

fn resolve_workspace_with_home(
    explicit: Option<&Path>,
    cwd: &Path,
    home: Option<&Path>,
) -> std::io::Result<PathBuf> {
    if let Some(path) = explicit {
        return path.canonicalize();
    }

    let cwd = cwd.canonicalize()?;
    let home = home.and_then(|path| path.canonicalize().ok());
    for directory in cwd.ancestors() {
        // A dotfiles repository at HOME must not merge unrelated projects'
        // tool roots, trust boundaries and session identities. Explicit HOME
        // still wins above, and launching at HOME still falls back to HOME.
        if home.as_deref() == Some(directory) {
            break;
        }
        if directory.join(".git").exists() {
            return Ok(directory.to_path_buf());
        }
    }
    Ok(cwd)
}

/// Mouse ownership policy. `Auto` (the default) captures on the fullscreen
/// surface and preserves terminal selection and history inline. `App` captures
/// on either surface; `Terminal` and `Off` never capture. Keyboard navigation
/// can claim the semantic viewport independently in every mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MouseMode {
    #[default]
    Auto,
    App,
    Terminal,
    Off,
}

impl MouseMode {
    pub fn parse(value: &str) -> anyhow::Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "app" => Ok(Self::App),
            "terminal" => Ok(Self::Terminal),
            "off" => Ok(Self::Off),
            _ => anyhow::bail!("invalid mouse mode {value:?}; use auto, app, terminal, or off"),
        }
    }

    /// Whether octet captures the mouse on the given terminal surface.
    ///
    /// `auto` follows the surface: the fullscreen (alternate-screen) default has
    /// no terminal scrollback, so the wheel/trackpad must scroll the in-app
    /// transcript; inline keeps reporting off so the terminal retains native
    /// selection and scrollback. `app` always captures; `terminal` and `off`
    /// never do.
    pub fn captures_mouse_on(self, surface: TuiMode) -> bool {
        match self {
            Self::App => true,
            Self::Auto => surface == TuiMode::Fullscreen,
            Self::Terminal | Self::Off => false,
        }
    }
}

/// Interactive terminal surface preference. Fullscreen is the product default;
/// explicit CLI selection takes precedence over the saved user preference.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TuiMode {
    #[default]
    Fullscreen,
    Inline,
}

impl TuiMode {
    pub fn parse(value: &str) -> anyhow::Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "fullscreen" => Ok(Self::Fullscreen),
            "inline" => Ok(Self::Inline),
            _ => anyhow::bail!("invalid TUI mode {value:?}; use fullscreen or inline"),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fullscreen => "fullscreen",
            Self::Inline => "inline",
        }
    }
}

/// Pi's `steeringMode` / `followUpMode` values: deliver queued messages one per
/// boundary, or every queued message together. Pi defaults both to
/// one-at-a-time.
pub fn parse_queue_delivery_mode(value: &str) -> anyhow::Result<octet_agent::QueueDeliveryMode> {
    match value.trim().to_ascii_lowercase().as_str() {
        "one-at-a-time" => Ok(octet_agent::QueueDeliveryMode::OneAtATime),
        "all" => Ok(octet_agent::QueueDeliveryMode::All),
        _ => anyhow::bail!("invalid queue delivery mode {value:?}; use one-at-a-time or all"),
    }
}

pub fn queue_delivery_mode_label(mode: octet_agent::QueueDeliveryMode) -> &'static str {
    match mode {
        octet_agent::QueueDeliveryMode::OneAtATime => "one-at-a-time",
        octet_agent::QueueDeliveryMode::All => "all",
    }
}

/// Tern Surface Protocol rendering policy for the interactive frontend.
//////
/// `Auto` (the default) negotiates native surfaces only when the terminal
/// advertises itself (`TERM_PROGRAM=tern`), so every other terminal keeps the
/// ANSI renderer untouched. `On` forces negotiation regardless of detection,
/// which is how a non-Tern host is exercised against the protocol path. `Off`
/// disables the native backend outright and always renders ANSI, even inside
/// Tern.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TernMode {
    #[default]
    Auto,
    On,
    Off,
}

impl TernMode {
    pub fn parse(value: &str) -> anyhow::Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "on" | "true" | "yes" | "1" => Ok(Self::On),
            "off" | "false" | "no" | "0" => Ok(Self::Off),
            _ => anyhow::bail!("invalid tern mode {value:?}; use auto, on, or off"),
        }
    }

    /// Whether octet may negotiate a native Tern surface at all. `Auto` still
    /// requires terminal detection, so this is the cheap deny-first gate.
    pub fn permitted(self) -> bool {
        !matches!(self, Self::Off)
    }

    /// Whether the terminal's own advertisement must be ignored and the
    /// protocol path attempted unconditionally.
    pub fn forced(self) -> bool {
        matches!(self, Self::On)
    }
}

/// Frontend selected for this invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mode {
    Interactive,
    Print { prompt: String },
    Rpc,
}

/// Session selected at startup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResumeSelector {
    New,
    Continue,
    Resume(Option<String>),
    /// Fork a selected session into a new session before launch.
    Fork(Option<String>),
    /// Resume the session file at this path (`--session` creates a missing one).
    File(PathBuf),
}

/// Product-level sandbox settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SandboxPolicy {
    pub allow_external_paths: bool,
    pub allow_edit: bool,
    pub allow_write: bool,
    pub allow_process: bool,
    pub allow_shell: bool,
    pub allow_remote_read: bool,
    pub shell_path: Option<PathBuf>,
    pub bash_timeout_secs: Option<u64>,
    pub max_output_bytes: usize,
    /// Source labels for the secret-safe effective policy diagnostic.
    pub policy_provenance: ToolPolicyProvenance,
}

impl Default for SandboxPolicy {
    fn default() -> Self {
        Self {
            // Full-access mode retains current-user path access. Final
            // configuration resolution forces this false in safe mode.
            allow_external_paths: true,
            allow_edit: true,
            allow_write: true,
            allow_process: true,
            allow_shell: true,
            // Direct network reads are separate from trusted-local filesystem
            // and process defaults and require an explicit opt-in.
            allow_remote_read: false,
            shell_path: None,
            bash_timeout_secs: None,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            policy_provenance: ToolPolicyProvenance::default(),
        }
    }
}

/// Tool names understood by the v0.1 coding product.
pub const SUPPORTED_TOOL_NAMES: [&str; 8] = [
    "read",
    "edit",
    "write",
    "bash",
    "powershell",
    "search_skills",
    "load_skill",
    "read_skill_resource",
];

/// One authoritative model-visible tool allowlist.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolPolicy {
    enabled: BTreeSet<String>,
    excluded: BTreeSet<String>,
    /// Original names supplied through an explicit allowlist. Keep this
    /// separate from `enabled`: later sandbox and exclusion gates may remove a
    /// requested name, and startup must still report that request as
    /// unavailable rather than silently accepting it.
    requested: Option<BTreeSet<String>>,
    allow_discovered_extensions: bool,
}

/// The platform whose shell the default model tool surface exposes.
///
/// The host value comes from the build target; tests inject the other value
/// to check the Windows surface and prompt on any CI host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellPlatform {
    /// Unix-like hosts: the model shell is `bash`.
    Posix,
    /// Native Windows: the model shell is `powershell`.
    Windows,
}

impl ShellPlatform {
    /// The platform this binary was built for.
    pub const fn host() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else {
            Self::Posix
        }
    }

    /// The built-in shell tool published by default on this platform.
    pub const fn default_shell_tool(self) -> &'static str {
        match self {
            Self::Posix => "bash",
            Self::Windows => "powershell",
        }
    }
}

impl Default for ToolPolicy {
    fn default() -> Self {
        Self::default_for(ShellPlatform::host())
    }
}

impl ToolPolicy {
    /// The default allowlist for `platform`: every supported built-in with
    /// exactly one shell. Windows publishes `powershell` and never `bash`, so
    /// a model there is not offered a shell whose syntax it cannot rely on;
    /// other platforms publish `bash` and never `powershell`.
    pub fn default_for(platform: ShellPlatform) -> Self {
        let shell = platform.default_shell_tool();
        Self {
            enabled: SUPPORTED_TOOL_NAMES
                .into_iter()
                .filter(|name| !matches!(*name, "bash" | "powershell") || *name == shell)
                .map(str::to_owned)
                .collect(),
            excluded: BTreeSet::new(),
            requested: None,
            allow_discovered_extensions: true,
        }
    }

    /// The default allowlist after the host's shell opt-in. On Windows an
    /// explicitly configured Bash-compatible `shell_path` is the user's
    /// choice of Bash, so `bash` replaces `powershell`; elsewhere the opt-in
    /// changes nothing.
    pub fn default_for_shell(platform: ShellPlatform, bash_shell_configured: bool) -> Self {
        let mut policy = Self::default_for(platform);
        if platform == ShellPlatform::Windows && bash_shell_configured {
            policy.enabled.remove("powershell");
            policy.enabled.insert("bash".to_owned());
        }
        policy
    }
}

impl ToolPolicy {
    /// Build and validate an explicit allowlist.
    pub fn only(names: impl IntoIterator<Item = String>) -> anyhow::Result<Self> {
        let mut enabled = BTreeSet::new();
        for name in names {
            let name = name.trim().to_owned();
            if !valid_tool_name(&name) {
                anyhow::bail!(
                    "invalid tool name {name:?}; built-ins: {}",
                    SUPPORTED_TOOL_NAMES.join(", ")
                );
            }
            enabled.insert(name);
        }
        Ok(Self {
            requested: Some(enabled.clone()),
            enabled,
            excluded: BTreeSet::new(),
            allow_discovered_extensions: false,
        })
    }

    /// Remove one validated tool name.
    pub fn exclude(&mut self, name: &str) -> anyhow::Result<()> {
        let name = name.trim().to_owned();
        if !valid_tool_name(&name) {
            anyhow::bail!(
                "invalid tool name {name:?}; built-ins: {}",
                SUPPORTED_TOOL_NAMES.join(", ")
            );
        }
        self.enabled.remove(&name);
        self.excluded.insert(name);
        Ok(())
    }

    /// Add one validated tool name to the allowlist.
    ///
    /// This is the additive opt-in path (`--powershell`): unlike
    /// [`Self::only`] it preserves every default entry, and it deliberately
    /// leaves `requested` untouched so an additive grant is never reported as
    /// an `--tools` allowlist request.
    pub fn include(&mut self, name: &str) -> anyhow::Result<()> {
        let name = name.trim().to_owned();
        if !valid_tool_name(&name) {
            anyhow::bail!(
                "invalid tool name {name:?}; built-ins: {}",
                SUPPORTED_TOOL_NAMES.join(", ")
            );
        }
        self.excluded.remove(&name);
        self.enabled.insert(name);
        Ok(())
    }

    /// Whether a schema and implementation may be registered.
    pub fn enabled(&self, name: &str) -> bool {
        self.enabled.contains(name)
            || (self.allow_discovered_extensions
                && !SUPPORTED_TOOL_NAMES.contains(&name)
                && valid_tool_name(name)
                && !self.excluded.contains(name))
    }

    /// Explicit requested names, when the user supplied `--tools`.
    pub fn explicit_names(&self) -> Option<impl Iterator<Item = &str>> {
        self.requested
            .as_ref()
            .map(|requested| requested.iter().map(String::as_str))
    }

    /// Deterministic enabled names for tests.
    #[cfg(test)]
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.enabled.iter().map(String::as_str)
    }
}

fn valid_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '_' | '-' | '.')
        })
}

impl SandboxPolicy {
    /// Whether this process is permitted to start *any* child process.
    ///
    /// Shell escapes, executable extensions, and the model `bash` tool all
    /// have process authority. Keep this gate shared so `--no-process` and
    /// `--no-shell` are truthful product-wide guarantees.
    pub fn process_execution_allowed(&self) -> bool {
        self.allow_process && self.allow_shell
    }

    /// Translate product settings to the frozen agent sandbox configuration.
    pub fn to_sandbox_config(&self, workspace: &Path) -> SandboxConfig {
        let mut sandbox = SandboxConfig::new(workspace);
        sandbox.allow_external_paths = self.allow_external_paths;
        sandbox.allow_edit = self.allow_edit;
        sandbox.allow_write = self.allow_write;
        sandbox.allow_process = self.allow_process;
        sandbox.allow_shell = self.allow_shell;
        sandbox.allow_remote_read = self.allow_remote_read;
        sandbox.shell_path = self.shell_path.clone();
        sandbox.bash_timeout = self.bash_timeout_secs.map(Duration::from_secs);
        sandbox.max_output_bytes = self.max_output_bytes;
        sandbox.policy_provenance = self.policy_provenance;
        sandbox
    }

    /// Resolve the safe policy metadata exposed by telemetry and headless
    /// diagnostics without disclosing configured path values.
    pub fn effective_tool_policy(
        &self,
        workspace: &Path,
        effect_policy: EffectPolicy,
    ) -> EffectiveToolPolicy {
        self.to_sandbox_config(workspace)
            .effective_tool_policy(effect_policy)
    }
}

/// Portable user-facing thinking levels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThinkingLevel {
    Off,
    On,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
    Ultra,
}

impl ThinkingLevel {
    pub fn parse(value: &str) -> anyhow::Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "off" => Ok(Self::Off),
            "on" => Ok(Self::On),
            "minimal" | "min" => Ok(Self::Minimal),
            "low" => Ok(Self::Low),
            "medium" | "med" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            "xhigh" | "x-high" => Ok(Self::Xhigh),
            "max" => Ok(Self::Max),
            "ultra" => Ok(Self::Ultra),
            _ => anyhow::bail!(
                "invalid thinking level {value:?}; use off, on, minimal, low, medium, high, xhigh, max, or ultra"
            ),
        }
    }

    pub fn to_effort(self) -> ReasoningEffort {
        match self {
            Self::Minimal => ReasoningEffort::Minimal,
            Self::Low => ReasoningEffort::Low,
            Self::Medium => ReasoningEffort::Medium,
            Self::High => ReasoningEffort::High,
            Self::Xhigh => ReasoningEffort::Xhigh,
            Self::Max => ReasoningEffort::Max,
            Self::Ultra => ReasoningEffort::Ultra,
            Self::Off | Self::On => {
                unreachable!("binary thinking is not represented by ReasoningEffort")
            }
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::On => "on",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
            Self::Ultra => "ultra",
        }
    }
}

/// Provider-context compaction strategy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CompactionMode {
    /// Never compact automatically.
    Disabled,
    /// Summarize older canonical messages into a local durable handoff.
    #[default]
    Local,
    /// Ask an OpenAI Responses route to compact its opaque replay window.
    NativeResponses,
}

impl CompactionMode {
    pub fn parse(value: &str) -> anyhow::Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "disabled" | "off" | "false" | "no" => Ok(Self::Disabled),
            "local" | "on" | "true" | "yes" => Ok(Self::Local),
            "native" | "native-responses" | "native_responses" | "responses" => {
                Ok(Self::NativeResponses)
            }
            _ => anyhow::bail!(
                "invalid compaction mode {value:?}; expected disabled, local, or native-responses"
            ),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Local => "local",
            Self::NativeResponses => "native-responses",
        }
    }

    pub fn enabled(self) -> bool {
        !matches!(self, Self::Disabled)
    }
}

/// Automatic compaction policy.
#[derive(Clone, Debug, PartialEq)]
pub struct CompactionPolicy {
    pub mode: CompactionMode,
    pub threshold_fraction: f64,
    /// Optional absolute active-context threshold. Unset uses the provider's
    /// full advertised window; `Some(0)` is equivalent to unset.
    /// `threshold_fraction` still applies.
    pub max_active_tokens: Option<u64>,
    pub keep_recent_tokens: u64,
    /// Optional model override for summary calls. When absent, bootstrap uses
    /// the active model; when present, bootstrap resolves this ID in the model
    /// catalog before constructing the agent.
    pub compact_model: Option<ModelId>,
}

impl Default for CompactionPolicy {
    fn default() -> Self {
        Self {
            mode: CompactionMode::Local,
            threshold_fraction: 1.0,
            max_active_tokens: None,
            keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
            compact_model: None,
        }
    }
}

/// Resolved configuration for one process.
#[derive(Clone, Debug)]
pub struct Config {
    pub workspace: PathBuf,
    pub invocation_cwd: PathBuf,
    pub model: Option<ModelId>,
    /// True when `model` came from an explicit command-line override rather
    /// than defaults that a resumed session may supersede.
    pub model_explicit: bool,
    /// Unset until a user preference or the selected model supplies a value.
    /// `Some(Off)` is a deliberate preference, not the absence of one.
    pub reasoning: Option<ReasoningConfig>,
    /// True when `reasoning` came from an explicit command-line override.
    pub reasoning_explicit: bool,
    /// True when `model` came from the user's own saved, project or environment
    /// configuration. Extension-contributed defaults never replace it.
    pub model_saved: bool,
    /// As `model_saved`, for `reasoning`.
    pub reasoning_saved: bool,
    /// Standard or Pro execution, selected independently from reasoning effort.
    pub reasoning_mode: ReasoningMode,
    /// True when the reasoning mode came from an explicit command-line override.
    pub reasoning_mode_explicit: bool,
    pub cache_retention: CacheRetention,
    /// Billable prompt-cache refresh policy. Project configuration cannot override it.
    pub cache_warming: CacheWarmMode,
    /// Opt-in presentation of cache misses and successful warming; accounting is unconditional.
    pub show_cache_miss_notices: bool,
    /// Host-owned admission policy for model-requested tool effects.
    pub effect_policy: EffectPolicy,
    pub sandbox: SandboxPolicy,
    /// Built-in appearance (auto, light, dark, Cards, Still) or a discovered TOML theme name.
    /// Unrecognized or malformed names fall back to the compiled default.
    pub theme: Option<String>,
    /// CLI/environment or interactive choice for this invocation. A reviewed
    /// extension's session-only startup preference may supersede a saved theme,
    /// never this explicit choice, and never writes the saved configuration.
    pub theme_explicit: bool,
    /// Explicit system prompt override. `None` uses composed built-in
    /// instructions, while `Some("")` intentionally blanks the system
    /// prompt.
    pub system_prompt: Option<String>,
    /// Additional theme directories or individual TOML files for discovery.
    pub theme_paths: Vec<PathBuf>,
    pub color: ColorMode,
    /// Whether octet owns mouse scrolling and cross-viewport selection.
    pub mouse: MouseMode,
    /// Force the chronological ASCII frontend even on a capable TTY.
    pub plain: bool,
    /// Tern Surface Protocol policy for the interactive frontend. `Auto`
    /// negotiates native surfaces only inside a Tern pane; `Off` always keeps
    /// the ANSI renderer.
    pub tern: TernMode,
    /// Opt in to bounded inline image placement for interactive tool results.
    /// Plain, print, and noninteractive frontends always remain payload-free.
    pub show_images: bool,
    /// Keep spinners, shimmer and other moving decoration still.
    pub reduce_motion: bool,
    /// Completed tool and thinking durations. `None` follows the active theme.
    pub show_durations: Option<bool>,
    pub session_dir: PathBuf,
    pub compaction: CompactionPolicy,
    /// Optional cumulative session spend limit in microdollars.
    pub max_cost_microdollars: Option<u64>,
    /// Optional warning threshold for one provider turn in microdollars.
    pub cost_warning_microdollars: Option<u64>,
    pub max_turns: Option<u64>,
    pub show_reasoning_in_print: bool,
    /// Prompt passed positionally for interactive startup, if any.
    pub initial_prompt: Option<String>,
    /// Named prompt template selected with `--prompt`.
    pub prompt_template: Option<String>,
    /// Expose the deterministic final expansion before provider submission.
    pub debug_prompt: bool,
    /// Explicit prompt-template files or directories, in precedence order.
    pub prompt_paths: Vec<PathBuf>,
    pub mode: Mode,
    pub resume: ResumeSelector,
    /// Additional directory paths to scan for agent skills.
    pub skill_paths: Vec<PathBuf>,
    /// Skip implicit and contributed skill roots; only explicit paths are loaded.
    pub no_skill_discovery: bool,
    /// Explicit executable-extension directories, in precedence order.
    pub extension_paths: Vec<PathBuf>,
    /// Executable extensions selected for activation.
    pub enabled_extensions: Vec<String>,
    /// User-config extensions explicitly switched off. Subtracted after every
    /// activation source so a `/extensions` toggle outranks mirrored Pi
    /// preferences on the next launch. Never populated from project config.
    pub disabled_extensions: Vec<String>,
    /// True when project, environment, or command-line activation participates
    /// in the effective list, making the user-config menu non-authoritative.
    pub extension_activation_overridden: bool,
    /// Persistent executable trust grants: global names or `name@manifest-path`.
    pub trusted_extensions: Vec<String>,
    /// One-shot extension names trusted only for this process invocation.
    pub invocation_trusted_extensions: Vec<String>,
    /// Whether this product surface may start executable extension processes
    /// at all. The native-host protocol reports discovery only, whatever the
    /// activation and host-authority grants in its request say.
    pub start_extension_processes: bool,
    /// One-shot process-owner gate for experimental remote Streamable HTTP MCP.
    /// This is deliberately not loaded from configuration, environment, or sessions.
    pub experimental_streamable_http_mcp: bool,
    /// Host-parsed values for manifest-declared CLI flags, keyed by extension and flag name.
    pub extension_flag_values: BTreeMap<String, BTreeMap<String, serde_json::Value>>,
    /// One authoritative allowlist used for schema and implementation registration.
    pub tools: ToolPolicy,
    /// Optional machine-readable agent telemetry output. Disabled by default.
    pub telemetry: Option<PathBuf>,
    /// Load bounded `AGENTS.md` context files. Workspace files additionally
    /// require `workspace_trusted`.
    pub context_files: bool,
    /// Disable all optional startup discovery network calls.
    pub offline: bool,
    /// Trust the workspace and load project config, context, and skills.
    pub workspace_trusted: bool,
}

impl Config {
    /// Whether an extension-contributed default model may apply: only when the
    /// user has neither chosen a model nor saved their own default.
    pub(crate) fn accepts_extension_model(&self) -> bool {
        !self.model_explicit && !self.model_saved
    }

    /// As `accepts_extension_model`, for the reasoning level.
    pub(crate) fn accepts_extension_reasoning(&self) -> bool {
        !self.reasoning_explicit && !self.reasoning_saved
    }

    /// Whether a tool will survive both the model-visible allowlist and the
    /// matching execution capability gate for this process.
    pub fn tool_available(&self, name: &str) -> bool {
        self.tool_available_on(name, ShellPlatform::host())
    }

    /// The shell tool whose live output is checkpointed into the session:
    /// `bash` when it is published, otherwise the Windows `powershell` tool.
    pub fn checkpointed_shell_tool(&self) -> &'static str {
        if !self.tool_available("bash") && self.tool_available("powershell") {
            "powershell"
        } else {
            "bash"
        }
    }

    /// [`Self::tool_available`] as it would be decided on `platform`.
    pub fn tool_available_on(&self, name: &str, platform: ShellPlatform) -> bool {
        self.tools.enabled(name)
            && match name {
                "edit" => self.sandbox.allow_edit,
                "write" => self.sandbox.allow_write,
                // Process mode deliberately has shell-equivalent authority.
                "bash" => self.sandbox.process_execution_allowed(),
                "powershell" => {
                    platform == ShellPlatform::Windows && self.sandbox.process_execution_allowed()
                }
                _ => true,
            }
    }
}

/// Parse a reasoning override such as `high` or `budget=2048`.
pub fn parse_reasoning(value: &str) -> anyhow::Result<ReasoningConfig> {
    let config = match value.trim().to_ascii_lowercase().as_str() {
        "off" => ReasoningConfig::Off,
        "on" => ReasoningConfig::On,
        "minimal" | "min" => ReasoningConfig::Effort(ReasoningEffort::Minimal),
        "low" => ReasoningConfig::Effort(ReasoningEffort::Low),
        "medium" | "med" => ReasoningConfig::Effort(ReasoningEffort::Medium),
        "high" => ReasoningConfig::Effort(ReasoningEffort::High),
        "xhigh" | "x-high" => ReasoningConfig::Effort(ReasoningEffort::Xhigh),
        "max" => ReasoningConfig::Effort(ReasoningEffort::Max),
        "ultra" => ReasoningConfig::Effort(ReasoningEffort::Ultra),
        other => {
            let budget = other
                .strip_prefix("budget=")
                .and_then(|raw| raw.parse::<u64>().ok())
                .filter(|budget| *budget > 0)
                .ok_or_else(|| anyhow::anyhow!("invalid reasoning setting {value:?}"))?;
            ReasoningConfig::Budget(budget)
        }
    };
    Ok(config)
}

/// Parse a reasoning execution mode.
pub fn parse_reasoning_mode(value: &str) -> anyhow::Result<ReasoningMode> {
    match value.trim().to_ascii_lowercase().as_str() {
        "standard" | "default" => Ok(ReasoningMode::Standard),
        "pro" => Ok(ReasoningMode::Pro),
        _ => anyhow::bail!("invalid reasoning mode {value:?}; use standard or pro"),
    }
}

/// Parse a prompt-cache retention policy.
pub fn parse_cache_retention(value: &str) -> anyhow::Result<CacheRetention> {
    match value.trim().to_ascii_lowercase().as_str() {
        "none" | "off" | "disabled" => Ok(CacheRetention::None),
        "short" => Ok(CacheRetention::Short),
        "long" => Ok(CacheRetention::Long),
        _ => anyhow::bail!("invalid cache retention {value:?}; use none, short, or long"),
    }
}

/// Parse the user-owned billable cache-warming policy.
pub fn parse_cache_warming(value: &str) -> anyhow::Result<CacheWarmMode> {
    match value.trim().to_ascii_lowercase().as_str() {
        "off" => Ok(CacheWarmMode::Off),
        "streaming" => Ok(CacheWarmMode::Streaming),
        "idle" => Ok(CacheWarmMode::Idle),
        _ => anyhow::bail!("invalid cache warming {value:?}; use off, streaming, or idle"),
    }
}

/// Stable configuration and diagnostics spelling for a cache-warming mode.
pub fn cache_warming_label(mode: CacheWarmMode) -> &'static str {
    match mode {
        CacheWarmMode::Off => "off",
        CacheWarmMode::Streaming => "streaming",
        CacheWarmMode::Idle => "idle",
    }
}

/// Default location for persistent sessions.
pub fn default_session_dir() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".octet")
        .join("sessions")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn mouse_mode_owner_decision_defaults_to_auto() {
        assert_eq!(MouseMode::default(), MouseMode::Auto);
        assert_eq!(MouseMode::parse("app").unwrap(), MouseMode::App);
        assert_eq!(MouseMode::parse("terminal").unwrap(), MouseMode::Terminal);
        assert_eq!(MouseMode::parse("off").unwrap(), MouseMode::Off);
        assert!(!MouseMode::Auto.captures_mouse_on(TuiMode::Inline));
        assert!(MouseMode::App.captures_mouse_on(TuiMode::Inline));
        assert!(!MouseMode::Terminal.captures_mouse_on(TuiMode::Inline));
        assert!(!MouseMode::Off.captures_mouse_on(TuiMode::Inline));
        assert!(MouseMode::parse("sometimes").is_err());
    }

    #[test]
    fn auto_mouse_captures_on_the_fullscreen_surface_only() {
        // Default fullscreen has no terminal scrollback: the wheel must scroll
        // the in-app transcript. Inline keeps native selection and scrollback.
        assert!(MouseMode::Auto.captures_mouse_on(TuiMode::Fullscreen));
        assert!(!MouseMode::Auto.captures_mouse_on(TuiMode::Inline));
        assert!(MouseMode::App.captures_mouse_on(TuiMode::Fullscreen));
        assert!(MouseMode::App.captures_mouse_on(TuiMode::Inline));
        for mode in [MouseMode::Terminal, MouseMode::Off] {
            assert!(!mode.captures_mouse_on(TuiMode::Fullscreen), "{mode:?}");
            assert!(!mode.captures_mouse_on(TuiMode::Inline), "{mode:?}");
        }
    }

    #[test]
    fn queue_delivery_modes_use_pis_values() {
        use octet_agent::QueueDeliveryMode;
        for (text, mode) in [
            ("one-at-a-time", QueueDeliveryMode::OneAtATime),
            ("all", QueueDeliveryMode::All),
            (" ALL ", QueueDeliveryMode::All),
        ] {
            assert_eq!(parse_queue_delivery_mode(text).unwrap(), mode);
        }
        assert_eq!(
            queue_delivery_mode_label(QueueDeliveryMode::OneAtATime),
            "one-at-a-time"
        );
        assert!(parse_queue_delivery_mode("batch").is_err());
        assert_eq!(QueueDeliveryMode::default(), QueueDeliveryMode::OneAtATime);
    }

    #[test]
    fn tui_mode_defaults_fullscreen_and_parses_only_supported_modes() {
        assert_eq!(TuiMode::default(), TuiMode::Fullscreen);
        assert_eq!(TuiMode::parse("fullscreen").unwrap(), TuiMode::Fullscreen);
        assert_eq!(TuiMode::parse("inline").unwrap(), TuiMode::Inline);
        assert_eq!(TuiMode::Inline.as_str(), "inline");
        assert!(TuiMode::parse("auto").is_err());
    }

    #[test]
    fn tern_mode_gates_native_surfaces_without_touching_detection() {
        assert_eq!(TernMode::default(), TernMode::Auto);
        assert_eq!(TernMode::parse("auto").unwrap(), TernMode::Auto);
        assert_eq!(TernMode::parse("on").unwrap(), TernMode::On);
        assert_eq!(TernMode::parse("1").unwrap(), TernMode::On);
        assert_eq!(TernMode::parse("off").unwrap(), TernMode::Off);
        assert_eq!(TernMode::parse("0").unwrap(), TernMode::Off);
        assert!(TernMode::parse("sometimes").is_err());
        // Off denies negotiation outright; On forces it past detection; Auto
        // still waits for the terminal to advertise itself.
        assert!(!TernMode::Off.permitted());
        assert!(TernMode::Auto.permitted());
        assert!(!TernMode::Auto.forced());
        assert!(TernMode::On.permitted());
        assert!(TernMode::On.forced());
    }

    #[test]
    fn colour_mode_accepts_the_three_portable_policies() {
        assert_eq!(ColorMode::parse("auto").unwrap(), ColorMode::Auto);
        assert_eq!(ColorMode::parse("always").unwrap(), ColorMode::Always);
        assert_eq!(ColorMode::parse("never").unwrap(), ColorMode::Never);
        assert!(ColorMode::parse("sometimes").is_err());
    }

    #[test]
    fn cache_retention_accepts_disable_and_rejects_unknown_values() {
        assert_eq!(parse_cache_retention("none").unwrap(), CacheRetention::None);
        assert_eq!(
            parse_cache_retention("short").unwrap(),
            CacheRetention::Short
        );
        assert_eq!(parse_cache_retention("long").unwrap(), CacheRetention::Long);
        assert!(parse_cache_retention("sometimes").is_err());
    }

    #[test]
    fn cache_warming_accepts_only_the_three_modes() {
        assert_eq!(CacheWarmMode::default(), CacheWarmMode::Streaming);
        for mode in [
            CacheWarmMode::Off,
            CacheWarmMode::Streaming,
            CacheWarmMode::Idle,
        ] {
            assert_eq!(
                parse_cache_warming(cache_warming_label(mode)).unwrap(),
                mode
            );
        }
        for invalid in ["", "on", "none", "sometimes"] {
            assert!(parse_cache_warming(invalid).is_err());
        }
    }

    #[test]
    fn explicit_workspace_wins_and_is_canonicalized() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = resolve_workspace(Some(directory.path()), Path::new("/")).unwrap();
        assert_eq!(workspace, directory.path().canonicalize().unwrap());
    }

    #[test]
    fn finds_nearest_git_ancestor() {
        let directory = tempfile::tempdir().unwrap();
        fs::create_dir(directory.path().join(".git")).unwrap();
        let nested = directory.path().join("a/b");
        fs::create_dir_all(&nested).unwrap();
        let workspace = resolve_workspace(None, &nested).unwrap();
        assert_eq!(workspace, directory.path().canonicalize().unwrap());
    }

    #[test]
    fn falls_back_to_cwd_without_git() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = resolve_workspace(None, directory.path()).unwrap();
        assert_eq!(workspace, directory.path().canonicalize().unwrap());
    }

    #[test]
    fn home_git_discovery_stops_before_home_and_its_ancestors() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let home = root.join("home");
        let cwd = home.join("project/nested");
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir(root.join(".git")).unwrap();
        for home_git in [false, true] {
            if home_git {
                fs::create_dir(home.join(".git")).unwrap();
            }
            assert_eq!(
                resolve_workspace_with_home(None, &cwd, Some(&home)).unwrap(),
                cwd
            );
            assert_eq!(
                resolve_workspace_with_home(None, &home, Some(&home)).unwrap(),
                home
            );
            assert_eq!(
                resolve_workspace_with_home(Some(&home), &cwd, Some(&home)).unwrap(),
                home
            );
        }
    }

    #[test]
    fn home_git_preserves_nearest_project_and_worktree_roots() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().canonicalize().unwrap();
        fs::create_dir(home.join(".git")).unwrap();
        for worktree in [false, true] {
            let project = home.join(if worktree { "worktree" } else { "project" });
            let nested_project = project.join("nested");
            let cwd = nested_project.join("src/deep");
            fs::create_dir_all(&cwd).unwrap();
            if worktree {
                fs::write(
                    project.join(".git"),
                    "gitdir: /fixture/common/worktrees/project\n",
                )
                .unwrap();
            } else {
                fs::create_dir(project.join(".git")).unwrap();
            }
            assert_eq!(
                resolve_workspace_with_home(None, &cwd, Some(&home)).unwrap(),
                project
            );
            fs::create_dir(nested_project.join(".git")).unwrap();
            assert_eq!(
                resolve_workspace_with_home(None, &cwd, Some(&home)).unwrap(),
                nested_project
            );
        }
    }

    #[test]
    fn home_boundary_does_not_match_a_path_prefix_or_outside_project() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let home = root.join("home");
        let outside = root.join("home-other/src");
        fs::create_dir(&home).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir(root.join(".git")).unwrap();
        assert_eq!(
            resolve_workspace_with_home(None, &outside, Some(&home)).unwrap(),
            root
        );
    }

    #[cfg(unix)]
    #[test]
    fn home_and_cwd_symlinks_use_canonical_discovery_boundaries() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let home = root.join("home");
        let cwd = home.join("project/src");
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir(home.join(".git")).unwrap();
        let home_link = root.join("home-link");
        symlink(&home, &home_link).unwrap();
        let cwd_link = root.join("cwd-link");
        symlink(&cwd, &cwd_link).unwrap();
        assert_eq!(
            resolve_workspace_with_home(None, &cwd_link, Some(&home_link)).unwrap(),
            cwd
        );
        assert_eq!(
            resolve_workspace_with_home(Some(&home_link), &cwd_link, Some(&home_link)).unwrap(),
            home
        );
        fs::create_dir(home.join("project/.git")).unwrap();
        assert_eq!(
            resolve_workspace_with_home(None, &cwd_link, Some(&home_link)).unwrap(),
            home.join("project")
        );
    }

    #[test]
    fn workspace_resolution_errors_never_fall_back_to_home() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path();
        let missing = home.join("missing");
        fs::create_dir(home.join(".git")).unwrap();
        assert!(resolve_workspace_with_home(None, &missing, Some(home)).is_err());
        assert!(resolve_workspace_with_home(Some(&missing), home, Some(home)).is_err());
        // An unavailable HOME does not replace a valid cwd or prevent normal
        // repository discovery outside a known home boundary.
        assert_eq!(
            resolve_workspace_with_home(None, home, Some(&missing)).unwrap(),
            home.canonicalize().unwrap()
        );
        assert_eq!(
            resolve_workspace_with_home(None, home, None).unwrap(),
            home.canonicalize().unwrap()
        );
    }

    #[test]
    fn trusted_local_paths_are_the_product_default() {
        let directory = tempfile::tempdir().unwrap();
        let policy = SandboxPolicy::default();
        assert!(policy.allow_external_paths);
        assert!(policy.allow_edit);
        assert!(policy.allow_write);
        assert!(policy.allow_process);
        assert!(policy.allow_shell);
        assert!(!policy.allow_remote_read);
        assert_eq!(policy.max_output_bytes, DEFAULT_MAX_OUTPUT_BYTES);
        let sandbox = policy.to_sandbox_config(directory.path());
        assert!(sandbox.allow_external_paths);
        assert!(!sandbox.allow_remote_read);
        assert_eq!(sandbox.max_output_bytes, DEFAULT_MAX_OUTPUT_BYTES);
    }

    #[test]
    fn tool_policy_validates_and_filters_names() {
        let mut policy = ToolPolicy::only(["read".to_owned(), "bash".to_owned()]).unwrap();
        policy.exclude("bash").unwrap();
        assert_eq!(policy.names().collect::<Vec<_>>(), vec!["read"]);
        assert_eq!(
            policy.explicit_names().unwrap().collect::<Vec<_>>(),
            vec!["bash", "read"],
            "startup diagnostics must retain explicitly requested names removed by later gates"
        );

        let extension_policy = ToolPolicy::only(["git_status".to_owned()]).unwrap();
        assert!(extension_policy.enabled("git_status"));
        assert!(!extension_policy.enabled("another_extension_tool"));
        assert!(ToolPolicy::only(["not a tool".to_owned()]).is_err());
    }

    #[test]
    fn tool_policy_preserves_case_sensitive_extension_identities() {
        let mut defaults = ToolPolicy::default();
        assert!(defaults.enabled("mcpScript"));
        defaults.exclude(" mcpScript ").unwrap();
        assert!(!defaults.enabled("mcpScript"));
        assert!(defaults.enabled("mcpscript"));
        defaults.include("mcpScript").unwrap();
        assert!(defaults.enabled("mcpScript"));

        assert!(defaults.enabled("Read"));
        defaults.exclude("Read").unwrap();
        assert!(!defaults.enabled("Read"));
        assert!(defaults.enabled("read"));
        defaults.include("Read").unwrap();
        defaults.exclude("read").unwrap();
        assert!(defaults.enabled("Read"));
        assert!(!defaults.enabled("read"));
        let exact = ToolPolicy::only(["Read".into()]).unwrap();
        assert!(exact.enabled("Read"));
        assert!(!exact.enabled("read"));

        let mut explicit = ToolPolicy::only([" mcpScript ".into(), "read".into()]).unwrap();
        assert!(explicit.enabled("mcpScript"));
        assert!(!explicit.enabled("mcpscript"));
        assert!(explicit.enabled("read"));
        assert_eq!(
            explicit.explicit_names().unwrap().collect::<Vec<_>>(),
            ["mcpScript", "read"]
        );
        explicit.exclude("mcpScript").unwrap();
        assert!(!explicit.enabled("mcpScript"));
        explicit.include("lateTool").unwrap();
        assert!(explicit.enabled("lateTool"));
        assert!(!explicit.enabled("latetool"));
        for invalid in ["", "not a tool", "tool/name", "töol", "tool\nname"] {
            assert!(!defaults.enabled(invalid));
            assert!(ToolPolicy::only([invalid.into()]).is_err());
        }
    }

    #[test]
    fn default_compaction_uses_only_the_fixed_reserve() {
        assert_eq!(CompactionPolicy::default().threshold_fraction, 1.0);
        assert_eq!(CompactionPolicy::default().max_active_tokens, None);
    }

    #[test]
    fn powershell_opt_in_is_additive_and_removable_again() {
        let mut policy = ToolPolicy::default_for(ShellPlatform::Posix);
        assert!(!policy.enabled("powershell"));
        policy.include("powershell").unwrap();
        // The opt-in never replaces the default allowlist and is not an
        // `--tools` request, so startup diagnostics do not claim one.
        for name in ["read", "edit", "write", "bash", "powershell"] {
            assert!(policy.enabled(name), "{name}");
        }
        assert!(policy.explicit_names().is_none());
        assert!(policy.include("not a tool").is_err());
        policy.exclude("powershell").unwrap();
        assert!(!policy.enabled("powershell"));
    }

    #[test]
    fn default_tool_policy_omits_builtin_search_and_keeps_powershell_explicit() {
        let policy = ToolPolicy::default_for(ShellPlatform::Posix);
        for name in ["read", "edit", "write", "bash"] {
            assert!(policy.enabled(name), "{name}");
        }
        assert!(policy.explicit_names().is_none());
        assert!(!policy.enabled("powershell"));
        assert!(ToolPolicy::only(["powershell".to_owned()])
            .unwrap()
            .enabled("powershell"));
        assert!(!policy.names().any(|name| name == "search"));
        assert!(!SUPPORTED_TOOL_NAMES.contains(&"search"));
        // Removal from the built-in inventory does not reserve an extension
        // name: the default policy still permits discovered extension tools.
        assert!(policy.enabled("search"));
    }

    #[test]
    fn host_default_tool_policy_matches_the_build_platform() {
        assert_eq!(
            ShellPlatform::host(),
            if cfg!(windows) {
                ShellPlatform::Windows
            } else {
                ShellPlatform::Posix
            }
        );
        assert_eq!(
            ToolPolicy::default(),
            ToolPolicy::default_for(ShellPlatform::host())
        );
    }

    #[test]
    fn windows_default_tool_policy_replaces_bash_with_powershell() {
        let policy = ToolPolicy::default_for(ShellPlatform::Windows);
        for name in ["read", "edit", "write", "powershell"] {
            assert!(policy.enabled(name), "{name}");
        }
        assert!(!policy.enabled("bash"));
        assert!(policy.explicit_names().is_none());
        assert_eq!(
            policy
                .names()
                .filter(|name| matches!(*name, "bash" | "powershell"))
                .collect::<Vec<_>>(),
            vec!["powershell"],
            "exactly one shell is published"
        );
    }

    #[test]
    fn windows_bash_is_an_explicit_opt_in() {
        // A configured Bash-compatible shell_path selects bash instead.
        let configured = ToolPolicy::default_for_shell(ShellPlatform::Windows, true);
        assert!(configured.enabled("bash"));
        assert!(!configured.enabled("powershell"));
        // So does an explicit `--tools` allowlist naming it.
        let explicit = ToolPolicy::only(["read".to_owned(), "bash".to_owned()]).unwrap();
        assert!(explicit.enabled("bash"));
        assert!(!explicit.enabled("powershell"));
        // Without an opt-in, PowerShell is the Windows shell; POSIX is unchanged.
        assert_eq!(
            ToolPolicy::default_for_shell(ShellPlatform::Windows, false),
            ToolPolicy::default_for(ShellPlatform::Windows)
        );
        for configured in [false, true] {
            assert_eq!(
                ToolPolicy::default_for_shell(ShellPlatform::Posix, configured),
                ToolPolicy::default_for(ShellPlatform::Posix)
            );
        }
    }

    #[test]
    fn thinking_levels_parse_short_and_full_names() {
        assert_eq!(ThinkingLevel::parse("off").unwrap(), ThinkingLevel::Off);
        assert_eq!(ThinkingLevel::parse("on").unwrap(), ThinkingLevel::On);
        assert_eq!(ThinkingLevel::parse("min").unwrap(), ThinkingLevel::Minimal);
        assert_eq!(ThinkingLevel::parse("high").unwrap(), ThinkingLevel::High);
        assert_eq!(ThinkingLevel::parse("xhigh").unwrap(), ThinkingLevel::Xhigh);
        assert_eq!(
            ThinkingLevel::parse("x-high").unwrap(),
            ThinkingLevel::Xhigh
        );
        assert_eq!(ThinkingLevel::parse("max").unwrap(), ThinkingLevel::Max);
        assert!(ThinkingLevel::parse("budget=2048").is_err());
    }

    #[test]
    fn thinking_level_xhigh_and_max_round_trip_labels_and_efforts() {
        for level in [ThinkingLevel::Xhigh, ThinkingLevel::Max] {
            assert_eq!(ThinkingLevel::parse(level.label()).unwrap(), level);
        }
        assert_eq!(ThinkingLevel::Xhigh.to_effort(), ReasoningEffort::Xhigh);
        assert_eq!(ThinkingLevel::Max.to_effort(), ReasoningEffort::Max);
    }

    #[test]
    fn reasoning_modes_parse_independently_from_effort() {
        assert_eq!(
            parse_reasoning_mode("standard").unwrap(),
            ReasoningMode::Standard
        );
        assert_eq!(
            parse_reasoning_mode("default").unwrap(),
            ReasoningMode::Standard
        );
        assert_eq!(parse_reasoning_mode("pro").unwrap(), ReasoningMode::Pro);
        assert!(parse_reasoning_mode("max").is_err());
    }

    #[test]
    fn reasoning_parser_accepts_effort_and_budget_values() {
        assert_eq!(parse_reasoning("off").unwrap(), ReasoningConfig::Off);
        assert_eq!(parse_reasoning("on").unwrap(), ReasoningConfig::On);
        assert_eq!(
            parse_reasoning("high").unwrap(),
            ReasoningConfig::Effort(ReasoningEffort::High)
        );
        assert_eq!(
            parse_reasoning("xhigh").unwrap(),
            ReasoningConfig::Effort(ReasoningEffort::Xhigh)
        );
        assert_eq!(
            parse_reasoning("max").unwrap(),
            ReasoningConfig::Effort(ReasoningEffort::Max)
        );
        assert_eq!(
            parse_reasoning("budget=2048").unwrap(),
            ReasoningConfig::Budget(2048)
        );
        assert!(parse_reasoning("nonsense").is_err());
    }
}
