//! Agent configuration loaded from config/agents.toml
//!
//! The TOML file is the SINGLE SOURCE OF TRUTH for all agent definitions.
//! No agents can be defined anywhere else.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use tracing::info;

/// Agent class determines the hierarchy level
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentClass {
    /// Simple sub-agent for specific tasks
    Agent,
    /// Project manager with a domain
    Capo,
    /// Worker assigned to a capo
    Soldier,
}

impl AgentClass {
    pub fn as_str(&self) -> &'static str {
        match self {
            AgentClass::Agent => "agent",
            AgentClass::Capo => "capo",
            AgentClass::Soldier => "soldier",
        }
    }
}

/// Global settings applied to all agents
#[derive(Debug, Clone, Default, Deserialize)]
pub struct GlobalConfig {
    /// Prompt file prepended to ALL agents
    #[serde(default)]
    pub prepend: String,

    /// Prompt file appended to ALL agents
    #[serde(default)]
    pub append: String,

    /// Text suffix appended to every prompt
    #[serde(default)]
    pub suffix: String,
}

/// Base prompt configuration by hierarchy type
#[derive(Debug, Clone, Default, Deserialize)]
pub struct BasePrompts {
    /// Base prompt for agents (empty = none)
    #[serde(default)]
    pub agent: String,

    /// Base prompt for capos (e.g., "capo-base")
    #[serde(default)]
    pub capo: String,

    /// Base prompt for soldiers (e.g., "soldier")
    #[serde(default)]
    pub soldier: String,
}

impl BasePrompts {
    /// Get the base prompt for a given class
    pub fn get(&self, class: AgentClass) -> Option<&str> {
        let base = match class {
            AgentClass::Agent => &self.agent,
            AgentClass::Capo => &self.capo,
            AgentClass::Soldier => &self.soldier,
        };

        if base.is_empty() {
            None
        } else {
            Some(base)
        }
    }
}

/// Configuration for a specific agent type (from TOML)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentConfig {
    /// Description of this agent type
    pub description: String,

    /// Maximum turns for this agent type
    pub max_turns: u32,

    /// Timeout in seconds
    pub timeout_secs: u64,

    /// Allowed tools
    pub tools: Vec<String>,

    /// Prompt template name (optional - soldiers use base only)
    #[serde(default)]
    pub prompt: Option<String>,
}

/// Context files configuration for a single agent class
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ClassContextConfig {
    #[serde(default)]
    pub files: Vec<String>,
}

/// Context injection configuration - auto-injects file contents into agent prompts
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ContextInjectionConfig {
    /// Files injected for ALL agents regardless of class
    #[serde(default)]
    pub always: Vec<String>,

    /// Files injected for capo-class agents
    #[serde(default)]
    pub capo: Option<ClassContextConfig>,

    /// Files injected for soldier-class agents
    #[serde(default)]
    pub soldier: Option<ClassContextConfig>,

    /// Files injected for agent-class agents
    #[serde(default)]
    pub agent: Option<ClassContextConfig>,

    /// Per-type overrides (merged with class-level, not replacing)
    #[serde(default)]
    pub types: HashMap<String, Vec<String>>,
}

impl ContextInjectionConfig {
    /// Get the list of context files for a given class and agent type.
    /// Merges: always + class-level + type-level, deduplicated.
    pub fn get_context_files(&self, class: AgentClass, agent_type: &str) -> Vec<String> {
        let mut files: Vec<String> = self.always.clone();

        // Add class-level files
        let class_files = match class {
            AgentClass::Agent => self.agent.as_ref(),
            AgentClass::Capo => self.capo.as_ref(),
            AgentClass::Soldier => self.soldier.as_ref(),
        };
        if let Some(class_config) = class_files {
            for f in &class_config.files {
                if !files.contains(f) {
                    files.push(f.clone());
                }
            }
        }

        // Add type-level files (merged, not replacing)
        if let Some(type_files) = self.types.get(agent_type) {
            for f in type_files {
                if !files.contains(f) {
                    files.push(f.clone());
                }
            }
        }

        files
    }
}

/// Complexity-based max_turns scaling for soldiers
///
/// When a task has a `complexity` field, the soldier's max_turns is overridden
/// based on the complexity tier. If a task has no complexity (None), the default
/// tier is used.
#[derive(Debug, Clone, Deserialize)]
pub struct ComplexityScaling {
    /// Max turns for small/simple tasks
    pub small: u32,
    /// Max turns for medium tasks (also the default when complexity is null)
    pub medium: u32,
    /// Max turns for large/complex tasks
    pub large: u32,
}

impl Default for ComplexityScaling {
    fn default() -> Self {
        Self {
            small: 25,
            medium: 35,
            large: 45,
        }
    }
}

/// The full configuration file structure
#[derive(Debug, Clone, Deserialize)]
struct ConfigFile {
    #[serde(default)]
    global: GlobalConfig,

    #[serde(default)]
    base_prompts: BasePrompts,

    #[serde(default)]
    context_injection: ContextInjectionConfig,

    #[serde(default)]
    complexity_scaling: ComplexityScaling,

    #[serde(default)]
    agents: HashMap<String, AgentConfig>,

    #[serde(default)]
    capos: HashMap<String, AgentConfig>,

    #[serde(default)]
    soldiers: HashMap<String, AgentConfig>,
}

/// Registry of all agent configurations - loaded from TOML
pub struct AgentRegistry {
    /// Global settings
    pub global: GlobalConfig,

    /// Base prompts by hierarchy
    pub base_prompts: BasePrompts,

    /// Context injection configuration
    pub context_injection: ContextInjectionConfig,

    /// Complexity-based max_turns scaling for soldiers
    pub complexity_scaling: ComplexityScaling,

    /// Agent type configs (research, social, code, etc.)
    agents: HashMap<String, AgentConfig>,

    /// Capo domain configs (trading, development, etc.)
    capos: HashMap<String, AgentConfig>,

    /// Soldier type configs (coder, reviewer, etc.)
    soldiers: HashMap<String, AgentConfig>,

    /// Path to the config file (for reloading)
    config_path: std::path::PathBuf,
}

impl AgentRegistry {
    /// Load agent registry from a TOML config file
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read agent config: {}", path.display()))?;

        let config: ConfigFile = toml::from_str(&content)
            .with_context(|| format!("Failed to parse agent config: {}", path.display()))?;

        info!(
            agents = config.agents.len(),
            capos = config.capos.len(),
            soldiers = config.soldiers.len(),
            path = %path.display(),
            "Loaded agent configuration"
        );

        info!(
            small = config.complexity_scaling.small,
            medium = config.complexity_scaling.medium,
            large = config.complexity_scaling.large,
            "Complexity scaling loaded"
        );

        Ok(Self {
            global: config.global,
            base_prompts: config.base_prompts,
            context_injection: config.context_injection,
            complexity_scaling: config.complexity_scaling,
            agents: config.agents,
            capos: config.capos,
            soldiers: config.soldiers,
            config_path: path.to_path_buf(),
        })
    }

    /// Reload configuration from the file
    pub fn reload(&mut self) -> Result<()> {
        let content = std::fs::read_to_string(&self.config_path)
            .with_context(|| format!("Failed to read agent config: {}", self.config_path.display()))?;

        let config: ConfigFile = toml::from_str(&content)
            .with_context(|| format!("Failed to parse agent config: {}", self.config_path.display()))?;

        self.global = config.global;
        self.base_prompts = config.base_prompts;
        self.context_injection = config.context_injection;
        self.complexity_scaling = config.complexity_scaling;
        self.agents = config.agents;
        self.capos = config.capos;
        self.soldiers = config.soldiers;

        info!(
            agents = self.agents.len(),
            capos = self.capos.len(),
            soldiers = self.soldiers.len(),
            "Reloaded agent configuration"
        );

        Ok(())
    }

    /// Get the list of prompt templates to load for an agent (in order)
    /// Returns: (base_prompt, specific_prompt) - either can be None
    pub fn get_prompts(&self, class: AgentClass, agent_type: &str) -> (Option<&str>, Option<&str>) {
        let base = self.base_prompts.get(class);

        let specific = match class {
            AgentClass::Agent => self.agents.get(agent_type).and_then(|c| c.prompt.as_deref()),
            AgentClass::Capo => self.capos.get(agent_type).and_then(|c| c.prompt.as_deref()),
            AgentClass::Soldier => self.soldiers.get(agent_type).and_then(|c| c.prompt.as_deref()),
        };

        (base, specific)
    }

    /// Get config for an agent type
    pub fn get_agent(&self, agent_type: &str) -> Option<&AgentConfig> {
        self.agents.get(agent_type)
    }

    /// Get config for a capo domain
    pub fn get_capo(&self, domain: &str) -> Option<&AgentConfig> {
        self.capos.get(domain)
    }

    /// Get config for a soldier type
    pub fn get_soldier(&self, soldier_type: &str) -> Option<&AgentConfig> {
        self.soldiers.get(soldier_type)
    }

    /// Get config by class and type
    pub fn get(&self, class: AgentClass, agent_type: &str) -> Option<&AgentConfig> {
        match class {
            AgentClass::Agent => self.get_agent(agent_type),
            AgentClass::Capo => self.get_capo(agent_type),
            AgentClass::Soldier => self.get_soldier(agent_type),
        }
    }

    /// List all agent types
    pub fn list_agents(&self) -> Vec<&str> {
        self.agents.keys().map(|s| s.as_str()).collect()
    }

    /// List all capo domains
    pub fn list_capos(&self) -> Vec<&str> {
        self.capos.keys().map(|s| s.as_str()).collect()
    }

    /// List all soldier types
    pub fn list_soldiers(&self) -> Vec<&str> {
        self.soldiers.keys().map(|s| s.as_str()).collect()
    }

    /// Get the list of context files to inject for a given agent class and type
    pub fn get_context_files(&self, class: AgentClass, agent_type: &str) -> Vec<String> {
        self.context_injection.get_context_files(class, agent_type)
    }

    /// Resolve the effective max_turns for a soldier given task complexity.
    ///
    /// Uses complexity_scaling tiers when task has a complexity field.
    /// Falls back to the soldier's configured max_turns when complexity is
    /// not a recognized scaling tier (e.g., "epic" is handled elsewhere).
    pub fn resolve_soldier_max_turns(
        &self,
        soldier_config: &AgentConfig,
        complexity: Option<&str>,
    ) -> u32 {
        match complexity {
            Some("small") | Some("simple") => self.complexity_scaling.small,
            Some("medium") => self.complexity_scaling.medium,
            Some("large") | Some("complex") => self.complexity_scaling.large,
            // No complexity set — use medium as default
            None => self.complexity_scaling.medium,
            // Unrecognized complexity (e.g., "epic" is filtered before this) —
            // fall back to per-type config
            Some(other) => {
                tracing::debug!(
                    complexity = %other,
                    fallback_max_turns = soldier_config.max_turns,
                    "Unrecognized complexity tier, using soldier type default"
                );
                soldier_config.max_turns
            }
        }
    }

    /// Get the config file path
    pub fn config_path(&self) -> &Path {
        &self.config_path
    }
}

/// Summary of available agent types (for API response)
#[derive(Debug, Clone, Serialize)]
pub struct AgentTypeSummary {
    pub name: String,
    pub class: AgentClass,
    pub description: String,
    pub max_turns: u32,
    pub tools: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_scaling() -> ComplexityScaling {
        ComplexityScaling {
            small: 25,
            medium: 35,
            large: 45,
        }
    }

    fn test_soldier_config(max_turns: u32) -> AgentConfig {
        AgentConfig {
            description: "test".to_string(),
            max_turns,
            timeout_secs: 900,
            tools: vec![],
            prompt: None,
        }
    }

    fn test_registry(scaling: ComplexityScaling) -> AgentRegistry {
        AgentRegistry {
            global: GlobalConfig::default(),
            base_prompts: BasePrompts::default(),
            context_injection: ContextInjectionConfig::default(),
            complexity_scaling: scaling,
            agents: HashMap::new(),
            capos: HashMap::new(),
            soldiers: HashMap::new(),
            config_path: std::path::PathBuf::from("/dev/null"),
        }
    }

    #[test]
    fn complexity_small_returns_small_tier() {
        let reg = test_registry(test_scaling());
        let config = test_soldier_config(40);
        assert_eq!(reg.resolve_soldier_max_turns(&config, Some("small")), 25);
    }

    #[test]
    fn complexity_simple_returns_small_tier() {
        let reg = test_registry(test_scaling());
        let config = test_soldier_config(40);
        assert_eq!(reg.resolve_soldier_max_turns(&config, Some("simple")), 25);
    }

    #[test]
    fn complexity_medium_returns_medium_tier() {
        let reg = test_registry(test_scaling());
        let config = test_soldier_config(40);
        assert_eq!(reg.resolve_soldier_max_turns(&config, Some("medium")), 35);
    }

    #[test]
    fn complexity_large_returns_large_tier() {
        let reg = test_registry(test_scaling());
        let config = test_soldier_config(40);
        assert_eq!(reg.resolve_soldier_max_turns(&config, Some("large")), 45);
    }

    #[test]
    fn complexity_complex_returns_large_tier() {
        let reg = test_registry(test_scaling());
        let config = test_soldier_config(40);
        assert_eq!(reg.resolve_soldier_max_turns(&config, Some("complex")), 45);
    }

    #[test]
    fn complexity_none_defaults_to_medium() {
        let reg = test_registry(test_scaling());
        let config = test_soldier_config(40);
        assert_eq!(reg.resolve_soldier_max_turns(&config, None), 35);
    }

    #[test]
    fn complexity_unrecognized_falls_back_to_soldier_config() {
        let reg = test_registry(test_scaling());
        let config = test_soldier_config(40);
        // "epic" is filtered before this in the spawn loop, but test the fallback
        assert_eq!(reg.resolve_soldier_max_turns(&config, Some("epic")), 40);
        assert_eq!(reg.resolve_soldier_max_turns(&config, Some("unknown")), 40);
    }

    #[test]
    fn custom_scaling_values_applied() {
        let scaling = ComplexityScaling {
            small: 10,
            medium: 20,
            large: 30,
        };
        let reg = test_registry(scaling);
        let config = test_soldier_config(99);
        assert_eq!(reg.resolve_soldier_max_turns(&config, Some("small")), 10);
        assert_eq!(reg.resolve_soldier_max_turns(&config, Some("medium")), 20);
        assert_eq!(reg.resolve_soldier_max_turns(&config, Some("large")), 30);
        assert_eq!(reg.resolve_soldier_max_turns(&config, None), 20);
    }

    #[test]
    fn default_scaling_has_correct_values() {
        let scaling = ComplexityScaling::default();
        assert_eq!(scaling.small, 25);
        assert_eq!(scaling.medium, 35);
        assert_eq!(scaling.large, 45);
    }
}
