//! The only way the CLI, workers and (later) remote machines talk to the
//! pool: HTTP against the ninox server's `/api/v1/pool`.

use super::split::NewChild;
use super::task::{NewTask, Task, TaskState};
use crate::store::PoolOrchestrator;
use anyhow::{anyhow, Context, Result};
use serde::{de::DeserializeOwned, Serialize};
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct PoolClient {
    base: String,
    http: reqwest::Client,
}

/// A non-2xx answer from the pool API.
#[derive(Debug)]
pub struct PoolHttpError {
    pub status: u16,
    pub message: String,
}

impl std::fmt::Display for PoolHttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (HTTP {})", self.message, self.status)
    }
}

impl std::error::Error for PoolHttpError {}

impl PoolClient {
    /// `base_url` like `http://127.0.0.1:8080` (no trailing slash needed).
    pub fn new(base_url: impl Into<String>) -> Self {
        let http = reqwest::Client::builder().timeout(Duration::from_secs(15)).build().unwrap_or_default();
        Self { base: base_url.into().trim_end_matches('/').to_string(), http }
    }

    /// The local server on the configured port.
    pub fn local(port: u16) -> Self {
        Self::new(format!("http://127.0.0.1:{port}"))
    }

    fn url(&self, path: &str) -> String {
        format!("{}/api/v1/pool{path}", self.base)
    }

    async fn send<T: DeserializeOwned>(&self, req: reqwest::RequestBuilder) -> Result<T> {
        let res = req.send().await.context("the ninox server is unreachable (is the daemon running?)")?;
        let status = res.status();
        if !status.is_success() {
            let body: serde_json::Value = res.json().await.unwrap_or_default();
            let message = body.get("error").and_then(|e| e.as_str()).unwrap_or("request failed").to_string();
            return Err(anyhow!(PoolHttpError { status: status.as_u16(), message }));
        }
        res.json().await.context("unreadable response from the pool API")
    }

    async fn post<B: Serialize, T: DeserializeOwned>(&self, path: &str, body: &B) -> Result<T> {
        self.send(self.http.post(self.url(path)).json(body)).await
    }

    pub async fn add_task(&self, new: &NewTask) -> Result<Task> {
        self.post("/tasks", new).await
    }

    pub async fn list_tasks(&self, state: Option<TaskState>) -> Result<Vec<Task>> {
        let mut req = self.http.get(self.url("/tasks"));
        if let Some(s) = state {
            req = req.query(&[("state", s.as_str())]);
        }
        self.send(req).await
    }

    pub async fn get_task(&self, id: &str) -> Result<Task> {
        self.send(self.http.get(self.url(&format!("/tasks/{id}")))).await
    }

    pub async fn heartbeat(&self, id: &str, holder: &str) -> Result<()> {
        let _: serde_json::Value = self.post(&format!("/tasks/{id}/heartbeat"), &serde_json::json!({ "holder": holder })).await?;
        Ok(())
    }

    pub async fn transition(&self, id: &str, holder: &str, to: TaskState, note: Option<&str>) -> Result<Task> {
        self.post(&format!("/tasks/{id}/transition"), &serde_json::json!({ "holder": holder, "to": to, "note": note })).await
    }

    pub async fn split(&self, id: &str, holder: &str, children: &[NewChild]) -> Result<Vec<Task>> {
        self.post(&format!("/tasks/{id}/split"), &serde_json::json!({ "holder": holder, "children": children })).await
    }

    pub async fn release(&self, id: &str, holder: &str, note: Option<&str>) -> Result<Task> {
        self.post(&format!("/tasks/{id}/release"), &serde_json::json!({ "holder": holder, "note": note })).await
    }

    pub async fn verdict(&self, id: &str, holder: &str, pass: bool, note: &str) -> Result<Task> {
        self.post(&format!("/tasks/{id}/verdict"), &serde_json::json!({ "holder": holder, "pass": pass, "note": note })).await
    }

    pub async fn import_plan(&self, plan_name: &str, repo: &str, markdown: &str) -> Result<ImportResult> {
        self.post("/import", &serde_json::json!({ "plan_name": plan_name, "repo": repo, "plan_markdown": markdown })).await
    }

    pub async fn register_orchestrator(&self, o: &PoolOrchestrator) -> Result<PoolOrchestrator> {
        self.post("/orchestrators", o).await
    }

    pub async fn orchestrators(&self) -> Result<Vec<PoolOrchestrator>> {
        self.send(self.http.get(self.url("/orchestrators"))).await
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ImportResult {
    pub created: Vec<Task>,
    pub existing: Vec<Task>,
}
