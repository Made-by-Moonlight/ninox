use axum::{
    extract::{Query, State},
    http::StatusCode,
    routing::get,
    Json, Router,
};
use ninox_core::{
    events::Engine,
    store::{FleetEvent, FleetEventKind, FleetEventQuery},
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

pub fn fleet_events_router(engine: Arc<Engine>) -> Router {
    Router::new().route("/", get(list)).with_state(engine)
}

#[derive(Debug, Default, Deserialize)]
struct Params {
    /// Epoch milliseconds; only events at or after it.
    since: Option<i64>,
    /// Comma-separated kinds, e.g. `pr_merged,completed`.
    kind: Option<String>,
    orchestrator: Option<String>,
    session: Option<String>,
    /// Only events with a larger id (resume after the last one seen).
    after_id: Option<i64>,
    /// Newest first; default 100, at most 1000.
    limit: Option<usize>,
}

#[derive(Debug, Serialize)]
struct Response {
    events: Vec<FleetEvent>,
    /// Newest id in the log at read time, even when filters excluded it.
    latest_id: i64,
}

async fn list(State(engine): State<Arc<Engine>>, Query(p): Query<Params>) -> Result<Json<Response>, (StatusCode, String)> {
    let mut kinds = Vec::new();
    for k in p.kind.as_deref().unwrap_or("").split(',').map(str::trim).filter(|k| !k.is_empty()) {
        kinds.push(FleetEventKind::parse(k).ok_or((StatusCode::BAD_REQUEST, format!("unknown kind '{k}'")))?);
    }
    let query = FleetEventQuery {
        since: p.since,
        kinds,
        orchestrator_id: p.orchestrator,
        session_id: p.session,
        after_id: p.after_id,
        oldest_first: false,
        limit: p.limit,
    };
    let store = engine.store.clone();
    let result = tokio::task::spawn_blocking(move || Ok::<_, anyhow::Error>((store.max_fleet_event_id()?, store.query_fleet_events(&query)?)))
        .await
        .map_err(anyhow::Error::from)
        .and_then(|r| r);
    match result {
        Ok((latest_id, events)) => Ok(Json(Response { events, latest_id })),
        Err(e) => {
            tracing::warn!("fleet events query: {e}");
            Err((StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use http::Request;
    use ninox_core::store::NewFleetEvent;
    use tower::ServiceExt;

    fn engine_with_events() -> Arc<Engine> {
        let _iso = ninox_core::test_isolation::isolate();
        let store = Arc::new(ninox_core::Store::open(tempfile::tempdir().unwrap().keep().join("t.db")).unwrap());
        for (i, (orch, kind)) in [("a", FleetEventKind::PrMerged), ("b", FleetEventKind::Completed), ("a", FleetEventKind::Spawned)].into_iter().enumerate() {
            store.record_fleet_event(&NewFleetEvent {
                at: 100 * (i as i64 + 1), session_id: format!("w{i}"), orchestrator_id: Some(orch.into()),
                kind, summary: format!("e{i}"), reference: String::new(), detail: None,
            }).unwrap();
        }
        Engine::new(store)
    }

    async fn get(engine: Arc<Engine>, uri: &str) -> (StatusCode, serde_json::Value) {
        let res = fleet_events_router(engine).oneshot(Request::get(uri).body(Body::empty()).unwrap()).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null))
    }

    #[tokio::test]
    async fn lists_newest_first_and_filters() {
        let engine = engine_with_events();
        let (st, v) = get(engine.clone(), "/").await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["latest_id"], 3);
        let sums: Vec<_> = v["events"].as_array().unwrap().iter().map(|e| e["summary"].as_str().unwrap()).collect();
        assert_eq!(sums, ["e2", "e1", "e0"]);
        assert_eq!(v["events"][2]["kind"], "pr_merged");
        assert!(v["events"][0].get("ref").is_some());

        let (_, v) = get(engine.clone(), "/?orchestrator=a&kind=pr_merged,spawned&since=150&limit=5").await;
        let sums: Vec<_> = v["events"].as_array().unwrap().iter().map(|e| e["summary"].as_str().unwrap()).collect();
        assert_eq!(sums, ["e2"]);
        let (_, v) = get(engine.clone(), "/?after_id=2").await;
        assert_eq!(v["events"].as_array().unwrap().len(), 1);
        assert_eq!(get(engine, "/?kind=bogus").await.0, StatusCode::BAD_REQUEST);
    }
}
