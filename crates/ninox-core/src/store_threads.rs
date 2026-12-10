//! Cross-tree message threads, rolled up on every delivered `message_events`
//! insert so the Swarm view never scans the 2000-row event table.
//!
//! A *zone* is the orchestrator a session belongs to: itself when it is an
//! orchestrator, else its `orchestrator_id`. A message is a *thread message*
//! when sender and recipient resolve to different zones and neither zone is
//! an ancestor of the other (a parent talking to its own sub-orchestrator is
//! one tree). Messages from the user or ninox itself never count.

use super::Store;
use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;

const DAY_MS: i64 = 86_400_000;
const RETENTION_DAYS: i64 = 30;
/// Texts kept per pair for "Inside the hub".
const MESSAGES_KEPT_PER_PAIR: i64 = 20;
/// Longest topic stored, in characters.
const TOPIC_MAX_CHARS: usize = 120;

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS orchestrator_threads (
            a_id TEXT NOT NULL, b_id TEXT NOT NULL, day INTEGER NOT NULL,
            a_to_b INTEGER NOT NULL DEFAULT 0, b_to_a INTEGER NOT NULL DEFAULT 0,
            last_at INTEGER NOT NULL,
            PRIMARY KEY (a_id, b_id, day)
        );
        CREATE TABLE IF NOT EXISTS thread_messages (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            a_id TEXT NOT NULL, b_id TEXT NOT NULL,
            from_session TEXT NOT NULL, to_session TEXT NOT NULL,
            text TEXT NOT NULL, at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS thread_messages_pair ON thread_messages (a_id, b_id, id);
        CREATE TABLE IF NOT EXISTS thread_backfill_done (done INTEGER PRIMARY KEY);
        CREATE TABLE IF NOT EXISTS thread_topics (
            a_id TEXT NOT NULL, b_id TEXT NOT NULL,
            topic TEXT NOT NULL, set_at INTEGER NOT NULL,
            PRIMARY KEY (a_id, b_id)
        );",
    )?;
    let backfilled: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM thread_backfill_done)", [], |r| r.get(0))?;
    if !backfilled {
        let empty: bool = conn.query_row("SELECT NOT EXISTS(SELECT 1 FROM orchestrator_threads)", [], |r| r.get(0))?;
        if empty {
            backfill(conn)?;
        }
        conn.execute("INSERT OR IGNORE INTO thread_backfill_done (done) VALUES (1)", [])?;
    }
    Ok(())
}

/// Recomputes the message rollups from `message_events` (topics are kept).
pub(super) fn rebuild(conn: &Connection) -> Result<()> {
    // Replaying events prunes topics of pairs that have no rollup row yet, so
    // the topics are set aside and restored for the pairs that come back.
    let topics: Vec<(String, String, String, i64)> = {
        let mut stmt = conn.prepare("SELECT a_id, b_id, topic, set_at FROM thread_topics")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    conn.execute_batch("DELETE FROM orchestrator_threads; DELETE FROM thread_messages;")?;
    backfill(conn)?;
    for (a, b, topic, at) in topics {
        conn.execute(
            "INSERT OR IGNORE INTO thread_topics (a_id, b_id, topic, set_at)
             SELECT ?1, ?2, ?3, ?4 WHERE EXISTS (SELECT 1 FROM orchestrator_threads WHERE a_id = ?1 AND b_id = ?2)",
            params![a, b, topic, at],
        )?;
    }
    Ok(())
}

/// Folds the retained `message_events` of the last 30 days into the rollup
/// tables once (marked by `thread_backfill_done`), so existing threads show
/// without new traffic.
fn backfill(conn: &Connection) -> Result<()> {
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
        - RETENTION_DAYS * DAY_MS;
    let rows: Vec<(Option<String>, String, String, i64)> = {
        let mut stmt = conn.prepare(
            "SELECT from_id, to_id, text, delivered_at FROM message_events
             WHERE outcome = 'delivered' AND delivered_at >= ?1 ORDER BY id",
        )?;
        let mapped = stmt.query_map([since], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        mapped.collect::<rusqlite::Result<_>>()?
    };
    for (from, to, text, at) in rows {
        if let Err(e) = record(conn, from.as_deref(), &to, &text, at) {
            tracing::warn!("thread backfill for {to}: {e}");
        }
    }
    Ok(())
}

/// Canonical (sorted) pair key.
pub fn pair_key<'a>(x: &'a str, y: &'a str) -> (&'a str, &'a str) {
    if x <= y { (x, y) } else { (y, x) }
}

/// The zone (orchestrator) a session belongs to, or `None` for ids that are
/// neither an orchestrator nor a known session (the user, ninox itself).
fn zone_of(conn: &Connection, session_id: &str) -> Result<Option<String>> {
    let is_orch: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM orchestrators WHERE id = ?1)", [session_id], |r| r.get(0))?;
    if is_orch {
        return Ok(Some(session_id.to_string()));
    }
    Ok(conn
        .query_row("SELECT orchestrator_id FROM sessions WHERE id = ?1", [session_id], |r| r.get::<_, Option<String>>(0))
        .optional()?
        .flatten())
}

/// Whether `ancestor` is `zone` or any orchestrator above it.
fn is_ancestor_or_self(conn: &Connection, ancestor: &str, zone: &str) -> Result<bool> {
    let mut cur = zone.to_string();
    for _ in 0..32 {
        if cur == ancestor {
            return Ok(true);
        }
        let parent: Option<String> = conn
            .query_row("SELECT orchestrator_id FROM sessions WHERE id = ?1", [&cur], |r| r.get::<_, Option<String>>(0))
            .optional()?
            .flatten();
        match parent {
            Some(p) => cur = p,
            None => return Ok(false),
        }
    }
    Ok(false)
}

/// The pair of zones a message from `from` to `to` is a thread between, or
/// `None` when it is not a thread message.
fn thread_pair(conn: &Connection, from: &str, to: &str) -> Result<Option<(String, String)>> {
    let (Some(zf), Some(zt)) = (zone_of(conn, from)?, zone_of(conn, to)?) else { return Ok(None) };
    if zf == zt || is_ancestor_or_self(conn, &zf, &zt)? || is_ancestor_or_self(conn, &zt, &zf)? {
        return Ok(None);
    }
    Ok(Some((zf, zt)))
}

/// Folds one delivered message into the rollups. A no-op for non-thread
/// messages. Called under the store lock by `record_message_attempt`.
pub(super) fn record(conn: &Connection, from: Option<&str>, to: &str, text: &str, at: i64) -> Result<()> {
    let Some(from) = from else { return Ok(()) };
    let Some((zf, zt)) = thread_pair(conn, from, to)? else { return Ok(()) };
    let (a, b) = pair_key(&zf, &zt);
    let forward = zf.as_str() == a;
    let day = at.div_euclid(DAY_MS);
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "INSERT INTO orchestrator_threads (a_id, b_id, day, a_to_b, b_to_a, last_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(a_id, b_id, day) DO UPDATE SET
           a_to_b = a_to_b + excluded.a_to_b, b_to_a = b_to_a + excluded.b_to_a,
           last_at = MAX(last_at, excluded.last_at)",
        params![a, b, day, forward as i64, !forward as i64, at],
    )?;
    tx.execute(
        "INSERT INTO thread_messages (a_id, b_id, from_session, to_session, text, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![a, b, from, to, text, at],
    )?;
    tx.execute(
        "DELETE FROM thread_messages WHERE a_id = ?1 AND b_id = ?2
           AND id NOT IN (SELECT id FROM thread_messages WHERE a_id = ?1 AND b_id = ?2 ORDER BY id DESC LIMIT ?3)",
        params![a, b, MESSAGES_KEPT_PER_PAIR],
    )?;
    let first_of_day: bool = tx.query_row(
        "SELECT a_to_b + b_to_a = 1 FROM orchestrator_threads WHERE a_id = ?1 AND b_id = ?2 AND day = ?3",
        params![a, b, day],
        |r| r.get(0),
    )?;
    if first_of_day {
        let cutoff = at - RETENTION_DAYS * DAY_MS;
        tx.execute("DELETE FROM orchestrator_threads WHERE day < ?1", params![cutoff.div_euclid(DAY_MS)])?;
        tx.execute("DELETE FROM thread_messages WHERE at < ?1", params![cutoff])?;
        tx.execute(
            "DELETE FROM thread_topics WHERE NOT EXISTS
               (SELECT 1 FROM orchestrator_threads t WHERE t.a_id = thread_topics.a_id AND t.b_id = thread_topics.b_id)",
            [],
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// One conversation between two orchestrators, over a window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ThreadSummary {
    pub a_id:    String,
    pub b_id:    String,
    pub a_to_b:  u32,
    pub b_to_a:  u32,
    pub last_at: i64,
    /// Set by `ninox send --topic`; `None` until someone names the thread.
    pub topic:   Option<String>,
}

impl ThreadSummary {
    pub fn total(&self) -> u32 {
        self.a_to_b + self.b_to_a
    }
}

/// One stored thread message, oldest first within a pair.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ThreadMessage {
    pub from_session: String,
    pub to_session:   String,
    pub text:         String,
    pub at:           i64,
}

impl Store {
    /// Threads with traffic at or after `since_ms`, busiest first, ties by
    /// pair so the order is deterministic.
    pub fn thread_summaries(&self, since_ms: i64) -> Result<Vec<ThreadSummary>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT t.a_id, t.b_id, SUM(t.a_to_b), SUM(t.b_to_a), MAX(t.last_at),
                    (SELECT topic FROM thread_topics p WHERE p.a_id = t.a_id AND p.b_id = t.b_id)
             FROM orchestrator_threads t WHERE t.day >= ?1 GROUP BY t.a_id, t.b_id HAVING MAX(t.last_at) >= ?2
             ORDER BY SUM(t.a_to_b) + SUM(t.b_to_a) DESC, t.a_id, t.b_id",
        )?;
        let rows = stmt.query_map(params![since_ms.div_euclid(DAY_MS), since_ms], |r| {
            Ok(ThreadSummary {
                a_id:    r.get(0)?,
                b_id:    r.get(1)?,
                a_to_b:  r.get::<_, i64>(2)? as u32,
                b_to_a:  r.get::<_, i64>(3)? as u32,
                last_at: r.get(4)?,
                topic:   r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The last (up to 20) messages between two zones, oldest first.
    pub fn thread_messages(&self, x: &str, y: &str) -> Result<Vec<ThreadMessage>> {
        let (a, b) = pair_key(x, y);
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT from_session, to_session, text, at FROM thread_messages WHERE a_id = ?1 AND b_id = ?2 ORDER BY id",
        )?;
        let rows = stmt.query_map(params![a, b], |r| {
            Ok(ThreadMessage { from_session: r.get(0)?, to_session: r.get(1)?, text: r.get(2)?, at: r.get(3)? })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Names the thread a message from `from` to `to` belongs to. Last write
    /// wins. Returns false (and stores nothing) when the pair isn't a
    /// cross-tree thread or the topic is blank.
    pub fn set_thread_topic(&self, from: &str, to: &str, topic: &str, at: i64) -> Result<bool> {
        let topic: String = topic.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(TOPIC_MAX_CHARS).collect();
        if topic.is_empty() {
            return Ok(false);
        }
        let conn = self.conn.lock().unwrap();
        let Some((zf, zt)) = thread_pair(&conn, from, to)? else { return Ok(false) };
        let (a, b) = pair_key(&zf, &zt);
        conn.execute(
            "INSERT INTO thread_topics (a_id, b_id, topic, set_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(a_id, b_id) DO UPDATE SET topic = excluded.topic, set_at = excluded.set_at",
            params![a, b, topic, at],
        )?;
        Ok(true)
    }

    /// The zone `session_id` belongs to; see the module docs.
    pub fn zone_of_session(&self, session_id: &str) -> Result<Option<String>> {
        zone_of(&self.conn.lock().unwrap(), session_id)
    }
}

/// A minimal session row for tests in this crate.
#[cfg(test)]
pub(crate) fn test_session(id: &str, orchestrator_id: Option<&str>) -> crate::types::Session {
    serde_json::from_value(serde_json::json!({
        "id": id, "orchestrator_id": orchestrator_id, "name": id, "repo": "r",
        "status": "working", "agent_type": "claude-code", "cost_usd": 0.0, "started_at": 0,
    }))
    .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{MessageKind, MessageOutcome, Orchestrator};

    fn store() -> Store {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path().join("t.db")).unwrap();
        std::mem::forget(dir);
        s
    }

    fn orch(s: &Store, id: &str) {
        s.upsert_orchestrator(&Orchestrator { id: id.into(), name: id.into(), created_at: 1 }).unwrap();
    }

    fn worker(s: &Store, id: &str, orch_id: &str) {
        s.upsert_session(&test_session(id, Some(orch_id))).unwrap();
    }

    fn send(s: &Store, from: Option<&str>, to: &str, text: &str, at: i64) {
        s.record_message_attempt(from, to, text, MessageKind::Freeform, MessageOutcome::Delivered, None, None, at).unwrap();
    }

    #[test]
    fn cross_tree_messages_roll_up_per_direction() {
        let s = store();
        orch(&s, "o1");
        orch(&s, "o2");
        worker(&s, "w1", "o1");
        send(&s, Some("o1"), "o2", "hi", 1_000);
        send(&s, Some("o2"), "o1", "yo", 2_000);
        send(&s, Some("w1"), "o2", "from worker", 3_000);
        let t = s.thread_summaries(0).unwrap();
        assert_eq!(t.len(), 1);
        assert_eq!((t[0].a_id.as_str(), t[0].b_id.as_str()), ("o1", "o2"));
        assert_eq!((t[0].a_to_b, t[0].b_to_a, t[0].last_at), (2, 1, 3_000));
        assert_eq!(s.thread_messages("o2", "o1").unwrap().len(), 3);
    }

    #[test]
    fn user_system_same_tree_and_ancestor_messages_do_not_count() {
        let s = store();
        orch(&s, "o1");
        orch(&s, "sub");
        s.upsert_session(&test_session("sub", Some("o1"))).unwrap();
        worker(&s, "w1", "o1");
        worker(&s, "w2", "o1");
        send(&s, None, "o1", "from the user", 1);
        send(&s, Some("ninox:system"), "w1", "nudge", 2);
        send(&s, Some("w1"), "w2", "same tree", 3);
        send(&s, Some("o1"), "sub", "parent to sub-orchestrator", 4);
        send(&s, Some("sub"), "w1", "sub to parent's worker", 5);
        assert!(s.thread_summaries(0).unwrap().is_empty());
    }

    #[test]
    fn only_delivered_attempts_count() {
        let s = store();
        orch(&s, "o1");
        orch(&s, "o2");
        s.record_message_attempt(Some("o1"), "o2", "held", MessageKind::Freeform, MessageOutcome::Queued, None, None, 1).unwrap();
        s.record_message_attempt(Some("o1"), "o2", "boom", MessageKind::Freeform, MessageOutcome::Failed, None, None, 2).unwrap();
        assert!(s.thread_summaries(0).unwrap().is_empty());
    }

    #[test]
    fn keeps_the_last_twenty_texts_per_pair() {
        let s = store();
        orch(&s, "o1");
        orch(&s, "o2");
        for i in 0..25 {
            send(&s, Some("o1"), "o2", &format!("m{i}"), 1_000 + i);
        }
        let m = s.thread_messages("o1", "o2").unwrap();
        assert_eq!((m.len(), m[0].text.as_str(), m[19].text.as_str()), (20, "m5", "m24"));
        assert_eq!(s.thread_summaries(0).unwrap()[0].total(), 25, "counts are not capped");
    }

    #[test]
    fn topic_is_per_unordered_pair_last_write_wins() {
        let s = store();
        orch(&s, "o1");
        orch(&s, "o2");
        worker(&s, "w2", "o2");
        send(&s, Some("o1"), "o2", "x", 1);
        assert!(s.set_thread_topic("o1", "o2", "queue rollout", 10).unwrap());
        assert!(s.set_thread_topic("w2", "o1", "  queue   cutover ", 11).unwrap());
        assert_eq!(s.thread_summaries(0).unwrap()[0].topic.as_deref(), Some("queue cutover"));
        assert!(!s.set_thread_topic("o1", "o1", "self", 12).unwrap());
        assert!(!s.set_thread_topic("o1", "o2", "   ", 12).unwrap());
    }

    #[test]
    fn a_topic_outlives_its_set_date_while_the_thread_is_active() {
        let s = store();
        orch(&s, "o1");
        orch(&s, "o2");
        send(&s, Some("o1"), "o2", "x", DAY_MS);
        s.set_thread_topic("o1", "o2", "long running", DAY_MS).unwrap();
        send(&s, Some("o1"), "o2", "y", 40 * DAY_MS);
        assert_eq!(s.thread_summaries(0).unwrap()[0].topic.as_deref(), Some("long running"));
        send(&s, Some("o1"), "o2", "z", 41 * DAY_MS);
        assert_eq!(s.thread_summaries(0).unwrap()[0].topic.as_deref(), Some("long running"));
    }

    #[test]
    fn a_topic_goes_when_its_thread_has_no_traffic_left() {
        let s = store();
        orch(&s, "o1");
        orch(&s, "o2");
        orch(&s, "o3");
        send(&s, Some("o1"), "o2", "x", DAY_MS);
        s.set_thread_topic("o1", "o2", "old topic", DAY_MS).unwrap();
        send(&s, Some("o1"), "o3", "y", 90 * DAY_MS);
        let conn = s.conn.lock().unwrap();
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM thread_topics", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn old_days_fall_outside_the_window_and_are_pruned() {
        let s = store();
        orch(&s, "o1");
        orch(&s, "o2");
        send(&s, Some("o1"), "o2", "old", DAY_MS);
        send(&s, Some("o1"), "o2", "new", 40 * DAY_MS);
        let t = s.thread_summaries(33 * DAY_MS).unwrap();
        assert_eq!((t.len(), t[0].total()), (1, 1));
        assert_eq!(s.thread_summaries(0).unwrap()[0].total(), 1, "the 39-day-old day row was pruned");
    }

    #[test]
    fn creating_the_tables_backfills_recent_delivered_events() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64;
        {
            let s = Store::open(&path).unwrap();
            for id in ["oa", "ob"] {
                s.upsert_orchestrator(&Orchestrator { id: id.into(), name: id.into(), created_at: 1 }).unwrap();
            }
            s.record_message_attempt(Some("oa"), "ob", "old", MessageKind::Freeform, MessageOutcome::Delivered, None, None, now - 40 * DAY_MS).unwrap();
            s.record_message_attempt(Some("oa"), "ob", "hi", MessageKind::Freeform, MessageOutcome::Delivered, None, None, now - 1000).unwrap();
            s.record_message_attempt(Some("ob"), "oa", "no", MessageKind::Freeform, MessageOutcome::Failed, None, None, now - 500).unwrap();
            let conn = s.conn.lock().unwrap();
            conn.execute_batch("DROP TABLE orchestrator_threads; DROP TABLE thread_messages; DROP TABLE thread_topics; DROP TABLE thread_backfill_done;").unwrap();
        }
        let s = Store::open(&path).unwrap();
        let t = s.thread_summaries(0).unwrap();
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].a_to_b + t[0].b_to_a, 1, "only the recent delivered message");
    }

    #[test]
    fn an_empty_marker_table_does_not_skip_the_backfill() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64;
        {
            let s = Store::open(&path).unwrap();
            for id in ["oa", "ob"] {
                s.upsert_orchestrator(&Orchestrator { id: id.into(), name: id.into(), created_at: 1 }).unwrap();
            }
            s.record_message_attempt(Some("oa"), "ob", "hi", MessageKind::Freeform, MessageOutcome::Delivered, None, None, now - 1000).unwrap();
            let conn = s.conn.lock().unwrap();
            conn.execute_batch("DELETE FROM orchestrator_threads; DELETE FROM thread_messages; DELETE FROM thread_backfill_done;").unwrap();
        }
        let s = Store::open(&path).unwrap();
        assert_eq!(s.thread_summaries(0).unwrap().len(), 1, "no marker row, so the backfill runs");
    }

    #[test]
    fn rebuild_recomputes_the_rollups_from_the_events() {
        let s = store();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64;
        for id in ["oa", "ob"] {
            s.upsert_orchestrator(&Orchestrator { id: id.into(), name: id.into(), created_at: 1 }).unwrap();
        }
        s.record_message_attempt(Some("oa"), "ob", "hi", MessageKind::Freeform, MessageOutcome::Delivered, None, None, now - 1000).unwrap();
        s.record_message_attempt(Some("ob"), "oa", "yo", MessageKind::Freeform, MessageOutcome::Delivered, None, None, now - 500).unwrap();
        s.set_thread_topic("oa", "ob", "queue drain", now).unwrap();
        let conn = s.conn.lock().unwrap();
        conn.execute_batch("DELETE FROM orchestrator_threads; DELETE FROM thread_messages;").unwrap();
        rebuild(&conn).unwrap();
        drop(conn);
        assert_eq!(s.thread_summaries(0).unwrap()[0].topic.as_deref(), Some("queue drain"), "topics survive a rebuild");
        assert_eq!(s.thread_summaries(0).unwrap().len(), 1);
        assert_eq!(s.thread_messages("ob", "oa").unwrap().len(), 2);
    }

    #[test]
    fn mirror_copy_reads_the_source_without_writing_it() {
        let dir = tempfile::tempdir().unwrap();
        let (src, dst) = (dir.path().join("src.db"), dir.path().join("dst.db"));
        {
            let s = Store::open(&src).unwrap();
            s.upsert_orchestrator(&Orchestrator { id: "oa".into(), name: "oa".into(), created_at: 1 }).unwrap();
        }
        let before = std::fs::read(&src).unwrap();
        Store::mirror_copy(&src, &dst).unwrap();
        assert_eq!(std::fs::read(&src).unwrap(), before, "the source is untouched");
        assert!(Store::open(&dst).unwrap().zone_of_session("oa").unwrap().is_some());
    }
}
