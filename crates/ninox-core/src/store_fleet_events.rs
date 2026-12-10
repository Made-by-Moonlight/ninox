//! The fleet event log: an append-only history of what landed and what
//! broke, kept for `FLEET_EVENTS_RETENTION_MS`.

use super::Store;
use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension, ToSql};
use serde::{Deserialize, Serialize};

pub const FLEET_EVENTS_RETENTION_MS: i64 = 30 * 24 * 60 * 60 * 1000;

/// What a `fleet_events` row records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FleetEventKind {
    StepDone,
    PrMerged,
    PrCiFailed,
    PrChecksPassing,
    PrConflict,
    PrReview,
    Completed,
    NeedsYou,
    Unblocked,
    Spawned,
    Killed,
    TaskTransition,
    TaskStalled,
}

impl FleetEventKind {
    pub const ALL: [FleetEventKind; 13] = [
        Self::StepDone,
        Self::PrMerged,
        Self::PrCiFailed,
        Self::PrChecksPassing,
        Self::PrConflict,
        Self::PrReview,
        Self::Completed,
        Self::NeedsYou,
        Self::Unblocked,
        Self::Spawned,
        Self::Killed,
        Self::TaskTransition,
        Self::TaskStalled,
    ];

    /// Kinds that overwrite one another as a session's last known state, so an
    /// event repeating the latest of its family is a re-read, not a
    /// transition. `None` for kinds that are discrete occurrences (a spawn, a
    /// completion, a step) and always log.
    fn state_family(self) -> Option<Vec<FleetEventKind>> {
        use FleetEventKind::*;
        match self {
            PrCiFailed | PrChecksPassing | PrConflict | PrMerged => Some(vec![PrCiFailed, PrChecksPassing, PrConflict, PrMerged]),
            NeedsYou | Unblocked => Some(vec![NeedsYou, Unblocked]),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::StepDone => "step_done",
            Self::PrMerged => "pr_merged",
            Self::PrCiFailed => "pr_ci_failed",
            Self::PrChecksPassing => "pr_checks_passing",
            Self::PrConflict => "pr_conflict",
            Self::PrReview => "pr_review",
            Self::Completed => "completed",
            Self::NeedsYou => "needs_you",
            Self::Unblocked => "unblocked",
            Self::Spawned => "spawned",
            Self::Killed => "killed",
            Self::TaskTransition => "task_transition",
            Self::TaskStalled => "task_stalled",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == s)
    }
}

/// An event to record; `at` is stamped by the caller so tests are deterministic.
#[derive(Debug, Clone)]
pub struct NewFleetEvent {
    pub at: i64,
    pub session_id: String,
    pub orchestrator_id: Option<String>,
    pub kind: FleetEventKind,
    pub summary: String,
    /// PR number, task text or report path; empty when the kind has none.
    pub reference: String,
    /// Kind-specific JSON, e.g. `completed`'s evidence and worker type.
    pub detail: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FleetEvent {
    pub id: i64,
    pub at: i64,
    pub session_id: String,
    pub orchestrator_id: Option<String>,
    pub kind: FleetEventKind,
    pub summary: String,
    #[serde(rename = "ref")]
    pub reference: String,
    pub detail: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Default)]
pub struct FleetEventQuery {
    pub since: Option<i64>,
    pub kinds: Vec<FleetEventKind>,
    pub orchestrator_id: Option<String>,
    pub session_id: Option<String>,
    /// Only rows with a larger id: lets a reconnecting client resume without gaps.
    pub after_id: Option<i64>,
    /// Oldest first instead of newest first.
    pub oldest_first: bool,
    pub limit: Option<usize>,
}

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS fleet_events (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            at INTEGER NOT NULL,
            session_id TEXT NOT NULL,
            orchestrator_id TEXT,
            kind TEXT NOT NULL,
            summary TEXT NOT NULL,
            ref TEXT NOT NULL DEFAULT '',
            detail TEXT
        );
        CREATE INDEX IF NOT EXISTS fleet_events_at ON fleet_events (at);
        CREATE INDEX IF NOT EXISTS fleet_events_session_ref ON fleet_events (session_id, ref, id);",
    )?;
    Ok(())
}

/// Appends `ev`. A state-like kind (see `FleetEventKind::state_family`) is
/// skipped when the latest event of its family for the same session and ref is
/// identical (same kind and summary), which is a re-read of a state already
/// logged; returns `None` then.
pub(super) fn insert_fleet_event(conn: &Connection, ev: &NewFleetEvent) -> Result<Option<FleetEvent>> {
    if let Some(family) = ev.kind.state_family() {
        let family = family.iter().map(|k| format!("'{}'", k.as_str())).collect::<Vec<_>>().join(",");
        let last: Option<(String, String)> = conn
            .query_row(
                &format!(
                    "SELECT kind, summary FROM fleet_events WHERE session_id = ?1 AND ref = ?2
                     AND kind IN ({family}) ORDER BY id DESC LIMIT 1"
                ),
                params![ev.session_id, ev.reference],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if last.is_some_and(|(k, s)| k == ev.kind.as_str() && s == ev.summary) {
            return Ok(None);
        }
    }
    let detail = ev.detail.as_ref().map(|d| d.to_string());
    conn.execute(
        "INSERT INTO fleet_events (at, session_id, orchestrator_id, kind, summary, ref, detail)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![ev.at, ev.session_id, ev.orchestrator_id, ev.kind.as_str(), ev.summary, ev.reference, detail],
    )?;
    Ok(Some(FleetEvent {
        id: conn.last_insert_rowid(),
        at: ev.at,
        session_id: ev.session_id.clone(),
        orchestrator_id: ev.orchestrator_id.clone(),
        kind: ev.kind,
        summary: ev.summary.clone(),
        reference: ev.reference.clone(),
        detail: ev.detail.clone(),
    }))
}


impl Store {
    /// See [`insert_fleet_event`].
    pub fn record_fleet_event(&self, ev: &NewFleetEvent) -> Result<Option<FleetEvent>> {
        insert_fleet_event(&self.conn.lock().unwrap(), ev)
    }

    /// Newest first.
    pub fn query_fleet_events(&self, q: &FleetEventQuery) -> Result<Vec<FleetEvent>> {
        let mut sql = String::from(
            "SELECT id, at, session_id, orchestrator_id, kind, summary, ref, detail
             FROM fleet_events WHERE 1=1",
        );
        let mut args: Vec<Box<dyn ToSql>> = Vec::new();
        if let Some(after) = q.after_id {
            sql.push_str(" AND id > ?");
            args.push(Box::new(after));
        }
        if let Some(since) = q.since {
            sql.push_str(" AND at >= ?");
            args.push(Box::new(since));
        }
        if !q.kinds.is_empty() {
            sql.push_str(&format!(" AND kind IN ({})", vec!["?"; q.kinds.len()].join(",")));
            for k in &q.kinds {
                args.push(Box::new(k.as_str()));
            }
        }
        if let Some(o) = &q.orchestrator_id {
            sql.push_str(" AND orchestrator_id = ?");
            args.push(Box::new(o.clone()));
        }
        if let Some(s) = &q.session_id {
            sql.push_str(" AND session_id = ?");
            args.push(Box::new(s.clone()));
        }
        sql.push_str(if q.oldest_first { " ORDER BY id ASC LIMIT ?" } else { " ORDER BY id DESC LIMIT ?" });
        args.push(Box::new(q.limit.unwrap_or(100).min(1000) as i64));
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(args.iter().map(|a| a.as_ref())), |r| {
            let kind: String = r.get(4)?;
            let detail: Option<String> = r.get(7)?;
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, kind, r.get(5)?, r.get(6)?, detail))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, at, session_id, orchestrator_id, kind, summary, reference, detail): (
                i64, i64, String, Option<String>, String, String, String, Option<String>,
            ) = row?;
            let Some(kind) = FleetEventKind::parse(&kind) else { continue };
            out.push(FleetEvent {
                id, at, session_id, orchestrator_id, kind, summary, reference,
                detail: detail.and_then(|d| serde_json::from_str(&d).ok()),
            });
        }
        Ok(out)
    }

    /// Rows with `id > after`, oldest first; what the SSE tailer forwards.
    pub fn fleet_events_after(&self, after: i64, limit: usize) -> Result<Vec<FleetEvent>> {
        self.query_fleet_events(&FleetEventQuery {
            after_id: Some(after),
            oldest_first: true,
            limit: Some(limit),
            ..Default::default()
        })
    }

    /// Id of the newest event, or 0 when the log is empty.
    pub fn max_fleet_event_id(&self) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.query_row("SELECT COALESCE(MAX(id), 0) FROM fleet_events", [], |r| r.get(0))?)
    }

    /// Deletes events older than the retention window; returns rows removed.
    pub fn prune_fleet_events(&self, now: i64) -> Result<usize> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute("DELETE FROM fleet_events WHERE at < ?1", [now - FLEET_EVENTS_RETENTION_MS])?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> Store {
        let _iso = crate::test_isolation::isolate();
        Store::open(std::path::Path::new(":memory:")).unwrap()
    }

    fn ev(at: i64, session: &str, kind: FleetEventKind, summary: &str, r: &str) -> NewFleetEvent {
        NewFleetEvent {
            at, session_id: session.into(), orchestrator_id: Some("orch".into()),
            kind, summary: summary.into(), reference: r.into(), detail: None,
        }
    }

    #[test]
    fn identical_latest_event_is_suppressed_but_a_real_transition_is_not() {
        let s = store();
        let fail = ev(1, "w1", FleetEventKind::PrCiFailed, "CI failed", "12");
        assert!(s.record_fleet_event(&fail).unwrap().is_some());
        assert!(s.record_fleet_event(&fail).unwrap().is_none());
        let pass = ev(2, "w1", FleetEventKind::PrChecksPassing, "checks passing", "12");
        assert!(s.record_fleet_event(&pass).unwrap().is_some());
        assert!(s.record_fleet_event(&fail).unwrap().is_some(), "fail again after passing is a new transition");
        assert_eq!(s.query_fleet_events(&Default::default()).unwrap().len(), 3);
    }

    #[test]
    fn discrete_occurrences_always_log_even_when_identical() {
        let s = store();
        for kind in [FleetEventKind::Spawned, FleetEventKind::Completed, FleetEventKind::Killed, FleetEventKind::StepDone] {
            let e = ev(1, "w1", kind, "same", "");
            assert!(s.record_fleet_event(&e).unwrap().is_some());
            assert!(s.record_fleet_event(&e).unwrap().is_some(), "{kind:?} is not a state");
        }
    }

    #[test]
    fn unrelated_kinds_between_re_reads_do_not_defeat_suppression() {
        let s = store();
        let fail = ev(1, "w1", FleetEventKind::PrCiFailed, "CI failed", "12");
        s.record_fleet_event(&fail).unwrap();
        s.record_fleet_event(&ev(2, "w1", FleetEventKind::PrReview, "comment", "12")).unwrap();
        assert!(s.record_fleet_event(&fail).unwrap().is_none());
    }

    #[test]
    fn query_filters_and_orders_newest_first() {
        let s = store();
        s.record_fleet_event(&ev(10, "w1", FleetEventKind::Spawned, "spawned", "")).unwrap();
        s.record_fleet_event(&ev(20, "w2", FleetEventKind::PrMerged, "merged", "3")).unwrap();
        let mut other = ev(30, "w3", FleetEventKind::PrMerged, "merged", "4");
        other.orchestrator_id = Some("other".into());
        s.record_fleet_event(&other).unwrap();
        let all = s.query_fleet_events(&Default::default()).unwrap();
        assert_eq!(all.iter().map(|e| e.at).collect::<Vec<_>>(), [30, 20, 10]);
        let q = FleetEventQuery { kinds: vec![FleetEventKind::PrMerged], orchestrator_id: Some("orch".into()), ..Default::default() };
        assert_eq!(s.query_fleet_events(&q).unwrap().len(), 1);
        let q = FleetEventQuery { since: Some(15), limit: Some(1), ..Default::default() };
        assert_eq!(s.query_fleet_events(&q).unwrap()[0].at, 30);
    }

    #[test]
    fn events_after_an_id_come_oldest_first_without_skipping() {
        let s = store();
        for i in 0..5 {
            s.record_fleet_event(&ev(i, "w1", FleetEventKind::StepDone, &format!("step {i}"), &i.to_string())).unwrap();
        }
        assert_eq!(s.max_fleet_event_id().unwrap(), 5);
        let page = s.fleet_events_after(1, 2).unwrap();
        assert_eq!(page.iter().map(|e| e.id).collect::<Vec<_>>(), [2, 3]);
        assert_eq!(s.fleet_events_after(5, 10).unwrap().len(), 0);
    }

    #[test]
    fn prune_drops_only_events_past_retention() {
        let s = store();
        let now = FLEET_EVENTS_RETENTION_MS * 2;
        s.record_fleet_event(&ev(now - FLEET_EVENTS_RETENTION_MS - 1, "w1", FleetEventKind::Spawned, "old", "")).unwrap();
        s.record_fleet_event(&ev(now - FLEET_EVENTS_RETENTION_MS + 1, "w2", FleetEventKind::Spawned, "new", "")).unwrap();
        assert_eq!(s.prune_fleet_events(now).unwrap(), 1);
        let left = s.query_fleet_events(&Default::default()).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].summary, "new");
    }

    #[test]
    fn cursor_and_events_commit_together_or_not_at_all() {
        use crate::pr_events::PrCursor;
        use crate::store::CursorKey;
        let s = store();
        let key = CursorKey { subscriber: "w1".into(), repo: "o/r".into(), number: 7 };
        let cursor = PrCursor { initialized: true, ..Default::default() };
        let row = |summary: &str| ev(1, "w1", FleetEventKind::PrReview, summary, "7");

        s.save_pr_event_cursor_with_fleet_events(&key, &cursor, 1, &[row("a"), row("b")]).unwrap();
        assert!(s.load_pr_event_cursor(&key).unwrap().is_some());
        assert_eq!(s.query_fleet_events(&Default::default()).unwrap().len(), 2);

        let key2 = CursorKey { number: 8, ..key.clone() };
        s.conn.lock().unwrap().execute("DROP TABLE fleet_events", []).unwrap();
        assert!(s.save_pr_event_cursor_with_fleet_events(&key2, &cursor, 2, &[row("c")]).is_err());
        assert!(s.load_pr_event_cursor(&key2).unwrap().is_none(), "a failed log must not advance the cursor");
    }

    #[test]
    fn kind_strings_round_trip() {
        for k in FleetEventKind::ALL {
            assert_eq!(FleetEventKind::parse(k.as_str()), Some(k));
            assert_eq!(serde_json::to_string(&k).unwrap(), format!("\"{}\"", k.as_str()));
        }
    }
}
