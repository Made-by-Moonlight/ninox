//! Writers for the fleet event log (`store_fleet_events.rs`). Every writer
//! goes through [`emit`], which resolves the session's orchestrator and relies
//! on the store's state-aware dedupe so a re-read of a known state is silent.
//! Writers only touch the database: the daemon's SSE tailer delivers rows
//! written by short-lived processes (hooks, `ninox complete`) too.

use crate::store::{FleetEvent, FleetEventKind, NewFleetEvent, Store};
use crate::pr_events::{PrEvent, PrEventKind};
use anyhow::Result;

/// Logs `kind` for `session_id`; `Ok(None)` when it repeats the last known
/// state.
pub fn emit(
    store: &Store,
    session_id: &str,
    kind: FleetEventKind,
    summary: impl Into<String>,
    reference: impl Into<String>,
    detail: Option<serde_json::Value>,
    now: i64,
) -> Result<Option<FleetEvent>> {
    let orchestrator_id = store.get_session(session_id)?.and_then(|s| s.orchestrator_id);
    store.record_fleet_event(&NewFleetEvent {
        at: now,
        session_id: session_id.to_string(),
        orchestrator_id,
        kind,
        summary: summary.into(),
        reference: reference.into(),
        detail,
    })
}

/// One `step_done` per call; the caller passes only items that newly flipped
/// to completed (`TaskListChange::newly_completed`).
pub fn record_step_done(store: &Store, session_id: &str, step_text: &str, now: i64) -> Result<()> {
    emit(store, session_id, FleetEventKind::StepDone, step_text, step_text, None, now)?;
    Ok(())
}

fn fleet_kind(kind: PrEventKind) -> Option<FleetEventKind> {
    Some(match kind {
        PrEventKind::CiPassed => FleetEventKind::PrChecksPassing,
        PrEventKind::CiFailed => FleetEventKind::PrCiFailed,
        PrEventKind::MergeableConflict => FleetEventKind::PrConflict,
        PrEventKind::Merged => FleetEventKind::PrMerged,
        PrEventKind::ReviewComment | PrEventKind::ReviewApproved | PrEventKind::ChangesRequested => {
            FleetEventKind::PrReview
        }
        _ => return None,
    })
}

/// The fleet-relevant subset of a PR event delivery for the session that owns
/// the PR, ready for `Store::save_pr_event_cursor_with_fleet_events`.
pub fn pr_event_rows(store: &Store, session_id: &str, number: u64, events: &[PrEvent], now: i64) -> Result<Vec<NewFleetEvent>> {
    let orchestrator_id = store.get_session(session_id)?.and_then(|s| s.orchestrator_id);
    Ok(events.iter().filter_map(|e| {
        Some(NewFleetEvent {
            at: now,
            session_id: session_id.to_string(),
            orchestrator_id: orchestrator_id.clone(),
            kind: fleet_kind(e.kind)?,
            summary: format!("PR #{number}: {}", e.detail),
            reference: number.to_string(),
            detail: None,
        })
    }).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pr_events_map_to_fleet_kinds_and_skip_the_rest() {
        let _iso = crate::test_isolation::isolate();
        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        let ev = |kind, d: &str| PrEvent { kind, detail: d.into() };
        let batch = [
            ev(PrEventKind::CiFailed, "test failed"),
            ev(PrEventKind::BehindBase, "behind"),
            ev(PrEventKind::Merged, "merged"),
        ];
        let rows = pr_event_rows(&store, "w1", 7, &batch, 1).unwrap();
        assert_eq!(rows.iter().map(|r| r.kind).collect::<Vec<_>>(), [FleetEventKind::PrCiFailed, FleetEventKind::PrMerged]);
        assert!(rows.iter().all(|r| r.reference == "7"));
    }

    #[test]
    fn step_done_is_logged_per_call() {
        let _iso = crate::test_isolation::isolate();
        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        record_step_done(&store, "w1", "write tests", 1).unwrap();
        record_step_done(&store, "w1", "ship it", 3).unwrap();
        let rows = store.query_fleet_events(&Default::default()).unwrap();
        assert_eq!(rows.iter().map(|e| e.summary.as_str()).collect::<Vec<_>>(), ["ship it", "write tests"]);
    }
}
