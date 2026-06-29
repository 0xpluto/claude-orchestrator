//! Hierarchical Objectives System
//!
//! Goals → Milestones → Sprints → Tasks
//!
//! This provides context that flows down to soldiers when they work on tasks.
//! Every task can be traced back to the ultimate goal it supports.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Objective level in the hierarchy
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ObjectiveLevel {
    /// Top-level long-term objective
    Goal,
    /// Concrete achievement that supports a goal
    Milestone,
    /// Time-boxed work period under a milestone
    Sprint,
}

impl ObjectiveLevel {
    pub fn as_str(&self) -> &'static str {
        match self {
            ObjectiveLevel::Goal => "goal",
            ObjectiveLevel::Milestone => "milestone",
            ObjectiveLevel::Sprint => "sprint",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "goal" => Some(ObjectiveLevel::Goal),
            "milestone" => Some(ObjectiveLevel::Milestone),
            "sprint" => Some(ObjectiveLevel::Sprint),
            _ => None,
        }
    }

    /// Get the expected parent level (None for goals which are top-level)
    pub fn parent_level(&self) -> Option<ObjectiveLevel> {
        match self {
            ObjectiveLevel::Goal => None,
            ObjectiveLevel::Milestone => Some(ObjectiveLevel::Goal),
            ObjectiveLevel::Sprint => Some(ObjectiveLevel::Milestone),
        }
    }

    /// Get the expected child level (None for sprints which have tasks directly)
    pub fn child_level(&self) -> Option<ObjectiveLevel> {
        match self {
            ObjectiveLevel::Goal => Some(ObjectiveLevel::Milestone),
            ObjectiveLevel::Milestone => Some(ObjectiveLevel::Sprint),
            ObjectiveLevel::Sprint => None, // Tasks are children of sprints
        }
    }
}

impl std::fmt::Display for ObjectiveLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// Status of an objective
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ObjectiveStatus {
    /// Not yet started
    #[default]
    Pending,
    /// Currently being worked on
    Active,
    /// Completed successfully
    Completed,
    /// Blocked by something
    Blocked,
    /// No longer relevant
    Deprecated,
}

impl ObjectiveStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            ObjectiveStatus::Pending => "pending",
            ObjectiveStatus::Active => "active",
            ObjectiveStatus::Completed => "completed",
            ObjectiveStatus::Blocked => "blocked",
            ObjectiveStatus::Deprecated => "deprecated",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "pending" => Some(ObjectiveStatus::Pending),
            "active" => Some(ObjectiveStatus::Active),
            "completed" => Some(ObjectiveStatus::Completed),
            "blocked" => Some(ObjectiveStatus::Blocked),
            "deprecated" => Some(ObjectiveStatus::Deprecated),
            _ => None,
        }
    }
}

impl std::fmt::Display for ObjectiveStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// An objective in the hierarchy (goal, milestone, or sprint)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Objective {
    /// Unique identifier (e.g., "goal-1", "m1", "sprint-2024-02")
    pub id: String,

    /// Parent objective ID (None for top-level goals)
    pub parent_id: Option<String>,

    /// Level in the hierarchy
    pub level: ObjectiveLevel,

    /// Short title
    pub title: String,

    /// Detailed description
    pub description: Option<String>,

    /// Current status
    pub status: ObjectiveStatus,

    /// What's blocking this (if status == Blocked)
    pub blocker: Option<String>,

    /// Priority (higher = more important)
    pub priority: i32,

    /// Associated capo domain (optional)
    pub domain: Option<String>,

    /// Extra metadata as JSON
    #[serde(default)]
    pub metadata: serde_json::Value,

    /// When this was created
    pub created_at: DateTime<Utc>,

    /// When this was last updated
    pub updated_at: DateTime<Utc>,
}

impl Objective {
    /// Create a new goal (top-level objective)
    pub fn new_goal(id: impl Into<String>, title: impl Into<String>) -> Self {
        let now = Utc::now();
        Self {
            id: id.into(),
            parent_id: None,
            level: ObjectiveLevel::Goal,
            title: title.into(),
            description: None,
            status: ObjectiveStatus::Active,
            blocker: None,
            priority: 0,
            domain: None,
            metadata: serde_json::Value::Null,
            created_at: now,
            updated_at: now,
        }
    }

    /// Create a new milestone under a goal
    pub fn new_milestone(
        id: impl Into<String>,
        goal_id: impl Into<String>,
        title: impl Into<String>,
    ) -> Self {
        let now = Utc::now();
        Self {
            id: id.into(),
            parent_id: Some(goal_id.into()),
            level: ObjectiveLevel::Milestone,
            title: title.into(),
            description: None,
            status: ObjectiveStatus::Pending,
            blocker: None,
            priority: 0,
            domain: None,
            metadata: serde_json::Value::Null,
            created_at: now,
            updated_at: now,
        }
    }

    /// Create a new sprint under a milestone
    pub fn new_sprint(
        id: impl Into<String>,
        milestone_id: impl Into<String>,
        title: impl Into<String>,
    ) -> Self {
        let now = Utc::now();
        Self {
            id: id.into(),
            parent_id: Some(milestone_id.into()),
            level: ObjectiveLevel::Sprint,
            title: title.into(),
            description: None,
            status: ObjectiveStatus::Active,
            blocker: None,
            priority: 0,
            domain: None,
            metadata: serde_json::Value::Null,
            created_at: now,
            updated_at: now,
        }
    }

    /// Set the description
    pub fn with_description(mut self, desc: impl Into<String>) -> Self {
        self.description = Some(desc.into());
        self
    }

    /// Set the status
    pub fn with_status(mut self, status: ObjectiveStatus) -> Self {
        self.status = status;
        self
    }

    /// Set the blocker
    pub fn with_blocker(mut self, blocker: impl Into<String>) -> Self {
        self.blocker = Some(blocker.into());
        self.status = ObjectiveStatus::Blocked;
        self
    }

    /// Set the priority
    pub fn with_priority(mut self, priority: i32) -> Self {
        self.priority = priority;
        self
    }

    /// Set the domain
    pub fn with_domain(mut self, domain: impl Into<String>) -> Self {
        self.domain = Some(domain.into());
        self
    }
}

/// The full context chain for a task
/// This is injected into soldier prompts so they understand WHY their work matters
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObjectiveChain {
    /// The ultimate goal (top-level)
    pub goal: Option<ChainLink>,

    /// The milestone this supports
    pub milestone: Option<ChainLink>,

    /// The sprint this belongs to
    pub sprint: Option<ChainLink>,
}

/// A single link in the objective chain (simplified view)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChainLink {
    pub id: String,
    pub title: String,
    pub status: ObjectiveStatus,
    pub blocker: Option<String>,
}

impl ObjectiveChain {
    /// Format the chain as markdown for injection into prompts
    pub fn to_markdown(&self) -> String {
        let mut lines = Vec::new();

        lines.push("## Your Context Chain\n".to_string());

        if let Some(ref goal) = self.goal {
            lines.push(format!(
                "**Goal:** {} ({})",
                goal.title,
                goal.status.as_str()
            ));
            if let Some(ref blocker) = goal.blocker {
                lines.push(format!("  - Blocker: {}", blocker));
            }
            lines.push("↓".to_string());
        }

        if let Some(ref milestone) = self.milestone {
            lines.push(format!(
                "**Milestone:** {} ({})",
                milestone.title,
                milestone.status.as_str()
            ));
            if let Some(ref blocker) = milestone.blocker {
                lines.push(format!("  - Blocker: {}", blocker));
            }
            lines.push("↓".to_string());
        }

        if let Some(ref sprint) = self.sprint {
            lines.push(format!(
                "**Sprint:** {} ({})",
                sprint.title,
                sprint.status.as_str()
            ));
            if let Some(ref blocker) = sprint.blocker {
                lines.push(format!("  - Blocker: {}", blocker));
            }
            lines.push("↓".to_string());
        }

        lines.push("**Your Task:** (see below)".to_string());
        lines.push("".to_string());
        lines.push("---".to_string());
        lines.push("".to_string());

        // Add motivation based on chain
        if let Some(ref goal) = self.goal {
            lines.push(format!(
                "*Your work directly contributes to: {}*",
                goal.title
            ));
        }

        lines.join("\n")
    }

    /// Check if the chain is empty (no objectives linked)
    pub fn is_empty(&self) -> bool {
        self.goal.is_none() && self.milestone.is_none() && self.sprint.is_none()
    }
}

impl From<&Objective> for ChainLink {
    fn from(obj: &Objective) -> Self {
        Self {
            id: obj.id.clone(),
            title: obj.title.clone(),
            status: obj.status,
            blocker: obj.blocker.clone(),
        }
    }
}

/// Request to create a new objective
#[derive(Debug, Deserialize)]
pub struct CreateObjectiveRequest {
    /// Unique ID (optional - will be generated if not provided)
    pub id: Option<String>,

    /// Parent objective ID (required for milestones and sprints)
    pub parent_id: Option<String>,

    /// Level in hierarchy
    pub level: ObjectiveLevel,

    /// Title
    pub title: String,

    /// Description
    pub description: Option<String>,

    /// Initial status (defaults to pending for milestones, active for goals/sprints)
    pub status: Option<ObjectiveStatus>,

    /// Blocker (sets status to blocked)
    pub blocker: Option<String>,

    /// Priority
    pub priority: Option<i32>,

    /// Associated domain
    pub domain: Option<String>,

    /// Extra metadata
    pub metadata: Option<serde_json::Value>,
}

/// Request to update an objective
#[derive(Debug, Deserialize, Default)]
pub struct UpdateObjectiveRequest {
    /// New title
    pub title: Option<String>,

    /// New description
    pub description: Option<String>,

    /// New status
    pub status: Option<ObjectiveStatus>,

    /// New blocker (None to clear)
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    pub blocker: Option<Option<String>>,

    /// New priority
    pub priority: Option<i32>,

    /// New domain
    pub domain: Option<String>,

    /// New parent (for reparenting)
    pub parent_id: Option<String>,

    /// Metadata to merge
    pub metadata: Option<serde_json::Value>,
}

// Helper to distinguish between "not provided" and "provided as null"
fn deserialize_optional_string<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(Some)
}

/// Response for listing objectives
#[derive(Debug, Serialize)]
pub struct ObjectiveListResponse {
    pub objectives: Vec<Objective>,
    pub total: usize,
}

/// Response for a single objective with its descendants
#[derive(Debug, Serialize)]
pub struct ObjectiveWithDescendants {
    pub objective: Objective,
    pub children: Vec<Objective>,
    pub chain: ObjectiveChain,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_objective_levels() {
        assert_eq!(ObjectiveLevel::Goal.parent_level(), None);
        assert_eq!(
            ObjectiveLevel::Milestone.parent_level(),
            Some(ObjectiveLevel::Goal)
        );
        assert_eq!(
            ObjectiveLevel::Sprint.parent_level(),
            Some(ObjectiveLevel::Milestone)
        );

        assert_eq!(
            ObjectiveLevel::Goal.child_level(),
            Some(ObjectiveLevel::Milestone)
        );
        assert_eq!(
            ObjectiveLevel::Milestone.child_level(),
            Some(ObjectiveLevel::Sprint)
        );
        assert_eq!(ObjectiveLevel::Sprint.child_level(), None);
    }

    #[test]
    fn test_chain_markdown() {
        let chain = ObjectiveChain {
            goal: Some(ChainLink {
                id: "goal-1".to_string(),
                title: "Achieve profitability".to_string(),
                status: ObjectiveStatus::Active,
                blocker: None,
            }),
            milestone: Some(ChainLink {
                id: "m1".to_string(),
                title: "Prove execution".to_string(),
                status: ObjectiveStatus::Blocked,
                blocker: Some("Need 0.2 SOL".to_string()),
            }),
            sprint: Some(ChainLink {
                id: "sprint-1".to_string(),
                title: "Trading pipeline".to_string(),
                status: ObjectiveStatus::Active,
                blocker: None,
            }),
        };

        let md = chain.to_markdown();
        assert!(md.contains("Goal:"));
        assert!(md.contains("Milestone:"));
        assert!(md.contains("Sprint:"));
        assert!(md.contains("Need 0.2 SOL"));
    }
}
