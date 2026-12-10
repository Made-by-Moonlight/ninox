use axum::{
    extract::State,
    http::StatusCode,
    response::{
        sse::{Event as SseEvent, KeepAlive, Sse},
        IntoResponse,
    },
    routing::get,
    Json, Router,
};
use ninox_core::{
    events::Engine,
    swarm::{self, LayoutMemory, NoProgress, Snapshot},
};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

/// How often the stream re-reads the store; an update is sent only when the
/// snapshot changed.
const STREAM_POLL: Duration = Duration::from_secs(2);

#[derive(Clone)]
struct SwarmState {
    engine: Arc<Engine>,
    /// Shared by the snapshot and the stream so both draw the same order.
    memory: Arc<Mutex<Option<LayoutMemory>>>,
}

impl SwarmState {
    fn snapshot(&self) -> anyhow::Result<Snapshot> {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_millis() as i64;
        let mut memory = self.memory.lock().unwrap_or_else(|e| e.into_inner());
        swarm::snapshot_from_store(&self.engine.store, &NoProgress, &mut memory, now)
    }
}

pub fn swarm_router(engine: Arc<Engine>) -> Router {
    Router::new()
        .route("/snapshot", get(snapshot))
        .route("/stream", get(stream))
        .with_state(SwarmState { engine, memory: Arc::new(Mutex::new(None)) })
}

/// The store reads block, so they run off the async workers.
async fn snapshot_blocking(s: &SwarmState) -> anyhow::Result<Snapshot> {
    let s = s.clone();
    tokio::task::spawn_blocking(move || s.snapshot()).await?
}

async fn snapshot(State(s): State<SwarmState>) -> Result<Json<Snapshot>, StatusCode> {
    snapshot_blocking(&s).await.map(Json).map_err(|e| {
        tracing::warn!("swarm snapshot: {e}");
        StatusCode::INTERNAL_SERVER_ERROR
    })
}

/// Server-sent `snapshot` events: one immediately, then one whenever the
/// content changes (the timestamp alone doesn't count).
async fn stream(State(s): State<SwarmState>) -> impl IntoResponse {
    let events = futures::stream::unfold((s, None::<String>, true), |(s, mut last, mut first)| async move {
        loop {
            if !std::mem::take(&mut first) {
                tokio::time::sleep(STREAM_POLL).await;
            }
            let Ok(mut snap) = snapshot_blocking(&s).await else { continue };
            let at = std::mem::replace(&mut snap.generated_at, 0);
            let body = serde_json::to_string(&snap).unwrap_or_default();
            if last.as_deref() == Some(body.as_str()) {
                continue;
            }
            snap.generated_at = at;
            let data = serde_json::to_string(&snap).unwrap_or_default();
            last = Some(body);
            let event = SseEvent::default().event("snapshot").data(data);
            return Some((Ok::<_, std::convert::Infallible>(event), (s, last, false)));
        }
    });
    Sse::new(events).keep_alive(KeepAlive::default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ninox_core::{store::Store, types::Orchestrator};
    use tower::ServiceExt;

    fn engine() -> Arc<Engine> {
        let _iso = ninox_core::test_isolation::isolate();
        let dir = tempfile::tempdir().unwrap();
        Engine::new(Arc::new(Store::open(dir.keep().join("t.db")).unwrap()))
    }

    #[tokio::test]
    async fn snapshot_endpoint_returns_zones_and_rail() {
        let _iso = ninox_core::test_isolation::isolate();
        let e = engine();
        e.store.upsert_orchestrator(&Orchestrator { id: "o1".into(), name: "[T-1] ship the thing".into(), created_at: 1 }).unwrap();
        let res = swarm_router(e)
            .oneshot(http::Request::get("/snapshot").body(axum::body::Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let body = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let zones: Vec<&serde_json::Value> = v["band"].as_array().unwrap().iter().chain(v["zones"].as_array().unwrap()).collect();
        assert_eq!(zones.len(), 1);
        assert_eq!(zones[0]["display_name"], "ship the thing");
        assert!(v["rail"]["needs_decision"].as_array().unwrap().is_empty());
        assert_eq!(v["header"]["in_progress"], 0);
    }

    #[tokio::test]
    async fn stream_sends_the_snapshot_first() {
        use futures::StreamExt;
        let _iso = ninox_core::test_isolation::isolate();
        let res = swarm_router(engine())
            .oneshot(http::Request::get("/stream").body(axum::body::Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let mut body = res.into_body().into_data_stream();
        let first = tokio::time::timeout(Duration::from_secs(5), body.next()).await.unwrap().unwrap().unwrap();
        let text = String::from_utf8(first.to_vec()).unwrap();
        assert!(text.starts_with("event: snapshot\n"), "{text}");
    }
}
