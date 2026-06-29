//! Prompt template management with variable injection

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tokio::fs;
use tokio::sync::RwLock;
use tracing::{info, warn};

/// A prompt template loaded from disk
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PromptTemplate {
    /// Name of the prompt (derived from filename)
    pub name: String,

    /// Raw template content
    pub content: String,

    /// Path to the source file
    pub source_path: PathBuf,

    /// Variables found in the template ({{var}} syntax)
    pub variables: Vec<String>,

    /// Last modified time
    pub modified_at: chrono::DateTime<chrono::Utc>,
}

impl PromptTemplate {
    /// Render the template with the given variables
    pub fn render(&self, variables: &HashMap<String, String>) -> String {
        let mut result = self.content.clone();

        for (key, value) in variables {
            let pattern = format!("{{{{{}}}}}", key);
            result = result.replace(&pattern, value);
        }

        // Also handle some built-in variables
        let now = chrono::Utc::now();
        result = result.replace("{{date}}", &now.format("%Y-%m-%d").to_string());
        result = result.replace("{{datetime}}", &now.format("%Y-%m-%d %H:%M:%S UTC").to_string());
        result = result.replace("{{timestamp}}", &now.timestamp().to_string());

        result
    }

    /// Extract variable names from the template
    fn extract_variables(content: &str) -> Vec<String> {
        let mut variables = Vec::new();
        let mut chars = content.chars().peekable();

        while let Some(c) = chars.next() {
            if c == '{' && chars.peek() == Some(&'{') {
                chars.next(); // consume second {
                let mut var_name = String::new();

                while let Some(&c) = chars.peek() {
                    if c == '}' {
                        chars.next();
                        if chars.peek() == Some(&'}') {
                            chars.next();
                            if !var_name.is_empty()
                                && !variables.contains(&var_name)
                                && !["date", "datetime", "timestamp"].contains(&var_name.as_str())
                            {
                                variables.push(var_name);
                            }
                            break;
                        }
                    } else {
                        var_name.push(c);
                        chars.next();
                    }
                }
            }
        }

        variables
    }
}

/// Registry of all available prompt templates
pub struct PromptRegistry {
    /// Directory containing prompt files
    prompts_dir: PathBuf,

    /// Loaded templates (name -> template)
    templates: RwLock<HashMap<String, PromptTemplate>>,
}

impl PromptRegistry {
    /// Create a new registry and load prompts from the directory
    pub async fn new(prompts_dir: impl AsRef<Path>) -> Result<Self> {
        let prompts_dir = prompts_dir.as_ref().to_path_buf();

        let registry = Self {
            prompts_dir,
            templates: RwLock::new(HashMap::new()),
        };

        registry.reload().await?;

        Ok(registry)
    }

    /// Reload all prompts from disk
    pub async fn reload(&self) -> Result<()> {
        let mut templates = HashMap::new();

        if !self.prompts_dir.exists() {
            warn!(path = %self.prompts_dir.display(), "Prompts directory does not exist");
            return Ok(());
        }

        let mut entries = fs::read_dir(&self.prompts_dir)
            .await
            .with_context(|| format!("Failed to read prompts directory: {}", self.prompts_dir.display()))?;

        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();

            if path.extension().map_or(false, |ext| ext == "md") {
                match self.load_template(&path).await {
                    Ok(template) => {
                        info!(
                            name = %template.name,
                            variables = ?template.variables,
                            "Loaded prompt template"
                        );
                        templates.insert(template.name.clone(), template);
                    }
                    Err(e) => {
                        warn!(path = %path.display(), error = %e, "Failed to load prompt template");
                    }
                }
            }
        }

        info!(count = templates.len(), "Loaded prompt templates");

        let mut guard = self.templates.write().await;
        *guard = templates;

        Ok(())
    }

    /// Load a single template from a file
    async fn load_template(&self, path: &Path) -> Result<PromptTemplate> {
        let content = fs::read_to_string(path)
            .await
            .with_context(|| format!("Failed to read prompt file: {}", path.display()))?;

        let name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or_else(|| anyhow::anyhow!("Invalid prompt filename"))?
            .to_string();

        let metadata = fs::metadata(path).await?;
        let modified_at = metadata
            .modified()
            .map(|t| chrono::DateTime::<chrono::Utc>::from(t))
            .unwrap_or_else(|_| chrono::Utc::now());

        let variables = PromptTemplate::extract_variables(&content);

        Ok(PromptTemplate {
            name,
            content,
            source_path: path.to_path_buf(),
            variables,
            modified_at,
        })
    }

    /// Get a prompt template by name
    pub async fn get(&self, name: &str) -> Option<PromptTemplate> {
        let guard = self.templates.read().await;
        guard.get(name).cloned()
    }

    /// List all available prompt names
    pub async fn list(&self) -> Vec<PromptSummary> {
        let guard = self.templates.read().await;
        guard
            .values()
            .map(|t| PromptSummary {
                name: t.name.clone(),
                variables: t.variables.clone(),
                modified_at: t.modified_at,
            })
            .collect()
    }

    /// Render a prompt by name with variables
    pub async fn render(
        &self,
        name: &str,
        variables: &HashMap<String, String>,
    ) -> Option<String> {
        self.get(name).await.map(|t| t.render(variables))
    }

    /// Get the prompts directory path
    pub fn prompts_dir(&self) -> &Path {
        &self.prompts_dir
    }

    /// Get count of loaded prompts
    pub async fn count(&self) -> usize {
        self.templates.read().await.len()
    }
}

/// Summary of a prompt template (for listing)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PromptSummary {
    pub name: String,
    pub variables: Vec<String>,
    pub modified_at: chrono::DateTime<chrono::Utc>,
}

/// Request to render a prompt
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenderRequest {
    /// Name of the prompt template
    pub prompt_name: String,

    /// Variables to inject
    #[serde(default)]
    pub variables: HashMap<String, String>,

    /// Additional content to append to the prompt
    pub append: Option<String>,

    /// Additional content to prepend to the prompt
    pub prepend: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_variables() {
        let content = "Hello {{name}}, your balance is {{balance}}. Date: {{date}}";
        let vars = PromptTemplate::extract_variables(content);
        assert_eq!(vars, vec!["name", "balance"]); // date is built-in
    }

    #[test]
    fn test_render() {
        let template = PromptTemplate {
            name: "test".into(),
            content: "Hello {{name}}, you have ${{amount}}".into(),
            source_path: PathBuf::new(),
            variables: vec!["name".into(), "amount".into()],
            modified_at: chrono::Utc::now(),
        };

        let mut vars = HashMap::new();
        vars.insert("name".into(), "Alice".into());
        vars.insert("amount".into(), "100".into());

        let result = template.render(&vars);
        assert_eq!(result, "Hello Alice, you have $100");
    }
}
