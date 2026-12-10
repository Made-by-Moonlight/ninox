use ninox_core::events::{Engine, Event};
use axum::{
    extract::{Query, State},
    response::{
        sse::{Event as SseEvent, KeepAlive, Sse},
        IntoResponse,
    },
    routing::get,
    Router,
};
use futures::StreamExt;
use std::{sync::Arc, time::Duration};
use tokio_stream::wrappers::BroadcastStream;

pub fn events_router(engine: Arc<Engine>) -> Router {
    Router::new().route("/", get(sse_handler)).with_state(engine)
}

/// How often each SSE connection looks for new `fleet_events` rows. Writers
/// include short-lived hook and CLI processes that can't use the in-process
/// broadcast, so the table is the source of truth.
const FLEET_TAIL_POLL: Duration = Duration::from_secs(1);

/// Rows forwarded per poll; a larger backlog drains over the next polls.
const FLEET_TAIL_BATCH: usize = 200;

#[derive(Debug, Default, serde::Deserialize)]
struct SseParams {
    /// Send `fleet_event`s with a larger id than this. A client that read
    /// history passes its `latest_id`, so nothing logged in between is lost;
    /// omitted, only rows logged after the connection opens are sent.
    after_id: Option<i64>,
}

async fn sse_handler(State(engine): State<Arc<Engine>>, Query(params): Query<SseParams>) -> impl IntoResponse {
    let live = BroadcastStream::new(engine.subscribe()).filter_map(|r| async move {
        let data = event_to_json(&r.ok()?)?;
        Some(Ok::<_, std::convert::Infallible>(SseEvent::default().data(data)))
    });
    let stream = futures::stream::select(live, fleet_event_stream(engine.store.clone(), params.after_id));
    Sse::new(stream).keep_alive(KeepAlive::default())
}

/// Events logged after `after_id` (default: after this connection opened), as
/// `fleet_event` messages. History is `GET /api/v1/fleet-events`.
fn fleet_event_stream(
    store: Arc<ninox_core::Store>,
    after_id: Option<i64>,
) -> impl futures::Stream<Item = Result<SseEvent, std::convert::Infallible>> {
    let start = after_id.unwrap_or_else(|| store.max_fleet_event_id().unwrap_or(0));
    futures::stream::unfold((store, start, std::collections::VecDeque::new()), |(store, mut cursor, mut queued)| async move {
        loop {
            if let Some(ev) = queued.pop_front() {
                let ev: ninox_core::store::FleetEvent = ev;
                cursor = ev.id;
                let data = serde_json::json!({"type": "fleet_event", "payload": ev}).to_string();
                return Some((Ok(SseEvent::default().data(data)), (store, cursor, queued)));
            }
            tokio::time::sleep(FLEET_TAIL_POLL).await;
            let (s, after) = (store.clone(), cursor);
            match tokio::task::spawn_blocking(move || s.fleet_events_after(after, FLEET_TAIL_BATCH)).await {
                Ok(Ok(rows)) => queued.extend(rows),
                Ok(Err(e)) => tracing::warn!("tail fleet events: {e}"),
                Err(e) => tracing::warn!("tail fleet events: {e}"),
            }
        }
    })
}

fn event_to_json(event: &Event) -> Option<String> {
    let v = match event {
        Event::OrchestratorSpawned(o) => serde_json::json!({"type": "orchestrator_spawned", "payload": o}),
        Event::OrchestratorRemoved(id) => serde_json::json!({"type": "orchestrator_removed", "payload": {"id": id}}),
        Event::SessionUpdated(s, _fields) => serde_json::json!({"type": "session_updated", "payload": s}),
        Event::SessionSpawned(s) => serde_json::json!({"type": "worker_spawned", "payload": s}),
        Event::SessionDone(id) => {
            serde_json::json!({"type": "worker_done", "payload": {"session_id": id}})
        }
        Event::CiUpdated { pr_id, status } => {
            serde_json::json!({"type": "ci_update", "payload": {"pr_id": pr_id, "status": status}})
        }
        Event::PrOpened { session_id, pr } => {
            serde_json::json!({"type": "pr_event", "payload": {"session_id": session_id, "pr": pr}})
        }
        Event::ExtraPrDetected(pr) => {
            serde_json::json!({"type": "extra_pr_event", "payload": {"session_id": pr.session_id, "pr": pr}})
        }
        Event::ReviewComment { pr_id, comment } => {
            serde_json::json!({"type": "review_comment", "payload": {"pr_id": pr_id, "comment": comment}})
        }
        Event::PrEvents { session_id, repo, number, events } => serde_json::json!({
            "type": "pr_events",
            "payload": {"session_id": session_id, "repo": repo, "number": number, "events": events},
        }),
        Event::Notification(n) => serde_json::json!({"type": "notification", "payload": n}),
        Event::HeldMessages { held, by_sender } => {
            serde_json::json!({"type": "held_messages", "payload": {"held": held, "by_sender": by_sender}})
        }
        Event::MessagesDelivered { session_id, count } => {
            serde_json::json!({"type": "messages_delivered", "payload": {"session_id": session_id, "count": count}})
        }
        Event::SessionTranscript { session_id, entry } => {
            serde_json::json!({"type": "session_transcript", "payload": {"session_id": session_id, "entry": entry}})
        }
        Event::SessionTasks { session_id, tasks, status_line } => {
            serde_json::json!({"type": "session_tasks", "payload": {"session_id": session_id, "tasks": tasks, "status_line": status_line}})
        }
        Event::TerminalOutput { .. } => return None,
        Event::ClientOutput { .. } => return None,
        Event::ClientClosed { .. } => return None,
    };
    serde_json::to_string(&v).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ninox_core::events::Event;

    #[tokio::test]
    async fn fleet_tail_forwards_rows_written_after_connect_and_only_those() {
        use futures::StreamExt;
        use ninox_core::store::{FleetEventKind, NewFleetEvent};
        let _iso = ninox_core::test_isolation::isolate();
        let store = Arc::new(ninox_core::Store::open(tempfile::tempdir().unwrap().keep().join("t.db")).unwrap());
        let new = |summary: &str| NewFleetEvent {
            at: 1, session_id: "w1".into(), orchestrator_id: Some("orch".into()),
            kind: FleetEventKind::PrMerged, summary: summary.into(), reference: summary.into(), detail: None,
        };
        store.record_fleet_event(&new("before")).unwrap();
        let mut stream = Box::pin(fleet_event_stream(store.clone(), None));
        store.record_fleet_event(&new("after")).unwrap();
        let item = tokio::time::timeout(Duration::from_secs(5), stream.next()).await.unwrap().unwrap().unwrap();
        let text = format!("{item:?}");
        assert!(text.contains("fleet_event") && text.contains("after") && !text.contains("before"), "{text}");
    }

    #[tokio::test]
    async fn fleet_tail_resumes_from_after_id_so_a_snapshot_gap_is_closed() {
        use futures::StreamExt;
        use ninox_core::store::{FleetEventKind, NewFleetEvent};
        let _iso = ninox_core::test_isolation::isolate();
        let store = Arc::new(ninox_core::Store::open(tempfile::tempdir().unwrap().keep().join("t.db")).unwrap());
        let new = |summary: &str| NewFleetEvent {
            at: 1, session_id: "w1".into(), orchestrator_id: None,
            kind: FleetEventKind::Spawned, summary: summary.into(), reference: String::new(), detail: None,
        };
        let seen = store.record_fleet_event(&new("seen")).unwrap().unwrap().id;
        store.record_fleet_event(&new("landed between snapshot and connect")).unwrap();
        let mut stream = Box::pin(fleet_event_stream(store.clone(), Some(seen)));
        let item = tokio::time::timeout(Duration::from_secs(5), stream.next()).await.unwrap().unwrap().unwrap();
        let text = format!("{item:?}");
        assert!(text.contains("landed between") && !text.contains("\"seen\""), "{text}");
    }

    #[test]
    fn session_tasks_format() {
        use ninox_core::{session_tasks::TaskList, status_line::{StatusLine, StatusLineKind}};
        let line = event_to_json(&Event::SessionTasks {
            session_id: "s1".into(),
            tasks: TaskList::from_items(vec![], 3),
            status_line: StatusLine { kind: StatusLineKind::None, text: "No current task recorded".into() },
        })
        .unwrap();
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["type"], "session_tasks");
        assert_eq!(v["payload"]["session_id"], "s1");
        assert_eq!(v["payload"]["tasks"]["updated_at"], 3);
        assert_eq!(v["payload"]["status_line"]["kind"], "none");
    }

    #[test]
    fn session_done_format() {
        let line = event_to_json(&Event::SessionDone("s1".into())).unwrap();
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["type"], "worker_done");
        assert_eq!(v["payload"]["session_id"], "s1");
    }

    #[test]
    fn messages_delivered_format() {
        let line = event_to_json(&Event::MessagesDelivered { session_id: "s1".into(), count: 2 }).unwrap();
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["type"], "messages_delivered");
        assert_eq!(v["payload"]["session_id"], "s1");
        assert_eq!(v["payload"]["count"], 2);
    }

    #[test]
    fn session_transcript_format() {
        use ninox_core::runtime::TranscriptEntry;
        let line = event_to_json(&Event::SessionTranscript {
            session_id: "s1".into(),
            entry:      TranscriptEntry::AgentText("hi".into()),
        })
        .unwrap();
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["type"], "session_transcript");
        assert_eq!(v["payload"]["session_id"], "s1");
        assert_eq!(v["payload"]["entry"]["kind"], "agent_text");
        assert_eq!(v["payload"]["entry"]["data"], "hi");
    }

    #[test]
    fn terminal_output_skipped() {
        let event = Event::TerminalOutput {
            session_id: "s1".into(),
            bytes: b"hello".to_vec(),
        };
        assert!(event_to_json(&event).is_none());
    }
}
