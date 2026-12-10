use ninox_core::{events::Engine, types::Orchestrator};
use axum::{extract::{Query, State}, http::StatusCode, routing::get, Json, Router};
use std::sync::Arc;

pub fn orchestrators_router(engine: Arc<Engine>) -> Router {
    Router::new()
        .route("/", get(list))
        .with_state(engine)
}

async fn list(State(e): State<Arc<Engine>>, Query(q): Query<super::sessions::ArchivedQuery>) -> Result<Json<Vec<Orchestrator>>, StatusCode> {
    let hidden = e.store.archived_tree_ids().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    e.store
        .list_orchestrators()
        .map(|all| Json(all.into_iter().filter(|o| hidden.contains(&o.id) == q.archived).collect()))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}
