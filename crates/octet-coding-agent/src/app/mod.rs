#![allow(missing_docs)]

pub mod bootstrap;
mod delegation_models;
pub(crate) mod resource_paths;
pub(crate) mod subscriptions;

use std::path::PathBuf;
use std::sync::Arc;

use octet_agent::{Agent, DurableGoalStore, GoalDriver};
use octet_ai::{
    AgentDelegation, AiClient, Model, ModelCatalog, ModelId, ReasoningConfig, ReasoningControl,
    ReasoningEffort, ReasoningMode,
};

use crate::app::bootstrap::CodexContextNotes;
use crate::config::Config;
use crate::config::ThinkingLevel;
use crate::extensions::SUBAGENTS_EXTENSION_NAME;
use crate::prompts::PromptRegistry;
use crate::session_store::SessionStore;

/// Label suitable for status and durable provenance entries.
pub fn reasoning_label(reasoning: &ReasoningConfig) -> String {
    match reasoning {
        ReasoningConfig::Off => "off".to_owned(),
        ReasoningConfig::On => "on".to_owned(),
        ReasoningConfig::Effort(octet_ai::ReasoningEffort::Minimal) => "minimal".to_owned(),
        ReasoningConfig::Effort(octet_ai::ReasoningEffort::Low) => "low".to_owned(),
        ReasoningConfig::Effort(octet_ai::ReasoningEffort::Medium) => "medium".to_owned(),
        ReasoningConfig::Effort(octet_ai::ReasoningEffort::High) => "high".to_owned(),
        ReasoningConfig::Effort(octet_ai::ReasoningEffort::Xhigh) => "xhigh".to_owned(),
        ReasoningConfig::Effort(octet_ai::ReasoningEffort::Max) => "max".to_owned(),
        ReasoningConfig::Effort(octet_ai::ReasoningEffort::Ultra) => "ultra".to_owned(),
        ReasoningConfig::Budget(budget) => format!("budget={budget}"),
    }
}

/// Whether the selected route can provide complete Ultra semantics. Ultra is
/// more than a wire effort: it also requires the host-side V2 collaboration
/// runtime advertised by model metadata.
pub fn model_supports_ultra(model: &Model) -> bool {
    model
        .spec
        .capabilities
        .reasoning
        .as_ref()
        .is_some_and(|capability| {
            capability.control == ReasoningControl::Effort
                && capability.supports(&ReasoningConfig::Effort(ReasoningEffort::Ultra))
        })
        && model
            .spec
            .capabilities
            .agent_delegation
            .is_some_and(|version| {
                version == AgentDelegation::V2 && octet_agent::delegation_runtime_supports(version)
            })
}

/// Translate a portable thinking selection to the target model's advertised
/// reasoning control mechanism.
pub fn thinking_to_reasoning(
    level: ThinkingLevel,
    model: &Model,
) -> anyhow::Result<ReasoningConfig> {
    let Some(capability) = &model.spec.capabilities.reasoning else {
        return Ok(ReasoningConfig::Off);
    };
    let requested = match level {
        ThinkingLevel::Off => ReasoningConfig::Off,
        ThinkingLevel::On => ReasoningConfig::On,
        _ => ReasoningConfig::Effort(level.to_effort()),
    };
    let choices = capability
        .choices()
        .into_iter()
        .filter(|c| {
            *c != ReasoningConfig::Effort(ReasoningEffort::Ultra) || model_supports_ultra(model)
        })
        .collect::<Vec<_>>();
    let selected = if choices.contains(&requested) {
        requested
    } else if let ReasoningConfig::Effort(effort) = requested {
        choices
            .iter()
            .filter_map(|c| match c {
                ReasoningConfig::Effort(e) if *e <= effort => Some(*e),
                _ => None,
            })
            .max()
            .map(ReasoningConfig::Effort)
            .or_else(|| {
                choices
                    .iter()
                    .find(|c| **c != ReasoningConfig::Off)
                    .cloned()
            })
            .or_else(|| choices.first().cloned())
            .ok_or_else(|| anyhow::anyhow!("{} has no usable reasoning choice", model.spec.id.0))?
    } else {
        capability
            .default_selection()
            .filter(|c| {
                choices.contains(c)
                    && (requested != ReasoningConfig::On || *c != ReasoningConfig::Off)
            })
            .or_else(|| {
                choices
                    .iter()
                    .find(|c| **c != ReasoningConfig::Off)
                    .cloned()
            })
            .or_else(|| choices.first().cloned())
            .ok_or_else(|| anyhow::anyhow!("{} has no usable reasoning choice", model.spec.id.0))?
    };
    if let ReasoningConfig::Effort(effort) = selected {
        if capability.control == ReasoningControl::TokenBudget {
            return Ok(ReasoningConfig::Budget(
                capability.budget(effort).ok_or_else(|| {
                    anyhow::anyhow!("{} has no reasoning budgets", model.spec.id.0)
                })?,
            ));
        }
    }
    Ok(selected)
}

/// Translate a thinking selection while enforcing the product's subagent
/// observability boundary.
pub fn thinking_to_reasoning_with_subagents(
    level: ThinkingLevel,
    model: &Model,
    subagents_available: bool,
) -> anyhow::Result<ReasoningConfig> {
    let reasoning = thinking_to_reasoning(level, model)?;
    if !subagents_available && reasoning == ReasoningConfig::Effort(ReasoningEffort::Ultra) {
        let fallback = thinking_to_reasoning(ThinkingLevel::Max, model)?;
        return Ok(
            if fallback != ReasoningConfig::Effort(ReasoningEffort::Ultra) {
                fallback
            } else {
                anyhow::bail!(
                    "{} has no ordinary reasoning choice without subagents",
                    model.spec.id.0
                )
            },
        );
    }
    Ok(reasoning)
}

fn effort_level(effort: ReasoningEffort) -> ThinkingLevel {
    match effort {
        ReasoningEffort::Minimal => ThinkingLevel::Minimal,
        ReasoningEffort::Low => ThinkingLevel::Low,
        ReasoningEffort::Medium => ThinkingLevel::Medium,
        ReasoningEffort::High => ThinkingLevel::High,
        ReasoningEffort::Xhigh => ThinkingLevel::Xhigh,
        ReasoningEffort::Max => ThinkingLevel::Max,
        ReasoningEffort::Ultra => ThinkingLevel::Ultra,
    }
}

/// Use the selected endpoint's default only when no user/session preference exists.
/// Without an advertised default, use the capability's first enabled choice;
/// absent reasoning metadata stays Off. Callers still normalize the
/// selection and enforce runtime gates (including Ultra's subagents requirement).
pub fn default_reasoning_for_model(model: &Model) -> ReasoningConfig {
    model
        .spec
        .capabilities
        .reasoning
        .as_ref()
        .and_then(|capability| capability.default_selection())
        .unwrap_or(ReasoningConfig::Off)
}

/// Normalize a CLI/config reasoning selection against the resolved model.
pub fn normalize_reasoning_for_model(
    reasoning: &ReasoningConfig,
    model: &Model,
) -> anyhow::Result<ReasoningConfig> {
    if model
        .spec
        .capabilities
        .reasoning
        .as_ref()
        .is_some_and(|capability| capability.control == ReasoningControl::AlwaysOn)
    {
        return Ok(ReasoningConfig::On);
    }
    match reasoning {
        ReasoningConfig::Off => thinking_to_reasoning(ThinkingLevel::Off, model),
        ReasoningConfig::On => thinking_to_reasoning(ThinkingLevel::On, model),
        ReasoningConfig::Effort(effort) => thinking_to_reasoning(effort_level(*effort), model),
        ReasoningConfig::Budget(budget) => match &model.spec.capabilities.reasoning {
            Some(capability) if capability.control == ReasoningControl::TokenBudget => {
                if *budget < 1024 || *budget >= model.spec.limits.max_output_tokens {
                    anyhow::bail!(
                        "reasoning budget {budget} must be between 1024 and {} for {}",
                        model.spec.limits.max_output_tokens.saturating_sub(1),
                        model.spec.id.0
                    );
                }
                Ok(ReasoningConfig::Budget(*budget))
            }
            Some(_) => anyhow::bail!(
                "{} uses effort-based thinking; use --reasoning high/medium/low/minimal instead of budget={budget}",
                model.spec.id.0
            ),
            None => {
                // Model doesn't support thinking — fall back to Off.
                Ok(ReasoningConfig::Off)
            }
        },
    }
}

/// Migrate the obsolete Pro execution bit at the product boundary.
///
/// Persisted Pro selections become Ultra only when live metadata advertises
/// both Ultra effort and V2 delegation. Otherwise the wire mode is removed and
/// the independently selected effort is normalized normally.
#[allow(dead_code)]
pub fn normalize_reasoning_selection_for_model(
    reasoning: &ReasoningConfig,
    mode: ReasoningMode,
    model: &Model,
) -> anyhow::Result<(ReasoningConfig, ReasoningMode, Option<String>)> {
    normalize_reasoning_selection_for_model_with_subagents(reasoning, mode, model, true)
}

/// Normalize reasoning while enforcing the product's subagent observability
/// boundary. Ultra is not a safe standalone model tier: the active first-party
/// subagents extension must provide the owner-bound observation surface before
/// octet can select it.
pub fn normalize_reasoning_selection_for_model_with_subagents(
    reasoning: &ReasoningConfig,
    mode: ReasoningMode,
    model: &Model,
    subagents_available: bool,
) -> anyhow::Result<(ReasoningConfig, ReasoningMode, Option<String>)> {
    let normalized = normalize_reasoning_for_model(reasoning, model)?;
    if !subagents_available
        && (normalized == ReasoningConfig::Effort(ReasoningEffort::Ultra)
            || (mode == ReasoningMode::Pro && model_supports_ultra(model)))
    {
        let fallback =
            normalize_reasoning_for_model(&ReasoningConfig::Effort(ReasoningEffort::Max), model)?;
        let fallback = if fallback != ReasoningConfig::Effort(ReasoningEffort::Ultra) {
            fallback
        } else {
            anyhow::bail!(
                "{} has no ordinary reasoning choice without subagents",
                model.spec.id.0
            )
        };
        return Ok((
            fallback,
            ReasoningMode::Standard,
            Some(format!(
                "Ultra is disabled until the trusted {SUBAGENTS_EXTENSION_NAME} extension is active; using standard reasoning for {}",
                model.spec.id.0
            )),
        ));
    }
    if mode == ReasoningMode::Standard {
        let warning = (normalized != *reasoning).then(|| {
            if *reasoning == ReasoningConfig::Off {
                format!(
                    "{} cannot honor reasoning=off; using advertised reasoning={}",
                    model.spec.id.0,
                    reasoning_label(&normalized)
                )
            } else {
                format!(
                    "{} does not support reasoning={}; using reasoning={}",
                    model.spec.id.0,
                    reasoning_label(reasoning),
                    reasoning_label(&normalized)
                )
            }
        });
        return Ok((normalized, ReasoningMode::Standard, warning));
    }

    if model_supports_ultra(model) {
        return Ok((
            ReasoningConfig::Effort(ReasoningEffort::Ultra),
            ReasoningMode::Standard,
            Some(format!(
                "legacy reasoning_mode=pro migrated to reasoning=ultra with V2 delegation for {}",
                model.spec.id.0
            )),
        ));
    }

    Ok((
        normalized.clone(),
        ReasoningMode::Standard,
        Some(format!(
            "legacy reasoning_mode=pro is obsolete; {} does not advertise Ultra with V2 delegation, using standard mode with reasoning={}",
            model.spec.id.0,
            reasoning_label(&normalized)
        )),
    ))
}

/// Convert a current model-specific reasoning setting back to a portable level
/// before switching models. Custom token budgets cannot be safely translated.
pub fn level_from_reasoning(
    reasoning: &ReasoningConfig,
    model: &Model,
) -> anyhow::Result<ThinkingLevel> {
    match reasoning {
        ReasoningConfig::Off
            if model
                .spec
                .capabilities
                .reasoning
                .as_ref()
                .is_some_and(|capability| capability.control == ReasoningControl::AlwaysOn) =>
        {
            Ok(ThinkingLevel::On)
        }
        ReasoningConfig::Off => Ok(ThinkingLevel::Off),
        ReasoningConfig::On => Ok(ThinkingLevel::On),
        ReasoningConfig::Effort(effort) => Ok(effort_level(*effort)),
        ReasoningConfig::Budget(budget) => {
            let Some(capability) = &model.spec.capabilities.reasoning else {
                // Model doesn't support thinking — fall back to Off.
                return Ok(ThinkingLevel::Off);
            };
            let Some(budgets) = capability.effort_budgets else {
                anyhow::bail!("{} has no portable thinking budgets", model.spec.id.0);
            };
            match *budget {
                value if value == budgets.minimal => Ok(ThinkingLevel::Minimal),
                value if value == budgets.low => Ok(ThinkingLevel::Low),
                value if value == budgets.medium => Ok(ThinkingLevel::Medium),
                value if value == budgets.high => Ok(ThinkingLevel::High),
                value if value == budgets.xhigh => Ok(ThinkingLevel::Xhigh),
                value if value == budgets.max => Ok(ThinkingLevel::Max),
                _ => anyhow::bail!(
                    "budget={budget} cannot be translated while switching models; choose /thinking explicitly"
                ),
            }
        }
    }
}

fn thinking_level_order(level: ThinkingLevel) -> u8 {
    match level {
        ThinkingLevel::Off => 0,
        ThinkingLevel::On => 1,
        ThinkingLevel::Minimal => 2,
        ThinkingLevel::Low => 3,
        ThinkingLevel::Medium => 4,
        ThinkingLevel::High => 5,
        ThinkingLevel::Xhigh => 6,
        ThinkingLevel::Max => 7,
        ThinkingLevel::Ultra => 8,
    }
}

fn supported_levels_for_model(model: &Model) -> Vec<ThinkingLevel> {
    let Some(capability) = &model.spec.capabilities.reasoning else {
        return vec![ThinkingLevel::Off];
    };
    let mut levels = capability
        .choices()
        .into_iter()
        .filter_map(|choice| match choice {
            ReasoningConfig::Off => Some(ThinkingLevel::Off),
            ReasoningConfig::On => Some(ThinkingLevel::On),
            ReasoningConfig::Effort(ReasoningEffort::Ultra) if !model_supports_ultra(model) => None,
            ReasoningConfig::Effort(effort) => Some(effort_level(effort)),
            ReasoningConfig::Budget(_) => None,
        })
        .collect::<Vec<_>>();
    // Exact provider inventories can list choices in any order. The user-facing
    // selector and Shift+Tab always walk the same portable low-to-high order.
    levels.sort_by_key(|level| thinking_level_order(*level));
    levels
}

/// Returns the model's portable thinking levels after applying the product's
/// subagent observability gate.
pub fn supported_levels_with_subagents(
    model: &Model,
    subagents_available: bool,
) -> Vec<ThinkingLevel> {
    supported_levels_for_model(model)
        .into_iter()
        .filter(|level| *level != ThinkingLevel::Ultra || subagents_available)
        .collect()
}

/// Pi keeps a configured default the model cannot honour by moving it to the
/// nearest supported level above it, else the nearest below, never an error.
pub(crate) fn clamp_thinking_level(
    level: ThinkingLevel,
    supported: &[ThinkingLevel],
) -> ThinkingLevel {
    if supported.contains(&level) {
        return level;
    }
    let rank = thinking_level_order(level);
    supported
        .iter()
        .copied()
        .filter(|candidate| thinking_level_order(*candidate) >= rank)
        .min_by_key(|candidate| thinking_level_order(*candidate))
        .or_else(|| {
            supported
                .iter()
                .copied()
                .max_by_key(|candidate| thinking_level_order(*candidate))
        })
        .unwrap_or(level)
}

/// Explicit interactive choices must not silently normalize an unsupported effort.
/// Startup/configuration normalization intentionally retains its separate policy.
pub fn requested_thinking_to_reasoning(
    level: ThinkingLevel,
    model: &Model,
    subagents_available: bool,
) -> anyhow::Result<ReasoningConfig> {
    anyhow::ensure!(
        supported_levels_with_subagents(model, subagents_available).contains(&level),
        "thinking {} is not supported by {} with the current subagent capabilities",
        level.label(),
        model.spec.id.0,
    );
    let reasoning = thinking_to_reasoning_with_subagents(level, model, subagents_available)?;
    // Ultra is a host delegation tier, not a wire update effort. Agent/RunControl
    // check the observation runtime and rebase reasoning at a safe boundary.
    if model.responses_features().reasoning_effort_updates
        && reasoning != ReasoningConfig::Effort(ReasoningEffort::Ultra)
    {
        let update = octet_ai::ResponsesConfigurationUpdate {
            reasoning: reasoning.clone(),
        };
        octet_ai::responses::validate_responses_input(
            model,
            &octet_ai::ResponsesInput::new(vec![update.to_item()]),
            &reasoning,
            false,
        )?;
    }
    Ok(reasoning)
}

/// An Agent-owning runtime transition. These are valid only while idle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reconfig {
    Model(ModelId),
    Thinking(ReasoningConfig),
    ThinkingMode {
        mode: ReasoningMode,
        reasoning: ReasoningConfig,
    },
    NewSession,
    Resume(PathBuf),
    Fork(PathBuf),
}

/// Apply one consuming configuration transition at an idle boundary.
pub fn apply_reconfig(mut app: App, reconfig: Reconfig) -> anyhow::Result<App> {
    match reconfig {
        Reconfig::Model(id) => {
            if try_apply_model_reconfig(&mut app, &id)? {
                return Ok(app);
            }
            let model = app.catalog.resolve(&id)?;
            let reasoning = scoped_model_reasoning(&app, &id)?;
            bootstrap::rebuild_app(app, Some(model), reasoning, None, None)
        }
        Reconfig::Thinking(reasoning) => {
            bootstrap::rebuild_app(app, None, Some(reasoning), None, None)
        }
        Reconfig::ThinkingMode { mode, reasoning } => {
            bootstrap::rebuild_app(app, None, Some(reasoning), Some(mode), None)
        }
        Reconfig::NewSession => {
            let path = app.sessions.new_path(&crate::modes::timestamp());
            bootstrap::rebuild_app(
                app,
                None,
                None,
                None,
                Some(bootstrap::SessionSelection::CreateNew(path)),
            )
        }
        Reconfig::Resume(path) => bootstrap::rebuild_app(
            app,
            None,
            None,
            None,
            Some(bootstrap::SessionSelection::OpenExisting(path)),
        ),
        Reconfig::Fork(path) => bootstrap::rebuild_app(
            app,
            None,
            None,
            None,
            Some(bootstrap::SessionSelection::Forked(path)),
        ),
    }
}

fn scoped_model_reasoning(app: &App, id: &ModelId) -> anyhow::Result<Option<ReasoningConfig>> {
    app.model_scope
        .as_ref()
        .and_then(|scope| scope.iter().find(|entry| &entry.id == id))
        .and_then(|entry| entry.reasoning.as_deref())
        .map(crate::config::parse_reasoning)
        .transpose()
}

/// Commit a compatible idle selection without replacing the App or its fleet.
/// False leaves the selection to the existing blocking rebuild path.
pub(crate) fn try_apply_model_reconfig(app: &mut App, id: &ModelId) -> anyhow::Result<bool> {
    app.synchronize_extension_provider_catalog();
    let model = app.catalog.resolve(id)?;
    let reasoning = scoped_model_reasoning(app, id)?;
    bootstrap::try_select_model_at_idle(app, model, reasoning)
}

/// Mode-agnostic application state. TUI state and themes stay outside this type.
pub struct App {
    pub agent: Agent,
    pub model: Model,
    pub client: AiClient,
    pub config: Config,
    pub catalog: ModelCatalog,
    /// Ordered invocation scope; None means the whole available catalog.
    /// Retained through rebuilds, never written as a project trust/default.
    pub model_scope: Option<Vec<crate::cli::parity::ScopedModel>>,
    pub sessions: SessionStore,
    pub reasoning: ReasoningConfig,
    pub reasoning_mode: ReasoningMode,
    pub system: String,
    pub system_tokens: u64,
    /// Session-only keybinding overrides contributed by enabled extensions with
    /// the live resource binding. Never persisted; cleared on withdrawal.
    pub user_keybindings: std::collections::BTreeMap<String, Vec<String>>,
    pub skills: Arc<dyn octet_agent::skills::SkillRegistry>,
    pub prompts: Arc<PromptRegistry>,
    pub executable_extensions: crate::extensions::ExecutableExtensions,
    pub(crate) resource_paths: resource_paths::ResourcePathConsumer,
    pub goal_store: Arc<DurableGoalStore>,
    pub goal_driver: GoalDriver,
    pub goal_session_id: String,
    /// The one Codex context note this session may still deliver.
    ///
    /// It is never rendered at startup: a frontend pulls it through
    /// [`App::take_codex_context_note`] on the first assistant turn after
    /// readiness, or reads it (without consuming) from an on-demand surface such
    /// as `/context` or `/status` via [`App::codex_context_report`]. The set is
    /// effective-model-only and once-per-session, and it survives
    /// `rebuild_app`.
    pub codex_context_notes: CodexContextNotes,
    /// Which provider inventories readiness initialized for this launch.
    ///
    /// `Fleet` means the catalog is already complete; a narrowed plan means some
    /// configured providers were deferred and [`App::enrich_catalog`] must run
    /// before a surface enumerates every route.
    pub(crate) readiness: crate::app::bootstrap::CatalogReadiness,
}

fn catalog_route_matches_active_model(catalog: &ModelCatalog, active: &Model) -> bool {
    let Ok(current) = catalog.resolve(&active.spec.id) else {
        return false;
    };
    current.endpoint.id == active.endpoint.id
        && current.spec.endpoint == active.spec.endpoint
        && same_model_facts(&current, active)
}

fn same_model_facts(current: &Model, active: &Model) -> bool {
    current.spec.id == active.spec.id
        && current.spec.api_name == active.spec.api_name
        && current.spec.display_name == active.spec.display_name
        && current.spec.protocol == active.spec.protocol
        && current.spec.capabilities == active.spec.capabilities
        && current.spec.limits == active.spec.limits
        && current.spec.pricing == active.spec.pricing
        && current.spec.cache == active.spec.cache
}

pub(crate) enum PreparedAppSubmission {
    Ordinary(octet_agent::UserInput),
    Host(Box<octet_agent::PreparedHostPrompt>),
}

impl PreparedAppSubmission {
    pub(crate) async fn start(
        self,
        agent: &mut Agent,
        mode: octet_agent::PreparedPromptMode,
    ) -> Result<octet_agent::Run<'_>, Box<octet_agent::AgentError>> {
        match self {
            Self::Host(prepared) => agent.prompt_prepared(*prepared, mode).await,
            Self::Ordinary(input) => match mode {
                octet_agent::PreparedPromptMode::Normal => agent.prompt(input).await,
                octet_agent::PreparedPromptMode::ResponsesPrewarm => {
                    agent.prompt_with_responses_prewarm(input).await
                }
                octet_agent::PreparedPromptMode::WithoutTools => {
                    agent.prompt_without_tools(input).await
                }
            },
        }
        .map_err(Box::new)
    }
}

/// The provider's display label, or its endpoint id when it has none. Extension
/// providers have generated endpoint ids that mean nothing to a person. A free
/// function over two fields, so it can be called while `app.agent` is borrowed.
pub(crate) fn provider_label<'a>(catalog: &'a ModelCatalog, model: &'a Model) -> &'a str {
    catalog
        .endpoint_label(&model.endpoint.id)
        .unwrap_or(&model.endpoint.id.0)
}

/// The model's name for people. A labelled provider (an extension or configured
/// provider) names its models by API name, because their catalog ids are
/// generated, such as `claude-code/m-<hash>`. Other models keep their catalog id.
pub(crate) fn model_reference<'a>(catalog: &'a ModelCatalog, model: &'a Model) -> &'a str {
    if catalog.endpoint_label(&model.endpoint.id).is_some() && !model.spec.api_name.is_empty() {
        &model.spec.api_name
    } else {
        &model.spec.id.0
    }
}

/// `provider/model` as a person would type it in `/model`: a labelled
/// provider's name and API model name, otherwise the catalog id.
pub(crate) fn qualified_model_reference(catalog: &ModelCatalog, model: &Model) -> String {
    match catalog.endpoint_label(&model.endpoint.id) {
        Some(label) => format!("{label}/{}", model_reference(catalog, model)),
        None => model.spec.id.0.clone(),
    }
}

impl App {
    pub(crate) fn prepare_submission(
        &mut self,
        input: octet_agent::UserInput,
    ) -> anyhow::Result<(PreparedAppSubmission, Vec<String>)> {
        let notices = self.synchronize_extension_provider_catalog_for_request()?;
        self.agent.set_tool_inference_resolver(Some(
            self.executable_extensions
                .tool_inference_model_resolver(&self.catalog),
        ));
        if !catalog_route_matches_active_model(&self.catalog, self.agent.model())
            || !same_model_facts(&self.model, self.agent.model())
            || self.model.endpoint.id != self.agent.model().endpoint.id
        {
            anyhow::bail!("App and Agent selected models differ at prompt preparation");
        }
        let transport = self
            .executable_extensions
            .prepare_selected_provider_transport(self.agent.model())?;
        let prepared = match transport {
            Some(fetch) => {
                PreparedAppSubmission::Host(Box::new(self.agent.prepare_host_prompt(input, fetch)))
            }
            None => PreparedAppSubmission::Ordinary(input),
        };
        Ok((prepared, notices))
    }

    /// Attaches every extension process whose handshake has settled.
    ///
    /// The first interactive frame is drawn before the extension host is ready
    /// (`ExtensionStartupTiming::AfterFirstFrame`), so an interactive frontend
    /// calls this at its idle boundary: each extension joins the live host as
    /// it registers, and a deferred failure becomes a visible notice instead of
    /// a silent disappearance.
    pub(crate) async fn pump_extension_startup(
        &mut self,
    ) -> anyhow::Result<crate::extensions::DeferredStartupProgress> {
        let was_pending = self.executable_extensions.startup_pending();
        let (host, session) = self.agent.extension_host_and_session();
        let mut progress = self
            .executable_extensions
            .pump_deferred_startup(host, session)
            .await;
        // Providers the new processes registered join the catalog before the
        // caller re-resolves resources: a mirrored Pi default model names one.
        if !progress.attached.is_empty() {
            progress
                .notices
                .extend(self.synchronize_extension_provider_catalog());
        }
        if was_pending && !self.executable_extensions.startup_pending() {
            self.executable_extensions.complete_provider_reload(None);
        }
        self.activate_resource_paths_consumer();
        // Each process needs its own service binding, even when an earlier
        // attachment already made the fleet's aggregate service available.
        if !progress.attached.is_empty() {
            self.executable_extensions
                .bind_agent_sessions(&self.agent)?;
        }
        Ok(progress)
    }

    /// Waits for the deferred extensions that registered a `before_prompt`
    /// hook, and only those.
    ///
    /// A prompt submitted before the host is ready must still run the hooks
    /// that own it; it must never wait for an unrelated extension. Extensions
    /// that already attached are never waited for again. Returns the notices
    /// from projecting the providers of what attached.
    pub(crate) async fn await_extension_prompt_hooks(&mut self) -> anyhow::Result<Vec<String>> {
        let attached = self.executable_extensions.attached_count();
        let was_pending = self.executable_extensions.startup_pending();
        let (host, session) = self.agent.extension_host_and_session();
        let result = self
            .executable_extensions
            .await_pending_prompt_hooks(host, session)
            .await;
        let notices = if self.executable_extensions.attached_count() > attached {
            self.synchronize_extension_provider_catalog()
        } else {
            Vec::new()
        };
        self.activate_resource_paths_consumer();
        // This wait also installs completed non-hook activations. Bind even
        // when another prompt-hook owner times out after subagents attached.
        if self.executable_extensions.attached_count() > attached {
            self.executable_extensions
                .bind_agent_sessions(&self.agent)?;
        }
        if was_pending && !self.executable_extensions.startup_pending() {
            self.executable_extensions.complete_provider_reload(None);
        }
        result.map(|()| notices)
    }

    /// Resolve an invocation's ordered patterns against this effective catalog.
    /// This only controls cycling; explicit model selection remains available.
    #[cfg(test)]
    pub(crate) fn set_model_scope_patterns(
        &mut self,
        patterns: Option<&str>,
    ) -> anyhow::Result<()> {
        self.model_scope = patterns
            .map(|patterns| {
                let patterns = crate::cli::parity::model_patterns(patterns)?;
                crate::cli::parity::resolve_catalog_scope(&patterns, &self.catalog)
            })
            .transpose()?;
        Ok(())
    }

    /// Available cycling targets in scope order, or stable catalog order.
    pub fn model_cycle(&self) -> Vec<String> {
        match &self.model_scope {
            Some(scope) => scope
                .iter()
                .filter(|entry| self.catalog.resolve(&entry.id).is_ok())
                .map(|entry| entry.id.0.clone())
                .collect(),
            None => {
                let mut models = self
                    .catalog
                    .models()
                    .map(|spec| spec.id.0.clone())
                    .collect::<Vec<_>>();
                models.sort();
                models
            }
        }
    }

    /// Select priority service for this live session. This is an idle-boundary
    /// control: the running Agent cannot be mutably borrowed at the same time.
    /// It survives compatible rebuilds, not a restart or a different session.
    pub fn set_fast_mode(&mut self, enabled: bool) -> anyhow::Result<()> {
        if !crate::commands::codex_fast_tier_endpoint(&self.model) {
            anyhow::bail!("fast mode is unavailable on this model route");
        }
        // Priority billing is not fully qualified across requests and hard
        // reservations. Persist uncertainty before selecting a billing-changing
        // tier; disabling it must not erase that sticky exposure.
        if enabled
            && !self
                .agent
                .session()
                .usage_uncertainty_records()
                .iter()
                .any(|record| record.operation == "responses-priority-tier")
        {
            self.agent.session_mut().record_usage_uncertainty(
                self.model.endpoint.id.clone(),
                self.model.spec.id.clone(),
                "responses-priority-tier",
            )?;
        }
        self.agent
            .set_service_tier(enabled.then_some(octet_ai::ServiceTier::Priority))?;
        Ok(())
    }

    /// Whether this application has the owner-bound subagent observer needed
    /// before Ultra may be selected or submitted.
    pub fn subagents_available(&self) -> bool {
        self.model.spec.capabilities.tools
            && self
                .agent
                .registered_tool_names()
                .iter()
                .any(|name| name == "subagent_spawn")
            && self.executable_extensions.has_agent_session_service()
    }

    /// The one Codex context note this session's effective model still owes, if
    /// any. Read-only: this is the on-demand surface (`/context`, `/status`,
    /// `/telemetry`) and never delivers or latches.
    ///
    /// Returns nothing for a model that needs no note (any non-Codex route, or
    /// a Codex route using its provider default window).
    #[cfg(test)]
    pub fn codex_context_report(&self) -> Option<&str> {
        self.codex_context_notes.note_for(&self.model.spec.id)
    }

    /// Deliver the one Codex context note for the effective model, at most once
    /// per session.
    ///
    /// Startup renders nothing; the frontend calls this when the user can act on
    /// it (the first assistant turn after readiness) and every later call
    /// returns `None`, so the note can never repeat or leak into a second model.
    #[cfg(test)]
    pub fn take_codex_context_note(&self) -> Option<String> {
        self.codex_context_notes.take_for(&self.model.spec.id)
    }

    /// Complete the catalog with the provider inventories a narrowed readiness
    /// plan deferred at startup.
    ///
    /// Enrichment is never readiness: readiness already initialized the active
    /// model's own route. Fleet surfaces may call this synchronously; the idle
    /// `/model` picker instead builds the fleet on a worker and applies its
    /// result through `apply_picker_catalog` while the panel remains interactive.
    /// Both paths keep the agent, session, and active model untouched.
    /// Complete the catalog for one surface that is about to enumerate routes,
    /// reporting a failure instead of hiding a partial provider list.
    ///
    /// Surfaces call this immediately before they build their list, so the
    /// deferred discovery happens only when someone asks to see every provider.
    pub fn enrich_catalog_for_surface(&mut self) -> Option<String> {
        match self.enrich_catalog() {
            Ok(()) => None,
            Err(error) => Some(format!(
                "could not load every provider: {error}; showing the current launch's routes"
            )),
        }
    }

    pub fn enrich_catalog(&mut self) -> anyhow::Result<()> {
        use crate::app::bootstrap::{enriched_model_catalog, CatalogReadiness};
        if self.readiness.is_fleet() {
            return Ok(());
        }
        let (catalog, notes) =
            enriched_model_catalog(self.config.offline, Some(&self.model.spec.id))?;
        self.catalog = catalog;
        self.codex_context_notes.merge(notes);
        self.readiness = CatalogReadiness::Fleet;
        self.synchronize_extension_provider_catalog();
        Ok(())
    }

    /// Admit one deferred picker inventory only for the model that launched it.
    /// A failed or obsolete build leaves the current catalog and selection in
    /// place; extension declarations are reprojected at the idle owner boundary.
    pub(crate) fn apply_picker_catalog(
        &mut self,
        expected_model: &ModelId,
        mut catalog: ModelCatalog,
        notes: crate::app::bootstrap::CodexContextNotes,
    ) -> anyhow::Result<bool> {
        if self.readiness.is_fleet() || self.model.spec.id != *expected_model {
            return Ok(false);
        }
        self.executable_extensions
            .rescan_post_mutation_resources(&self.config);
        self.executable_extensions
            .synchronize_provider_catalog(&mut catalog, &self.client);
        if !catalog_route_matches_active_model(&catalog, &self.model) {
            anyhow::bail!(
                "the active model {} route changed during catalog discovery; keeping the current routes",
                self.model.spec.id.0
            );
        }
        self.catalog = catalog;
        self.codex_context_notes.merge(notes);
        self.readiness = crate::app::bootstrap::CatalogReadiness::Fleet;
        if self.executable_extensions.has_agent_session_service() {
            self.agent.set_delegation_model_resolver(Arc::new(
                delegation_models::CodingAgentModelResolver::new(self.catalog.clone()),
            ));
        }
        Ok(true)
    }

    /// Install a reviewed in-TUI provider setup without replacing the active
    /// session or silently switching models. Extension routes are reprojected
    /// onto the rebuilt catalog before it becomes visible to the picker.
    pub(crate) fn apply_provider_setup_catalog(
        &mut self,
        mut catalog: ModelCatalog,
        notes: crate::app::bootstrap::CodexContextNotes,
    ) -> anyhow::Result<()> {
        self.executable_extensions
            .rescan_post_mutation_resources(&self.config);
        self.executable_extensions
            .synchronize_provider_catalog(&mut catalog, &self.client);
        if !catalog_route_matches_active_model(&catalog, &self.model) {
            anyhow::bail!(
                "the active model {} route changed during provider setup; restart octet to load the saved provider",
                self.model.spec.id.0
            );
        }
        self.catalog = catalog;
        self.codex_context_notes.merge(notes);
        self.readiness = crate::app::bootstrap::CatalogReadiness::Fleet;
        if self.executable_extensions.has_agent_session_service() {
            self.agent.set_delegation_model_resolver(Arc::new(
                delegation_models::CodingAgentModelResolver::new(self.catalog.clone()),
            ));
        }
        Ok(())
    }

    /// Current provider-visible tool schema reserve, including live extension
    /// catalog changes published after application bootstrap.
    pub fn current_tool_schema_tokens(&self) -> u64 {
        crate::app::bootstrap::tool_schema_reserve(&self.agent.registered_tool_definitions())
    }

    /// Synchronizes secret-free API 0.3 provider declarations at a product
    /// catalog boundary after extension activity has been observed. Also consumes
    /// queued, generation-fenced PostMutation resource rescans at that boundary.
    pub fn synchronize_extension_provider_catalog(&mut self) -> Vec<String> {
        let mut diagnostics = self
            .executable_extensions
            .rescan_post_mutation_resources(&self.config);
        diagnostics.extend(
            self.executable_extensions
                .synchronize_provider_catalog(&mut self.catalog, &self.client),
        );
        if self.executable_extensions.has_agent_session_service() {
            self.agent.set_delegation_model_resolver(Arc::new(
                delegation_models::CodingAgentModelResolver::new(self.catalog.clone()),
            ));
        }
        diagnostics
    }

    /// Reconciles provider declarations at the request boundary and rejects a
    /// model whose catalog route was withdrawn or replaced.
    ///
    /// Projection cleanup removes the old host-stream transport. Without this
    /// fence, an `Agent` retaining that inert local endpoint could fall through
    /// to its placeholder localhost HTTP URL after an extension mutation.
    pub fn synchronize_extension_provider_catalog_for_request(
        &mut self,
    ) -> anyhow::Result<Vec<String>> {
        let diagnostics = self.synchronize_extension_provider_catalog();
        let _ = self.catalog.resolve(&self.model.spec.id).map_err(|_| {
            anyhow::anyhow!(
                "the active model {} is no longer available after an extension provider update; select a model before prompting",
                self.model.spec.id.0
            )
        })?;
        if !catalog_route_matches_active_model(&self.catalog, &self.model)
            && !self.rebind_reloaded_extension_provider_model()?
        {
            anyhow::bail!(
                "the active model {} route changed after an extension provider update; select it again before prompting",
                self.model.spec.id.0
            );
        }
        Ok(diagnostics)
    }

    fn rebind_reloaded_extension_provider_model(&mut self) -> anyhow::Result<bool> {
        let Some(model) = self
            .executable_extensions
            .reloaded_provider_model(&self.catalog, &self.model)
        else {
            return Ok(false);
        };
        if !same_model_facts(&model, &self.model) {
            return Ok(false);
        }
        Ok(bootstrap::try_select_model_at_idle(self, model, None)?
            && catalog_route_matches_active_model(&self.catalog, &self.model))
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.executable_extensions
            .clear_provider_catalog(&mut self.catalog, &self.client);
        // The catalog is disposable: shutdown must never fail because this
        // best-effort projection could not be refreshed.
        let _ = self
            .sessions
            .refresh_catalog_for_open_session(self.agent.session());
    }
}

#[cfg(test)]
mod tests {
    /// A Pi extension provider's model: generated catalog id, real API name,
    /// and an endpoint labelled with the provider's name.
    fn extension_provider_catalog() -> (ModelCatalog, Model) {
        let mut catalog = ModelCatalog::builtin().unwrap();
        let base = catalog.resolve(&ModelId("gpt-6-astra".into())).unwrap();
        let mut spec = (*base.spec).clone();
        spec.id = ModelId("claude-code/m-0123456789abcdef0123456789abcdef".into());
        spec.api_name = "claude-opus-4-5".into();
        spec.display_name = None;
        catalog.register_model(spec.clone()).unwrap();
        catalog
            .set_endpoint_label(spec.endpoint.clone(), "claude-code")
            .unwrap();
        let model = catalog.resolve(&spec.id).unwrap();
        (catalog, model)
    }

    #[test]
    fn a_labelled_provider_model_is_named_by_its_api_name_not_its_generated_id() {
        let (catalog, model) = extension_provider_catalog();
        assert_eq!(model_reference(&catalog, &model), "claude-opus-4-5");
        assert_eq!(
            qualified_model_reference(&catalog, &model),
            "claude-code/claude-opus-4-5"
        );
        let labels = crate::presentation::ModelLabels::from_catalog(&catalog);
        assert_eq!(labels.reference(&model.spec.id.0), "claude-opus-4-5");

        let builtin = ModelCatalog::builtin().unwrap();
        let plain = builtin.resolve(&ModelId("gpt-6-astra".into())).unwrap();
        assert_eq!(model_reference(&builtin, &plain), "gpt-6-astra");
        assert_eq!(qualified_model_reference(&builtin, &plain), plain.spec.id.0);
    }

    #[test]
    fn pi_model_notice_names_an_extension_model_as_pi_does_and_stays_quiet_when_it_matches() {
        let (catalog, model) = extension_provider_catalog();
        let shown = qualified_model_reference(&catalog, &model);
        let same = serde_json::json!({"defaultProvider": "claude-code", "defaultModel": "claude-opus-4-5"});
        assert_eq!(
            crate::cli::pi_model_notice_for(Some(&shown), Some(&same)),
            None
        );
        let other =
            serde_json::json!({"defaultProvider": "openai-codex", "defaultModel": "gpt-6.2-sol"});
        assert_eq!(
            crate::cli::pi_model_notice_for(Some(&shown), Some(&other)).as_deref(),
            Some("using octet's model claude-code/claude-opus-4-5 (your Pi default is openai-codex/gpt-6.2-sol); switch with /model")
        );
    }

    #[test]
    fn pi_default_thinking_clamps_up_first_then_down() {
        use ThinkingLevel::*;
        let supported = [Off, Low, High];
        assert_eq!(clamp_thinking_level(Max, &supported), High);
        assert_eq!(clamp_thinking_level(Medium, &supported), High);
        assert_eq!(clamp_thinking_level(Minimal, &supported), Low);
        assert_eq!(clamp_thinking_level(Low, &supported), Low);
        assert_eq!(clamp_thinking_level(Medium, &[Off]), Off);
        assert_eq!(clamp_thinking_level(Off, &[On]), On);
        assert_eq!(clamp_thinking_level(Medium, &[]), Medium);
    }

    use octet_ai::OpenAiChatReasoningMode;
    use std::sync::Arc;

    use super::*;
    use octet_ai::{EndpointId, ReasoningCapability, ReasoningEffort, ReasoningEffortBudgets};

    fn model_with(capability: Option<ReasoningCapability>) -> Model {
        let catalog = ModelCatalog::builtin().unwrap();
        let base = catalog
            .resolve(&ModelId("gpt-5.4-mini-responses".into()))
            .unwrap();
        let mut spec = (*base.spec).clone();
        spec.capabilities.reasoning = capability;
        Model {
            spec: Arc::new(spec),
            endpoint: base.endpoint,
        }
    }

    #[test]
    fn active_model_route_fails_closed_when_catalog_withdraws_or_replaces_it() {
        let mut catalog = ModelCatalog::builtin().unwrap();
        let model = catalog
            .resolve(&ModelId("gpt-5.4-mini-responses".into()))
            .unwrap();
        assert!(catalog_route_matches_active_model(&catalog, &model));

        assert!(catalog.remove_model_if_endpoint(&model.spec.id, &model.endpoint.id));
        assert!(!catalog_route_matches_active_model(&catalog, &model));

        let mut endpoint = (*model.endpoint).clone();
        endpoint.id = EndpointId("active-route-replacement".into());
        catalog.register_endpoint(endpoint.clone()).unwrap();
        let mut specification = (*model.spec).clone();
        specification.endpoint = endpoint.id.clone();
        catalog.register_model(specification).unwrap();
        assert!(!catalog_route_matches_active_model(&catalog, &model));
    }

    #[test]
    fn legacy_pro_migrates_only_when_ultra_and_v2_are_advertised() {
        let unsupported = model_with(Some(ReasoningCapability {
            options: None,
            control: ReasoningControl::Effort,
            exposes_text: true,
            preserves_state: true,
            effort_budgets: None,
            openai_chat_mode: octet_ai::OpenAiChatReasoningMode::Standard,
            min_effort: ReasoningEffort::Minimal,
            max_effort: ReasoningEffort::Ultra,
        }));
        let (reasoning, mode, diagnostic) = normalize_reasoning_selection_for_model(
            &ReasoningConfig::Effort(ReasoningEffort::Max),
            ReasoningMode::Pro,
            &unsupported,
        )
        .unwrap();
        assert_eq!(reasoning, ReasoningConfig::Effort(ReasoningEffort::Max));
        assert_eq!(mode, ReasoningMode::Standard);
        assert!(diagnostic
            .unwrap()
            .contains("does not advertise Ultra with V2"));

        let mut spec = (*unsupported.spec).clone();
        spec.capabilities.agent_delegation = Some(AgentDelegation::V2);
        let supported = Model {
            spec: Arc::new(spec),
            endpoint: unsupported.endpoint,
        };
        let (reasoning, mode, diagnostic) = normalize_reasoning_selection_for_model(
            &ReasoningConfig::Effort(ReasoningEffort::Max),
            ReasoningMode::Pro,
            &supported,
        )
        .unwrap();
        assert_eq!(reasoning, ReasoningConfig::Effort(ReasoningEffort::Ultra));
        assert_eq!(mode, ReasoningMode::Standard);
        assert!(diagnostic.unwrap().contains("migrated"));
    }

    #[test]
    fn ultra_requires_the_observing_subagents_extension() {
        let base = model_with(Some(ReasoningCapability {
            options: None,
            control: ReasoningControl::Effort,
            exposes_text: true,
            preserves_state: true,
            effort_budgets: None,
            openai_chat_mode: octet_ai::OpenAiChatReasoningMode::Standard,
            min_effort: ReasoningEffort::Minimal,
            max_effort: ReasoningEffort::Ultra,
        }));
        let mut spec = (*base.spec).clone();
        spec.capabilities.agent_delegation = Some(AgentDelegation::V2);
        let model = Model {
            spec: Arc::new(spec),
            endpoint: base.endpoint,
        };
        assert!(!supported_levels_with_subagents(&model, false).contains(&ThinkingLevel::Ultra));
        assert!(supported_levels_with_subagents(&model, true).contains(&ThinkingLevel::Ultra));

        let (reasoning, mode, diagnostic) = normalize_reasoning_selection_for_model_with_subagents(
            &ReasoningConfig::Effort(ReasoningEffort::Ultra),
            ReasoningMode::Standard,
            &model,
            false,
        )
        .unwrap();
        assert_eq!(reasoning, ReasoningConfig::Effort(ReasoningEffort::Max));
        assert_eq!(mode, ReasoningMode::Standard);
        assert!(diagnostic.unwrap().contains("octet-subagents"));

        let (reasoning, _, _) = normalize_reasoning_selection_for_model_with_subagents(
            &ReasoningConfig::Effort(ReasoningEffort::Ultra),
            ReasoningMode::Standard,
            &model,
            true,
        )
        .unwrap();
        assert_eq!(reasoning, ReasoningConfig::Effort(ReasoningEffort::Ultra));

        let mut qualified = model;
        Arc::make_mut(&mut qualified.spec).protocol = octet_ai::Protocol::OpenAiResponses;
        Arc::make_mut(&mut qualified.spec)
            .capabilities
            .responses_features
            .reasoning_effort_updates = true;
        Arc::make_mut(&mut qualified.endpoint)
            .runtime
            .responses_features
            .reasoning_effort_updates = true;
        assert!(qualified.responses_features().reasoning_effort_updates);
        assert_eq!(
            requested_thinking_to_reasoning(ThinkingLevel::Ultra, &qualified, true).unwrap(),
            ReasoningConfig::Effort(ReasoningEffort::Ultra)
        );
        assert!(requested_thinking_to_reasoning(ThinkingLevel::Ultra, &qualified, false).is_err());
    }
    #[test]
    fn ultra_floor_cannot_override_the_effective_runtime_ceiling() {
        let model = model_with(Some(ReasoningCapability {
            options: None,
            control: ReasoningControl::Effort,
            exposes_text: true,
            preserves_state: true,
            effort_budgets: None,
            openai_chat_mode: octet_ai::OpenAiChatReasoningMode::Standard,
            min_effort: ReasoningEffort::Ultra,
            max_effort: ReasoningEffort::Ultra,
        }));

        assert_eq!(
            thinking_to_reasoning(ThinkingLevel::Ultra, &model).unwrap(),
            ReasoningConfig::Off
        );

        let provider_values = model_with(Some(ReasoningCapability {
            options: None,
            control: ReasoningControl::Effort,
            exposes_text: true,
            preserves_state: true,
            effort_budgets: None,
            openai_chat_mode: OpenAiChatReasoningMode::ProviderValues {
                values: vec!["ultra".into()],
                default: Some("ultra".into()),
                system_message: true,
            },
            min_effort: ReasoningEffort::Ultra,
            max_effort: ReasoningEffort::Ultra,
        }));
        assert!(thinking_to_reasoning(ThinkingLevel::Ultra, &provider_values).is_err());
    }

    #[test]
    fn maps_effort_and_token_budget_thinking() {
        let effort = model_with(Some(ReasoningCapability {
            options: None,
            control: ReasoningControl::Effort,
            exposes_text: true,
            preserves_state: false,
            effort_budgets: None,
            openai_chat_mode: octet_ai::OpenAiChatReasoningMode::Standard,
            min_effort: octet_ai::ReasoningEffort::Minimal,
            max_effort: octet_ai::ReasoningEffort::Max,
        }));
        assert_eq!(
            thinking_to_reasoning(ThinkingLevel::High, &effort).unwrap(),
            ReasoningConfig::Effort(ReasoningEffort::High)
        );

        let budget = model_with(Some(ReasoningCapability {
            options: None,
            control: ReasoningControl::TokenBudget,
            exposes_text: true,
            preserves_state: false,
            effort_budgets: Some(ReasoningEffortBudgets {
                minimal: 1024,
                low: 2048,
                medium: 4096,
                high: 8192,
                xhigh: 16384,
                max: 32768,
            }),
            openai_chat_mode: octet_ai::OpenAiChatReasoningMode::Standard,
            min_effort: octet_ai::ReasoningEffort::Minimal,
            max_effort: octet_ai::ReasoningEffort::Max,
        }));
        assert_eq!(
            thinking_to_reasoning(ThinkingLevel::High, &budget).unwrap(),
            ReasoningConfig::Budget(8192)
        );
        assert_eq!(
            normalize_reasoning_for_model(&ReasoningConfig::Effort(ReasoningEffort::High), &budget)
                .unwrap(),
            ReasoningConfig::Budget(8192)
        );
        assert!(normalize_reasoning_for_model(&ReasoningConfig::Budget(2048), &effort).is_err());
    }

    fn effort_model(max_effort: ReasoningEffort) -> Model {
        model_with(Some(ReasoningCapability {
            options: None,
            control: ReasoningControl::Effort,
            exposes_text: true,
            preserves_state: false,
            effort_budgets: None,
            openai_chat_mode: octet_ai::OpenAiChatReasoningMode::Standard,
            min_effort: ReasoningEffort::Minimal,
            max_effort,
        }))
    }

    #[test]
    fn model_defaults_preserve_exact_choices_and_runtime_gates() {
        for (default, expected) in [
            (Some("high"), ReasoningConfig::Effort(ReasoningEffort::High)),
            (Some("none"), ReasoningConfig::Off),
            (None, ReasoningConfig::Effort(ReasoningEffort::Low)),
            (Some("ultra"), ReasoningConfig::Effort(ReasoningEffort::Max)),
        ] {
            let mut model = effort_model(ReasoningEffort::Ultra);
            let spec = Arc::make_mut(&mut model.spec);
            spec.capabilities.agent_delegation = Some(AgentDelegation::V2);
            spec.capabilities.reasoning.as_mut().unwrap().options =
                Some(octet_ai::types::ReasoningOptions {
                    values: ["none", "low", "high", "max", "ultra"]
                        .map(str::to_owned)
                        .to_vec(),
                    default: default.map(str::to_owned),
                });
            let requested = default_reasoning_for_model(&model);
            let (effective, mode, _) = normalize_reasoning_selection_for_model_with_subagents(
                &requested,
                ReasoningMode::Standard,
                &model,
                false,
            )
            .unwrap();
            assert_eq!(effective, expected, "default={default:?}");
            assert_eq!(mode, ReasoningMode::Standard);
            assert!(model
                .spec
                .capabilities
                .reasoning
                .as_ref()
                .unwrap()
                .supports(&effective));
        }
        assert_eq!(
            default_reasoning_for_model(&model_with(None)),
            ReasoningConfig::Off
        );
    }

    #[test]
    fn model_default_effort_maps_to_the_advertised_token_budget() {
        let model = model_with(Some(ReasoningCapability {
            options: Some(octet_ai::types::ReasoningOptions {
                values: vec!["none".into(), "low".into(), "high".into()],
                default: Some("high".into()),
            }),
            control: ReasoningControl::TokenBudget,
            exposes_text: true,
            preserves_state: false,
            effort_budgets: Some(ReasoningEffortBudgets {
                minimal: 1024,
                low: 2048,
                medium: 4096,
                high: 8192,
                xhigh: 16384,
                max: 32768,
            }),
            openai_chat_mode: OpenAiChatReasoningMode::Standard,
            min_effort: ReasoningEffort::Low,
            max_effort: ReasoningEffort::High,
        }));
        assert_eq!(
            normalize_reasoning_for_model(&default_reasoning_for_model(&model), &model).unwrap(),
            ReasoningConfig::Budget(8192),
        );
    }

    #[test]
    fn clamps_effort_to_model_ceiling() {
        // A High-ceiling model clamps a Max request down to High.
        let high = effort_model(ReasoningEffort::High);
        assert_eq!(
            thinking_to_reasoning(ThinkingLevel::Max, &high).unwrap(),
            ReasoningConfig::Effort(ReasoningEffort::High)
        );

        // A Max-ceiling model passes Max and Xhigh through unchanged.
        let max = effort_model(ReasoningEffort::Max);
        assert_eq!(
            thinking_to_reasoning(ThinkingLevel::Max, &max).unwrap(),
            ReasoningConfig::Effort(ReasoningEffort::Max)
        );
        assert_eq!(
            thinking_to_reasoning(ThinkingLevel::Xhigh, &max).unwrap(),
            ReasoningConfig::Effort(ReasoningEffort::Xhigh)
        );
    }

    #[test]
    fn supported_levels_gate_on_ceiling() {
        let high = effort_model(ReasoningEffort::High);
        assert!(!supported_levels_with_subagents(&high, false).contains(&ThinkingLevel::Xhigh));
        assert!(!supported_levels_with_subagents(&high, false).contains(&ThinkingLevel::Max));

        let xhigh = effort_model(ReasoningEffort::Xhigh);
        assert!(supported_levels_with_subagents(&xhigh, false).contains(&ThinkingLevel::Xhigh));
        assert!(!supported_levels_with_subagents(&xhigh, false).contains(&ThinkingLevel::Max));

        let max = effort_model(ReasoningEffort::Max);
        assert!(supported_levels_with_subagents(&max, false).contains(&ThinkingLevel::Xhigh));
        assert!(supported_levels_with_subagents(&max, false).contains(&ThinkingLevel::Max));
    }

    #[test]
    fn supported_levels_respect_the_model_floor() {
        let mut model = effort_model(ReasoningEffort::Max);
        let mut spec = (*model.spec).clone();
        spec.capabilities.reasoning.as_mut().unwrap().min_effort = ReasoningEffort::Medium;
        model.spec = Arc::new(spec);

        assert_eq!(
            supported_levels_with_subagents(&model, false),
            vec![
                ThinkingLevel::Off,
                ThinkingLevel::Medium,
                ThinkingLevel::High,
                ThinkingLevel::Xhigh,
                ThinkingLevel::Max,
            ]
        );
    }

    #[test]
    fn token_budget_maps_xhigh_and_max() {
        let budget = model_with(Some(ReasoningCapability {
            options: None,
            control: ReasoningControl::TokenBudget,
            exposes_text: true,
            preserves_state: false,
            effort_budgets: Some(ReasoningEffortBudgets {
                minimal: 1024,
                low: 2048,
                medium: 4096,
                high: 8192,
                xhigh: 16384,
                max: 32768,
            }),
            openai_chat_mode: octet_ai::OpenAiChatReasoningMode::Standard,
            min_effort: ReasoningEffort::Minimal,
            max_effort: ReasoningEffort::Max,
        }));
        assert_eq!(
            thinking_to_reasoning(ThinkingLevel::Xhigh, &budget).unwrap(),
            ReasoningConfig::Budget(16384)
        );
        assert_eq!(
            thinking_to_reasoning(ThinkingLevel::Max, &budget).unwrap(),
            ReasoningConfig::Budget(32768)
        );
    }

    #[test]
    fn provider_reported_toggle_and_effort_values_are_exact() {
        let toggle = model_with(Some(ReasoningCapability {
            options: None,
            control: ReasoningControl::Toggle,
            exposes_text: true,
            preserves_state: false,
            effort_budgets: None,
            openai_chat_mode: OpenAiChatReasoningMode::ProviderValues {
                values: vec!["none".into(), "default".into()],
                default: Some("default".into()),
                system_message: true,
            },
            min_effort: ReasoningEffort::Minimal,
            max_effort: ReasoningEffort::High,
        }));
        assert_eq!(
            supported_levels_with_subagents(&toggle, false),
            vec![ThinkingLevel::Off, ThinkingLevel::On]
        );
        assert_eq!(
            thinking_to_reasoning(ThinkingLevel::On, &toggle).unwrap(),
            ReasoningConfig::On
        );
        assert_eq!(
            normalize_reasoning_for_model(&ReasoningConfig::Effort(ReasoningEffort::High), &toggle)
                .unwrap(),
            ReasoningConfig::On
        );

        let levels = model_with(Some(ReasoningCapability {
            options: None,
            control: ReasoningControl::Effort,
            exposes_text: true,
            preserves_state: false,
            effort_budgets: None,
            openai_chat_mode: OpenAiChatReasoningMode::ProviderValues {
                values: vec!["none".into(), "high".into(), "low".into()],
                default: Some("low".into()),
                system_message: true,
            },
            min_effort: ReasoningEffort::Low,
            max_effort: ReasoningEffort::High,
        }));
        assert_eq!(
            supported_levels_with_subagents(&levels, false),
            vec![ThinkingLevel::Off, ThinkingLevel::Low, ThinkingLevel::High]
        );
        assert_eq!(
            thinking_to_reasoning(ThinkingLevel::Medium, &levels).unwrap(),
            ReasoningConfig::Effort(ReasoningEffort::Low)
        );
    }

    #[test]
    fn always_on_reasoning_exposes_only_on_and_normalizes_stale_off() {
        let model = model_with(Some(ReasoningCapability {
            options: None,
            control: ReasoningControl::AlwaysOn,
            exposes_text: true,
            preserves_state: false,
            effort_budgets: None,
            openai_chat_mode: OpenAiChatReasoningMode::SystemMessage,
            min_effort: ReasoningEffort::Minimal,
            max_effort: ReasoningEffort::High,
        }));
        assert_eq!(
            supported_levels_with_subagents(&model, false),
            vec![ThinkingLevel::On]
        );
        assert_eq!(
            thinking_to_reasoning(ThinkingLevel::Off, &model).unwrap(),
            ReasoningConfig::On
        );
        assert_eq!(
            thinking_to_reasoning(ThinkingLevel::High, &model).unwrap(),
            ReasoningConfig::On
        );
        assert_eq!(
            normalize_reasoning_for_model(&ReasoningConfig::Off, &model).unwrap(),
            ReasoningConfig::On
        );
        assert_eq!(
            level_from_reasoning(&ReasoningConfig::Off, &model).unwrap(),
            ThinkingLevel::On
        );
    }

    #[test]
    fn unsupported_model_allows_only_off() {
        let model = model_with(None);
        assert_eq!(
            thinking_to_reasoning(ThinkingLevel::Off, &model).unwrap(),
            ReasoningConfig::Off
        );
        // When a model lacks thinking support, all levels silently fall back
        // to Off rather than crashing, so a stale persisted thinking config
        // doesn't lock the user out after switching models.
        assert_eq!(
            thinking_to_reasoning(ThinkingLevel::High, &model).unwrap(),
            ReasoningConfig::Off
        );
        assert_eq!(
            supported_levels_with_subagents(&model, false),
            vec![ThinkingLevel::Off]
        );
    }
}
