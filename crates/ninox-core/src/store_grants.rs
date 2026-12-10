//! Persistence for anchored grants: the prompts a user typed to an
//! orchestrator, the prompts ninox itself injected (so the former can be told
//! from the latter), the grants forwarded from them, and the audit of what each
//! grant let through. Only the orchestrator's prompt hook writes
//! `user_prompts`; nothing else inserts into it.

use super::Store;
use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};

pub(super) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS user_prompts (
        id              TEXT PRIMARY KEY,
        session_id      TEXT NOT NULL,
        text            TEXT NOT NULL,
        text_hash       TEXT NOT NULL,
        transcript_path TEXT,
        submitted_at    INTEGER NOT NULL
    );
    CREATE INDEX IF NOT EXISTS user_prompts_session ON user_prompts (session_id, submitted_at);
    CREATE TABLE IF NOT EXISTS injected_prompts (
        id          INTEGER PRIMARY KEY AUTOINCREMENT,
        session_id  TEXT NOT NULL,
        text_hash   TEXT NOT NULL,
        text        TEXT NOT NULL DEFAULT '',
        injected_at INTEGER NOT NULL
    );
    CREATE INDEX IF NOT EXISTS injected_prompts_session ON injected_prompts (session_id, injected_at);
    CREATE TABLE IF NOT EXISTS grants (
        id                 TEXT PRIMARY KEY,
        orchestrator_id    TEXT NOT NULL,
        worker_id          TEXT NOT NULL,
        user_prompt_id     TEXT NOT NULL,
        quote              TEXT NOT NULL,
        preceding_question TEXT,
        allow_patterns     TEXT NOT NULL,
        note               TEXT,
        created_at         INTEGER NOT NULL,
        state              TEXT NOT NULL,
        expires_at         INTEGER NOT NULL
    );
    CREATE INDEX IF NOT EXISTS grants_worker ON grants (worker_id, state);
    CREATE UNIQUE INDEX IF NOT EXISTS grants_anchor_worker ON grants (user_prompt_id, worker_id);
    CREATE TABLE IF NOT EXISTS grant_renders (
        grant_id    TEXT NOT NULL,
        worker_id   TEXT NOT NULL,
        rendered_at INTEGER NOT NULL,
        PRIMARY KEY (grant_id, worker_id)
    );
    CREATE TABLE IF NOT EXISTS grant_uses (
        id                   INTEGER PRIMARY KEY AUTOINCREMENT,
        grant_id             TEXT NOT NULL,
        tool                 TEXT NOT NULL,
        input_summary        TEXT NOT NULL,
        used_at              INTEGER NOT NULL,
        answered_open_dialog INTEGER NOT NULL DEFAULT 0
    );
    CREATE INDEX IF NOT EXISTS grant_uses_grant ON grant_uses (grant_id);
    CREATE TABLE IF NOT EXISTS grant_confirmations (
        tool_use_id TEXT PRIMARY KEY,
        set_id      TEXT NOT NULL,
        consumed_at INTEGER NOT NULL
    );
    CREATE TABLE IF NOT EXISTS grant_asks (
        tool_use_id TEXT PRIMARY KEY,
        set_id      TEXT NOT NULL,
        digest      TEXT NOT NULL,
        asked_at    INTEGER NOT NULL
    );
    CREATE TABLE IF NOT EXISTS grant_key (
        id  INTEGER PRIMARY KEY CHECK (id = 1),
        key BLOB NOT NULL
    );
";

/// Prompts are kept this long, then pruned.
pub const PROMPT_RETENTION_SECS: i64 = 30 * 24 * 60 * 60;
/// Injection records must cover the whole quote lookback
/// (`grants::QUOTE_LOOKBACK_SECS`) plus the matching window, because a
/// keystroke ninox typed long ago still reads as typed in the transcript.
const INJECTION_RETENTION_SECS: i64 = 25 * 60 * 60;
/// An injected text shorter than this only matches a prompt exactly, never
/// by being contained in one.
const MIN_CONTAINMENT_CHARS: usize = 8;
/// Longest injected text kept for the containment match; a longer message is
/// matched by its prefix (and by the hash of the whole).
const MAX_INJECTION_TEXT_CHARS: usize = 4000;

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(SCHEMA)?;
    let key: Vec<u8> = [uuid::Uuid::new_v4(), uuid::Uuid::new_v4()].iter().flat_map(|u| u.as_bytes().to_vec()).collect();
    conn.execute("INSERT OR IGNORE INTO grant_key (id, key) VALUES (1, ?1)", params![key])?;
    Ok(())
}

/// Collapse every run of whitespace to one space and trim.
pub fn normalize_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Hex SHA-256 of the whitespace-normalised text.
pub fn hash_text(text: &str) -> String {
    let digest = Sha256::digest(normalize_ws(text).as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserPrompt {
    pub id: String,
    pub session_id: String,
    pub text: String,
    pub text_hash: String,
    pub transcript_path: Option<String>,
    pub submitted_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantState {
    Active,
    /// Forwarded with patterns the user still has to confirm; shown to no
    /// worker and matching nothing until then.
    AwaitingConfirm,
    Expired,
    Revoked,
}

impl GrantState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::AwaitingConfirm => "awaiting_confirm",
            Self::Expired => "expired",
            Self::Revoked => "revoked",
        }
    }

    /// Anything unrecognised is not `Active`: a row this build can't read
    /// must never allow anything.
    fn parse(s: &str) -> Self {
        match s {
            "active" => Self::Active,
            "awaiting_confirm" => Self::AwaitingConfirm,
            "revoked" => Self::Revoked,
            _ => Self::Expired,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    pub id: String,
    pub orchestrator_id: String,
    pub worker_id: String,
    pub user_prompt_id: String,
    pub quote: String,
    pub preceding_question: Option<String>,
    pub allow_patterns: Vec<String>,
    pub note: Option<String>,
    pub created_at: i64,
    pub state: GrantState,
    pub expires_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantUse {
    pub grant_id: String,
    pub tool: String,
    pub input_summary: String,
    pub used_at: i64,
    pub answered_open_dialog: bool,
}

fn grant_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Grant> {
    let patterns: String = row.get(6)?;
    let state: String = row.get(9)?;
    Ok(Grant {
        id: row.get(0)?,
        orchestrator_id: row.get(1)?,
        worker_id: row.get(2)?,
        user_prompt_id: row.get(3)?,
        quote: row.get(4)?,
        preceding_question: row.get(5)?,
        // An unparseable pattern list means no patterns: message-only.
        allow_patterns: serde_json::from_str(&patterns).unwrap_or_default(),
        note: row.get(7)?,
        created_at: row.get(8)?,
        state: GrantState::parse(&state),
        expires_at: row.get(10)?,
    })
}

const GRANT_COLS: &str = "id, orchestrator_id, worker_id, user_prompt_id, quote, preceding_question,
    allow_patterns, note, created_at, state, expires_at";

impl Store {
    pub fn get_user_prompt(&self, id: &str) -> Result<Option<UserPrompt>> {
        let conn = self.conn.lock().unwrap();
        Ok(conn
            .query_row(
                "SELECT id, session_id, text, text_hash, transcript_path, submitted_at FROM user_prompts WHERE id = ?1",
                params![id],
                |r| {
                    Ok(UserPrompt {
                        id: r.get(0)?,
                        session_id: r.get(1)?,
                        text: r.get(2)?,
                        text_hash: r.get(3)?,
                        transcript_path: r.get(4)?,
                        submitted_at: r.get(5)?,
                    })
                },
            )
            .optional()?)
    }

    /// Deletes anchored prompts older than [`PROMPT_RETENTION_SECS`] and
    /// stale injection records.
    pub fn prune_prompts(&self, now: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM user_prompts WHERE submitted_at < ?1", params![now - PROMPT_RETENTION_SECS])?;
        conn.execute("DELETE FROM injected_prompts WHERE injected_at < ?1", params![now - INJECTION_RETENTION_SECS])?;
        Ok(())
    }

    /// Records that ninox typed or sent `text` into `session_id`. The
    /// normalised text is kept (local only, pruned after
    /// [`INJECTION_RETENTION_SECS`]) so a prompt that merely wraps or merges
    /// it still matches.
    pub fn record_injection(&self, session_id: &str, text: &str, now: i64) -> Result<()> {
        let kept: String = normalize_ws(text).chars().take(MAX_INJECTION_TEXT_CHARS).collect();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO injected_prompts (session_id, text_hash, text, injected_at) VALUES (?1, ?2, ?3, ?4)",
            params![session_id, hash_text(text), kept, now],
        )?;
        // Every injection pays for pruning, so the table cannot outgrow its
        // retention without any scheduled job.
        conn.execute("DELETE FROM injected_prompts WHERE injected_at < ?1", params![now - INJECTION_RETENTION_SECS])?;
        Ok(())
    }

    /// Whether ninox injected something into `session_id` within
    /// `window_secs` of `at` that `text` is, or contains. Does not consume.
    pub fn injected_by_ninox(&self, session_id: &str, text: &str, at: i64, window_secs: i64) -> Result<bool> {
        let hash = hash_text(text);
        let prompt = normalize_ws(text);
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare_cached(
            "SELECT text_hash, text FROM injected_prompts
             WHERE session_id = ?1 AND injected_at BETWEEN ?2 AND ?3",
        )?;
        let rows: Vec<(String, String)> = stmt
            .query_map(params![session_id, at - window_secs, at + window_secs], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows.iter().any(|(h, t)| {
            *h == hash || (t.chars().count() >= MIN_CONTAINMENT_CHARS && prompt.contains(t.as_str()))
        }))
    }

    /// Whether any grant is already anchored to the prompt `prompt_id`.
    pub fn anchor_consumed(&self, prompt_id: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.query_row("SELECT EXISTS(SELECT 1 FROM grants WHERE user_prompt_id = ?1)", params![prompt_id], |r| r.get(0))?)
    }

    /// Anchors `grants` to `prompt` in one transaction: stores the prompt and
    /// every grant, or nothing. `Ok(false)` when the prompt already anchors a
    /// grant, which consumes it for good: one forward names every worker.
    pub fn insert_grants_for_anchor(&self, prompt: &UserPrompt, grants: &[Grant]) -> Result<bool> {
        let mut conn = self.conn.lock().unwrap();
        // IMMEDIATE takes the write lock before the used-check, so two
        // forwards of one prompt cannot both pass it.
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let used: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM grants WHERE user_prompt_id = ?1)",
            params![prompt.id],
            |r| r.get(0),
        )?;
        if used {
            return Ok(false);
        }
        tx.execute(
            "INSERT OR IGNORE INTO user_prompts (id, session_id, text, text_hash, transcript_path, submitted_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![prompt.id, prompt.session_id, prompt.text, prompt.text_hash, prompt.transcript_path, prompt.submitted_at],
        )?;
        for g in grants {
            tx.execute(
                "INSERT INTO grants (id, orchestrator_id, worker_id, user_prompt_id, quote, preceding_question,
                    allow_patterns, note, created_at, state, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    g.id, g.orchestrator_id, g.worker_id, g.user_prompt_id, g.quote, g.preceding_question,
                    serde_json::to_string(&g.allow_patterns)?, g.note, g.created_at, g.state.as_str(), g.expires_at
                ],
            )?;
        }
        tx.commit()?;
        Ok(true)
    }

    pub fn insert_grant(&self, grant: &Grant) -> Result<()> {
        let patterns = serde_json::to_string(&grant.allow_patterns)?;
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO grants (id, orchestrator_id, worker_id, user_prompt_id, quote, preceding_question,
                allow_patterns, note, created_at, state, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                grant.id, grant.orchestrator_id, grant.worker_id, grant.user_prompt_id, grant.quote,
                grant.preceding_question, patterns, grant.note, grant.created_at, grant.state.as_str(),
                grant.expires_at
            ],
        )?;
        Ok(())
    }

    pub fn get_grant(&self, id: &str) -> Result<Option<Grant>> {
        let conn = self.conn.lock().unwrap();
        Ok(conn
            .query_row(&format!("SELECT {GRANT_COLS} FROM grants WHERE id = ?1"), params![id], grant_from_row)
            .optional()?)
    }

    /// Grants held by `worker_id` that are `active` and not past
    /// `expires_at` at `now`, oldest first.
    pub fn active_grants_for_worker(&self, worker_id: &str, now: i64) -> Result<Vec<Grant>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {GRANT_COLS} FROM grants
             WHERE worker_id = ?1 AND state = 'active' AND expires_at > ?2 ORDER BY created_at, rowid"
        ))?;
        let rows = stmt.query_map(params![worker_id, now], grant_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Active grants `worker_id` holds that its hooks have not shown it yet.
    pub fn unrendered_active_grants(&self, worker_id: &str, now: i64) -> Result<Vec<Grant>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {GRANT_COLS} FROM grants
             WHERE worker_id = ?1 AND state = 'active' AND expires_at > ?2
               AND id NOT IN (SELECT grant_id FROM grant_renders WHERE worker_id = ?1)
             ORDER BY created_at, rowid"
        ))?;
        let rows = stmt.query_map(params![worker_id, now], grant_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn mark_grant_rendered(&self, grant_id: &str, worker_id: &str, now: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO grant_renders (grant_id, worker_id, rendered_at) VALUES (?1, ?2, ?3)",
            params![grant_id, worker_id, now],
        )?;
        Ok(())
    }

    pub fn grants_for_orchestrator(&self, orchestrator_id: &str) -> Result<Vec<Grant>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {GRANT_COLS} FROM grants WHERE orchestrator_id = ?1 ORDER BY created_at DESC, rowid DESC"
        ))?;
        let rows = stmt.query_map(params![orchestrator_id], grant_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Every grant that is still `active` or `awaiting_confirm`: what the
    /// sweeper has to judge.
    pub fn open_grants(&self) -> Result<Vec<Grant>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {GRANT_COLS} FROM grants WHERE state IN ('active', 'awaiting_confirm') ORDER BY created_at, rowid"
        ))?;
        let rows = stmt.query_map([], grant_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Every grant, newest first (the user-level `--all` listing).
    pub fn all_grants(&self) -> Result<Vec<Grant>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare_cached(&format!("SELECT {GRANT_COLS} FROM grants ORDER BY created_at DESC, rowid DESC"))?;
        let rows = stmt.query_map([], grant_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// What a grant let through, oldest first.
    pub fn grant_uses(&self, grant_id: &str) -> Result<Vec<GrantUse>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare_cached(
            "SELECT grant_id, tool, input_summary, used_at, answered_open_dialog FROM grant_uses
             WHERE grant_id = ?1 ORDER BY used_at, id",
        )?;
        let rows = stmt.query_map(params![grant_id], |r| {
            Ok(GrantUse {
                grant_id: r.get(0)?,
                tool: r.get(1)?,
                input_summary: r.get(2)?,
                used_at: r.get(3)?,
                answered_open_dialog: r.get::<_, i64>(4)? != 0,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Drops ask and spent-approval records no confirmation can still need:
    /// an ask is only usable inside the confirm window, and a spent approval
    /// names a set that can no longer await.
    pub fn prune_confirmation_records(&self, now: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM grant_asks WHERE asked_at < ?1", params![now - 2 * crate::grants::CONFIRM_WINDOW_SECS])?;
        conn.execute("DELETE FROM grant_confirmations WHERE consumed_at < ?1", params![now - 7 * 24 * 60 * 60])?;
        Ok(())
    }

    /// Moves an `active` grant to `state`; a grant already expired or
    /// revoked is left as it is. `true` when a row changed.
    pub fn set_grant_state(&self, id: &str, state: GrantState) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let n = conn.execute(
            "UPDATE grants SET state = ?2 WHERE id = ?1 AND state IN ('active', 'awaiting_confirm')",
            params![id, state.as_str()],
        )?;
        Ok(n > 0)
    }

    #[cfg(test)]
    pub fn set_orchestrator_for_test(&self, session_id: &str, orchestrator: &str) {
        let conn = self.conn.lock().unwrap();
        conn.execute("UPDATE sessions SET orchestrator_id = ?2 WHERE id = ?1", params![session_id, orchestrator]).unwrap();
    }

    #[cfg(test)]
    pub fn force_active_for_test(&self) {
        let conn = self.conn.lock().unwrap();
        conn.execute("UPDATE grants SET state = 'active' WHERE state = 'awaiting_confirm'", []).unwrap();
    }

    #[cfg(test)]
    pub fn rewrite_patterns_for_test(&self, json: &str) {
        let conn = self.conn.lock().unwrap();
        conn.execute("UPDATE grants SET allow_patterns = ?1", params![json]).unwrap();
    }

    #[cfg(test)]
    pub fn force_awaiting_for_test(&self) {
        let conn = self.conn.lock().unwrap();
        conn.execute("UPDATE grants SET state = 'awaiting_confirm' WHERE state = 'active'", []).unwrap();
    }

    /// The grants forwarded under one anchor prompt (a "set") that still
    /// await the user's confirmation, for `orchestrator`.
    pub fn awaiting_set(&self, set_id: &str, orchestrator: &str) -> Result<Vec<Grant>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "SELECT {GRANT_COLS} FROM grants WHERE user_prompt_id = ?1 AND orchestrator_id = ?2
             AND state = 'awaiting_confirm' ORDER BY created_at, rowid"
        ))?;
        let rows = stmt.query_map(params![set_id, orchestrator], grant_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn awaiting_sets(&self, orchestrator: &str) -> Result<Vec<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT DISTINCT user_prompt_id FROM grants WHERE orchestrator_id = ?1 AND state = 'awaiting_confirm'",
        )?;
        let rows = stmt.query_map(params![orchestrator], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Records that the orchestrator hook asked the user about `set_id`
    /// (as it then stood, `digest`) for the tool call `tool_use_id`.
    pub fn record_ask(&self, tool_use_id: &str, set_id: &str, digest: &str, at: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO grant_asks (tool_use_id, set_id, digest, asked_at) VALUES (?1, ?2, ?3, ?4)",
            params![tool_use_id, set_id, digest, at],
        )?;
        Ok(())
    }

    pub fn ask_for(&self, tool_use_id: &str) -> Result<Option<(String, String, i64)>> {
        let conn = self.conn.lock().unwrap();
        Ok(conn
            .query_row(
                "SELECT set_id, digest, asked_at FROM grant_asks WHERE tool_use_id = ?1",
                params![tool_use_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?)
    }

    pub fn confirmation_consumed(&self, tool_use_id: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        Ok(conn
            .query_row("SELECT 1 FROM grant_confirmations WHERE tool_use_id = ?1", params![tool_use_id], |_| Ok(()))
            .optional()?
            .is_some())
    }

    /// Spends the approval `tool_use_id` on the set: activates its awaiting
    /// grants, their lifetime starting now. One approval activates once; a
    /// spent id, or a set with nothing awaiting, changes nothing. Returns how
    /// many grants went active.
    pub fn activate_set(&self, set_id: &str, orchestrator: &str, tool_use_id: &str, now: i64) -> Result<usize> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let spent = tx.execute(
            "INSERT OR IGNORE INTO grant_confirmations (tool_use_id, set_id, consumed_at) VALUES (?1, ?2, ?3)",
            params![tool_use_id, set_id, now],
        )?;
        if spent == 0 {
            return Ok(0);
        }
        let n = tx.execute(
            "UPDATE grants SET state = 'active', expires_at = ?4 + (expires_at - created_at)
             WHERE user_prompt_id = ?1 AND orchestrator_id = ?2 AND state = 'awaiting_confirm' AND created_at <= ?4
               AND ?4 <= created_at + ?3",
            params![set_id, orchestrator, crate::grants::CONFIRM_WINDOW_SECS, now],
        )?;
        if n == 0 {
            return Ok(0);
        }
        tx.commit()?;
        Ok(n)
    }

    pub fn expire_awaiting(&self, set_id: &str, orchestrator: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE grants SET state = 'expired' WHERE user_prompt_id = ?1 AND orchestrator_id = ?2 AND state = 'awaiting_confirm'",
            params![set_id, orchestrator],
        )?;
        Ok(())
    }

    pub fn record_grant_use(&self, use_: &GrantUse) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO grant_uses (grant_id, tool, input_summary, used_at, answered_open_dialog)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![use_.grant_id, use_.tool, use_.input_summary, use_.used_at, use_.answered_open_dialog as i64],
        )?;
        Ok(())
    }

    /// The key behind every grant tag. Created by the migration; a store
    /// opened for a hook that has none yields no tag, so nothing renders.
    pub fn grant_key(&self) -> Result<Vec<u8>> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.query_row("SELECT key FROM grant_key WHERE id = 1", [], |r| r.get(0))?)
    }

    pub fn grant_use_count(&self, grant_id: &str) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.query_row("SELECT COUNT(*) FROM grant_uses WHERE grant_id = ?1", params![grant_id], |r| r.get(0))?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path().join("ninox.db")).unwrap();
        (dir, store)
    }

    fn grant(id: &str, worker: &str, state: GrantState, expires_at: i64) -> Grant {
        Grant {
            id: id.into(),
            orchestrator_id: "orch".into(),
            worker_id: worker.into(),
            user_prompt_id: "p1".into(),
            quote: "yes go ahead and push".into(),
            preceding_question: None,
            allow_patterns: vec!["Bash(git push origin *)".into()],
            note: None,
            created_at: 100,
            state,
            expires_at,
        }
    }

    #[test]
    fn hash_ignores_whitespace_shape_but_not_case() {
        assert_eq!(hash_text("a  b\n c"), hash_text(" a b c "));
        assert_ne!(hash_text("Yes"), hash_text("yes"));
    }

    fn prompt(id: &str, session: &str, text: &str, at: i64) -> UserPrompt {
        UserPrompt {
            id: id.into(), session_id: session.into(), text: text.into(), text_hash: hash_text(text),
            transcript_path: None, submitted_at: at,
        }
    }

    #[test]
    fn anchored_prompts_older_than_30_days_are_pruned() {
        let (_d, s) = store();
        let now = 10_000_000;
        s.insert_grants_for_anchor(&prompt("old", "orch", "old prompt text here", now - PROMPT_RETENTION_SECS - 1), &[]).unwrap();
        s.insert_grants_for_anchor(&prompt("new", "orch", "fresh prompt text here", now - 5), &[]).unwrap();
        s.prune_prompts(now).unwrap();
        assert!(s.get_user_prompt("old").unwrap().is_none());
        assert!(s.get_user_prompt("new").unwrap().is_some());
    }

    #[test]
    fn injected_by_ninox_matches_exact_or_contained_text_within_the_window_and_does_not_consume() {
        let (_d, s) = store();
        let t = "[from w1] the build is green and ready to merge";
        s.record_injection("orch", t, 1000).unwrap();
        assert!(s.injected_by_ninox("orch", t, 1000, 60).unwrap());
        assert!(s.injected_by_ninox("orch", t, 1000, 60).unwrap(), "not consumed");
        assert!(s.injected_by_ninox("orch", &format!("ok: {t} -- go"), 1030, 60).unwrap(), "merged into a longer prompt");
        assert!(!s.injected_by_ninox("orch", t, 1000 + 61, 60).unwrap(), "outside window");
        assert!(!s.injected_by_ninox("other", t, 1000, 60).unwrap(), "other session");
        assert!(!s.injected_by_ninox("orch", "something else entirely here", 1000, 60).unwrap());
    }

    #[test]
    fn a_short_injected_text_never_matches_by_containment() {
        let (_d, s) = store();
        s.record_injection("orch", "ok", 1000).unwrap();
        assert!(!s.injected_by_ninox("orch", "ok so yes go ahead and push", 1000, 60).unwrap());
        assert!(s.injected_by_ninox("orch", "ok", 1000, 60).unwrap(), "exact still matches");
    }

    #[test]
    fn injection_records_outlive_the_24h_quote_lookback() {
        let (_d, s) = store();
        s.record_injection("orch", "[from w1] a message from long ago", 1000).unwrap();
        s.prune_prompts(1000 + 24 * 3600 + 600).unwrap();
        assert!(s.injected_by_ninox("orch", "[from w1] a message from long ago", 1000, 60).unwrap());
        s.prune_prompts(1000 + INJECTION_RETENTION_SECS + 1).unwrap();
        assert!(!s.injected_by_ninox("orch", "[from w1] a message from long ago", 1000, 60).unwrap());
    }

    #[test]
    fn a_prompt_anchors_grants_once_all_or_nothing() {
        let (_d, s) = store();
        let p = prompt("p1", "orch", "yes go ahead and push", 100);
        assert!(s.insert_grants_for_anchor(&p, &[grant("a", "w1", GrantState::Active, 1000), grant("b", "w2", GrantState::Active, 1000)]).unwrap());
        assert!(s.anchor_consumed("p1").unwrap());
        assert!(!s.insert_grants_for_anchor(&p, &[grant("c", "w3", GrantState::Active, 1000)]).unwrap(), "second forward refused");
        assert!(s.get_grant("c").unwrap().is_none());
        // a failing insert (duplicate grant id) rolls the whole forward back
        let p2 = prompt("p2", "orch", "another approval for you", 100);
        let dup = [grant("x", "w1", GrantState::Active, 1000), grant("x", "w2", GrantState::Active, 1000)];
        assert!(s.insert_grants_for_anchor(&p2, &dup).is_err());
        assert!(!s.anchor_consumed("p2").unwrap());
        assert!(s.get_user_prompt("p2").unwrap().is_none(), "the anchor row rolled back too");
    }

    #[test]
    fn active_grants_excludes_expired_revoked_and_other_workers() {
        let (_d, s) = store();
        s.insert_grant(&Grant { user_prompt_id: "live".into(), ..grant("live", "w1", GrantState::Active, 1_000) }).unwrap();
        s.insert_grant(&Grant { user_prompt_id: "past".into(), ..grant("past", "w1", GrantState::Active, 150) }).unwrap();
        s.insert_grant(&Grant { user_prompt_id: "rev".into(), ..grant("rev", "w1", GrantState::Revoked, 1_000) }).unwrap();
        s.insert_grant(&Grant { user_prompt_id: "exp".into(), ..grant("exp", "w1", GrantState::Expired, 1_000) }).unwrap();
        s.insert_grant(&Grant { user_prompt_id: "other".into(), ..grant("other", "w2", GrantState::Active, 1_000) }).unwrap();
        let ids: Vec<_> = s.active_grants_for_worker("w1", 200).unwrap().into_iter().map(|g| g.id).collect();
        assert_eq!(ids, ["live"]);
    }

    #[test]
    fn set_grant_state_only_moves_active_grants() {
        let (_d, s) = store();
        s.insert_grant(&grant("g", "w1", GrantState::Active, 1_000)).unwrap();
        assert!(s.set_grant_state("g", GrantState::Revoked).unwrap());
        assert!(!s.set_grant_state("g", GrantState::Expired).unwrap());
        assert_eq!(s.get_grant("g").unwrap().unwrap().state, GrantState::Revoked);
    }

    #[test]
    fn unknown_state_string_never_reads_as_active() {
        assert_eq!(GrantState::parse("???"), GrantState::Expired);
    }

    #[test]
    fn grant_uses_are_counted_per_grant() {
        let (_d, s) = store();
        for gid in ["a", "a", "b"] {
            s.record_grant_use(&GrantUse {
                grant_id: gid.into(),
                tool: "Bash".into(),
                input_summary: "git push origin x".into(),
                used_at: 1,
                answered_open_dialog: false,
            })
            .unwrap();
        }
        assert_eq!(s.grant_use_count("a").unwrap(), 2);
    }

    #[test]
    fn hook_open_of_unmigrated_db_reports_schema_missing() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("ninox.db");
        Connection::open(&path).unwrap().execute("CREATE TABLE unrelated (x INTEGER)", []).unwrap();
        let store = Store::open_for_hook(&path).unwrap().unwrap();
        let err = store.get_user_prompt("p").unwrap_err();
        assert!(super::super::is_schema_missing(&err), "{err}");
    }

    #[test]
    fn injection_retention_covers_the_quote_lookback_plus_the_match_window() {
        const { assert!(INJECTION_RETENTION_SECS >= 24 * 3600 + 30 * 60) };
    }

    #[test]
    fn recording_an_injection_prunes_stale_ones_without_a_scheduled_job() {
        let (_d, s) = store();
        s.record_injection("orch", "old injected text here", 1000).unwrap();
        s.record_injection("orch", "fresh injected text here", 1000 + INJECTION_RETENTION_SECS + 1).unwrap();
        assert!(!s.injected_by_ninox("orch", "old injected text here", 1000, 10).unwrap());
        assert!(s.injected_by_ninox("orch", "fresh injected text here", 1000 + INJECTION_RETENTION_SECS + 1, 10).unwrap());
    }

    #[test]
    fn the_database_itself_refuses_a_second_grant_for_one_prompt_and_worker() {
        let (_d, s) = store();
        let p = prompt("u1", "orch", "go ahead and push it", 10);
        let g = |id: &str| Grant {
            id: id.into(), orchestrator_id: "orch".into(), worker_id: "w1".into(), user_prompt_id: "u1".into(),
            quote: "go ahead and push it".into(), preceding_question: None, allow_patterns: vec![], note: None,
            created_at: 10, state: GrantState::Active, expires_at: 100,
        };
        assert!(s.insert_grants_for_anchor(&p, &[g("a")]).unwrap());
        assert!(s.insert_grant(&g("b")).is_err());
    }
}
