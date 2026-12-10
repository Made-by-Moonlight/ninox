//! Archived fleets: an orchestrator island (the orchestrator and its worker
//! tree) hidden from the main fleet views. Nothing is deleted; the flag lives
//! on the orchestrator row and the tree is derived from `orchestrator_id`.

use super::Store;
use crate::types::Session;
use anyhow::Result;
use rusqlite::{params, Connection};

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    if !Store::column_exists(conn, "orchestrators", "archived_at")? {
        conn.execute("ALTER TABLE orchestrators ADD COLUMN archived_at INTEGER", [])?;
    }
    if !Store::column_exists(conn, "orchestrators", "unarchived_at")? {
        conn.execute("ALTER TABLE orchestrators ADD COLUMN unarchived_at INTEGER", [])?;
    }
    Ok(())
}

impl Store {
    /// `false` when no such orchestrator exists.
    pub fn archive_orchestrator(&self, id: &str, now: i64) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute("UPDATE orchestrators SET archived_at = ?2 WHERE id = ?1", params![id, now])? > 0)
    }

    /// Stamps `now` so the retention clock restarts for the whole tree.
    pub fn unarchive_orchestrator(&self, id: &str, now: i64) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute("UPDATE orchestrators SET archived_at = NULL, unarchived_at = ?2 WHERE id = ?1", params![id, now])? > 0)
    }

    pub fn orchestrator_archived_at(&self, id: &str) -> Result<Option<i64>> {
        let conn = self.conn.lock().unwrap();
        let row = conn.query_row("SELECT archived_at FROM orchestrators WHERE id = ?1", [id], |r| r.get(0));
        match row {
            Ok(v) => Ok(v),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// `(orchestrator id, archived_at)`, most recently archived first.
    pub fn archived_orchestrators(&self) -> Result<Vec<(String, i64)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, archived_at FROM orchestrators WHERE archived_at IS NOT NULL ORDER BY archived_at DESC",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Every session in an archived tree: the archived orchestrators, their
    /// workers, and recursively any sub-orchestrators and their workers.
    pub fn archived_tree_ids(&self) -> Result<std::collections::HashSet<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!("WITH RECURSIVE {ARCHIVED_TREE} SELECT id FROM tree"))?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect::<Result<_, _>>().map_err(Into::into)
    }

    /// Whether the session is in an archived tree (see [`Self::archived_tree_ids`]).
    pub fn is_archived_session(&self, session_id: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            &format!("WITH RECURSIVE {ARCHIVED_TREE} SELECT EXISTS(SELECT 1 FROM tree WHERE id = ?1)"),
            [session_id],
            |r| r.get(0),
        )
        .map_err(Into::into)
    }

    /// Per session, when its tree was last unarchived: retention measures
    /// from here, so reviving an old fleet does not expire its workers.
    pub fn unarchived_floors(&self) -> Result<std::collections::HashMap<String, i64>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "WITH RECURSIVE t(id, ts) AS (
               SELECT id, unarchived_at FROM orchestrators WHERE unarchived_at IS NOT NULL
               UNION
               SELECT s.id, t.ts FROM sessions s JOIN t ON s.orchestrator_id = t.id)
             SELECT id, MAX(ts) FROM t GROUP BY id",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        rows.collect::<Result<_, _>>().map_err(Into::into)
    }

    /// The orchestrator's own row plus everything under it, sub-orchestrators included.
    pub fn tree_sessions(&self, orchestrator_id: &str) -> Result<Vec<Session>> {
        let ids: std::collections::HashSet<String> = {
            let conn = self.conn.lock().unwrap();
            let mut stmt = conn.prepare(
                "WITH RECURSIVE t(id) AS (
                   SELECT ?1
                   UNION
                   SELECT s.id FROM sessions s JOIN t ON s.orchestrator_id = t.id)
                 SELECT id FROM t",
            )?;
            let rows = stmt.query_map([orchestrator_id], |r| r.get::<_, String>(0))?;
            rows.collect::<Result<_, _>>()?
        };
        Ok(self.list_sessions()?.into_iter().filter(|s| ids.contains(&s.id)).collect())
    }
}

/// The recursive CTE shared by the archive queries: `tree(id)`.
pub(crate) const ARCHIVED_TREE: &str = "tree(id) AS (
    SELECT id FROM orchestrators WHERE archived_at IS NOT NULL
    UNION
    SELECT s.id FROM sessions s JOIN tree ON s.orchestrator_id = tree.id)";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Orchestrator;

    fn store() -> Store {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path().join("t.db")).unwrap();
        std::mem::forget(dir);
        s
    }

    fn orch(s: &Store, id: &str) {
        s.upsert_orchestrator(&Orchestrator { id: id.into(), name: id.into(), created_at: 1 }).unwrap();
    }

    #[test]
    fn archive_round_trips_and_lists_newest_first() {
        let s = store();
        orch(&s, "a");
        orch(&s, "b");
        assert_eq!(s.orchestrator_archived_at("a").unwrap(), None);
        assert!(s.archive_orchestrator("a", 10).unwrap());
        assert!(s.archive_orchestrator("b", 20).unwrap());
        assert_eq!(s.archived_orchestrators().unwrap(), vec![("b".into(), 20), ("a".into(), 10)]);
        assert!(s.unarchive_orchestrator("b", 30).unwrap());
        assert_eq!(s.archived_orchestrators().unwrap(), vec![("a".into(), 10)]);
        assert!(!s.archive_orchestrator("ghost", 1).unwrap());
    }

    #[test]
    fn migration_adds_the_column_to_a_pre_existing_table() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute("CREATE TABLE orchestrators (id TEXT PRIMARY KEY, name TEXT NOT NULL, created_at INTEGER NOT NULL)", []).unwrap();
        migrate(&conn).unwrap();
        migrate(&conn).unwrap();
        assert!(Store::column_exists(&conn, "orchestrators", "archived_at").unwrap());
    }
}
