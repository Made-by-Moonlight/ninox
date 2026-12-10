//! Persistence for `crate::session_tasks`: one mirrored task list per session.

use super::Store;
use crate::session_tasks::{TaskItem, TaskList, TaskListChange};
use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use std::collections::HashMap;

pub(super) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS session_tasks (
        session_id  TEXT PRIMARY KEY,
        items       TEXT NOT NULL,
        in_progress TEXT,
        done        INTEGER NOT NULL,
        total       INTEGER NOT NULL,
        updated_at  INTEGER NOT NULL
    );
";

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(SCHEMA)?;
    Ok(())
}

fn row_to_list(items: String, in_progress: Option<String>, done: i64, total: i64, updated_at: i64) -> TaskList {
    TaskList {
        items: serde_json::from_str::<Vec<TaskItem>>(&items).unwrap_or_default(),
        in_progress,
        done: done.max(0) as u32,
        total: total.max(0) as u32,
        updated_at,
    }
}

fn read(conn: &Connection, session_id: &str) -> Result<Option<TaskList>> {
    Ok(conn
        .query_row(
            "SELECT items, in_progress, done, total, updated_at FROM session_tasks WHERE session_id = ?1",
            params![session_id],
            |r| Ok(row_to_list(r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?)
}

impl Store {
    pub fn session_tasks(&self, session_id: &str) -> Result<Option<TaskList>> {
        read(&self.conn.lock().unwrap(), session_id)
    }

    pub fn all_session_tasks(&self) -> Result<HashMap<String, TaskList>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT session_id, items, in_progress, done, total, updated_at FROM session_tasks")?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, row_to_list(r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))
        })?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    /// Read the stored list, let `f` compute the next one and write it, all
    /// under one immediate transaction so parallel tool calls can't write a
    /// stale snapshot. `f` returning `None` means no change: nothing is
    /// written and the result is `None`.
    pub fn update_session_tasks<F>(&self, session_id: &str, f: F) -> Result<Option<TaskListChange>>
    where
        F: FnOnce(Option<&TaskList>) -> Option<TaskList>,
    {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let old = read(&tx, session_id)?;
        let Some(new) = f(old.as_ref()) else { return Ok(None) };
        tx.execute(
            "INSERT INTO session_tasks (session_id, items, in_progress, done, total, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(session_id) DO UPDATE SET
                items = excluded.items, in_progress = excluded.in_progress, done = excluded.done,
                total = excluded.total, updated_at = excluded.updated_at",
            params![session_id, serde_json::to_string(&new.items)?, new.in_progress, new.done as i64, new.total as i64, new.updated_at],
        )?;
        tx.commit()?;
        Ok(Some(TaskListChange { old, new }))
    }
}
