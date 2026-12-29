use std::path::Path;

use anyhow::Result;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};

use crate::types::Step;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecipeEntry {
    pub intent_key: String,
    pub bundle_id: String,
    pub steps: Vec<Step>,
    pub success_count: i64,
    pub failure_count: i64,
}

/// Tier-0 SQLite cache for deterministic desktop shortcut recipes so repeated
/// flows execute in <20 ms with 0 LLM tokens.
pub struct RecipeStore {
    conn: Connection,
}

impl RecipeStore {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS recipes (
                intent_key TEXT NOT NULL,
                bundle_id TEXT NOT NULL,
                steps_json TEXT NOT NULL,
                success_count INTEGER NOT NULL DEFAULT 1,
                failure_count INTEGER NOT NULL DEFAULT 0,
                updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                PRIMARY KEY (intent_key, bundle_id)
            );",
        )?;
        Ok(Self { conn })
    }

    pub fn lookup(&self, intent: &str, bundle_id: &str) -> Result<Option<RecipeEntry>> {
        let norm_intent = normalize_intent(intent);
        let mut stmt = self.conn.prepare(
            "SELECT intent_key, bundle_id, steps_json, success_count, failure_count
             FROM recipes
             WHERE intent_key = ?1 AND (bundle_id = ?2 OR bundle_id = '*')
             ORDER BY CASE WHEN bundle_id = ?2 THEN 0 ELSE 1 END, success_count DESC
             LIMIT 1",
        )?;
        let mut rows = stmt.query(params![norm_intent, bundle_id])?;
        if let Some(row) = rows.next()? {
            let steps_json: String = row.get(2)?;
            let steps: Vec<Step> = serde_json::from_str(&steps_json)?;
            let success_count: i64 = row.get(3)?;
            let failure_count: i64 = row.get(4)?;
            // Suppress unreliable cached recipes
            if failure_count > success_count + 1 {
                return Ok(None);
            }
            return Ok(Some(RecipeEntry {
                intent_key: row.get(0)?,
                bundle_id: row.get(1)?,
                steps,
                success_count,
                failure_count,
            }));
        }
        Ok(None)
    }

    pub fn record_success(&self, intent: &str, bundle_id: &str, steps: &[Step]) -> Result<()> {
        let norm_intent = normalize_intent(intent);
        let steps_json = serde_json::to_string(steps)?;
        self.conn.execute(
            "INSERT INTO recipes (intent_key, bundle_id, steps_json, success_count, failure_count)
             VALUES (?1, ?2, ?3, 1, 0)
             ON CONFLICT(intent_key, bundle_id) DO UPDATE SET
                steps_json = excluded.steps_json,
                success_count = recipes.success_count + 1,
                updated_at = CURRENT_TIMESTAMP",
            params![norm_intent, bundle_id, steps_json],
        )?;
        Ok(())
    }

    pub fn record_failure(&self, intent: &str, bundle_id: &str) -> Result<()> {
        let norm_intent = normalize_intent(intent);
        self.conn.execute(
            "UPDATE recipes
             SET failure_count = failure_count + 1, updated_at = CURRENT_TIMESTAMP
             WHERE intent_key = ?1 AND bundle_id = ?2",
            params![norm_intent, bundle_id],
        )?;
        Ok(())
    }
}

fn normalize_intent(intent: &str) -> String {
    intent
        .trim()
        .to_ascii_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recipe_roundtrip_and_failure_suppression() {
        let store = RecipeStore::open_in_memory().unwrap();
        let steps = vec![Step::Hotkey {
            keys: vec!["cmd".into(), "l".into()],
        }];
        store
            .record_success("Focus address bar", "com.apple.Safari", &steps)
            .unwrap();
        let hit = store
            .lookup("  focus   ADDRESS bar ", "com.apple.Safari")
            .unwrap()
            .unwrap();
        assert_eq!(hit.steps.len(), 1);
        assert_eq!(hit.success_count, 1);

        // 3 failures exceed success_count(1) + 1 -> disabled
        for _ in 0..3 {
            store
                .record_failure("focus address bar", "com.apple.Safari")
                .unwrap();
        }
        assert!(store
            .lookup("focus address bar", "com.apple.Safari")
            .unwrap()
            .is_none());
    }
}
