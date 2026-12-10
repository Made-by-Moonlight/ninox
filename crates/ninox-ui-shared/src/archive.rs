//! Archive and revive for orchestrator fleets, shared by the CLI, the GUI
//! and the TUI. The archive itself is `Engine::archive_orchestrator`; this
//! adds the user-facing confirmation text and the revive relaunch.

use std::sync::Arc;

use ninox_core::config::AppConfig;
use ninox_core::events::{ArchiveError, ArchivePlan, Engine};
use ninox_core::store::Store;

use crate::restart::{self, ResumeOutcome};
use crate::spawn_util::relaunch_in_place;

/// Resolves an orchestrator by exact id, else by exact name.
pub fn resolve_orchestrator(store: &Store, reference: &str) -> anyhow::Result<String> {
    let all = store.list_orchestrators()?;
    if all.iter().any(|o| o.id == reference) {
        return Ok(reference.to_string());
    }
    let by_name: Vec<_> = all.iter().filter(|o| o.name == reference).collect();
    match by_name.as_slice() {
        [only] => Ok(only.id.clone()),
        [] => anyhow::bail!("no orchestrator with id or name '{reference}'"),
        many => anyhow::bail!(
            "orchestrator name '{reference}' is ambiguous — use an id: {}",
            many.iter().map(|o| o.id.as_str()).collect::<Vec<_>>().join(", "),
        ),
    }
}

/// What the confirmation shows: what will stop and which PRs are still open.
pub fn describe_plan(plan: &ArchivePlan) -> String {
    let mut out = String::new();
    if plan.needs_stop() {
        out.push_str("Archiving stops these live sessions:\n");
        for s in &plan.live {
            out.push_str(&format!("  {} ({}, {:?})\n", s.id, s.name, s.status));
        }
        for id in &plan.queued {
            out.push_str(&format!("  {id} (waiting in the spawn queue; will be cancelled)\n"));
        }
    }
    if !plan.open_prs.is_empty() {
        out.push_str("Open PRs in this fleet (they stay tracked; nothing is merged or closed):\n");
        for (id, pr) in &plan.open_prs {
            out.push_str(&format!("  {} — {} ({id})\n", pr.label(), pr.title));
        }
    }
    out
}

/// A user-facing message for an archive that did not happen.
pub fn describe_error(e: &ArchiveError) -> String {
    match e {
        ArchiveError::NeedsStop(plan) => format!("{e}\n{}", describe_plan(plan)),
        other => other.to_string(),
    }
}

#[derive(Debug)]
pub enum ReviveOutcome {
    /// Unarchived only: the orchestrator is already live, or revive was asked not to relaunch.
    Unarchived,
    Resumed(Vec<String>),
    /// Over the session limit; the message says where it waits.
    Queued(String),
    /// The harness could not resume, so the orchestrator restarted on a fresh conversation.
    Fresh(Vec<String>),
}

/// Unarchives the orchestrator, then relaunches it in place — resuming its
/// conversation where the harness can. Its workers stay as they are.
pub async fn revive_orchestrator(
    engine: Arc<Engine>,
    id: &str,
    config: &AppConfig,
    stream_pty: bool,
    relaunch: bool,
) -> Result<ReviveOutcome, String> {
    engine.unarchive_orchestrator(id).map_err(|e| e.to_string())?;
    let session = engine.store.get_session(id).map_err(|e| e.to_string())?.ok_or_else(|| format!("{id}: no session row"))?;
    if !relaunch || !session.status.is_terminal() {
        return Ok(ReviveOutcome::Unarchived);
    }
    if restart::can_resume(&session, config) {
        return match restart::resume_gated(engine, session, true, config, stream_pty, false).await? {
            ResumeOutcome::Resumed(argv) => Ok(ReviveOutcome::Resumed(argv)),
            ResumeOutcome::Queued(msg) => Ok(ReviveOutcome::Queued(msg)),
        };
    }
    let req = restart::refile_request(&engine.store, session, true, config, chrono_now_ms())
        .ok_or("no workspace recorded, or the harness cannot relaunch it")?;
    relaunch_in_place(engine, req, config, stream_pty).await.map(ReviveOutcome::Fresh)
}

fn chrono_now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ninox_core::types::{Orchestrator, Session, SessionStatus};
    use std::time::Duration;

    fn row(id: &str, orch: Option<&str>, status: SessionStatus, ws: &str) -> Session {
        Session {
            id: id.into(), orchestrator_id: orch.map(str::to_string), name: id.into(),
            repo: String::new(), status, agent_type: "revive-fake".into(), cost_usd: 0.0,
            started_at: 1, pr_number: None, pr_id: None, workspace_path: Some(ws.into()),
            pid: None, model: None, observed_model: None, context_tokens: None, brain_reads: Vec::new(), brain_write: None,
            context_used_pct: None, context_total_tokens: None, context_window_size: None,
            claude_session_id: Some(format!("uuid-{id}")), summary: None, terminal_at: None, gate_status: None, merged_at: None,
            activity: Default::default(), activity_note: None, activity_since: None,
            machine_id: None, worker_type: None, success_criteria: Vec::new(), completion_outcome: None,
            self_completed_at: None, cleanup_result: None, cleanup_at: None,
        }
    }

    #[test]
    fn resolve_finds_an_orchestrator_by_id_or_name_and_rejects_the_rest() {
        let store = Store::open(tempfile::tempdir().unwrap().keep().join("t.db")).unwrap();
        for (id, name) in [("o-1", "alpha"), ("o-2", "beta"), ("o-3", "beta")] {
            store.upsert_orchestrator(&Orchestrator { id: id.into(), name: name.into(), created_at: 1 }).unwrap();
        }
        assert_eq!(resolve_orchestrator(&store, "o-1").unwrap(), "o-1");
        assert_eq!(resolve_orchestrator(&store, "alpha").unwrap(), "o-1");
        assert!(resolve_orchestrator(&store, "beta").unwrap_err().to_string().contains("ambiguous"));
        assert!(resolve_orchestrator(&store, "nope").is_err());
    }

    /// Revive on the real tmux backend with a stand-in harness: the archived,
    /// stopped orchestrator is unarchived and relaunched in place under its
    /// own id, while its worker stays stopped and archived-with-it history intact.
    #[tokio::test]
    async fn revive_unarchives_and_relaunches_the_orchestrator_but_not_its_workers() {
        let _iso = ninox_core::test_isolation::isolate();
        let store = Arc::new(Store::open(tempfile::tempdir().unwrap().keep().join("t.db")).unwrap());
        let ws = tempfile::tempdir().unwrap();
        let wsp = ws.path().to_str().unwrap();
        let o_id = format!("revive-o-{}", std::process::id());
        let w_id = format!("revive-w-{}", std::process::id());
        let mut config = AppConfig::default();
        config.harnesses.insert("revive-fake".into(), ninox_core::harness::HarnessSpec {
            enabled: true,
            binary: Some("sh".into()),
            resume_args: vec!["-c".into(), "'printf \"❯ \\n\"; exec cat'".into(), "x".into(), "{session_id}".into()],
            ..Default::default()
        });
        store.upsert_orchestrator(&Orchestrator { id: o_id.clone(), name: "o".into(), created_at: 1 }).unwrap();
        store.upsert_session(&row(&o_id, None, SessionStatus::Terminated, wsp)).unwrap();
        store.upsert_session(&row(&w_id, Some(&o_id), SessionStatus::Terminated, wsp)).unwrap();
        store.archive_orchestrator(&o_id, 5).unwrap();

        let engine = Engine::new(store.clone());
        let outcome = revive_orchestrator(engine, &o_id, &config, false, true).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let live = ninox_core::runtime::has_session(&o_id).await;
        let worker_live = ninox_core::runtime::has_session(&w_id).await;
        let _ = ninox_core::tmux::kill_session(&o_id).await;

        assert!(matches!(outcome, Ok(ReviveOutcome::Resumed(_))), "{outcome:?}");
        assert_eq!(store.orchestrator_archived_at(&o_id).unwrap(), None, "unarchived");
        assert!(live, "the orchestrator is running again under its own id");
        assert!(!worker_live, "workers are not revived");
        assert_eq!(store.get_session(&w_id).unwrap().unwrap().status, SessionStatus::Terminated);
    }

    #[tokio::test]
    async fn revive_without_relaunch_only_unarchives() {
        let _iso = ninox_core::test_isolation::isolate();
        let store = Arc::new(Store::open(tempfile::tempdir().unwrap().keep().join("t.db")).unwrap());
        store.upsert_orchestrator(&Orchestrator { id: "o".into(), name: "o".into(), created_at: 1 }).unwrap();
        store.upsert_session(&row("o", None, SessionStatus::Terminated, "/nowhere")).unwrap();
        store.archive_orchestrator("o", 5).unwrap();
        let out = revive_orchestrator(Engine::new(store.clone()), "o", &AppConfig::default(), false, false).await;
        assert!(matches!(out, Ok(ReviveOutcome::Unarchived)), "{out:?}");
        assert_eq!(store.orchestrator_archived_at("o").unwrap(), None);
        assert_eq!(store.get_session("o").unwrap().unwrap().status, SessionStatus::Terminated);
    }
}
