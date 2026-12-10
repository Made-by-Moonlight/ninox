//! The work-pool driver: what `Poller::with_pool_driver` runs each tick.
//! It renews or expires leases, claims top-level tasks into pool
//! orchestrators' queues, spawns one fresh session per task (and one fresh
//! Evaluator per finished task) within the free session slots, ends
//! sessions whose task moved on, and lands passed tasks into the local
//! integration branch.
//!
//! This is the one in-process exception to "everything goes over HTTP":
//! it runs inside the server/daemon process next to the store. Remote
//! machines (slice 4) will drive their slots through the HTTP API instead.

use anyhow::{Context, Result};
use async_trait::async_trait;
use ninox_core::config::AppConfig;
use ninox_core::pool::landing::{self, LandOutcome};
use ninox_core::pool::scheduler::pick_launches;
use ninox_core::pool::{session_task_id, PoolDriver, Task, TaskState};
use ninox_core::store::{ClaimKind, PoolOrchestrator, Store, TaskFilter};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

/// What the driver can see of a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Life {
    /// Alive and working (or its activity is unknown).
    Working,
    /// Alive but idle or blocked.
    Quiet,
    /// Waiting for a free slot in the spawn queue.
    Queued,
    /// Terminal.
    Ended,
    /// No record at all.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Worker,
    Evaluator,
}

pub struct Launch<'a> {
    pub task: &'a Task,
    pub orch: &'a PoolOrchestrator,
    pub session_id: String,
    pub role: Role,
    pub prompt: String,
}

/// Everything the tick does to the outside world, so the tick itself is
/// testable without real sessions.
#[async_trait]
pub trait Effects: Send + Sync {
    async fn life(&self, session_id: &str) -> Life;
    /// Non-terminal sessions whose id names a pool task.
    async fn live_pool_sessions(&self) -> Vec<String>;
    async fn launch(&self, l: &Launch<'_>) -> Result<()>;
    /// Ends the session and removes its worktree; the task branch stays.
    async fn end_session(&self, session_id: &str) -> Result<()>;
    fn free_slots(&self) -> usize;
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn ms(secs: u64) -> i64 {
    (secs as i64).saturating_mul(1000)
}

pub fn new_session_id(task: &Task, role: Role) -> String {
    let nonce = &uuid::Uuid::new_v4().simple().to_string()[..4];
    match role {
        Role::Worker => format!("pool-{}-a{}-{nonce}", task.id, task.attempt),
        Role::Evaluator => format!("pool-{}-eval-a{}-{nonce}", task.id, task.attempt),
    }
}

pub fn worker_prompt(task: &Task, orch: &PoolOrchestrator) -> String {
    let mut p = format!("# Task {}: {}\n\n", task.id, task.title);
    if !task.context.trim().is_empty() {
        p += &format!("{}\n\n", task.context.trim());
    }
    if !task.acceptance.is_empty() {
        p += "## Acceptance criteria\n";
        for a in &task.acceptance {
            p += &format!("- {a}\n");
        }
        p += "\n";
    }
    p += &format!(
        "## Where you work\nThis worktree is on branch `{}`, cut from `{}`. Commit your work here; never push, never open a pull request.\n",
        task.branch(), orch.integration_branch
    );
    if let Some(note) = task.note.as_deref().filter(|n| !n.is_empty()) {
        p += &format!("\n## Feedback from the previous attempt\n{note}\n");
        if note.starts_with("conflict") {
            p += &format!(
                "Your branch already holds earlier work. Run `git merge {}`, resolve the conflicts, commit, then `ninox task done`.\n",
                orch.integration_branch
            );
        }
    }
    p
}

pub fn evaluator_prompt(task: &Task, orch: &PoolOrchestrator) -> String {
    let mut p = format!("# Evaluate task {}: {}\n\n", task.id, task.title);
    if !task.context.trim().is_empty() {
        p += &format!("## What was asked\n{}\n\n", task.context.trim());
    }
    p += "## Acceptance criteria\n";
    if task.acceptance.is_empty() {
        p += "- (none listed: judge the diff against the task description)\n";
    }
    for a in &task.acceptance {
        p += &format!("- {a}\n");
    }
    p += &format!(
        "\n## How\nThis worktree is on `{}`. Read `git diff {}...HEAD` and run the project's tests where the criteria call for it. \
         Do not edit code. Then give your verdict with `ninox task verdict`.\n",
        task.branch(), orch.integration_branch
    );
    p
}

pub async fn tick(store: &Store, config: &AppConfig, fx: &dyn Effects, landing_base: &Path, now: i64) {
    if !config.pool.enabled {
        return;
    }
    if let Err(e) = run(store, config, fx, landing_base, now).await {
        tracing::warn!("pool driver: {e:#}");
    }
}

async fn run(store: &Store, config: &AppConfig, fx: &dyn Effects, landing_base: &Path, now: i64) -> Result<()> {
    let (ttl, stall) = (ms(config.pool.lease_ttl_secs), ms(config.pool.stall_window_secs));
    let max_attempts = config.pool.max_attempts;
    maintain_leases(store, fx, ttl, stall, max_attempts, now).await?;
    store.pool_expire_leases(now, max_attempts)?;
    let orchs = store.pool_orchestrators()?;
    claim_top_level(store, fx, &orchs, ttl, now).await?;
    end_stale_sessions(store, fx).await?;
    drop_split_branches(store)?;
    let mut free = fx.free_slots();
    free = launch_evaluators(store, fx, &orchs, free, ttl, now).await?;
    launch_workers(store, fx, &orchs, free, ttl, max_attempts, now).await?;
    land(store, &orchs, landing_base, max_attempts, now).await?;
    Ok(())
}

async fn maintain_leases(store: &Store, fx: &dyn Effects, ttl: i64, stall: i64, max_attempts: u32, now: i64) -> Result<()> {
    for t in store.pool_list_tasks(&TaskFilter::default())? {
        let Some(holder) = t.lease_holder.clone() else { continue };
        if !matches!(t.state, TaskState::Claimed | TaskState::Working | TaskState::Evaluating) {
            continue;
        }
        let Some((kind, who)) = holder.split_once(':') else { continue };
        let life = match (kind, fx.life(who).await) {
            // An orchestrator registered by id with no session of its own is virtual and always present.
            ("orch", Life::Unknown) => Life::Working,
            (_, l) => l,
        };
        let renew = |store: &Store| store.pool_heartbeat(&t.id, &holder, now, ttl).map(|_| ());
        match life {
            Life::Working => {
                if t.state == TaskState::Working {
                    store.pool_touch(&t.id, now)?;
                }
                renew(store)?;
            }
            Life::Quiet if t.state == TaskState::Working && now - t.last_activity_at > stall => {
                // Alive but silent past the window: keep the lease pinned and let the orchestrator decide.
                store.pool_set_stalled(&t.id, true, now)?;
            }
            Life::Quiet | Life::Queued => renew(store)?,
            Life::Ended | Life::Unknown => {
                if t.stalled {
                    store.pool_set_stalled(&t.id, false, now)?;
                }
                match t.state {
                    TaskState::Working => {
                        store.pool_transition(&t.id, None, TaskState::Ready, Some("session ended without finishing"), now, max_attempts)?;
                    }
                    TaskState::Claimed => {
                        store.pool_transition(&t.id, None, TaskState::Ready, Some("orchestrator ended"), now, max_attempts)?;
                    }
                    _ => store.pool_clear_lease(&t.id)?,
                }
            }
        }
    }
    Ok(())
}

async fn claim_top_level(store: &Store, fx: &dyn Effects, orchs: &[PoolOrchestrator], ttl: i64, now: i64) -> Result<()> {
    for o in orchs {
        if fx.life(&o.orchestrator_id).await == Life::Ended {
            continue;
        }
        let queued = store
            .pool_list_tasks(&TaskFilter { state: Some(TaskState::Claimed), owner: Some(o.orchestrator_id.clone()), root: None })?
            .len();
        let room = (o.queue_cap as usize).saturating_sub(queued);
        if room == 0 {
            continue;
        }
        let repo = Path::new(&o.repo);
        if let Err(e) = landing::ensure_integration_branch(repo, &o.integration_branch, &o.base_branch) {
            tracing::warn!("pool: {}: {e:#}", o.orchestrator_id);
            continue;
        }
        let kind = ClaimKind::TopLevel { owner: o.orchestrator_id.clone(), repo: o.repo.clone() };
        store.pool_claim(&format!("orch:{}", o.orchestrator_id), &kind, room, now, ttl)?;
    }
    Ok(())
}

async fn end_stale_sessions(store: &Store, fx: &dyn Effects) -> Result<()> {
    for sid in fx.live_pool_sessions().await {
        let Some(tid) = session_task_id(&sid) else { continue };
        let keep = store.pool_get_task(tid)?.is_some_and(|t| {
            t.session_id.as_deref() == Some(sid.as_str())
                && match (t.state, t.lease_holder.as_deref()) {
                    (TaskState::Working, Some(h)) => h == format!("session:{sid}"),
                    (TaskState::Evaluating, Some(h)) => h == format!("eval:{sid}"),
                    _ => false,
                }
        });
        if !keep {
            if let Err(e) = fx.end_session(&sid).await {
                tracing::warn!("pool: ending {sid}: {e:#}");
            }
        }
    }
    Ok(())
}

/// A split parent's own branch is discarded so its glue run starts fresh from
/// the integration branch (the children's work lands there first).
fn drop_split_branches(store: &Store) -> Result<()> {
    let parents = store.pool_list_tasks(&TaskFilter { state: Some(TaskState::WaitingOnChildren), ..Default::default() })?;
    for t in parents {
        if let Err(e) = landing::delete_branch(Path::new(&t.repo), &t.branch()) {
            tracing::warn!("pool: dropping the branch of split task {}: {e:#}", t.id);
        }
    }
    Ok(())
}

fn find_orch<'a>(orchs: &'a [PoolOrchestrator], t: &Task) -> Option<&'a PoolOrchestrator> {
    orchs.iter().find(|o| Some(o.orchestrator_id.as_str()) == t.owner.as_deref())
}

async fn launch_evaluators(store: &Store, fx: &dyn Effects, orchs: &[PoolOrchestrator], mut free: usize, ttl: i64, now: i64) -> Result<usize> {
    let waiting = store.pool_list_tasks(&TaskFilter { state: Some(TaskState::Evaluating), ..Default::default() })?;
    for t in waiting.into_iter().filter(|t| t.lease_holder.is_none()) {
        if free == 0 {
            break;
        }
        let Some(o) = find_orch(orchs, &t) else { continue };
        let sid = new_session_id(&t, Role::Evaluator);
        store.pool_assign_evaluator(&t.id, &sid, now, ttl)?;
        let prompt = evaluator_prompt(&t, o);
        if let Err(e) = fx.launch(&Launch { task: &t, orch: o, session_id: sid, role: Role::Evaluator, prompt }).await {
            store.pool_transition(&t.id, None, TaskState::Blocked, Some(&format!("evaluator could not start: {e:#}")), now, u32::MAX)?;
        }
        free -= 1;
    }
    Ok(free)
}

async fn launch_workers(store: &Store, fx: &dyn Effects, orchs: &[PoolOrchestrator], free: usize, ttl: i64, max_attempts: u32, now: i64) -> Result<()> {
    if free == 0 {
        return Ok(());
    }
    let all = store.pool_list_tasks(&TaskFilter::default())?;
    let landed: HashSet<String> = all.iter().filter(|t| t.state == TaskState::Landed).map(|t| t.id.clone()).collect();
    let claimed: Vec<Task> = all.iter().filter(|t| t.state == TaskState::Claimed).cloned().collect();
    let mut running: HashMap<String, usize> = HashMap::new();
    for t in all.iter().filter(|t| t.lease_holder.is_some() && matches!(t.state, TaskState::Working | TaskState::Evaluating)) {
        *running.entry(t.owner.clone().unwrap_or_default()).or_insert(0) += 1;
    }
    for id in pick_launches(&claimed, &landed, free, &running) {
        let Some(t) = claimed.iter().find(|t| t.id == id) else { continue };
        let Some(o) = find_orch(orchs, t) else { continue };
        let sid = new_session_id(t, Role::Worker);
        let started = store.pool_claim(&format!("session:{sid}"), &ClaimKind::Subtask { task_id: id.clone() }, 1, now, ttl)?;
        let Some(started) = started.into_iter().next() else { continue };
        let prompt = worker_prompt(&started, o);
        if let Err(e) = fx.launch(&Launch { task: &started, orch: o, session_id: sid, role: Role::Worker, prompt }).await {
            tracing::warn!("pool: starting {id}: {e:#}");
            store.pool_transition(&id, None, TaskState::Ready, Some(&format!("spawn failed: {e:#}")), now, max_attempts)?;
        }
    }
    Ok(())
}

async fn land(store: &Store, orchs: &[PoolOrchestrator], landing_base: &Path, max_attempts: u32, now: i64) -> Result<()> {
    for o in orchs {
        for _ in 0..16 {
            let all = store.pool_list_tasks(&TaskFilter::default())?;
            let landed: HashSet<String> = all.iter().filter(|t| t.state == TaskState::Landed).map(|t| t.id.clone()).collect();
            let queue: Vec<Task> = all
                .into_iter()
                .filter(|t| t.state == TaskState::InMergeQueue && t.owner.as_deref() == Some(o.orchestrator_id.as_str()))
                .collect();
            let Some(id) = landing::next_to_land(&queue, &landed) else { break };
            let Some(t) = queue.iter().find(|t| t.id == id) else { break };
            let (repo, dir) = (std::path::PathBuf::from(&o.repo), landing::landing_dir(landing_base, Path::new(&o.repo)));
            let (integration, branch) = (o.integration_branch.clone(), t.branch());
            let message = format!("land {}: {}", t.id, t.title);
            let outcome = tokio::task::spawn_blocking(ninox_core::test_isolation::propagate(move || {
                landing::land_branch(&repo, &dir, &integration, &branch, &message)
            }))
            .await
            .context("landing task panicked")?;
            match outcome {
                Ok(LandOutcome::Merged { sha }) => {
                    store.pool_transition(&t.id, None, TaskState::Landed, Some(&format!("merged {sha}")), now, max_attempts)?;
                }
                Ok(LandOutcome::Conflict { files }) => {
                    let note = format!(
                        "conflict landing into {}: {}. Merge {} into {} and resolve",
                        o.integration_branch, files.join(", "), o.integration_branch, t.branch()
                    );
                    store.pool_transition(&t.id, None, TaskState::Ready, Some(&note), now, max_attempts)?;
                }
                Err(e) => {
                    tracing::warn!("pool: landing {}: {e:#}", t.id);
                    store.pool_transition(&t.id, None, TaskState::Blocked, Some(&format!("landing failed: {e:#}")), now, u32::MAX)?;
                }
            }
        }
    }
    Ok(())
}

// ── the real world ──────────────────────────────────────────────────────────

pub struct RealEffects {
    store: Arc<Store>,
    config: AppConfig,
}

impl RealEffects {
    pub fn new(store: Arc<Store>, config: AppConfig) -> Self {
        Self { store, config }
    }

    fn queued_ids(&self) -> HashSet<String> {
        self.store.list_queue().unwrap_or_default().into_iter().map(|e| e.id).collect()
    }
}

#[async_trait]
impl Effects for RealEffects {
    async fn life(&self, id: &str) -> Life {
        use ninox_core::types::ActivityState;
        match self.store.get_session(id) {
            Ok(Some(s)) if s.status.is_terminal() => Life::Ended,
            Ok(Some(s)) => match s.activity {
                ActivityState::Idle | ActivityState::Blocked => Life::Quiet,
                _ => Life::Working,
            },
            Ok(None) if self.queued_ids().contains(id) => Life::Queued,
            Ok(None) => Life::Unknown,
            Err(_) => Life::Unknown,
        }
    }

    async fn live_pool_sessions(&self) -> Vec<String> {
        self.store
            .list_sessions()
            .unwrap_or_default()
            .into_iter()
            .filter(|s| !s.status.is_terminal() && ninox_core::pool::is_pool_session_id(&s.id))
            .map(|s| s.id)
            .collect()
    }

    async fn launch(&self, l: &Launch<'_>) -> Result<()> {
        let type_name = match l.role {
            Role::Worker => "Implementor",
            Role::Evaluator => "Evaluator",
        };
        let registry = self.config.worker_type_registry();
        let spec = crate::cli::resolve_requested_worker_type(&registry, type_name)
            .map_err(|_| anyhow::anyhow!("worker type '{type_name}' can't be spawned as a worker"))?;
        let agent = ninox_core::model_resolution::effective_agent(
            &ninox_core::model_resolution::SpawnModelRequest::worker(Some(&spec)),
            &self.config,
        )
        .agent;
        anyhow::ensure!(self.config.registry().spec(&agent.harness).worker_args.is_some(), "harness '{}' has no worker mode", agent.harness);
        let brain = match self.store.get_session(&l.orch.orchestrator_id)? {
            Some(row) => ninox_core::brain_set::BrainSet::from_session(&row, &self.config),
            None => ninox_core::brain_set::resolve_child(&self.store, None, &self.config, &[], None)?,
        };
        let launch = crate::session_queue::WorkerLaunch {
            id: l.session_id.clone(),
            workspace: l.task.repo.clone(),
            display_name: format!("{} {}", l.task.id, l.task.title),
            summary: crate::cli::first_line(&l.task.title, 140),
            prompt: spec.compose_prompt(&l.prompt)?,
            orchestrator_id: Some(l.orch.orchestrator_id.clone()),
            agent,
            worker_type: Some(spec.name.clone()),
            success_criteria: crate::cli::resolve_success_criteria(&[], &[], true),
            started_at: now_ms(),
            ninox_brain: Some(brain.write_str()),
            ninox_config: std::env::var("NINOX_CONFIG").ok(),
            brain: Some(brain),
            pool: Some(crate::session_queue::PoolWorktree {
                branch: l.task.branch(),
                start_point: l.orch.integration_branch.clone(),
            }),
        };
        crate::cli::admit_and_launch_worker(&self.store, &self.config, launch, false).await.map(|_| ())
    }

    async fn end_session(&self, id: &str) -> Result<()> {
        let _ = ninox_core::runtime::kill_session(id).await;
        let Some(mut row) = self.store.get_session(id)? else { return Ok(()) };
        if !row.status.is_terminal() {
            row.status = ninox_core::types::SessionStatus::Terminated;
            row.terminal_at = Some(now_ms());
            self.store.upsert_session(&row)?;
        }
        if let Some(ws) = row.workspace_path.as_deref() {
            let suffix = format!("/.claude/worktrees/{id}");
            if let Some(repo) = ws.strip_suffix(&suffix) {
                let _ = std::process::Command::new("git")
                    .args(["-C", repo, "worktree", "remove", "--force", ws])
                    .output();
            }
        }
        Ok(())
    }

    fn free_slots(&self) -> usize {
        let limit = self.config.limits.limit_for(None).map_or(usize::MAX / 2, |l| l as usize);
        let running = self.store.running_session_count(None).unwrap_or(0);
        let queued = self.store.list_queue().map(|q| q.len()).unwrap_or(0);
        limit.saturating_sub(running + queued)
    }
}

/// What `Poller::with_pool_driver` runs. Spawns can take a while, so the work
/// runs off the poller's tick, at most one run at a time.
pub fn driver(store: Arc<Store>) -> PoolDriver {
    let running = Arc::new(std::sync::atomic::AtomicBool::new(false));
    Arc::new(move |now: i64| {
        let (store, running) = (store.clone(), running.clone());
        Box::pin(async move {
            if running.swap(true, std::sync::atomic::Ordering::AcqRel) {
                return;
            }
            tokio::spawn(async move {
                let config = AppConfig::load_or_default();
                if config.pool.enabled {
                    let base = AppConfig::sessions_dir().join("pool-landing");
                    let fx = RealEffects::new(store.clone(), config.clone());
                    tick(&store, &config, &fx, &base, now).await;
                }
                running.store(false, std::sync::atomic::Ordering::Release);
            });
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ninox_core::pool::{NewChild, NewTask, SplitLimits};
    use ninox_core::store::FleetEventKind;
    use std::process::Command;
    use std::sync::Mutex;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C").arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[derive(Default)]
    struct FakeState {
        lives: HashMap<String, Life>,
        launched: Vec<(String, Role, String, String)>,
        ended: Vec<String>,
        free: usize,
        fail_launch: bool,
        /// (file, body) a worker "writes" on its branch when launched.
        writes: HashMap<String, (String, String)>,
    }

    struct Fake {
        st: Mutex<FakeState>,
        repo: std::path::PathBuf,
    }

    impl Fake {
        fn launched(&self) -> Vec<(String, Role, String, String)> {
            self.st.lock().unwrap().launched.clone()
        }
        fn set_life(&self, id: &str, l: Life) {
            self.st.lock().unwrap().lives.insert(id.to_string(), l);
        }
    }

    #[async_trait]
    impl Effects for Fake {
        async fn life(&self, id: &str) -> Life {
            self.st.lock().unwrap().lives.get(id).copied().unwrap_or(Life::Unknown)
        }
        async fn live_pool_sessions(&self) -> Vec<String> {
            let st = self.st.lock().unwrap();
            st.lives.iter().filter(|(id, l)| ninox_core::pool::is_pool_session_id(id) && matches!(l, Life::Working | Life::Quiet)).map(|(i, _)| i.clone()).collect()
        }
        async fn launch(&self, l: &Launch<'_>) -> Result<()> {
            let mut st = self.st.lock().unwrap();
            if st.fail_launch {
                anyhow::bail!("no such harness");
            }
            if l.role == Role::Worker {
                let branch = l.task.branch();
                if git_try(&self.repo, &["show-ref", "--verify", "--quiet", &format!("refs/heads/{branch}")]).is_err() {
                    git(&self.repo, &["branch", &branch, &l.orch.integration_branch]);
                }
                if let Some((file, body)) = st.writes.get(&l.task.title) {
                    let wt = self.repo.parent().unwrap().join(format!("w-{}", l.session_id));
                    ninox_core::pool::landing::free_branch(&self.repo, &branch)?;
                    git(&self.repo, &["worktree", "add", &wt.to_string_lossy(), &branch]);
                    std::fs::write(wt.join(file), body)?;
                    git(&wt, &["add", "."]);
                    git(&wt, &["commit", "-q", "--allow-empty", "-m", &format!("work for {}", l.task.title)]);
                    git(&self.repo, &["worktree", "remove", "--force", &wt.to_string_lossy()]);
                }
            }
            st.lives.insert(l.session_id.clone(), Life::Working);
            st.launched.push((l.session_id.clone(), l.role, l.task.id.clone(), l.prompt.clone()));
            Ok(())
        }
        async fn end_session(&self, id: &str) -> Result<()> {
            let mut st = self.st.lock().unwrap();
            st.lives.insert(id.to_string(), Life::Ended);
            st.ended.push(id.to_string());
            Ok(())
        }
        fn free_slots(&self) -> usize {
            self.st.lock().unwrap().free
        }
    }

    fn git_try(dir: &Path, args: &[&str]) -> Result<()> {
        let out = Command::new("git").arg("-C").arg(dir).args(args).output()?;
        anyhow::ensure!(out.status.success());
        Ok(())
    }

    struct World {
        _iso: ninox_core::test_isolation::Isolation,
        _dir: tempfile::TempDir,
        store: Store,
        fx: Fake,
        config: AppConfig,
        repo: std::path::PathBuf,
        landing: std::path::PathBuf,
        now: i64,
    }

    const TTL_MS: i64 = 120_000;

    fn world(free: usize) -> World {
        let iso = ninox_core::test_isolation::isolate();
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("base.txt"), "base\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "base"]);
        let store = Store::open(Path::new(":memory:")).unwrap();
        store
            .pool_register_orchestrator(&PoolOrchestrator {
                orchestrator_id: "orch".into(),
                repo: repo.to_string_lossy().into(),
                integration_branch: "integ".into(),
                base_branch: "main".into(),
                queue_cap: 3,
            })
            .unwrap();
        let mut config = AppConfig::default();
        config.pool.enabled = true;
        let fx = Fake { st: Mutex::new(FakeState { free, ..Default::default() }), repo: repo.clone() };
        World { _iso: iso, landing: dir.path().join("landing"), _dir: dir, store, fx, config, repo, now: 1_000_000 }
    }

    impl World {
        fn add(&self, title: &str, deps: &[&str]) -> Task {
            let new = NewTask {
                title: title.into(),
                context: format!("do {title}"),
                acceptance: vec![format!("{title} works")],
                deps: deps.iter().map(|d| d.to_string()).collect(),
                repo: self.repo.to_string_lossy().into(),
                ..Default::default()
            };
            self.store.pool_add_task(&new, self.now).unwrap().0
        }
        async fn tick(&mut self) {
            self.now += 1_000;
            tick(&self.store, &self.config, &self.fx, &self.landing, self.now).await;
        }
        fn task(&self, id: &str) -> Task {
            self.store.pool_get_task(id).unwrap().unwrap()
        }
        fn state(&self, id: &str) -> TaskState {
            self.task(id).state
        }
        /// What the worker does through the API: hand the task to evaluation.
        fn worker_done(&self, id: &str) {
            let t = self.task(id);
            self.store.pool_transition(id, t.lease_holder.as_deref(), TaskState::Evaluating, None, self.now, 3).unwrap();
        }
        fn verdict(&self, id: &str, pass: bool, note: &str) {
            let t = self.task(id);
            self.store.pool_verdict(id, t.lease_holder.as_deref(), pass, note, self.now, 3).unwrap();
        }
        fn integration_files(&self) -> Vec<String> {
            git(&self.repo, &["ls-tree", "-r", "--name-only", "integ"]).lines().map(str::to_string).collect()
        }
    }

    #[tokio::test]
    async fn driver_is_a_noop_when_the_pool_is_disabled() {
        let mut w = world(5);
        let a = w.add("a", &[]);
        w.config.pool.enabled = false;
        w.tick().await;
        assert_eq!(w.state(&a.id), TaskState::Ready);
        assert!(w.fx.launched().is_empty());
    }

    #[tokio::test]
    async fn claims_up_to_the_queue_cap_and_starts_only_into_free_slots() {
        let mut w = world(2);
        let ids: Vec<_> = (0..5).map(|i| w.add(&format!("t{i}"), &[]).id).collect();
        w.tick().await;
        let states: Vec<_> = ids.iter().map(|i| w.state(i)).collect();
        assert_eq!(states.iter().filter(|s| **s == TaskState::Working).count(), 2, "two free slots");
        assert_eq!(states.iter().filter(|s| **s == TaskState::Claimed).count(), 1, "queue cap 3 minus the two started");
        assert_eq!(states.iter().filter(|s| **s == TaskState::Ready).count(), 2);
        let launched = w.fx.launched();
        assert_eq!(launched.len(), 2);
        assert!(launched[0].0.starts_with(&format!("pool-{}-a0-", launched[0].2)));
        assert!(launched[0].3.contains("Acceptance criteria") && launched[0].3.contains(&format!("pool/{}", launched[0].2)));
        assert!(w.repo.join(".git").exists() && git(&w.repo, &["branch", "--list", "integ"]).contains("integ"), "integration branch created");
    }

    #[tokio::test]
    async fn dependents_start_only_after_their_dependency_has_landed() {
        let mut w = world(5);
        let a = w.add("a", &[]);
        let b = w.add("b", &["x"].iter().map(|_| a.id.as_str()).collect::<Vec<_>>());
        w.fx.st.lock().unwrap().writes.insert("a".into(), ("a.txt".into(), "a".into()));
        w.tick().await;
        assert_eq!((w.state(&a.id), w.state(&b.id)), (TaskState::Working, TaskState::Waiting));
        w.worker_done(&a.id);
        w.tick().await;
        let eval = w.fx.launched().into_iter().find(|l| l.1 == Role::Evaluator).expect("an evaluator was launched");
        assert!(eval.3.contains("Do not edit code"));
        w.verdict(&a.id, true, "ok");
        w.tick().await;
        assert_eq!(w.state(&a.id), TaskState::Landed);
        assert!(w.integration_files().contains(&"a.txt".to_string()));
        w.tick().await;
        assert_eq!(w.state(&b.id), TaskState::Working, "b started once a landed");
    }

    #[tokio::test]
    async fn finished_worker_session_is_ended_and_exactly_one_evaluator_is_launched() {
        let mut w = world(5);
        let a = w.add("a", &[]);
        w.fx.st.lock().unwrap().writes.insert("a".into(), ("a.txt".into(), "a".into()));
        w.tick().await;
        let worker_sid = w.task(&a.id).session_id.unwrap();
        w.worker_done(&a.id);
        w.tick().await;
        w.tick().await;
        w.tick().await;
        assert!(w.fx.st.lock().unwrap().ended.contains(&worker_sid), "worker session ended");
        assert_eq!(w.fx.launched().iter().filter(|l| l.1 == Role::Evaluator).count(), 1);
        assert!(w.task(&a.id).lease_holder.unwrap().starts_with("eval:"));
    }

    #[tokio::test]
    async fn failed_evaluation_requeues_with_feedback_in_the_next_workers_prompt() {
        let mut w = world(5);
        let a = w.add("a", &[]);
        w.fx.st.lock().unwrap().writes.insert("a".into(), ("a.txt".into(), "a".into()));
        w.tick().await;
        w.worker_done(&a.id);
        w.tick().await;
        w.verdict(&a.id, false, "missing the edge case");
        assert_eq!(w.state(&a.id), TaskState::Ready);
        w.tick().await;
        let second = w.fx.launched().into_iter().filter(|l| l.1 == Role::Worker).nth(1).expect("second worker");
        assert!(second.3.contains("Feedback from the previous attempt") && second.3.contains("missing the edge case"));
        assert!(second.0.contains("-a1-"), "attempt counted in the session id: {}", second.0);
    }

    #[tokio::test]
    async fn a_dead_worker_session_requeues_its_task_at_once() {
        let mut w = world(5);
        let a = w.add("a", &[]);
        w.tick().await;
        let sid = w.task(&a.id).session_id.unwrap();
        w.fx.set_life(&sid, Life::Ended);
        w.tick().await;
        let t = w.task(&a.id);
        assert_eq!(t.attempt, 1);
        assert_eq!(t.note.as_deref(), Some("session ended without finishing"));
        assert_eq!(w.fx.launched().len(), 2, "requeued, claimed and started again in a fresh session");
    }

    #[tokio::test]
    async fn expired_lease_with_an_unknown_session_requeues_the_task() {
        let mut w = world(0);
        let a = w.add("a", &[]);
        w.tick().await;
        assert_eq!(w.state(&a.id), TaskState::Claimed, "no free slots: queued, not running");
        w.now += TTL_MS * 5;
        w.fx.set_life("orch", Life::Ended);
        w.tick().await;
        assert_eq!(w.state(&a.id), TaskState::Ready, "the orchestrator ended, so its claim returned to the pool");
    }

    #[tokio::test]
    async fn a_live_but_silent_worker_is_marked_stalled_and_never_auto_released() {
        let mut w = world(5);
        let a = w.add("a", &[]);
        w.tick().await;
        let sid = w.task(&a.id).session_id.unwrap();
        w.fx.set_life(&sid, Life::Quiet);
        w.now += ms(w.config.pool.stall_window_secs) + 5_000;
        w.tick().await;
        assert!(w.task(&a.id).stalled);
        assert_eq!(w.store.query_fleet_events(&ninox_core::store::FleetEventQuery { kinds: vec![FleetEventKind::TaskStalled], ..Default::default() }).unwrap().len(), 1);
        w.now += TTL_MS * 20;
        w.tick().await;
        assert_eq!(w.state(&a.id), TaskState::Working, "still held; the orchestrator decides");
        w.fx.set_life(&sid, Life::Working);
        w.tick().await;
        assert!(!w.task(&a.id).stalled, "activity clears the flag");
    }

    #[tokio::test]
    async fn spawn_failure_returns_the_task_with_a_note() {
        let mut w = world(5);
        let a = w.add("a", &[]);
        w.fx.st.lock().unwrap().fail_launch = true;
        w.tick().await;
        let t = w.task(&a.id);
        assert_eq!(t.state, TaskState::Claimed.max_ready());
        assert!(t.note.unwrap().contains("spawn failed"));
    }

    #[tokio::test]
    async fn conflict_requeues_to_a_fresh_worker_on_the_same_branch_and_lands_in_order() {
        let mut w = world(5);
        let a = w.add("a", &[]);
        let b = w.add("b", &[]);
        {
            let mut st = w.fx.st.lock().unwrap();
            st.writes.insert("a".into(), ("shared.txt".into(), "from a\n".into()));
            st.writes.insert("b".into(), ("shared.txt".into(), "from b\n".into()));
        }
        w.tick().await;
        for id in [&a.id, &b.id] {
            w.worker_done(id);
        }
        w.tick().await;
        w.verdict(&a.id, true, "ok");
        w.verdict(&b.id, true, "ok");
        w.tick().await;
        // Whichever queued first landed; the other hit the conflict and went back for a fresh worker.
        let (first, second) = if w.state(&a.id) == TaskState::Landed { (&a, &b) } else { (&b, &a) };
        assert_eq!(w.state(&first.id), TaskState::Landed);
        let b_task = w.task(&second.id);
        assert!(matches!(b_task.state, TaskState::Ready | TaskState::Claimed | TaskState::Working), "{:?}", b_task.state);
        assert!(b_task.note.as_deref().unwrap_or("").starts_with("conflict"), "{:?}", b_task.note);
        assert_eq!(b_task.attempt, 1);
        assert_eq!(git(&w.landing_dir(), &["status", "--porcelain"]), "", "integration left clean");
        w.tick().await;
        let again = w.fx.launched().into_iter().rfind(|l| l.1 == Role::Worker && l.2 == second.id).unwrap();
        assert!(again.3.contains("git merge integ"), "the retry prompt says how to resolve");
    }

    #[tokio::test]
    async fn split_children_land_before_the_glue_task() {
        let mut w = world(5);
        let p = w.add("parent", &[]);
        {
            let mut st = w.fx.st.lock().unwrap();
            for (t, f) in [("c1", "c1.txt"), ("c2", "c2.txt"), ("parent", "glue.txt")] {
                st.writes.insert(t.into(), (f.into(), t.into()));
            }
        }
        w.tick().await;
        let holder = w.task(&p.id).lease_holder;
        let kids = w
            .store
            .pool_split(
                &p.id,
                holder.as_deref(),
                &[
                    NewChild { title: "c1".into(), context: String::new(), acceptance: vec![], deps_on: vec![] },
                    NewChild { title: "c2".into(), context: String::new(), acceptance: vec![], deps_on: vec![0] },
                ],
                &SplitLimits::from(&w.config.pool),
                w.now,
            )
            .unwrap();
        assert_eq!(w.state(&p.id), TaskState::WaitingOnChildren);
        for step in 0..40 {
            w.tick().await;
            for t in w.store.pool_list_tasks(&TaskFilter::default()).unwrap() {
                match t.state {
                    TaskState::Working if t.lease_holder.as_deref().is_some_and(|h| h.starts_with("session:")) => {
                        let sid = t.lease_holder.clone().unwrap();
                        if w.fx.st.lock().unwrap().lives.get(&sid["session:".len()..]) == Some(&Life::Working) {
                            w.worker_done(&t.id);
                        }
                    }
                    TaskState::Evaluating if t.lease_holder.as_deref().is_some_and(|h| h.starts_with("eval:")) => w.verdict(&t.id, true, "ok"),
                    _ => {}
                }
            }
            if w.state(&p.id) == TaskState::Landed {
                let log = git(&w.repo, &["log", "--format=%s", "--first-parent", "integ"]);
                let order: Vec<_> = log.lines().filter(|l| l.starts_with("land ")).collect::<Vec<_>>().into_iter().rev().collect();
                assert_eq!(order.len(), 3, "{log}");
                assert!(order[0].contains("c1") && order[1].contains("c2") && order[2].contains("parent"), "{order:?} after {step} ticks");
                assert_eq!(kids.len(), 2);
                return;
            }
        }
        panic!("the split tree never landed: {:?}", w.store.pool_list_tasks(&TaskFilter::default()).unwrap().iter().map(|t| (t.title.clone(), t.state)).collect::<Vec<_>>());
    }

    trait MaxReady {
        fn max_ready(self) -> TaskState;
    }
    impl MaxReady for TaskState {
        /// After a failed spawn the task is back in `ready` or re-claimed by the same tick's queue.
        fn max_ready(self) -> TaskState {
            TaskState::Ready
        }
    }

    impl World {
        fn landing_dir(&self) -> std::path::PathBuf {
            landing::landing_dir(&self.landing, &self.repo)
        }
    }
}
