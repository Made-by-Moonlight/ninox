//! Archiving a fleet: hide an orchestrator and its workers from the main
//! views without deleting anything. A tree with live sessions is archived
//! only when the caller asked to stop them; every row, transcript, plan and
//! worktree record stays so the fleet can be read later or revived.

use super::Engine;
use crate::types::{Session, SessionStatus};

/// What archiving an orchestrator's tree would touch, read before acting so
/// the user confirms exactly what stops.
#[derive(Debug, Clone, Default)]
pub struct ArchivePlan {
    pub orchestrator_id:   String,
    pub orchestrator_name: String,
    /// Sessions in the tree (the orchestrator included) that would stop.
    pub live:              Vec<Session>,
    /// `(session id, PR)` for every PR in the tree that is still open.
    pub open_prs:          Vec<(String, crate::session_prs::SessionPr)>,
    /// Sessions waiting in the spawn queue; archiving cancels them.
    pub queued:            Vec<String>,
}

impl ArchivePlan {
    pub fn needs_stop(&self) -> bool {
        !self.live.is_empty() || !self.queued.is_empty()
    }
}

/// Why an archive did not happen.
#[derive(Debug)]
pub enum ArchiveError {
    NotAnOrchestrator(String),
    AlreadyArchived(String),
    /// Live sessions and `stop` was not set.
    NeedsStop(ArchivePlan),
    Other(anyhow::Error),
}

impl std::fmt::Display for ArchiveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAnOrchestrator(id) => write!(f, "no orchestrator named {id}"),
            Self::AlreadyArchived(id) => write!(f, "{id} is already archived"),
            Self::NeedsStop(p) => write!(
                f,
                "{} still has {} live session(s); archiving stops them — confirm to stop and archive",
                p.orchestrator_id,
                p.live.len() + p.queued.len(),
            ),
            Self::Other(e) => write!(f, "{e:#}"),
        }
    }
}

impl std::error::Error for ArchiveError {}

impl From<anyhow::Error> for ArchiveError {
    fn from(e: anyhow::Error) -> Self {
        Self::Other(e)
    }
}

impl Engine {
    pub fn plan_archive(&self, orchestrator_id: &str) -> Result<ArchivePlan, ArchiveError> {
        if !self.store.is_orchestrator(orchestrator_id)? {
            return Err(ArchiveError::NotAnOrchestrator(orchestrator_id.to_string()));
        }
        let tree = self.store.tree_sessions(orchestrator_id)?;
        let orchestrator_name = tree
            .iter()
            .find(|s| s.id == orchestrator_id)
            .map(|s| s.name.clone())
            .unwrap_or_else(|| orchestrator_id.to_string());
        let tree_ids: std::collections::HashSet<&str> = tree.iter().map(|s| s.id.as_str()).collect();
        let queued = self
            .store
            .list_queue()?
            .into_iter()
            .filter(|e| tree_ids.contains(e.id.as_str()) || e.session.orchestrator_id.as_deref().is_some_and(|o| tree_ids.contains(o)))
            .map(|e| e.id)
            .collect();
        let open_prs = crate::session_prs::for_sessions(&self.store, tree.iter())
            .into_iter()
            .flat_map(|(id, prs)| prs.into_iter().filter(|p| p.is_open()).map(move |p| (id.clone(), p)))
            .collect();
        Ok(ArchivePlan {
            orchestrator_id: orchestrator_id.to_string(),
            orchestrator_name,
            live: tree.iter().filter(|s| !s.status.is_terminal() && s.status != SessionStatus::Queued).cloned().collect(),
            open_prs,
            queued,
        })
    }

    /// Archives the tree and returns the ids it stopped. Workers stop before
    /// the orchestrator. The flag is set first so nothing the stop emits
    /// reaches the user as a notification.
    pub async fn archive_orchestrator(&self, orchestrator_id: &str, stop: bool, now: i64) -> Result<Vec<String>, ArchiveError> {
        if self.store.orchestrator_archived_at(orchestrator_id)?.is_some() {
            return Err(ArchiveError::AlreadyArchived(orchestrator_id.to_string()));
        }
        let plan = self.plan_archive(orchestrator_id)?;
        if plan.needs_stop() && !stop {
            return Err(ArchiveError::NeedsStop(plan));
        }
        self.store.archive_orchestrator(orchestrator_id, now)?;
        for o in self.store.tree_sessions(orchestrator_id)?.iter().filter(|s| self.store.is_orchestrator(&s.id).unwrap_or(false)) {
            self.cancel_queued_under(&o.id);
        }
        let mut stopped = Vec::new();
        // Workers first, then sub-orchestrators, the root last.
        let rank = |s: &Session| {
            if s.id == orchestrator_id { 2 } else if self.store.is_orchestrator(&s.id).unwrap_or(false) { 1 } else { 0 }
        };
        let mut order: Vec<&Session> = plan.live.iter().collect();
        order.sort_by_key(|s| rank(s));
        for s in order {
            self.terminate_session(&s.id).await?;
            stopped.push(s.id.clone());
        }
        // An Interrupted worker is resumable and has a restore record: a later
        // revive must not hand it to fleet recovery, so it is stopped for good.
        for s in self.store.tree_sessions(orchestrator_id)?.into_iter().filter(|s| s.status == SessionStatus::Interrupted) {
            self.store.set_session_status(&s.id, &SessionStatus::Terminated, Some(now))?;
            self.store.clear_interruption(&s.id)?;
            // `Interrupted` is terminal to `upsert_session`, which therefore
            // never logs this kill; `set_session_status` bypasses it anyway.
            self.log_killed(&s.id, "Archived while Interrupted");
        }
        Ok(stopped)
    }

    pub fn unarchive_orchestrator(&self, orchestrator_id: &str) -> Result<(), ArchiveError> {
        if !self.store.is_orchestrator(orchestrator_id)? {
            return Err(ArchiveError::NotAnOrchestrator(orchestrator_id.to_string()));
        }
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0);
        self.store.unarchive_orchestrator(orchestrator_id, now)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests_support {
    use super::*;
    use crate::store::Store;
    use crate::types::Orchestrator;
    use std::sync::Arc;

    pub fn row(id: &str, orch: Option<&str>, status: SessionStatus) -> Session {
        Session {
            id: id.into(), orchestrator_id: orch.map(str::to_string), name: id.into(),
            repo: String::new(), status, agent_type: "claude-code".into(), cost_usd: 0.0,
            started_at: 1, pr_number: None, pr_id: None, workspace_path: None,
            pid: None, model: None, observed_model: None, context_tokens: None, brain_reads: Vec::new(), brain_write: None,
            context_used_pct: None, context_total_tokens: None, context_window_size: None,
            claude_session_id: None, summary: None, terminal_at: None, gate_status: None, merged_at: None,
            activity: Default::default(), activity_note: None, activity_since: None,
            machine_id: None, worker_type: None, success_criteria: Vec::new(), completion_outcome: None,
            self_completed_at: None, cleanup_result: None, cleanup_at: None,
        }
    }

    pub fn fixture(statuses: &[(&str, SessionStatus)]) -> (Arc<Store>, Arc<Engine>) {
        let dir = tempfile::tempdir().unwrap().keep();
        let store = Arc::new(Store::open(dir.join("t.db")).unwrap());
        store.upsert_orchestrator(&Orchestrator { id: "o".into(), name: "o".into(), created_at: 1 }).unwrap();
        store.upsert_session(&row("o", None, SessionStatus::Terminated)).unwrap();
        for (id, st) in statuses {
            store.upsert_session(&row(id, Some("o"), st.clone())).unwrap();
        }
        let engine = Engine::new(store.clone());
        (store, engine)
    }
}

#[cfg(test)]
mod tests {
    use super::tests_support::*;
    use super::*;
    use crate::events::Event;
    use crate::types::{Notification, NotificationKind};

    #[tokio::test]
    async fn a_finished_tree_archives_without_stop_and_keeps_every_row() {
        let (store, engine) = fixture(&[("a", SessionStatus::Done), ("b", SessionStatus::Terminated)]);
        let stopped = engine.archive_orchestrator("o", false, 42).await.unwrap();
        assert!(stopped.is_empty());
        assert_eq!(store.orchestrator_archived_at("o").unwrap(), Some(42));
        assert_eq!(store.list_sessions().unwrap().len(), 3, "archive deletes nothing");
    }

    #[tokio::test]
    async fn archiving_stops_interrupted_workers_and_drops_their_restore_record() {
        let (store, engine) = fixture(&[("a", SessionStatus::Interrupted)]);
        store.record_interruption("a", 5, &SessionStatus::Working, None).unwrap();
        engine.archive_orchestrator("o", true, 9).await.unwrap();
        assert_eq!(store.get_session("a").unwrap().unwrap().status, SessionStatus::Terminated);
        engine.unarchive_orchestrator("o").unwrap();
        assert_eq!(store.get_session("a").unwrap().unwrap().status, SessionStatus::Terminated, "revive never restores workers");
    }

    #[tokio::test]
    async fn archiving_logs_one_killed_event_per_stopped_worker_interrupted_or_live() {
        let (store, engine) = fixture(&[("int", SessionStatus::Interrupted), ("live", SessionStatus::Working)]);
        store.record_interruption("int", 5, &SessionStatus::Working, None).unwrap();
        engine.archive_orchestrator("o", true, 9).await.unwrap();
        let mut killed: Vec<String> = store.query_fleet_events(&Default::default()).unwrap().into_iter()
            .filter(|e| e.kind == crate::store::FleetEventKind::Killed).map(|e| e.session_id).collect();
        killed.sort();
        assert_eq!(killed, ["int", "live"], "each worker logged once, the interrupted one included");
    }

    #[tokio::test]
    async fn live_sessions_need_stop_and_the_plan_lists_them() {
        let (store, engine) = fixture(&[("a", SessionStatus::Working), ("b", SessionStatus::Done)]);
        let Err(ArchiveError::NeedsStop(plan)) = engine.archive_orchestrator("o", false, 1).await else {
            panic!("expected NeedsStop");
        };
        assert_eq!(plan.live.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), ["a"]);
        assert_eq!(store.orchestrator_archived_at("o").unwrap(), None, "nothing happened");
        assert_eq!(store.get_session("a").unwrap().unwrap().status, SessionStatus::Working);

        let stopped = engine.archive_orchestrator("o", true, 2).await.unwrap();
        assert_eq!(stopped, ["a"]);
        assert_eq!(store.get_session("a").unwrap().unwrap().status, SessionStatus::Terminated);
        assert_eq!(store.orchestrator_archived_at("o").unwrap(), Some(2));
    }

    #[tokio::test]
    async fn unarchive_restores_the_flag_and_double_archive_is_refused() {
        let (store, engine) = fixture(&[]);
        engine.archive_orchestrator("o", false, 1).await.unwrap();
        assert!(matches!(engine.archive_orchestrator("o", false, 2).await, Err(ArchiveError::AlreadyArchived(_))));
        engine.unarchive_orchestrator("o").unwrap();
        assert_eq!(store.orchestrator_archived_at("o").unwrap(), None);
        assert!(matches!(engine.plan_archive("ghost"), Err(ArchiveError::NotAnOrchestrator(_))));
    }

    #[tokio::test]
    async fn reaping_an_archived_orchestrator_touches_nothing() {
        use crate::events::ReapSelection;
        let (store, engine) = fixture(&[("a", SessionStatus::Done)]);
        engine.archive_orchestrator("o", false, 1).await.unwrap();
        let out = engine.reap_workers("o", ReapSelection::All, true).await.unwrap();
        assert!(out.is_empty());
        assert!(store.get_session("a").unwrap().is_some());
    }

    /// A sub-orchestrator and its workers are part of the parent's tree.
    #[tokio::test]
    async fn archiving_covers_sub_orchestrators_and_their_workers() {
        use crate::fleet::snapshot::{FleetSnapshot, NoProbe};
        use crate::types::Orchestrator;
        let (store, engine) = fixture(&[("w", SessionStatus::Working)]);
        store.upsert_orchestrator(&Orchestrator { id: "sub".into(), name: "sub".into(), created_at: 2 }).unwrap();
        store.upsert_session(&row("sub", Some("o"), SessionStatus::Working)).unwrap();
        store.upsert_session(&row("sub-w", Some("sub"), SessionStatus::Working)).unwrap();
        store.upsert_session(&row("other-w", None, SessionStatus::Working)).unwrap();

        let plan = engine.plan_archive("o").unwrap();
        let mut live: Vec<_> = plan.live.iter().map(|s| s.id.as_str()).collect();
        live.sort();
        assert_eq!(live, ["sub", "sub-w", "w"], "every live descendant is listed");

        let stopped = engine.archive_orchestrator("o", true, 9).await.unwrap();
        assert_eq!(stopped.last().map(String::as_str), Some("sub"), "workers stop before the sub-orchestrator");
        assert_eq!(stopped.len(), 3);
        for id in ["w", "sub", "sub-w"] {
            assert_eq!(store.get_session(id).unwrap().unwrap().status, SessionStatus::Terminated, "{id} stopped");
            assert!(store.is_archived_session(id).unwrap(), "{id} is hidden with the tree");
        }
        assert!(!store.is_archived_session("other-w").unwrap());
        assert_eq!(store.running_session_count(None).unwrap(), 1, "only the unrelated worker holds a slot");

        let reg = crate::config::AppConfig::default().registry();
        let dir = tempfile::tempdir().unwrap();
        let snap = FleetSnapshot::load(&store, &reg, &NoProbe, dir.path(), 1).unwrap();
        assert_eq!(snap.members.iter().map(|m| m.id()).collect::<Vec<_>>(), ["other-w"]);

        assert!(engine.reap_workers("sub", crate::events::ReapSelection::All, true).await.unwrap().is_empty());

        engine.unarchive_orchestrator("o").unwrap();
        assert!(!store.is_archived_session("sub-w").unwrap());
        assert!(store.unarchived_floors().unwrap().contains_key("sub-w"), "the whole tree restarts its retention clock");
    }

    #[tokio::test]
    async fn notifications_for_an_archived_tree_are_dropped_and_others_persist() {
        let (store, engine) = fixture(&[("a", SessionStatus::Done)]);
        store.upsert_session(&row("other", None, SessionStatus::Working)).unwrap();
        engine.archive_orchestrator("o", false, 1).await.unwrap();
        let note = |id: &str, session: &str| Notification {
            id: id.into(), kind: NotificationKind::WorkerDone, title: String::new(), body: String::new(),
            session_id: Some(session.into()), created_at: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64,
        };
        let mut rx = engine.subscribe();
        engine.emit(Event::Notification(note("n-archived", "a")));
        engine.emit(Event::Notification(note("n-live", "other")));
        let Event::Notification(got) = rx.recv().await.unwrap() else { panic!("expected a notification") };
        assert_eq!(got.id, "n-live", "the archived worker's notification never reached subscribers");
        let kept: Vec<_> = store.undismissed_notifications().unwrap().into_iter().map(|n| n.notification.id).collect();
        assert_eq!(kept, ["n-live"]);
    }

    #[tokio::test]
    async fn system_messages_to_an_archived_session_are_suppressed() {
        use crate::messaging::{deliver_system_message, DeliveryStatus};
        use crate::types::MessageKind;
        let (store, engine) = fixture(&[("a", SessionStatus::Done)]);
        engine.archive_orchestrator("o", false, 1).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let receipt = deliver_system_message(
            &store, dir.path(), "o", "worker a merged", crate::config::SendMechanism::default(), MessageKind::System,
        ).await.unwrap();
        assert!(matches!(receipt.status, DeliveryStatus::Suppressed { .. }), "{receipt}");
    }
}

#[cfg(test)]
mod hidden_from_tests {
    use super::tests_support::*;
    use crate::fleet::snapshot::{FleetSnapshot, NoProbe};
    use crate::types::SessionStatus;

    #[tokio::test]
    async fn an_archived_tree_leaves_the_snapshot_and_the_session_limit_count() {
        let (store, engine) = fixture(&[("a", SessionStatus::Working)]);
        store.upsert_session(&row("solo", None, SessionStatus::Working)).unwrap();
        let reg = crate::config::AppConfig::default().registry();
        let dir = tempfile::tempdir().unwrap();
        let before = FleetSnapshot::load(&store, &reg, &NoProbe, dir.path(), 1).unwrap();
        assert!(before.member("a").is_some());
        assert_eq!(store.running_session_count(None).unwrap(), 2);

        // A tree archived while still live (a half-finished stop) must not hold a slot either.
        store.archive_orchestrator("o", 5).unwrap();
        let after = FleetSnapshot::load(&store, &reg, &NoProbe, dir.path(), 1).unwrap();
        let ids: Vec<_> = after.members.iter().map(|m| m.id().to_string()).collect();
        assert_eq!(ids, ["solo"]);
        assert_eq!(store.running_session_count(None).unwrap(), 1);

        engine.unarchive_orchestrator("o").unwrap();
        let back = FleetSnapshot::load(&store, &reg, &NoProbe, dir.path(), 1).unwrap();
        assert!(back.member("a").is_some() && back.member("o").is_some());
    }
}
