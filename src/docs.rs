//! Dynamic documentation index
//!
//! Generates doc index by reading the docs/ directory at spawn time.
//! No manual INDEX.md maintenance - new docs are automatically discovered.
//!
//! This is "exhaustive pattern matching" for documentation:
//! - Add a doc to docs/ → agents see it
//! - Delete a doc → agents don't see it
//! - No stale references, no missed docs

use std::path::Path;
use tokio::fs;
use tracing::{info, warn};

/// A discovered documentation file
#[derive(Debug, Clone)]
pub struct DocEntry {
    /// Filename (e.g., "RUST_CODING_STANDARDS.md")
    pub filename: String,
    /// Title extracted from first # heading
    pub title: String,
    /// First paragraph (brief description)
    pub description: Option<String>,
}

/// Documentation index generated from directory scan
#[derive(Debug, Default)]
pub struct DocIndex {
    pub entries: Vec<DocEntry>,
    pub scan_path: String,
}

impl DocIndex {
    /// Render as markdown for prompt injection
    pub fn to_markdown(&self) -> String {
        if self.entries.is_empty() {
            return String::from("## Available Documentation\n\n*No documentation files found.*\n\n");
        }

        let mut md = String::new();
        md.push_str("## Available Documentation\n\n");
        md.push_str("Read docs only when relevant to your task. Use `cat docs/<filename>` to read.\n\n");
        md.push_str(&format!("*Auto-generated from `{}`*\n\n", self.scan_path));

        // Group by category based on filename prefix
        let mut categorized: std::collections::HashMap<&str, Vec<&DocEntry>> = std::collections::HashMap::new();

        for entry in &self.entries {
            let category = categorize_doc(&entry.filename);
            categorized.entry(category).or_default().push(entry);
        }

        // Sort categories
        let mut categories: Vec<_> = categorized.keys().collect();
        categories.sort();

        for category in categories {
            let entries = &categorized[category];
            md.push_str(&format!("### {}\n\n", category));
            md.push_str("| File | Description |\n");
            md.push_str("|------|-------------|\n");

            for entry in entries {
                let desc = entry.description.as_deref().unwrap_or(&entry.title);
                // Truncate long descriptions
                let desc_short = if desc.len() > 60 {
                    let boundary = desc.char_indices()
                        .take_while(|(i, _)| *i < 57)
                        .last()
                        .map(|(i, c)| i + c.len_utf8())
                        .unwrap_or(desc.len());
                    format!("{}...", &desc[..boundary])
                } else {
                    desc.to_string()
                };
                md.push_str(&format!("| `{}` | {} |\n", entry.filename, desc_short));
            }
            md.push_str("\n");
        }

        md
    }
}

/// Categorize a doc by its filename prefix
fn categorize_doc(filename: &str) -> &'static str {
    let lower = filename.to_lowercase();

    if lower.starts_with("rust_") || lower.starts_with("coding_") {
        "Coding Standards"
    } else if lower.starts_with("architecture") || lower.starts_with("library")
           || lower.starts_with("capability") || lower.starts_with("redundancy") {
        "Architecture"
    } else if lower.starts_with("trading") {
        "Trading"
    } else if lower.starts_with("philosophy") {
        "Philosophy"
    } else if lower.starts_with("security") || lower.starts_with("secrets") {
        "Security"
    } else if lower.starts_with("rogue") || lower.starts_with("token") {
        "Token Launch"
    } else if lower.starts_with("dev_plan") || lower.starts_with("consolidation") {
        "Project Status"
    } else if lower.starts_with("handoff") || lower.starts_with("ticket")
           || lower.starts_with("control") || lower.starts_with("cloudflare") {
        "Operations"
    } else {
        "Other"
    }
}

/// Scan a directory and build a documentation index
pub async fn scan_docs_directory(path: &str) -> DocIndex {
    let mut index = DocIndex {
        entries: Vec::new(),
        scan_path: path.to_string(),
    };

    let dir_path = Path::new(path);
    if !dir_path.exists() {
        warn!(path = path, "Docs directory does not exist");
        return index;
    }

    let mut entries = match fs::read_dir(dir_path).await {
        Ok(e) => e,
        Err(e) => {
            warn!(path = path, error = %e, "Failed to read docs directory");
            return index;
        }
    };

    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();

        // Only process .md files
        if path.extension().map(|e| e != "md").unwrap_or(true) {
            continue;
        }

        // Skip INDEX.md (we're replacing it)
        let filename = path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");

        if filename == "INDEX.md" {
            continue;
        }

        // Read file and extract metadata
        if let Ok(content) = fs::read_to_string(&path).await {
            let (title, description) = extract_doc_metadata(&content);

            index.entries.push(DocEntry {
                filename: filename.to_string(),
                title,
                description,
            });
        }
    }

    // Sort by filename for consistent ordering
    index.entries.sort_by(|a, b| a.filename.cmp(&b.filename));

    info!(
        path = path,
        count = index.entries.len(),
        "Scanned documentation directory"
    );

    index
}

/// Extract title and description from markdown content
fn extract_doc_metadata(content: &str) -> (String, Option<String>) {
    let mut title = String::new();
    let mut description = None;
    let mut in_title = false;
    let mut after_title = false;
    let mut desc_lines: Vec<&str> = Vec::new();

    for line in content.lines() {
        let trimmed = line.trim();

        // Look for first # heading as title
        if !in_title && trimmed.starts_with("# ") {
            title = trimmed.trim_start_matches('#').trim().to_string();
            in_title = true;
            after_title = true;
            continue;
        }

        // After title, collect first paragraph as description
        if after_title {
            if trimmed.is_empty() {
                if !desc_lines.is_empty() {
                    // End of first paragraph
                    break;
                }
                // Skip empty lines right after title
                continue;
            }

            // Skip markdown formatting, code blocks, etc.
            if trimmed.starts_with('#') || trimmed.starts_with("```")
               || trimmed.starts_with('|') || trimmed.starts_with('-') {
                if !desc_lines.is_empty() {
                    break;
                }
                continue;
            }

            desc_lines.push(trimmed);

            // Limit description length
            if desc_lines.join(" ").len() > 150 {
                break;
            }
        }
    }

    if !desc_lines.is_empty() {
        description = Some(desc_lines.join(" "));
    }

    // Fallback title if none found
    if title.is_empty() {
        title = "Untitled".to_string();
    }

    (title, description)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_categorize_doc() {
        assert_eq!(categorize_doc("RUST_CODING_STANDARDS.md"), "Coding Standards");
        assert_eq!(categorize_doc("TRADING_PIPELINE.md"), "Trading");
        assert_eq!(categorize_doc("SECURITY_AUDIT.md"), "Security");
        assert_eq!(categorize_doc("RANDOM_DOC.md"), "Other");
    }

    #[test]
    fn test_extract_metadata() {
        let content = "# My Title\n\nThis is the first paragraph.\nIt continues here.\n\n## Section";
        let (title, desc) = extract_doc_metadata(content);
        assert_eq!(title, "My Title");
        assert_eq!(desc, Some("This is the first paragraph. It continues here.".to_string()));
    }

    #[test]
    fn test_extract_metadata_no_desc() {
        let content = "# Just a Title\n\n## Next Section";
        let (title, desc) = extract_doc_metadata(content);
        assert_eq!(title, "Just a Title");
        assert_eq!(desc, None);
    }
}
