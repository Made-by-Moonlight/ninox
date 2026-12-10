//! Persistence for `crate::pool`: the task registry and the orchestrators
//! that opted into pool mode. Every mutation runs read→apply→write in one
//! immediate transaction and appends its fleet event in that same
//! transaction.
//!
//! Auth note for slice 4 (remotes): `holder` strings are claims checked
//! against the stored lease, not authenticated identities.

use super::fleet_events::insert_fleet_event;
use super::{FleetEventKind, NewFleetEvent, Store};
use crate::pool::split::{self, NewChild, SplitLimits};
use crate::pool::state::{can_transition, is_retry_edge, transition_error};
use crate::pool::task::{NewTask, Task, TaskRef, TaskState};
use crate::pool::PoolError;
use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};

pub(super) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS pool_tasks (
        id TEXT PRIMARY KEY,
        ref TEXT UNIQUE,
        title TEXT NOT NULL,
        context TEXT NOT NULL,
        acceptance TEXT NOT NULL DEFAULT '[]',
        domain TEXT,
        needs TEXT NOT NULL DEFAULT '[]',
        deps TEXT NOT NULL DEFAULT '[]',
        parent TEXT,
        split_depth INTEGER NOT NULL DEFAULT 0,
        root TEXT NOT NULL,
        repo TEXT NOT NULL,
        state TEXT NOT NULL,
        owner TEXT,
        lease_holder TEXT,
        lease_expires_at INTEGER,
        session_id TEXT,
        attempt INTEGER NOT NULL DEFAULT 0,
        note TEXT,
        stalled INTEGER NOT NULL DEFAULT 0,
        last_activity_at INTEGER NOT NULL,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
    );
    CREATE INDEX IF NOT EXISTS pool_tasks_state ON pool_tasks (state);
    CREATE INDEX IF NOT EXISTS pool_tasks_root ON pool_tasks (root);
    CREATE TABLE IF NOT EXISTS pool_orchestrators (
        orchestrator_id TEXT PRIMARY KEY,
        repo TEXT NOT NULL,
        integration_branch TEXT NOT NULL,
        base_branch TEXT NOT NULL,
        queue_cap INTEGER NOT NULL
    );
";

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(SCHEMA)?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolOrchestrator {
    pub orchestrator_id: String,
    pub repo: String,
    pub integration_branch: String,
    pub base_branch: String,
    pub queue_cap: u32,
}

#[derive(Debug, Clone, Default)]
pub struct TaskFilter {
    pub state: Option<TaskState>,
    pub owner: Option<String>,
    pub root: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimKind {
    /// Move `ready` tasks into `owner`'s local queue: unowned top-level
    /// tasks of the owner's repo, plus ready children of its own trees.
    TopLevel { owner: String, repo: String },
    /// Start one queued task of `owner` under a session lease.
    Subtask { task_id: String },
}

const COLS: &str = "id, ref, title, context, acceptance, domain, needs, deps, parent, split_depth, root, repo, state, \
    owner, lease_holder, lease_expires_at, session_id, attempt, note, stalled, last_activity_at, created_at, updated_at";

fn json_vec(s: String) -> Vec<String> {
    serde_json::from_str(&s).unwrap_or_default()
}

fn row_to_task(r: &rusqlite::Row<'_>) -> rusqlite::Result<Task> {
    let state: String = r.get(12)?;
    Ok(Task {
        id: r.get(0)?,
        ref_: r.get(1)?,
        title: r.get(2)?,
        context: r.get(3)?,
        acceptance: json_vec(r.get(4)?),
        domain: r.get(5)?,
        needs: json_vec(r.get(6)?),
        deps: json_vec(r.get(7)?),
        parent: r.get(8)?,
        split_depth: r.get::<_, i64>(9)?.max(0) as u32,
        root: r.get(10)?,
        repo: r.get(11)?,
        state: TaskState::parse(&state).unwrap_or(TaskState::Blocked),
        owner: r.get(13)?,
        lease_holder: r.get(14)?,
        lease_expires_at: r.get(15)?,
        session_id: r.get(16)?,
        attempt: r.get::<_, i64>(17)?.max(0) as u32,
        note: r.get(18)?,
        stalled: r.get::<_, i64>(19)? != 0,
        last_activity_at: r.get(20)?,
        created_at: r.get(21)?,
        updated_at: r.get(22)?,
    })
}

fn get(conn: &Connection, id: &str) -> Result<Option<Task>> {
    Ok(conn
        .query_row(&format!("SELECT {COLS} FROM pool_tasks WHERE id = ?1"), params![id], row_to_task)
        .optional()?)
}

fn require(conn: &Connection, id: &str) -> Result<Task> {
    get(conn, id)?.ok_or_else(|| anyhow::Error::new(PoolError::NotFound(id.to_string())))
}

fn state_of(conn: &Connection, id: &str) -> Result<Option<TaskState>> {
    Ok(get(conn, id)?.map(|t| t.state))
}

fn new_id() -> String {
    format!("t-{}", &uuid::Uuid::new_v4().simple().to_string()[..8])
}

fn lease_mismatch(t: &Task, holder: Option<&str>) -> anyhow::Error {
    anyhow::Error::new(PoolError::LeaseMismatch { task: t.id.clone(), holder: holder.map(str::to_string) })
}

/// A caller must be the lease holder when a lease exists. `None` is the
/// trusted in-process driver.
fn check_holder(t: &Task, holder: Option<&str>) -> Result<()> {
    match (&t.lease_holder, holder) {
        (Some(_), None) => Ok(()),
        (Some(l), Some(h)) if l == h => Ok(()),
        (Some(_), Some(_)) => Err(lease_mismatch(t, holder)),
        (None, Some(h)) if t.state == TaskState::Working || t.state == TaskState::Claimed || t.state == TaskState::Evaluating => {
            Err(lease_mismatch(t, Some(h)))
        }
        (None, _) => Ok(()),
    }
}

fn event(conn: &Connection, t: &Task, from: Option<TaskState>, to: TaskState, now: i64) -> Result<()> {
    insert_fleet_event(
        conn,
        &NewFleetEvent {
            at: now,
            session_id: t.session_id.clone().unwrap_or_else(|| "pool".into()),
            orchestrator_id: t.owner.clone(),
            kind: FleetEventKind::TaskTransition,
            summary: format!("{}: {} → {}", t.title, from.map_or("new", TaskState::as_str), to.as_str()),
            reference: t.id.clone(),
            detail: Some(serde_json::json!({
                "task": t.id, "from": from.map(TaskState::as_str), "to": to.as_str(),
                "attempt": t.attempt, "note": t.note,
            })),
        },
    )?;
    Ok(())
}

struct NewRow<'a> {
    new: &'a NewTask,
    ref_key: Option<String>,
    parent: Option<&'a Task>,
    state: TaskState,
}

fn insert_task(conn: &Connection, row: NewRow<'_>, now: i64) -> Result<Task> {
    let id = new_id();
    let (parent, depth, root, owner) = match row.parent {
        Some(p) => (Some(p.id.clone()), p.split_depth + 1, p.root.clone(), p.owner.clone()),
        None => (None, 0, id.clone(), None),
    };
    conn.execute(
        "INSERT INTO pool_tasks (id, ref, title, context, acceptance, domain, needs, deps, parent, split_depth, root, repo,
            state, owner, attempt, stalled, last_activity_at, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, 0, 0, ?15, ?15, ?15)",
        params![
            id, row.ref_key, row.new.title, row.new.context, serde_json::to_string(&row.new.acceptance)?,
            row.new.domain, serde_json::to_string(&row.new.needs)?, serde_json::to_string(&row.new.deps)?,
            parent, depth as i64, root, row.new.repo, row.state.as_str(), owner, now,
        ],
    )?;
    let t = require(conn, &id)?;
    event(conn, &t, None, t.state, now)?;
    Ok(t)
}

fn all_landed(conn: &Connection, deps: &[String]) -> Result<bool> {
    for d in deps {
        if state_of(conn, d)? != Some(TaskState::Landed) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Writes `to` (and the lease/attempt consequences) for `t`, with its event.
fn apply(conn: &Connection, t: &Task, to: TaskState, note: Option<&str>, now: i64, max_attempts: u32) -> Result<Task> {
    let mut to = to;
    let mut attempt = t.attempt;
    let mut note = note.map(str::to_string).or_else(|| t.note.clone());
    if is_retry_edge(t.state, to) {
        attempt += 1;
        if attempt >= max_attempts {
            to = TaskState::Blocked;
            note = Some(format!("blocked after {attempt} attempts: {}", note.unwrap_or_default()));
        }
    }
    if t.state == TaskState::Blocked && to == TaskState::Ready {
        attempt = 0;
    }
    // Anything that evaluates, lands, queues, blocks, waits or returns to the
    // pool holds no lease; an evaluator's lease is set by `pool_assign_evaluator`.
    let keeps_lease = matches!(to, TaskState::Claimed | TaskState::Working);
    let release_owner = to == TaskState::Ready && t.state == TaskState::Claimed && t.parent.is_none();
    conn.execute(
        "UPDATE pool_tasks SET state = ?2, attempt = ?3, note = ?4, stalled = 0, last_activity_at = ?5, updated_at = ?5,
            lease_holder = CASE WHEN ?6 THEN lease_holder ELSE NULL END,
            lease_expires_at = CASE WHEN ?6 THEN lease_expires_at ELSE NULL END,
            session_id = CASE WHEN ?7 THEN NULL ELSE session_id END,
            owner = CASE WHEN ?8 THEN NULL ELSE owner END
         WHERE id = ?1",
        params![t.id, to.as_str(), attempt as i64, note, now, keeps_lease, to == TaskState::Ready, release_owner],
    )?;
    let out = require(conn, &t.id)?;
    event(conn, &out, Some(t.state), to, now)?;
    if to == TaskState::Landed {
        promote_dependents(conn, now)?;
    }
    Ok(out)
}

/// `waiting → ready` for tasks whose deps all landed; `waiting_on_children →
/// ready` (the glue run) once every child landed.
fn promote_dependents(conn: &Connection, now: i64) -> Result<()> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLS} FROM pool_tasks WHERE state IN ('waiting', 'waiting_on_children') ORDER BY created_at, id"
    ))?;
    let pending: Vec<Task> = stmt.query_map([], row_to_task)?.collect::<rusqlite::Result<_>>()?;
    for t in pending {
        if all_landed(conn, &t.deps)? {
            apply(conn, &t, TaskState::Ready, None, now, u32::MAX)?;
        }
    }
    Ok(())
}

impl Store {
    pub fn pool_add_task(&self, new: &NewTask, now: i64) -> Result<(Task, bool)> {
        if new.title.trim().is_empty() {
            return Err(PoolError::Invalid("task title is empty".into()).into());
        }
        let ref_key = new.ref_.as_deref().map(|r| TaskRef::parse(r).map(|r| r.key())).transpose()
            .map_err(|e| anyhow::Error::new(PoolError::Invalid(e.to_string())))?;
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(key) = &ref_key {
            let existing: Option<String> =
                tx.query_row("SELECT id FROM pool_tasks WHERE ref = ?1", params![key], |r| r.get(0)).optional()?;
            if let Some(id) = existing {
                return Ok((require(&tx, &id)?, false));
            }
        }
        for d in &new.deps {
            if get(&tx, d)?.is_none() {
                return Err(PoolError::Invalid(format!("unknown dependency {d}")).into());
            }
        }
        let state = if all_landed(&tx, &new.deps)? { TaskState::Ready } else { TaskState::Waiting };
        let t = insert_task(&tx, NewRow { new, ref_key, parent: None, state }, now)?;
        tx.commit()?;
        Ok((t, true))
    }

    /// Registers a parsed plan atomically (all tasks or none). Tasks already
    /// known by ref are returned in `existing` and keep their state.
    pub fn pool_import(&self, plan: &[crate::pool::plan_import::PlanTask], now: i64) -> Result<(Vec<Task>, Vec<Task>)> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (mut created, mut existing) = (Vec::new(), Vec::new());
        for p in plan {
            let key = p.new.ref_.as_deref().map(|r| TaskRef::parse(r).map(|r| r.key())).transpose()
                .map_err(|e| anyhow::Error::new(PoolError::Invalid(e.to_string())))?;
            if let Some(key) = &key {
                let id: Option<String> =
                    tx.query_row("SELECT id FROM pool_tasks WHERE ref = ?1", params![key], |r| r.get(0)).optional()?;
                if let Some(id) = id {
                    existing.push(require(&tx, &id)?);
                    continue;
                }
            }
            let mut deps = Vec::new();
            for d in &p.dep_refs {
                let id: Option<String> =
                    tx.query_row("SELECT id FROM pool_tasks WHERE ref = ?1", params![d], |r| r.get(0)).optional()?;
                deps.push(id.ok_or_else(|| anyhow::Error::new(PoolError::Invalid(format!("unknown dependency {d}"))))?);
            }
            let mut new = p.new.clone();
            new.deps = deps;
            let state = if all_landed(&tx, &new.deps)? { TaskState::Ready } else { TaskState::Waiting };
            created.push(insert_task(&tx, NewRow { new: &new, ref_key: key, parent: None, state }, now)?);
        }
        tx.commit()?;
        Ok((created, existing))
    }

    pub fn pool_get_task(&self, id: &str) -> Result<Option<Task>> {
        get(&self.conn.lock().unwrap(), id)
    }

    pub fn pool_list_tasks(&self, f: &TaskFilter) -> Result<Vec<Task>> {
        let mut sql = format!("SELECT {COLS} FROM pool_tasks WHERE 1=1");
        let mut args: Vec<String> = Vec::new();
        if let Some(s) = f.state {
            sql.push_str(" AND state = ?");
            args.push(s.as_str().into());
        }
        if let Some(o) = &f.owner {
            sql.push_str(" AND owner = ?");
            args.push(o.clone());
        }
        if let Some(r) = &f.root {
            sql.push_str(" AND root = ?");
            args.push(r.clone());
        }
        sql.push_str(" ORDER BY created_at, rowid");
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(args.iter()), row_to_task)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn pool_claim(&self, holder: &str, kind: &ClaimKind, limit: usize, now: i64, ttl_ms: i64) -> Result<Vec<Task>> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut out = Vec::new();
        match kind {
            ClaimKind::TopLevel { owner, repo } => {
                let mut stmt = tx.prepare(&format!(
                    "SELECT {COLS} FROM pool_tasks WHERE state = 'ready' AND
                       ((owner IS NULL AND parent IS NULL AND repo = ?1) OR owner = ?2)
                     ORDER BY created_at, rowid LIMIT ?3"
                ))?;
                let rows: Vec<Task> =
                    stmt.query_map(params![repo, owner, limit as i64], row_to_task)?.collect::<rusqlite::Result<_>>()?;
                drop(stmt);
                for t in rows {
                    tx.execute("UPDATE pool_tasks SET owner = ?2 WHERE id = ?1", params![t.id, owner])?;
                    let t = require(&tx, &t.id)?;
                    let claimed = apply(&tx, &t, TaskState::Claimed, None, now, u32::MAX)?;
                    tx.execute(
                        "UPDATE pool_tasks SET lease_holder = ?2, lease_expires_at = ?3 WHERE id = ?1",
                        params![claimed.id, holder, now + ttl_ms],
                    )?;
                    out.push(require(&tx, &claimed.id)?);
                }
            }
            ClaimKind::Subtask { task_id } => {
                let t = require(&tx, task_id)?;
                if t.state != TaskState::Claimed || !all_landed(&tx, &t.deps)? {
                    return Ok(Vec::new());
                }
                let working = apply(&tx, &t, TaskState::Working, None, now, u32::MAX)?;
                tx.execute(
                    "UPDATE pool_tasks SET lease_holder = ?2, lease_expires_at = ?3,
                        session_id = CASE WHEN ?2 LIKE 'session:%' THEN substr(?2, 9) ELSE session_id END WHERE id = ?1",
                    params![working.id, holder, now + ttl_ms],
                )?;
                out.push(require(&tx, &working.id)?);
            }
        }
        tx.commit()?;
        Ok(out)
    }

    /// Extends the lease; the holder must match. Does not count as activity.
    pub fn pool_heartbeat(&self, id: &str, holder: &str, now: i64, ttl_ms: i64) -> Result<i64> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let t = require(&tx, id)?;
        if t.lease_holder.as_deref() != Some(holder) {
            return Err(lease_mismatch(&t, Some(holder)));
        }
        let expires = now + ttl_ms;
        tx.execute("UPDATE pool_tasks SET lease_expires_at = ?2 WHERE id = ?1", params![id, expires])?;
        tx.commit()?;
        Ok(expires)
    }

    /// Records that the holder did something just now (driver-observed).
    pub fn pool_touch(&self, id: &str, now: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("UPDATE pool_tasks SET last_activity_at = ?2, stalled = 0 WHERE id = ?1", params![id, now])?;
        Ok(())
    }

    /// Flags a live-but-silent holder; logs a `task_stalled` event on the
    /// false→true edge only. Never changes state or lease.
    pub fn pool_set_stalled(&self, id: &str, stalled: bool, now: i64) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let t = require(&tx, id)?;
        if t.stalled == stalled {
            return Ok(());
        }
        tx.execute("UPDATE pool_tasks SET stalled = ?2 WHERE id = ?1", params![id, stalled as i64])?;
        if stalled {
            insert_fleet_event(
                &tx,
                &NewFleetEvent {
                    at: now,
                    session_id: t.session_id.clone().unwrap_or_else(|| "pool".into()),
                    orchestrator_id: t.owner.clone(),
                    kind: FleetEventKind::TaskStalled,
                    summary: format!("{}: no activity, still holding its lease", t.title),
                    reference: t.id.clone(),
                    detail: Some(serde_json::json!({ "task": t.id, "last_activity_at": t.last_activity_at })),
                },
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// `holder` of `None` is the trusted in-process driver.
    pub fn pool_transition(&self, id: &str, holder: Option<&str>, to: TaskState, note: Option<&str>, now: i64, max_attempts: u32) -> Result<Task> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let t = require(&tx, id)?;
        check_holder(&t, holder)?;
        if !can_transition(t.state, to) {
            return Err(PoolError::Illegal(transition_error(t.state, to).to_string()).into());
        }
        let out = apply(&tx, &t, to, note, now, max_attempts)?;
        tx.commit()?;
        Ok(out)
    }

    /// Evaluator verdict: pass → `in_merge_queue`; fail → back to `ready`
    /// with `note` as feedback (blocked once attempts run out).
    pub fn pool_verdict(&self, id: &str, holder: Option<&str>, pass: bool, note: &str, now: i64, max_attempts: u32) -> Result<Task> {
        let to = if pass { TaskState::InMergeQueue } else { TaskState::Ready };
        let t = self.pool_get_task(id)?.ok_or_else(|| anyhow::Error::new(PoolError::NotFound(id.into())))?;
        if t.state != TaskState::Evaluating {
            return Err(PoolError::Illegal(format!("verdict on a task that is {}, not evaluating", t.state.as_str())).into());
        }
        self.pool_transition(id, holder, to, Some(note), now, max_attempts)
    }

    /// Driver: drops the lease of an `evaluating` task whose evaluator died,
    /// so another evaluator is launched.
    pub fn pool_clear_lease(&self, id: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE pool_tasks SET lease_holder = NULL, lease_expires_at = NULL, session_id = NULL
             WHERE id = ?1 AND state = 'evaluating'",
            params![id],
        )?;
        Ok(())
    }

    /// Driver: gives an `evaluating` task its evaluator session lease.
    pub fn pool_assign_evaluator(&self, id: &str, session_id: &str, now: i64, ttl_ms: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let n = conn.execute(
            "UPDATE pool_tasks SET lease_holder = ?2, lease_expires_at = ?3, session_id = ?4, last_activity_at = ?5
             WHERE id = ?1 AND state = 'evaluating'",
            params![id, format!("eval:{session_id}"), now + ttl_ms, session_id, now],
        )?;
        if n == 0 {
            return Err(PoolError::Illegal(format!("{id} is not evaluating")).into());
        }
        Ok(())
    }

    /// Expired claimed/working leases go back to `ready` (working ones count
    /// an attempt); an expired evaluator lease is just cleared so the driver
    /// launches another evaluator. A working task flagged `stalled` (holder
    /// alive but silent) is never auto-released: the orchestrator decides.
    /// Returns the tasks changed.
    pub fn pool_expire_leases(&self, now: i64, max_attempts: u32) -> Result<Vec<Task>> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut stmt = tx.prepare(&format!(
            "SELECT {COLS} FROM pool_tasks WHERE lease_expires_at IS NOT NULL AND lease_expires_at < ?1
             AND state IN ('claimed', 'working', 'evaluating') AND NOT (stalled = 1 AND state = 'working')
             ORDER BY created_at, rowid"
        ))?;
        let expired: Vec<Task> = stmt.query_map(params![now], row_to_task)?.collect::<rusqlite::Result<_>>()?;
        drop(stmt);
        let mut out = Vec::new();
        for t in expired {
            let t = match t.state {
                TaskState::Evaluating => {
                    tx.execute(
                        "UPDATE pool_tasks SET lease_holder = NULL, lease_expires_at = NULL, session_id = NULL WHERE id = ?1",
                        params![t.id],
                    )?;
                    require(&tx, &t.id)?
                }
                _ => apply(&tx, &t, TaskState::Ready, Some("lease expired"), now, max_attempts)?,
            };
            out.push(t);
        }
        tx.commit()?;
        Ok(out)
    }

    pub fn pool_split(&self, parent_id: &str, holder: Option<&str>, children: &[NewChild], limits: &SplitLimits, now: i64) -> Result<Vec<Task>> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let parent = require(&tx, parent_id)?;
        check_holder(&parent, holder)?;
        if parent.state != TaskState::Working {
            return Err(PoolError::Illegal(format!("only a working task can split; {} is {}", parent.id, parent.state.as_str())).into());
        }
        let tree: u32 = tx.query_row("SELECT COUNT(*) FROM pool_tasks WHERE root = ?1", params![parent.root], |r| r.get(0))?;
        split::validate(&parent, tree, children, limits).map_err(|e| anyhow::Error::new(PoolError::Illegal(e.to_string())))?;
        // Insert in a topological order so `deps_on` can point at ids.
        let order = topo_order(children);
        let mut ids: Vec<Option<String>> = vec![None; children.len()];
        let mut out: Vec<Option<Task>> = vec![None; children.len()];
        for i in order {
            let c = &children[i];
            let deps: Vec<String> = c.deps_on.iter().filter_map(|&d| ids[d].clone()).collect();
            let new = NewTask {
                ref_: None,
                title: c.title.clone(),
                context: c.context.clone(),
                acceptance: c.acceptance.clone(),
                domain: parent.domain.clone(),
                needs: parent.needs.clone(),
                deps,
                repo: parent.repo.clone(),
            };
            let state = if new.deps.is_empty() { TaskState::Ready } else { TaskState::Waiting };
            let t = insert_task(&tx, NewRow { new: &new, ref_key: None, parent: Some(&parent), state }, now)?;
            ids[i] = Some(t.id.clone());
            out[i] = Some(t);
        }
        let child_ids: Vec<String> = ids.into_iter().flatten().collect();
        let mut deps = parent.deps.clone();
        deps.extend(child_ids);
        tx.execute("UPDATE pool_tasks SET deps = ?2 WHERE id = ?1", params![parent.id, serde_json::to_string(&deps)?])?;
        let parent = require(&tx, &parent.id)?;
        apply(&tx, &parent, TaskState::WaitingOnChildren, Some("split"), now, u32::MAX)?;
        tx.commit()?;
        Ok(out.into_iter().flatten().collect())
    }

    pub fn pool_register_orchestrator(&self, o: &PoolOrchestrator) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO pool_orchestrators (orchestrator_id, repo, integration_branch, base_branch, queue_cap)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(orchestrator_id) DO UPDATE SET repo = excluded.repo,
                integration_branch = excluded.integration_branch, base_branch = excluded.base_branch,
                queue_cap = excluded.queue_cap",
            params![o.orchestrator_id, o.repo, o.integration_branch, o.base_branch, o.queue_cap as i64],
        )?;
        Ok(())
    }

    pub fn pool_orchestrators(&self) -> Result<Vec<PoolOrchestrator>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT orchestrator_id, repo, integration_branch, base_branch, queue_cap FROM pool_orchestrators ORDER BY orchestrator_id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(PoolOrchestrator {
                orchestrator_id: r.get(0)?,
                repo: r.get(1)?,
                integration_branch: r.get(2)?,
                base_branch: r.get(3)?,
                queue_cap: r.get::<_, i64>(4)?.max(0) as u32,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

/// Indices so every child comes after the siblings it depends on.
fn topo_order(children: &[NewChild]) -> Vec<usize> {
    let mut done = vec![false; children.len()];
    let mut order = Vec::with_capacity(children.len());
    while order.len() < children.len() {
        for i in 0..children.len() {
            if !done[i] && children[i].deps_on.iter().all(|&d| done[d]) {
                done[i] = true;
                order.push(i);
            }
        }
    }
    order
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::FleetEventQuery;

    const TTL: i64 = 120_000;

    fn store() -> Store {
        let _iso = crate::test_isolation::isolate();
        Store::open(std::path::Path::new(":memory:")).unwrap()
    }

    fn nt(title: &str, r: Option<&str>, deps: &[&str]) -> NewTask {
        NewTask {
            ref_: r.map(str::to_string), title: title.into(), context: "ctx".into(), acceptance: vec!["works".into()],
            deps: deps.iter().map(|s| s.to_string()).collect(), repo: "/repo".into(), ..Default::default()
        }
    }

    fn state(s: &Store, id: &str) -> TaskState {
        s.pool_get_task(id).unwrap().unwrap().state
    }

    /// ready → claimed (owner o) → working (session w1).
    fn start(s: &Store, id: &str, now: i64) {
        let o = ClaimKind::TopLevel { owner: "o".into(), repo: "/repo".into() };
        s.pool_claim("orch:o", &o, 10, now, TTL).unwrap();
        s.pool_claim("session:w1", &ClaimKind::Subtask { task_id: id.into() }, 1, now, TTL).unwrap();
    }

    fn land(s: &Store, id: &str, now: i64) {
        for to in [TaskState::Evaluating, TaskState::InMergeQueue, TaskState::Landed] {
            s.pool_transition(id, None, to, None, now, 3).unwrap();
        }
    }

    #[test]
    fn adding_same_ref_twice_returns_existing_without_reset() {
        let s = store();
        let (a, created) = s.pool_add_task(&nt("a", Some("local:p/a"), &[]), 1).unwrap();
        assert!(created);
        start(&s, &a.id, 2);
        land(&s, &a.id, 3);
        let (again, created) = s.pool_add_task(&nt("a again", Some("local:p/a"), &[]), 4).unwrap();
        assert!(!created);
        assert_eq!((again.id.as_str(), again.state), (a.id.as_str(), TaskState::Landed));
        let (gh, _) = s.pool_add_task(&nt("g", Some("github:Org/Repo#7"), &[]), 5).unwrap();
        assert_eq!(gh.ref_.as_deref(), Some("github:org/repo#7"));
        assert!(!s.pool_add_task(&nt("g2", Some("github:org/repo#7"), &[]), 6).unwrap().1);
    }

    #[test]
    fn dependent_stays_waiting_until_dep_lands_then_becomes_ready() {
        let s = store();
        let (a, _) = s.pool_add_task(&nt("a", None, &[]), 1).unwrap();
        let (b, _) = s.pool_add_task(&nt("b", None, &[&a.id]), 1).unwrap();
        assert_eq!((a.state, b.state), (TaskState::Ready, TaskState::Waiting));
        start(&s, &a.id, 2);
        land(&s, &a.id, 3);
        assert_eq!(state(&s, &b.id), TaskState::Ready);
        assert!(s.pool_add_task(&nt("c", None, &["t-nope"]), 4).is_err());
    }

    #[test]
    fn claim_is_atomic_two_claimers_one_task() {
        let s = store();
        s.pool_add_task(&nt("a", None, &[]), 1).unwrap();
        let k = |o: &str| ClaimKind::TopLevel { owner: o.into(), repo: "/repo".into() };
        assert_eq!(s.pool_claim("orch:o1", &k("o1"), 1, 2, TTL).unwrap().len(), 1);
        assert!(s.pool_claim("orch:o2", &k("o2"), 1, 2, TTL).unwrap().is_empty());
    }

    #[test]
    fn claim_respects_limit_repo_and_owner() {
        let s = store();
        for t in ["a", "b", "c"] {
            s.pool_add_task(&nt(t, None, &[]), 1).unwrap();
        }
        let mut other = nt("other-repo", None, &[]);
        other.repo = "/else".into();
        s.pool_add_task(&other, 1).unwrap();
        let got = s.pool_claim("orch:o", &ClaimKind::TopLevel { owner: "o".into(), repo: "/repo".into() }, 2, 2, TTL).unwrap();
        assert_eq!(got.iter().map(|t| t.title.as_str()).collect::<Vec<_>>(), ["a", "b"]);
        assert!(got.iter().all(|t| t.owner.as_deref() == Some("o") && t.state == TaskState::Claimed));
        let rest = s.pool_claim("orch:o", &ClaimKind::TopLevel { owner: "o".into(), repo: "/repo".into() }, 5, 3, TTL).unwrap();
        assert_eq!(rest.len(), 1, "the other repo's task is never claimed");
    }

    #[test]
    fn subtask_claim_only_starts_claimed_tasks() {
        let s = store();
        let (a, _) = s.pool_add_task(&nt("a", None, &[]), 1).unwrap();
        let k = ClaimKind::Subtask { task_id: a.id.clone() };
        assert!(s.pool_claim("session:w1", &k, 1, 2, TTL).unwrap().is_empty(), "still ready, not claimed");
        start(&s, &a.id, 3);
        let t = s.pool_get_task(&a.id).unwrap().unwrap();
        assert_eq!((t.state, t.lease_holder.as_deref(), t.session_id.as_deref()), (TaskState::Working, Some("session:w1"), Some("w1")));
    }

    #[test]
    fn expired_lease_returns_task_to_ready_and_bumps_attempt() {
        let s = store();
        let (a, _) = s.pool_add_task(&nt("a", None, &[]), 1).unwrap();
        start(&s, &a.id, 10);
        assert!(s.pool_expire_leases(10 + TTL, 3).unwrap().is_empty(), "not yet expired at the boundary");
        let changed = s.pool_expire_leases(10 + TTL + 1, 3).unwrap();
        assert_eq!(changed.len(), 1);
        let t = s.pool_get_task(&a.id).unwrap().unwrap();
        assert_eq!((t.state, t.attempt, t.lease_holder), (TaskState::Ready, 1, None));
        assert_eq!(t.note.as_deref(), Some("lease expired"));
    }

    #[test]
    fn stale_holder_transition_is_rejected_after_reclaim() {
        let s = store();
        let (a, _) = s.pool_add_task(&nt("a", None, &[]), 1).unwrap();
        start(&s, &a.id, 10);
        s.pool_expire_leases(10 + TTL + 1, 3).unwrap();
        let o = ClaimKind::TopLevel { owner: "o".into(), repo: "/repo".into() };
        s.pool_claim("orch:o", &o, 1, 20_000_000, TTL).unwrap();
        s.pool_claim("session:w2", &ClaimKind::Subtask { task_id: a.id.clone() }, 1, 20_000_000, TTL).unwrap();
        let err = s.pool_transition(&a.id, Some("session:w1"), TaskState::Evaluating, None, 20_000_001, 3).unwrap_err();
        assert!(matches!(err.downcast_ref::<PoolError>(), Some(PoolError::LeaseMismatch { .. })), "{err}");
        assert_eq!(state(&s, &a.id), TaskState::Working);
        s.pool_transition(&a.id, Some("session:w2"), TaskState::Evaluating, None, 20_000_002, 3).unwrap();
    }

    #[test]
    fn illegal_transition_is_typed_and_leaves_row_unchanged() {
        let s = store();
        let (a, _) = s.pool_add_task(&nt("a", None, &[]), 1).unwrap();
        let err = s.pool_transition(&a.id, None, TaskState::Landed, None, 2, 3).unwrap_err();
        assert!(matches!(err.downcast_ref::<PoolError>(), Some(PoolError::Illegal(m)) if m.contains("ready -> landed")));
        assert_eq!(state(&s, &a.id), TaskState::Ready);
        assert!(matches!(
            s.pool_transition("t-none", None, TaskState::Ready, None, 2, 3).unwrap_err().downcast_ref::<PoolError>(),
            Some(PoolError::NotFound(_))
        ));
    }

    #[test]
    fn third_failed_evaluation_blocks_the_task() {
        let s = store();
        let (a, _) = s.pool_add_task(&nt("a", None, &[]), 1).unwrap();
        for round in 0..3u32 {
            start(&s, &a.id, 10 + round as i64);
            s.pool_transition(&a.id, None, TaskState::Evaluating, None, 20, 3).unwrap();
            s.pool_assign_evaluator(&a.id, "ev", 20, TTL).unwrap();
            let t = s.pool_verdict(&a.id, Some("eval:ev"), false, "missing tests", 30, 3).unwrap();
            assert_eq!(t.attempt, round + 1);
            if round < 2 {
                assert_eq!(t.state, TaskState::Ready);
            } else {
                assert_eq!(t.state, TaskState::Blocked);
                assert!(t.note.unwrap().contains("missing tests"));
            }
        }
        let back = s.pool_transition(&a.id, None, TaskState::Ready, None, 40, 3).unwrap();
        assert_eq!((back.state, back.attempt), (TaskState::Ready, 0), "unblocking resets attempts");
    }

    #[test]
    fn verdict_pass_moves_to_merge_queue_and_requires_evaluating() {
        let s = store();
        let (a, _) = s.pool_add_task(&nt("a", None, &[]), 1).unwrap();
        assert!(s.pool_verdict(&a.id, None, true, "", 2, 3).is_err());
        start(&s, &a.id, 3);
        s.pool_transition(&a.id, None, TaskState::Evaluating, None, 4, 3).unwrap();
        assert_eq!(s.pool_verdict(&a.id, None, true, "ok", 5, 3).unwrap().state, TaskState::InMergeQueue);
    }

    #[test]
    fn stalled_working_task_is_not_auto_released_until_unstalled() {
        let s = store();
        let (a, _) = s.pool_add_task(&nt("a", None, &[]), 1).unwrap();
        start(&s, &a.id, 10);
        s.pool_set_stalled(&a.id, true, 11).unwrap();
        assert!(s.pool_expire_leases(10 + TTL * 10, 3).unwrap().is_empty());
        assert_eq!(state(&s, &a.id), TaskState::Working);
        s.pool_set_stalled(&a.id, false, 12).unwrap();
        assert_eq!(s.pool_expire_leases(10 + TTL * 10, 3).unwrap().len(), 1);
    }

    #[test]
    fn evaluating_holds_no_lease_until_an_evaluator_is_assigned() {
        let s = store();
        let (a, _) = s.pool_add_task(&nt("a", None, &[]), 1).unwrap();
        start(&s, &a.id, 3);
        let t = s.pool_transition(&a.id, Some("session:w1"), TaskState::Evaluating, None, 4, 3).unwrap();
        assert_eq!((t.lease_holder, t.session_id.as_deref()), (None, Some("w1")), "the worker's session id stays for reaping");
        assert!(s.pool_verdict(&a.id, Some("eval:x"), true, "", 5, 3).is_err(), "no evaluator holds it yet");
    }

    #[test]
    fn expired_evaluator_lease_is_cleared_not_requeued() {
        let s = store();
        let (a, _) = s.pool_add_task(&nt("a", None, &[]), 1).unwrap();
        start(&s, &a.id, 3);
        s.pool_transition(&a.id, None, TaskState::Evaluating, None, 4, 3).unwrap();
        s.pool_assign_evaluator(&a.id, "ev1", 5, TTL).unwrap();
        s.pool_expire_leases(5 + TTL + 1, 3).unwrap();
        let t = s.pool_get_task(&a.id).unwrap().unwrap();
        assert_eq!((t.state, t.lease_holder, t.session_id, t.attempt), (TaskState::Evaluating, None, None, 0));
    }

    #[test]
    fn release_of_a_claimed_top_level_task_returns_it_to_the_pool() {
        let s = store();
        let (a, _) = s.pool_add_task(&nt("a", None, &[]), 1).unwrap();
        s.pool_claim("orch:o", &ClaimKind::TopLevel { owner: "o".into(), repo: "/repo".into() }, 1, 2, TTL).unwrap();
        let t = s.pool_transition(&a.id, Some("orch:o"), TaskState::Ready, Some("not mine"), 3, 3).unwrap();
        assert_eq!((t.state, t.owner, t.attempt), (TaskState::Ready, None, 0));
    }

    #[test]
    fn stalled_flag_logs_once_and_clears_on_activity() {
        let s = store();
        let (a, _) = s.pool_add_task(&nt("a", None, &[]), 1).unwrap();
        start(&s, &a.id, 2);
        s.pool_set_stalled(&a.id, true, 100).unwrap();
        s.pool_set_stalled(&a.id, true, 101).unwrap();
        let n = |k| s.query_fleet_events(&FleetEventQuery { kinds: vec![k], ..Default::default() }).unwrap().len();
        assert_eq!(n(FleetEventKind::TaskStalled), 1);
        assert!(s.pool_get_task(&a.id).unwrap().unwrap().stalled);
        s.pool_touch(&a.id, 200).unwrap();
        assert!(!s.pool_get_task(&a.id).unwrap().unwrap().stalled);
        assert_eq!(state(&s, &a.id), TaskState::Working, "stalling never changes state");
    }

    #[test]
    fn every_transition_writes_exactly_one_task_transition_event() {
        let s = store();
        let (a, _) = s.pool_add_task(&nt("a", None, &[]), 1).unwrap();
        let count = || s.query_fleet_events(&FleetEventQuery { kinds: vec![FleetEventKind::TaskTransition], ..Default::default() }).unwrap().len();
        assert_eq!(count(), 1, "creation");
        s.pool_claim("orch:o", &ClaimKind::TopLevel { owner: "o".into(), repo: "/repo".into() }, 1, 2, TTL).unwrap();
        assert_eq!(count(), 2);
        s.pool_claim("session:w1", &ClaimKind::Subtask { task_id: a.id.clone() }, 1, 3, TTL).unwrap();
        assert_eq!(count(), 3);
        let ev = s.query_fleet_events(&FleetEventQuery { kinds: vec![FleetEventKind::TaskTransition], limit: Some(1), ..Default::default() }).unwrap();
        assert_eq!(ev[0].detail.as_ref().unwrap()["to"], "working");
        assert_eq!(ev[0].reference, a.id);
        assert_eq!(ev[0].orchestrator_id.as_deref(), Some("o"));
    }

    fn child(title: &str, deps_on: &[usize]) -> NewChild {
        NewChild { title: title.into(), context: "c".into(), acceptance: vec![], deps_on: deps_on.to_vec() }
    }
    const LIM: SplitLimits = SplitLimits { max_depth: 2, max_children: 3, max_tree_tasks: 6 };

    #[test]
    fn accepted_split_waits_on_children_and_glue_ready_after_all_land() {
        let s = store();
        let (p, _) = s.pool_add_task(&nt("parent", None, &[]), 1).unwrap();
        start(&s, &p.id, 2);
        let kids = s.pool_split(&p.id, Some("session:w1"), &[child("c1", &[]), child("c2", &[0])], &LIM, 3).unwrap();
        assert_eq!(kids.iter().map(|k| k.state).collect::<Vec<_>>(), [TaskState::Ready, TaskState::Waiting]);
        assert!(kids.iter().all(|k| k.parent.as_deref() == Some(p.id.as_str()) && k.split_depth == 1 && k.root == p.root));
        assert_eq!(kids[1].deps, vec![kids[0].id.clone()]);
        let parent = s.pool_get_task(&p.id).unwrap().unwrap();
        assert_eq!((parent.state, parent.lease_holder.is_none(), parent.deps.len()), (TaskState::WaitingOnChildren, true, 2));
        assert_eq!(kids[0].owner.as_deref(), Some("o"), "children join the owner's queue");

        // children run through the owner's queue
        for k in &kids {
            s.pool_claim("orch:o", &ClaimKind::TopLevel { owner: "o".into(), repo: "/repo".into() }, 5, 4, TTL).unwrap();
            s.pool_claim("session:wk", &ClaimKind::Subtask { task_id: k.id.clone() }, 1, 4, TTL).unwrap();
            land(&s, &k.id, 5);
            let expect = if k.id == kids[0].id { TaskState::WaitingOnChildren } else { TaskState::Ready };
            assert_eq!(state(&s, &p.id), expect);
        }
        assert_eq!(s.pool_get_task(&p.id).unwrap().unwrap().attempt, 0, "the glue run is not a retry");
    }

    #[test]
    fn rejected_split_leaves_parent_working_with_lease_intact() {
        let s = store();
        let (p, _) = s.pool_add_task(&nt("parent", None, &[]), 1).unwrap();
        start(&s, &p.id, 2);
        let too_many: Vec<_> = (0..4).map(|i| child(&format!("c{i}"), &[])).collect();
        for bad in [too_many, vec![child("x", &[9])], vec![child("x", &[1]), child("y", &[0])], vec![]] {
            let err = s.pool_split(&p.id, Some("session:w1"), &bad, &LIM, 3).unwrap_err();
            assert!(matches!(err.downcast_ref::<PoolError>(), Some(PoolError::Illegal(_))), "{err}");
        }
        let t = s.pool_get_task(&p.id).unwrap().unwrap();
        assert_eq!((t.state, t.lease_holder.as_deref()), (TaskState::Working, Some("session:w1")));
        assert_eq!(s.pool_list_tasks(&TaskFilter::default()).unwrap().len(), 1, "no children were written");
        let wrong = s.pool_split(&p.id, Some("session:other"), &[child("x", &[])], &LIM, 3).unwrap_err();
        assert!(matches!(wrong.downcast_ref::<PoolError>(), Some(PoolError::LeaseMismatch { .. })));
    }

    #[test]
    fn split_depth_and_tree_budget_are_enforced_down_the_tree() {
        let s = store();
        let (p, _) = s.pool_add_task(&nt("parent", None, &[]), 1).unwrap();
        start(&s, &p.id, 2);
        let lim = SplitLimits { max_depth: 1, max_children: 3, max_tree_tasks: 3 };
        let kids = s.pool_split(&p.id, None, &[child("c1", &[]), child("c2", &[])], &lim, 3).unwrap();
        s.pool_claim("orch:o", &ClaimKind::TopLevel { owner: "o".into(), repo: "/repo".into() }, 5, 4, TTL).unwrap();
        s.pool_claim("session:wk", &ClaimKind::Subtask { task_id: kids[0].id.clone() }, 1, 4, TTL).unwrap();
        let err = s.pool_split(&kids[0].id, None, &[child("gc", &[])], &lim, 5).unwrap_err();
        assert!(err.to_string().contains("depth"), "{err}");
    }

    #[test]
    fn import_is_idempotent_and_keeps_landed_state() {
        use crate::pool::plan_import;
        let s = store();
        let plan = plan_import::parse("toy", "/repo", "## A\n\n## B\ndeps: a\n").unwrap();
        let (created, existing) = s.pool_import(&plan, 1).unwrap();
        assert_eq!((created.len(), existing.len()), (2, 0));
        assert_eq!((created[0].state, created[1].state), (TaskState::Ready, TaskState::Waiting));
        assert_eq!(created[1].deps, vec![created[0].id.clone()]);
        start(&s, &created[0].id, 2);
        land(&s, &created[0].id, 3);
        let (created, existing) = s.pool_import(&plan, 4).unwrap();
        assert_eq!((created.len(), existing.len()), (0, 2));
        assert_eq!(existing[0].state, TaskState::Landed);
        assert_eq!(existing[1].state, TaskState::Ready);
    }

    #[test]
    fn orchestrator_registration_upserts() {
        let s = store();
        let mut o = PoolOrchestrator {
            orchestrator_id: "o".into(), repo: "/r".into(), integration_branch: "ib".into(), base_branch: "main".into(), queue_cap: 3,
        };
        s.pool_register_orchestrator(&o).unwrap();
        o.queue_cap = 5;
        s.pool_register_orchestrator(&o).unwrap();
        assert_eq!(s.pool_orchestrators().unwrap(), vec![o]);
    }
}
