//! Advisor settings and the reviewer-only `ADVISOR.md` priorities.
//!
//! `ADVISOR.md` is read by the advisor only and never reaches the primary
//! agent's context. Multiple files add up: the user-level file first, then
//! project files from the farthest ancestor down to the workspace, so narrower
//! guidance sits closer to the end of the reviewer prompt.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// How loud one advisory note is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Nit,
    Concern,
    Blocker,
}

impl Severity {
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "nit" | "note" => Some(Self::Nit),
            "concern" | "warning" => Some(Self::Concern),
            "blocker" | "block" | "critical" => Some(Self::Blocker),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nit => "nit",
            Self::Concern => "concern",
            Self::Blocker => "blocker",
        }
    }
}

/// When the reviewer looks at the primary session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReviewMode {
    /// Review every eligible model turn.
    Turn,
    /// Review once, when the run yields its final answer.
    AgentEnd,
}

impl ReviewMode {
    fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "turn" | "step" => Some(Self::Turn),
            "agent-end" | "agent_end" | "end" => Some(Self::AgentEnd),
            _ => None,
        }
    }
}

/// One reviewer model selection; every member defaults to `inherit`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelChoice {
    pub provider: String,
    pub model: String,
    pub reasoning: String,
}

impl Default for ModelChoice {
    fn default() -> Self {
        Self {
            provider: "inherit".into(),
            model: "inherit".into(),
            reasoning: "inherit".into(),
        }
    }
}

impl ModelChoice {
    /// The host's `policy.model_selection` wire object.
    pub fn wire(&self) -> Value {
        json!({
            "provider": self.provider,
            "model": self.model,
            "reasoning": self.reasoning,
        })
    }

    pub fn describe(&self) -> String {
        if self.model == "inherit" || self.model.is_empty() {
            "inherited model".into()
        } else if self.provider == "inherit" || self.provider.is_empty() {
            format!("{} ({})", self.model, self.reasoning)
        } else {
            format!("{}/{} ({})", self.provider, self.model, self.reasoning)
        }
    }
}

/// Effective advisor settings for this session.
#[derive(Clone, Debug)]
pub struct Settings {
    pub enabled: bool,
    pub review_mode: ReviewMode,
    pub review_interval: u64,
    pub continue_severity: Severity,
    pub immune_turns: u32,
    pub max_notes_per_update: usize,
    pub tools: Vec<String>,
    pub model: ModelChoice,
    pub max_turns: Option<u64>,
    pub review_timeout_secs: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            review_mode: ReviewMode::Turn,
            review_interval: 1,
            continue_severity: Severity::Concern,
            immune_turns: 3,
            max_notes_per_update: 4,
            tools: vec!["read".into()],
            model: ModelChoice::default(),
            max_turns: Some(12),
            review_timeout_secs: 180,
        }
    }
}

/// One discovered `ADVISOR.md` with where it came from.
#[derive(Clone, Debug)]
pub struct Priorities {
    pub path: PathBuf,
    pub text: String,
}

/// Everything the advisor loads from disk for one workspace.
#[derive(Clone, Debug)]
pub struct AdvisorFiles {
    pub settings: Settings,
    pub priorities: Vec<Priorities>,
    pub warnings: Vec<String>,
}

/// Directories from the workspace up to the git root (or home), farthest first.
fn ancestors(workspace: &Path, home: Option<&Path>) -> Vec<PathBuf> {
    let mut chain = Vec::new();
    let mut current = Some(workspace.to_path_buf());
    while let Some(directory) = current {
        chain.push(directory.clone());
        if directory.join(".git").exists() {
            break;
        }
        if home.is_some_and(|home| home == directory) {
            break;
        }
        current = directory.parent().map(Path::to_path_buf);
    }
    chain.reverse();
    chain
}

fn read_bounded(path: &Path, limit: usize) -> Option<String> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > limit as u64 {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

/// Read every `ADVISOR.md`: user-level, then project files far to near.
pub fn discover_priorities(workspace: &Path, home: Option<&Path>) -> Vec<Priorities> {
    const MAX_FILE: usize = 128 * 1024;
    const MAX_TOTAL: usize = 256 * 1024;
    let mut found = Vec::new();
    if let Some(home) = home {
        let user = home.join(".octet").join("ADVISOR.md");
        if let Some(text) = read_bounded(&user, MAX_FILE) {
            found.push(Priorities { path: user, text });
        }
    }
    for directory in ancestors(workspace, home) {
        for candidate in [
            directory.join(".octet").join("ADVISOR.md"),
            directory.join("ADVISOR.md"),
        ] {
            if found.iter().any(|priorities| priorities.path == candidate) {
                continue;
            }
            if let Some(text) = read_bounded(&candidate, MAX_FILE) {
                found.push(Priorities {
                    path: candidate,
                    text,
                });
            }
        }
    }
    // Keep the narrowest files when the total is capped: drop from the front.
    let mut total = 0usize;
    let mut keep_from = found.len();
    for (index, priorities) in found.iter().enumerate().rev() {
        total = total.saturating_add(priorities.text.len());
        if total > MAX_TOTAL {
            break;
        }
        keep_from = index;
    }
    found.drain(..keep_from);
    found
}

/// Apply one `advisor.toml` table over `settings`, warning on bad values.
fn apply_table(
    settings: &mut Settings,
    path: &Path,
    warnings: &mut Vec<String>,
    value: toml::Value,
) {
    let Some(table) = value.as_table() else {
        warnings.push(format!("{}: not a TOML table; ignored", path.display()));
        return;
    };
    let origin = path.display();
    if let Some(raw) = table.get("enabled") {
        match raw.as_bool() {
            Some(enabled) => settings.enabled = enabled,
            None => warnings.push(format!("{origin}: enabled must be a boolean")),
        }
    }
    if let Some(raw) = table.get("review_mode") {
        match raw.as_str().and_then(ReviewMode::parse) {
            Some(mode) => settings.review_mode = mode,
            None => warnings.push(format!("{origin}: review_mode must be turn or agent-end")),
        }
    }
    if let Some(raw) = table.get("review_interval") {
        match raw.as_integer() {
            Some(interval) if interval >= 1 => settings.review_interval = interval as u64,
            _ => warnings.push(format!(
                "{origin}: review_interval must be a positive integer"
            )),
        }
    }
    if let Some(raw) = table.get("continue_severity") {
        match raw.as_str().and_then(Severity::parse) {
            Some(severity) => settings.continue_severity = severity,
            None => warnings.push(format!(
                "{origin}: continue_severity must be nit, concern or blocker"
            )),
        }
    }
    if let Some(raw) = table.get("immune_turns") {
        match raw.as_integer() {
            Some(turns) if (0..=64).contains(&turns) => settings.immune_turns = turns as u32,
            _ => warnings.push(format!("{origin}: immune_turns must be 0..64")),
        }
    }
    if let Some(raw) = table.get("max_notes_per_update") {
        match raw.as_integer() {
            Some(notes) if (1..=32).contains(&notes) => {
                settings.max_notes_per_update = notes as usize
            }
            _ => warnings.push(format!("{origin}: max_notes_per_update must be 1..32")),
        }
    }
    if let Some(raw) = table.get("review_timeout_secs") {
        match raw.as_integer() {
            Some(seconds) if (10..=1800).contains(&seconds) => {
                settings.review_timeout_secs = seconds as u64
            }
            _ => warnings.push(format!("{origin}: review_timeout_secs must be 10..1800")),
        }
    }
    if let Some(raw) = table.get("max_turns") {
        match raw.as_integer() {
            Some(turns) if (1..=256).contains(&turns) => settings.max_turns = Some(turns as u64),
            _ => warnings.push(format!("{origin}: max_turns must be 1..256")),
        }
    }
    if let Some(raw) = table.get("tools") {
        match raw.as_array() {
            Some(items) => {
                let mut tools = Vec::new();
                for item in items {
                    match item.as_str() {
                        Some("read" | "bash" | "edit" | "write") => {
                            let name = item.as_str().unwrap_or_default().to_owned();
                            if !tools.contains(&name) {
                                tools.push(name);
                            }
                        }
                        _ => warnings.push(format!(
                            "{origin}: tools entries must be read, bash, edit or write"
                        )),
                    }
                }
                if !tools.is_empty() {
                    settings.tools = tools;
                }
            }
            None => warnings.push(format!("{origin}: tools must be an array of tool names")),
        }
    }
    if let Some(raw) = table.get("model") {
        if let Some(model) = raw.as_table() {
            for (key, slot) in [
                ("provider", 0usize),
                ("model", 1usize),
                ("reasoning", 2usize),
            ] {
                if let Some(value) = model.get(key).and_then(toml::Value::as_str) {
                    let text = value.trim().to_owned();
                    if text.is_empty() {
                        continue;
                    }
                    match slot {
                        0 => settings.model.provider = text,
                        1 => settings.model.model = text,
                        _ => settings.model.reasoning = text,
                    }
                }
            }
        } else {
            warnings.push(format!("{origin}: model must be a [model] table"));
        }
    }
}

/// Load settings and priorities for `workspace`.
pub fn load(workspace: &Path, home: Option<&Path>) -> AdvisorFiles {
    let mut settings = Settings::default();
    let mut warnings = Vec::new();
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(home) = home {
        candidates.push(home.join(".octet").join("advisor.toml"));
    }
    for directory in ancestors(workspace, home) {
        let candidate = directory.join(".octet").join("advisor.toml");
        if !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    }
    for path in candidates {
        let Some(text) = read_bounded(&path, 64 * 1024) else {
            continue;
        };
        match text.parse::<toml::Value>() {
            Ok(value) => apply_table(&mut settings, &path, &mut warnings, value),
            Err(error) => warnings.push(format!("{}: invalid TOML: {error}", path.display())),
        }
    }
    let priorities = discover_priorities(workspace, home);
    AdvisorFiles {
        settings,
        priorities,
        warnings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn severity_ranks_are_ordered() {
        assert!(Severity::Blocker > Severity::Concern);
        assert!(Severity::Concern > Severity::Nit);
        assert_eq!(Severity::parse("BLOCKER"), Some(Severity::Blocker));
        assert_eq!(Severity::parse("nothing"), None);
    }

    #[test]
    fn unknown_review_mode_is_a_warning_not_a_panic() {
        let mut settings = Settings::default();
        let mut warnings = Vec::new();
        let value: toml::Value = "review_mode = \"sometimes\"\nreview_interval = 0\n"
            .parse()
            .expect("valid toml");
        apply_table(
            &mut settings,
            Path::new("/tmp/advisor.toml"),
            &mut warnings,
            value,
        );
        assert_eq!(settings.review_mode, ReviewMode::Turn);
        assert_eq!(settings.review_interval, 1);
        assert_eq!(warnings.len(), 2);
    }

    #[test]
    fn tools_and_model_are_read_from_the_table() {
        let mut settings = Settings::default();
        let mut warnings = Vec::new();
        let value: toml::Value = "tools = [\"read\", \"bash\"]\n[model]\nmodel = \"m\"\nprovider = \"p\"\nreasoning = \"high\"\n"
            .parse()
            .expect("valid toml");
        apply_table(
            &mut settings,
            Path::new("/tmp/advisor.toml"),
            &mut warnings,
            value,
        );
        assert_eq!(settings.tools, vec!["read".to_owned(), "bash".to_owned()]);
        assert_eq!(settings.model.provider, "p");
        assert_eq!(settings.model.reasoning, "high");
        assert!(warnings.is_empty());
    }

    /// A scratch directory removed by [`scratch`]'s `Drop`.
    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn scratch(name: &str) -> Scratch {
        let root = std::env::temp_dir().join(format!(
            "octet-advisor-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("scratch dir");
        Scratch(root)
    }

    #[test]
    fn user_config_is_warned_about_once_when_workspace_is_home() {
        let scratch = scratch("dedup-config");
        let home = &scratch.0;
        std::fs::write(home.join("ADVISOR.md"), "# not toml").ok();
        std::fs::create_dir_all(home.join(".octet")).expect("dot octet");
        std::fs::write(home.join(".octet").join("advisor.toml"), "not = [toml").expect("bad toml");
        let files = load(home, Some(home));
        assert_eq!(files.warnings.len(), 1, "{:?}", files.warnings);
        assert!(files.warnings[0].contains("advisor.toml"));
    }

    #[test]
    fn the_narrowest_priorities_survive_the_total_cap() {
        const MAX_FILE: usize = 128 * 1024;
        let scratch = scratch("priorities-cap");
        let root = &scratch.0;
        let home = root.join("home");
        let project = root.join("project");
        let workspace = project.join("a").join("b");
        std::fs::create_dir_all(home.join(".octet")).expect("user dir");
        std::fs::create_dir_all(&workspace).expect("workspace dir");
        std::fs::create_dir_all(project.join(".git")).expect("project git");
        let user = home.join(".octet").join("ADVISOR.md");
        let wide = project.join("ADVISOR.md");
        let narrow = workspace.join("ADVISOR.md");
        for (path, byte) in [(&user, b'u'), (&wide, b'w'), (&narrow, b'n')] {
            std::fs::write(path, vec![byte; MAX_FILE]).expect("priorities file");
        }
        let found = discover_priorities(&workspace, Some(&home));
        let paths: Vec<&Path> = found
            .iter()
            .map(|priorities| priorities.path.as_path())
            .collect();
        assert_eq!(paths, vec![wide.as_path(), narrow.as_path()]);
        let total: usize = found.iter().map(|priorities| priorities.text.len()).sum();
        assert!(total <= 2 * MAX_FILE, "{total}");
    }
}
