//! `/api/v1/pool`: the only write path to the work pool for clients (CLI,
//! workers, and later remote machines). Handlers are thin: they map store
//! results to status codes. Limits and TTLs come from `[pool]` config on
//! every request.
//!
//! Auth note for slice 4 (remotes): the server binds loopback with no
//! per-client auth today; `holder` is a claim checked against the stored
//! lease, not an authenticated identity.

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};
use ninox_core::{
    config::AppConfig,
    events::Engine,
    pool::{NewChild, NewTask, PoolError, SplitLimits, Task, TaskState},
    store::{ClaimKind, PoolOrchestrator, TaskFilter},
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

type ApiError = (StatusCode, Json<serde_json::Value>);
type ApiResult<T> = Result<T, ApiError>;

pub fn pool_router(engine: Arc<Engine>) -> Router {
    Router::new()
        .route("/tasks", post(add_task).get(list_tasks))
        .route("/tasks/claim", post(claim))
        .route("/tasks/:id", get(get_task))
        .route("/tasks/:id/heartbeat", post(heartbeat))
        .route("/tasks/:id/transition", post(transition))
        .route("/tasks/:id/split", post(split))
        .route("/tasks/:id/release", post(release))
        .route("/tasks/:id/verdict", post(verdict))
        .route("/import", post(import_plan))
        .route("/orchestrators", post(register_orchestrator).get(list_orchestrators))
        .with_state(engine)
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn api_error(e: anyhow::Error) -> ApiError {
    let (code, msg) = match e.downcast_ref::<PoolError>() {
        Some(PoolError::NotFound(_)) => (StatusCode::NOT_FOUND, e.to_string()),
        Some(PoolError::LeaseMismatch { .. }) => (StatusCode::CONFLICT, e.to_string()),
        Some(PoolError::Illegal(_)) | Some(PoolError::Invalid(_)) => (StatusCode::UNPROCESSABLE_ENTITY, e.to_string()),
        None => {
            tracing::warn!("pool: {e:#}");
            (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
        }
    };
    (code, Json(serde_json::json!({ "error": msg })))
}

/// Store calls are short but synchronous; keep them off the async workers.
async fn run<T, F>(engine: &Arc<Engine>, f: F) -> ApiResult<T>
where
    T: Send + 'static,
    F: FnOnce(&ninox_core::Store, &AppConfig) -> anyhow::Result<T> + Send + 'static,
{
    let store = engine.store.clone();
    tokio::task::spawn_blocking(ninox_core::test_isolation::propagate(move || {
        let config = AppConfig::load_or_default();
        f(&store, &config)
    }))
    .await
    .map_err(|e| api_error(e.into()))?
    .map_err(api_error)
}

fn ttl_ms(c: &AppConfig) -> i64 {
    (c.pool.lease_ttl_secs as i64) * 1000
}

async fn add_task(State(e): State<Arc<Engine>>, Json(new): Json<NewTask>) -> ApiResult<(StatusCode, Json<Task>)> {
    let (task, created) = run(&e, move |s, _| s.pool_add_task(&new, now())).await?;
    Ok((if created { StatusCode::CREATED } else { StatusCode::OK }, Json(task)))
}

#[derive(Debug, Default, Deserialize)]
struct ListParams {
    state: Option<String>,
    owner: Option<String>,
    root: Option<String>,
}

async fn list_tasks(State(e): State<Arc<Engine>>, Query(p): Query<ListParams>) -> ApiResult<Json<Vec<Task>>> {
    let state = match p.state.as_deref() {
        None | Some("") => None,
        Some(s) => Some(TaskState::parse(s).ok_or_else(|| api_error(PoolError::Invalid(format!("unknown state '{s}'")).into()))?),
    };
    let filter = TaskFilter { state, owner: p.owner, root: p.root };
    Ok(Json(run(&e, move |s, _| s.pool_list_tasks(&filter)).await?))
}

async fn get_task(State(e): State<Arc<Engine>>, Path(id): Path<String>) -> ApiResult<Json<Task>> {
    let task = run(&e, move |s, _| s.pool_get_task(&id).map(|t| t.ok_or(id)))
        .await?
        .map_err(|id| api_error(PoolError::NotFound(id).into()))?;
    Ok(Json(task))
}

#[derive(Debug, Deserialize)]
struct ClaimBody {
    holder: String,
    kind: ClaimKindName,
    #[serde(default)]
    owner: Option<String>,
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    task_id: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ClaimKindName {
    TopLevel,
    Subtask,
}

async fn claim(State(e): State<Arc<Engine>>, Json(b): Json<ClaimBody>) -> ApiResult<Json<Vec<Task>>> {
    let invalid = |m: &str| api_error(PoolError::Invalid(m.into()).into());
    let (kind, limit) = match b.kind {
        ClaimKindName::TopLevel => (
            ClaimKind::TopLevel {
                owner: b.owner.ok_or_else(|| invalid("top_level claim needs owner"))?,
                repo: b.repo.ok_or_else(|| invalid("top_level claim needs repo"))?,
            },
            b.limit.unwrap_or(1),
        ),
        ClaimKindName::Subtask => (ClaimKind::Subtask { task_id: b.task_id.ok_or_else(|| invalid("subtask claim needs task_id"))? }, 1),
    };
    let holder = b.holder;
    Ok(Json(run(&e, move |s, c| s.pool_claim(&holder, &kind, limit, now(), ttl_ms(c))).await?))
}

#[derive(Debug, Deserialize)]
struct HolderBody {
    holder: String,
}

#[derive(Debug, Serialize)]
struct Lease {
    lease_expires_at: i64,
}

async fn heartbeat(State(e): State<Arc<Engine>>, Path(id): Path<String>, Json(b): Json<HolderBody>) -> ApiResult<Json<Lease>> {
    let at = run(&e, move |s, c| s.pool_heartbeat(&id, &b.holder, now(), ttl_ms(c))).await?;
    Ok(Json(Lease { lease_expires_at: at }))
}

#[derive(Debug, Deserialize)]
struct TransitionBody {
    holder: String,
    to: TaskState,
    #[serde(default)]
    note: Option<String>,
}

async fn transition(State(e): State<Arc<Engine>>, Path(id): Path<String>, Json(b): Json<TransitionBody>) -> ApiResult<Json<Task>> {
    Ok(Json(
        run(&e, move |s, c| s.pool_transition(&id, Some(&b.holder), b.to, b.note.as_deref(), now(), c.pool.max_attempts)).await?,
    ))
}

#[derive(Debug, Deserialize)]
struct SplitBody {
    holder: String,
    children: Vec<NewChild>,
}

async fn split(State(e): State<Arc<Engine>>, Path(id): Path<String>, Json(b): Json<SplitBody>) -> ApiResult<(StatusCode, Json<Vec<Task>>)> {
    let kids = run(&e, move |s, c| s.pool_split(&id, Some(&b.holder), &b.children, &SplitLimits::from(&c.pool), now())).await?;
    Ok((StatusCode::CREATED, Json(kids)))
}

#[derive(Debug, Deserialize)]
struct ReleaseBody {
    holder: String,
    #[serde(default)]
    note: Option<String>,
}

async fn release(State(e): State<Arc<Engine>>, Path(id): Path<String>, Json(b): Json<ReleaseBody>) -> ApiResult<Json<Task>> {
    Ok(Json(
        run(&e, move |s, c| s.pool_transition(&id, Some(&b.holder), TaskState::Ready, b.note.as_deref(), now(), c.pool.max_attempts)).await?,
    ))
}

#[derive(Debug, Deserialize)]
struct VerdictBody {
    holder: String,
    pass: bool,
    #[serde(default)]
    note: String,
}

async fn verdict(State(e): State<Arc<Engine>>, Path(id): Path<String>, Json(b): Json<VerdictBody>) -> ApiResult<Json<Task>> {
    Ok(Json(run(&e, move |s, c| s.pool_verdict(&id, Some(&b.holder), b.pass, &b.note, now(), c.pool.max_attempts)).await?))
}

#[derive(Debug, Deserialize)]
struct ImportBody {
    plan_name: String,
    repo: String,
    plan_markdown: String,
}

async fn import_plan(State(e): State<Arc<Engine>>, Json(b): Json<ImportBody>) -> ApiResult<Json<ninox_core::pool::client::ImportResult>> {
    let (created, existing) = run(&e, move |s, _| {
        let plan = ninox_core::pool::plan_import::parse(&b.plan_name, &b.repo, &b.plan_markdown)
            .map_err(|e| anyhow::Error::new(PoolError::Invalid(e.to_string())))?;
        s.pool_import(&plan, now())
    })
    .await?;
    Ok(Json(ninox_core::pool::client::ImportResult { created, existing }))
}

#[derive(Debug, Deserialize)]
struct OrchestratorBody {
    orchestrator_id: String,
    repo: String,
    #[serde(default)]
    integration_branch: Option<String>,
    #[serde(default)]
    base_branch: Option<String>,
    #[serde(default)]
    queue_cap: Option<u32>,
}

async fn register_orchestrator(State(e): State<Arc<Engine>>, Json(b): Json<OrchestratorBody>) -> ApiResult<Json<PoolOrchestrator>> {
    let o = run(&e, move |s, c| {
        if !c.pool.enabled {
            return Err(PoolError::Invalid("the pool is off: set [pool] enabled = true in config.toml".into()).into());
        }
        let o = PoolOrchestrator {
            orchestrator_id: b.orchestrator_id,
            repo: b.repo,
            integration_branch: b.integration_branch.unwrap_or_else(|| c.pool.integration_branch.clone()),
            base_branch: b.base_branch.unwrap_or_else(|| "main".into()),
            queue_cap: b.queue_cap.unwrap_or(c.pool.default_queue_cap),
        };
        s.pool_register_orchestrator(&o)?;
        if !s.list_orchestrators()?.iter().any(|x| x.id == o.orchestrator_id) {
            s.upsert_orchestrator(&ninox_core::types::Orchestrator {
                id: o.orchestrator_id.clone(),
                name: o.orchestrator_id.clone(),
                created_at: now(),
            })?;
        }
        Ok(o)
    })
    .await?;
    Ok(Json(o))
}

async fn list_orchestrators(State(e): State<Arc<Engine>>) -> ApiResult<Json<Vec<PoolOrchestrator>>> {
    Ok(Json(run(&e, |s, _| s.pool_orchestrators()).await?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    fn engine() -> (impl Sized, Arc<Engine>) {
        let iso = ninox_core::test_isolation::isolate();
        let e = Engine::new(Arc::new(ninox_core::Store::open(std::path::Path::new(":memory:")).unwrap()));
        (iso, e)
    }

    async fn call(e: &Arc<Engine>, method: &str, uri: &str, body: serde_json::Value) -> (StatusCode, serde_json::Value) {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let res = pool_router(e.clone()).oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null))
    }

    fn task(title: &str, r: &str) -> serde_json::Value {
        serde_json::json!({ "title": title, "ref": r, "repo": "/repo", "acceptance": ["works"] })
    }

    /// Adds, claims into queue `o` and starts under `session:w1`; returns the task id.
    async fn working(e: &Arc<Engine>, title: &str, r: &str) -> String {
        let (_, t) = call(e, "POST", "/tasks", task(title, r)).await;
        let id = t["id"].as_str().unwrap().to_string();
        call(e, "POST", "/tasks/claim", serde_json::json!({ "holder": "orch:o", "kind": "top_level", "owner": "o", "repo": "/repo", "limit": 5 })).await;
        let (st, got) = call(e, "POST", "/tasks/claim", serde_json::json!({ "holder": "session:w1", "kind": "subtask", "task_id": id })).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(got[0]["state"], "working");
        id
    }

    #[tokio::test]
    async fn post_tasks_dedupes_on_ref_with_200() {
        let (_iso, e) = engine();
        let (s1, a) = call(&e, "POST", "/tasks", task("a", "local:p/a")).await;
        let (s2, b) = call(&e, "POST", "/tasks", task("a2", "local:p/a")).await;
        assert_eq!((s1, s2), (StatusCode::CREATED, StatusCode::OK));
        assert_eq!(a["id"], b["id"]);
        let (s3, err) = call(&e, "POST", "/tasks", task("x", "bogus:1")).await;
        assert_eq!(s3, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(err["error"].as_str().unwrap().contains("ref"));
    }

    #[tokio::test]
    async fn claim_then_heartbeat_then_transition_happy_path() {
        let (_iso, e) = engine();
        let id = working(&e, "a", "local:p/a").await;
        let (st, lease) = call(&e, "POST", &format!("/tasks/{id}/heartbeat"), serde_json::json!({ "holder": "session:w1" })).await;
        assert_eq!(st, StatusCode::OK);
        assert!(lease["lease_expires_at"].as_i64().unwrap() > now());
        let (st, t) = call(&e, "POST", &format!("/tasks/{id}/transition"), serde_json::json!({ "holder": "session:w1", "to": "evaluating" })).await;
        assert_eq!((st, t["state"].as_str()), (StatusCode::OK, Some("evaluating")));
    }

    #[tokio::test]
    async fn wrong_holder_is_409_and_illegal_transition_is_422_naming_edge() {
        let (_iso, e) = engine();
        let id = working(&e, "a", "local:p/a").await;
        let (st, _) = call(&e, "POST", &format!("/tasks/{id}/transition"), serde_json::json!({ "holder": "session:other", "to": "evaluating" })).await;
        assert_eq!(st, StatusCode::CONFLICT);
        let (st, _) = call(&e, "POST", &format!("/tasks/{id}/heartbeat"), serde_json::json!({ "holder": "session:other" })).await;
        assert_eq!(st, StatusCode::CONFLICT);
        let (st, err) = call(&e, "POST", &format!("/tasks/{id}/transition"), serde_json::json!({ "holder": "session:w1", "to": "landed" })).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(err["error"].as_str().unwrap().contains("working -> landed"));
        let (st, _) = call(&e, "GET", "/tasks/t-none", serde_json::Value::Null).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn split_over_cap_is_422_and_parent_unchanged_then_valid_split_is_201() {
        let (_iso, e) = engine();
        let id = working(&e, "a", "local:p/a").await;
        let kids: Vec<_> = (0..6).map(|i| serde_json::json!({ "title": format!("c{i}") })).collect();
        let (st, err) = call(&e, "POST", &format!("/tasks/{id}/split"), serde_json::json!({ "holder": "session:w1", "children": kids })).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(err["error"].as_str().unwrap().contains("children"));
        let (_, parent) = call(&e, "GET", &format!("/tasks/{id}"), serde_json::Value::Null).await;
        assert_eq!(parent["state"], "working");
        let ok = serde_json::json!({ "holder": "session:w1", "children": [{ "title": "c1" }, { "title": "c2", "deps_on": [0] }] });
        let (st, made) = call(&e, "POST", &format!("/tasks/{id}/split"), ok).await;
        assert_eq!(st, StatusCode::CREATED);
        assert_eq!(made.as_array().unwrap().len(), 2);
        let (_, parent) = call(&e, "GET", &format!("/tasks/{id}"), serde_json::Value::Null).await;
        assert_eq!(parent["state"], "waiting_on_children");
    }

    #[tokio::test]
    async fn release_and_listing_filters() {
        let (_iso, e) = engine();
        let id = working(&e, "a", "local:p/a").await;
        call(&e, "POST", "/tasks", task("b", "local:p/b")).await;
        let (st, t) = call(&e, "POST", &format!("/tasks/{id}/release"), serde_json::json!({ "holder": "session:w1", "note": "stuck" })).await;
        assert_eq!((st, t["state"].as_str(), t["attempt"].as_i64()), (StatusCode::OK, Some("ready"), Some(1)));
        let (_, ready) = call(&e, "GET", "/tasks?state=ready", serde_json::Value::Null).await;
        assert_eq!(ready.as_array().unwrap().len(), 2);
        let (st, _) = call(&e, "GET", "/tasks?state=bogus", serde_json::Value::Null).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn import_rejects_bad_plans_writing_nothing_and_is_idempotent() {
        let (_iso, e) = engine();
        for bad in ["## A\ndeps: b\n\n## B\ndeps: a\n", "## A\ndeps: ghost\n", "no sections"] {
            let (st, err) = call(&e, "POST", "/import", serde_json::json!({ "plan_name": "p", "repo": "/r", "plan_markdown": bad })).await;
            assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{err}");
            let (_, all) = call(&e, "GET", "/tasks", serde_json::Value::Null).await;
            assert!(all.as_array().unwrap().is_empty(), "a rejected plan writes nothing");
        }
        let good = serde_json::json!({ "plan_name": "p", "repo": "/r", "plan_markdown": "## A\n\n## B\ndeps: a\n" });
        let (st, first) = call(&e, "POST", "/import", good.clone()).await;
        assert_eq!((st, first["created"].as_array().unwrap().len()), (StatusCode::OK, 2));
        let (_, again) = call(&e, "POST", "/import", good).await;
        assert_eq!((again["created"].as_array().unwrap().len(), again["existing"].as_array().unwrap().len()), (0, 2));
    }

    #[tokio::test]
    async fn pool_client_round_trips_against_a_loopback_server() {
        let (_iso, e) = engine();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = Router::new().nest("/api/v1/pool", pool_router(e.clone()));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = ninox_core::pool::client::PoolClient::local(port);
        let t = client.add_task(&NewTask { title: "a".into(), repo: "/r".into(), ..Default::default() }).await.unwrap();
        assert_eq!(client.get_task(&t.id).await.unwrap().title, "a");
        assert_eq!(client.list_tasks(Some(TaskState::Ready)).await.unwrap().len(), 1);
        let err = client.transition(&t.id, "session:x", TaskState::Landed, None).await.unwrap_err();
        let http = err.downcast_ref::<ninox_core::pool::client::PoolHttpError>().unwrap();
        assert_eq!(http.status, 422);
        let res = client.import_plan("p", "/r", "## X\n").await.unwrap();
        assert_eq!(res.created.len(), 1);
    }

    #[tokio::test]
    async fn orchestrator_registration_requires_the_pool_to_be_enabled() {
        let (_iso, e) = engine();
        let (st, err) = call(&e, "POST", "/orchestrators", serde_json::json!({ "orchestrator_id": "o", "repo": "/r" })).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(err["error"].as_str().unwrap().contains("[pool]"));
    }
}
