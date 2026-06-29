//! Database operations for objectives
//!
//! Provides CRUD operations and chain building for the objectives hierarchy.

use crate::objectives::{
    ChainLink, CreateObjectiveRequest, Objective, ObjectiveChain, ObjectiveLevel, ObjectiveStatus,
    UpdateObjectiveRequest,
};
use crate::store::MetricsStore;
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use sqlx::Row;

/// Store for objective operations
#[derive(Clone)]
pub struct ObjectiveStore {
    store: MetricsStore,
}

impl ObjectiveStore {
    /// Create a new objective store backed by the metrics store
    pub fn new(store: MetricsStore) -> Self {
        Self { store }
    }

    /// Create a new objective
    pub async fn create(&self, req: CreateObjectiveRequest) -> Result<Objective> {
        let now = Utc::now();

        // Generate ID if not provided
        let id = req.id.unwrap_or_else(|| {
            let prefix = match req.level {
                ObjectiveLevel::Goal => "goal",
                ObjectiveLevel::Milestone => "milestone",
                ObjectiveLevel::Sprint => "sprint",
            };
            format!("{}-{}", prefix, uuid::Uuid::new_v4().to_string()[..8].to_string())
        });

        // Validate parent relationship
        if let Some(ref parent_id) = req.parent_id {
            let parent = self.get(parent_id).await?;
            if let Some(parent) = parent {
                // Check that parent is the correct level
                let expected_parent = req.level.parent_level();
                if expected_parent != Some(parent.level) {
                    anyhow::bail!(
                        "Invalid parent: {} ({}) cannot be parent of {}",
                        parent_id,
                        parent.level,
                        req.level
                    );
                }
            } else {
                anyhow::bail!("Parent objective not found: {}", parent_id);
            }
        } else if req.level != ObjectiveLevel::Goal {
            anyhow::bail!("{} requires a parent_id", req.level);
        }

        // Determine default status
        let status = if let Some(ref _blocker) = req.blocker {
            ObjectiveStatus::Blocked
        } else {
            req.status.unwrap_or(match req.level {
                ObjectiveLevel::Goal => ObjectiveStatus::Active,
                ObjectiveLevel::Milestone => ObjectiveStatus::Pending,
                ObjectiveLevel::Sprint => ObjectiveStatus::Active,
            })
        };

        let metadata_json = req
            .metadata
            .as_ref()
            .map(|m| serde_json::to_string(m).unwrap_or_default());

        sqlx::query(
            r#"
            INSERT INTO objectives (id, parent_id, level, title, description, status, blocker, priority, domain, metadata, created_at, updated_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
            "#,
        )
        .bind(&id)
        .bind(&req.parent_id)
        .bind(req.level.as_str())
        .bind(&req.title)
        .bind(&req.description)
        .bind(status.as_str())
        .bind(&req.blocker)
        .bind(req.priority.unwrap_or(0))
        .bind(&req.domain)
        .bind(&metadata_json)
        .bind(now.to_rfc3339())
        .bind(now.to_rfc3339())
        .execute(self.store.pool())
        .await
        .with_context(|| format!("Failed to create objective: {}", id))?;

        // Return the created objective
        self.get(&id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Failed to retrieve created objective"))
    }

    /// Get an objective by ID
    pub async fn get(&self, id: &str) -> Result<Option<Objective>> {
        let row = sqlx::query(
            r#"
            SELECT id, parent_id, level, title, description, status, blocker, priority, domain, metadata, created_at, updated_at
            FROM objectives
            WHERE id = ?1
            "#,
        )
        .bind(id)
        .fetch_optional(self.store.pool())
        .await
        .with_context(|| format!("Failed to fetch objective: {}", id))?;

        row.map(|r| row_to_objective(&r)).transpose()
    }

    /// List all objectives, optionally filtered by level
    pub async fn list(&self, level: Option<ObjectiveLevel>) -> Result<Vec<Objective>> {
        let rows = if let Some(level) = level {
            sqlx::query(
                r#"
                SELECT id, parent_id, level, title, description, status, blocker, priority, domain, metadata, created_at, updated_at
                FROM objectives
                WHERE level = ?1
                ORDER BY priority DESC, created_at ASC
                "#,
            )
            .bind(level.as_str())
            .fetch_all(self.store.pool())
            .await?
        } else {
            sqlx::query(
                r#"
                SELECT id, parent_id, level, title, description, status, blocker, priority, domain, metadata, created_at, updated_at
                FROM objectives
                ORDER BY level, priority DESC, created_at ASC
                "#,
            )
            .fetch_all(self.store.pool())
            .await?
        };

        rows.iter().map(row_to_objective).collect()
    }

    /// List children of an objective
    pub async fn list_children(&self, parent_id: &str) -> Result<Vec<Objective>> {
        let rows = sqlx::query(
            r#"
            SELECT id, parent_id, level, title, description, status, blocker, priority, domain, metadata, created_at, updated_at
            FROM objectives
            WHERE parent_id = ?1
            ORDER BY priority DESC, created_at ASC
            "#,
        )
        .bind(parent_id)
        .fetch_all(self.store.pool())
        .await?;

        rows.iter().map(row_to_objective).collect()
    }

    /// Update an objective
    pub async fn update(&self, id: &str, req: UpdateObjectiveRequest) -> Result<Objective> {
        let existing = self
            .get(id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Objective not found: {}", id))?;

        let now = Utc::now();

        // Build update query dynamically based on what's provided
        let title = req.title.unwrap_or(existing.title);
        let description = req.description.or(existing.description);
        let status = req.status.unwrap_or(existing.status);
        let blocker = match req.blocker {
            Some(b) => b, // Explicitly set (Some(value) or Some(None))
            None => existing.blocker, // Not provided, keep existing
        };
        let priority = req.priority.unwrap_or(existing.priority);
        let domain = req.domain.or(existing.domain);
        let parent_id = req.parent_id.or(existing.parent_id);

        // Merge metadata if provided
        let metadata = if let Some(new_meta) = req.metadata {
            if existing.metadata.is_null() {
                new_meta
            } else {
                let mut merged = existing.metadata.clone();
                if let (Some(m1), Some(m2)) = (merged.as_object_mut(), new_meta.as_object()) {
                    for (k, v) in m2 {
                        m1.insert(k.clone(), v.clone());
                    }
                }
                merged
            }
        } else {
            existing.metadata
        };

        let metadata_json = if metadata.is_null() {
            None
        } else {
            Some(serde_json::to_string(&metadata)?)
        };

        sqlx::query(
            r#"
            UPDATE objectives SET
                title = ?1,
                description = ?2,
                status = ?3,
                blocker = ?4,
                priority = ?5,
                domain = ?6,
                parent_id = ?7,
                metadata = ?8,
                updated_at = ?9
            WHERE id = ?10
            "#,
        )
        .bind(&title)
        .bind(&description)
        .bind(status.as_str())
        .bind(&blocker)
        .bind(priority)
        .bind(&domain)
        .bind(&parent_id)
        .bind(&metadata_json)
        .bind(now.to_rfc3339())
        .bind(id)
        .execute(self.store.pool())
        .await
        .with_context(|| format!("Failed to update objective: {}", id))?;

        self.get(id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Failed to retrieve updated objective"))
    }

    /// Delete an objective (and optionally its descendants)
    pub async fn delete(&self, id: &str, cascade: bool) -> Result<()> {
        if cascade {
            // Collect all descendants to delete (iterative to avoid async recursion)
            let mut to_delete = vec![id.to_string()];
            let mut i = 0;
            while i < to_delete.len() {
                let current_id = to_delete[i].clone();
                let children = self.list_children(&current_id).await?;
                for child in children {
                    to_delete.push(child.id);
                }
                i += 1;
            }

            // Delete in reverse order (children first)
            for obj_id in to_delete.iter().rev() {
                // Unlink tasks
                sqlx::query("UPDATE tasks SET objective_id = NULL WHERE objective_id = ?1")
                    .bind(obj_id)
                    .execute(self.store.pool())
                    .await?;

                // Delete objective
                sqlx::query("DELETE FROM objectives WHERE id = ?1")
                    .bind(obj_id)
                    .execute(self.store.pool())
                    .await
                    .with_context(|| format!("Failed to delete objective: {}", obj_id))?;
            }

            return Ok(());
        } else {
            // Check if has children
            let children = self.list_children(id).await?;
            if !children.is_empty() {
                anyhow::bail!(
                    "Cannot delete objective {} with children. Use cascade=true or delete children first.",
                    id
                );
            }
        }

        // Unlink any tasks from this objective
        sqlx::query("UPDATE tasks SET objective_id = NULL WHERE objective_id = ?1")
            .bind(id)
            .execute(self.store.pool())
            .await?;

        sqlx::query("DELETE FROM objectives WHERE id = ?1")
            .bind(id)
            .execute(self.store.pool())
            .await
            .with_context(|| format!("Failed to delete objective: {}", id))?;

        Ok(())
    }

    /// Get the full ancestor chain for an objective (for context injection)
    pub async fn get_chain(&self, id: &str) -> Result<ObjectiveChain> {
        let mut chain = ObjectiveChain {
            goal: None,
            milestone: None,
            sprint: None,
        };

        let mut current_id = Some(id.to_string());

        while let Some(ref obj_id) = current_id {
            if let Some(obj) = self.get(obj_id).await? {
                let link = ChainLink::from(&obj);

                match obj.level {
                    ObjectiveLevel::Goal => chain.goal = Some(link),
                    ObjectiveLevel::Milestone => chain.milestone = Some(link),
                    ObjectiveLevel::Sprint => chain.sprint = Some(link),
                }

                current_id = obj.parent_id;
            } else {
                break;
            }
        }

        Ok(chain)
    }

    /// List active objectives for a specific domain
    pub async fn list_by_domain(&self, domain: &str) -> Result<Vec<Objective>> {
        let rows = sqlx::query(
            r#"
            SELECT id, parent_id, level, title, description, status, blocker, priority, domain, metadata, created_at, updated_at
            FROM objectives
            WHERE domain = ?1 AND status IN ('active', 'pending')
            ORDER BY level, priority DESC, created_at ASC
            "#,
        )
        .bind(domain)
        .fetch_all(self.store.pool())
        .await
        .with_context(|| format!("Failed to list objectives for domain: {}", domain))?;

        rows.iter().map(row_to_objective).collect()
    }

    /// Get the context chain for a task by its objective_id
    pub async fn get_task_chain(&self, objective_id: Option<&str>) -> Result<ObjectiveChain> {
        match objective_id {
            Some(id) => self.get_chain(id).await,
            None => Ok(ObjectiveChain {
                goal: None,
                milestone: None,
                sprint: None,
            }),
        }
    }

    /// Link a task to an objective
    pub async fn link_task(&self, domain: &str, task_id: u32, objective_id: &str) -> Result<()> {
        // Verify objective exists
        self.get(objective_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Objective not found: {}", objective_id))?;

        sqlx::query("UPDATE tasks SET objective_id = ?1 WHERE domain = ?2 AND id = ?3")
            .bind(objective_id)
            .bind(domain)
            .bind(task_id as i64)
            .execute(self.store.pool())
            .await
            .with_context(|| {
                format!(
                    "Failed to link task {}/{} to objective {}",
                    domain, task_id, objective_id
                )
            })?;

        Ok(())
    }

    /// Unlink a task from its objective
    pub async fn unlink_task(&self, domain: &str, task_id: u32) -> Result<()> {
        sqlx::query("UPDATE tasks SET objective_id = NULL WHERE domain = ?1 AND id = ?2")
            .bind(domain)
            .bind(task_id as i64)
            .execute(self.store.pool())
            .await?;

        Ok(())
    }

    /// Get objective ID for a task
    pub async fn get_task_objective(&self, domain: &str, task_id: u32) -> Result<Option<String>> {
        let row = sqlx::query("SELECT objective_id FROM tasks WHERE domain = ?1 AND id = ?2")
            .bind(domain)
            .bind(task_id as i64)
            .fetch_optional(self.store.pool())
            .await?;

        Ok(row.and_then(|r| r.get::<Option<String>, _>("objective_id")))
    }

    /// List all tasks under an objective (and its descendants)
    pub async fn list_objective_tasks(
        &self,
        objective_id: &str,
        include_descendants: bool,
    ) -> Result<Vec<(String, u32)>> {
        let mut objective_ids = vec![objective_id.to_string()];

        if include_descendants {
            // Collect all descendant IDs
            let mut to_process = vec![objective_id.to_string()];
            while let Some(id) = to_process.pop() {
                let children = self.list_children(&id).await?;
                for child in children {
                    objective_ids.push(child.id.clone());
                    to_process.push(child.id);
                }
            }
        }

        // Query tasks for all objective IDs
        let placeholders = objective_ids
            .iter()
            .enumerate()
            .map(|(i, _)| format!("?{}", i + 1))
            .collect::<Vec<_>>()
            .join(", ");

        let query = format!(
            "SELECT domain, id FROM tasks WHERE objective_id IN ({}) ORDER BY domain, id",
            placeholders
        );

        let mut query = sqlx::query(&query);
        for id in &objective_ids {
            query = query.bind(id);
        }

        let rows = query.fetch_all(self.store.pool()).await?;

        Ok(rows
            .iter()
            .map(|r| {
                let domain: String = r.get("domain");
                let id: i64 = r.get("id");
                (domain, id as u32)
            })
            .collect())
    }
}

fn row_to_objective(row: &sqlx::sqlite::SqliteRow) -> Result<Objective> {
    let level_str: String = row.get("level");
    let level = ObjectiveLevel::from_str(&level_str)
        .ok_or_else(|| anyhow::anyhow!("Invalid objective level: {}", level_str))?;

    let status_str: String = row.get("status");
    let status = ObjectiveStatus::from_str(&status_str).unwrap_or_default();

    let metadata_str: Option<String> = row.get("metadata");
    let metadata = metadata_str
        .map(|s| serde_json::from_str(&s).unwrap_or(serde_json::Value::Null))
        .unwrap_or(serde_json::Value::Null);

    let created_at_str: String = row.get("created_at");
    let created_at = DateTime::parse_from_rfc3339(&created_at_str)
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now());

    let updated_at_str: String = row.get("updated_at");
    let updated_at = DateTime::parse_from_rfc3339(&updated_at_str)
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now());

    Ok(Objective {
        id: row.get("id"),
        parent_id: row.get("parent_id"),
        level,
        title: row.get("title"),
        description: row.get("description"),
        status,
        blocker: row.get("blocker"),
        priority: row.get("priority"),
        domain: row.get("domain"),
        metadata,
        created_at,
        updated_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Tests would go here with a test database
}
