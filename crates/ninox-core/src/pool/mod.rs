//! The pull-based work pool: tasks registered once, claimed under leases,
//! run one-per-fresh-session, evaluated, and landed into a local
//! integration branch. Pure logic lives here; persistence is
//! `store_pool.rs`, HTTP is `ninox-server`'s `routes/pool.rs`.

pub mod client;
pub mod landing;
pub mod plan_import;
pub mod refs;
pub mod scheduler;
pub mod split;
pub mod state;
pub mod task;

pub use split::{NewChild, SplitError, SplitLimits};
pub use state::{can_transition, transition_error};
pub use task::{NewTask, Task, TaskRef, TaskState};

/// Typed failures the HTTP layer maps to status codes (found with
/// `anyhow::Error::downcast_ref`).
#[derive(Debug)]
pub enum PoolError {
    NotFound(String),
    /// The caller does not hold the task's lease (stale or never held).
    LeaseMismatch { task: String, holder: Option<String> },
    Illegal(String),
    Invalid(String),
}

impl std::fmt::Display for PoolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(id) => write!(f, "no such task: {id}"),
            Self::LeaseMismatch { task, holder } => {
                write!(f, "lease on {task} is not held by {}", holder.as_deref().unwrap_or("(none given)"))
            }
            Self::Illegal(m) | Self::Invalid(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for PoolError {}

/// What `Poller::with_pool_driver` runs each tick (installed by the UI
/// layer, which owns the spawn code); takes the current time in ms.
pub type PoolDriver =
    std::sync::Arc<dyn Fn(i64) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send + Sync>;

/// Sessions the pool spawns are named `pool-<task id>-a<attempt>-<4 hex>`
/// (workers) or `pool-<task id>-eval-a<attempt>-<4 hex>` (evaluators).
pub const SESSION_PREFIX: &str = "pool-";

pub fn is_pool_session_id(id: &str) -> bool {
    session_task_id(id).is_some()
}

pub fn is_evaluator_session_id(id: &str) -> bool {
    session_task_id(id).is_some() && id.contains("-eval-")
}

/// The task id a pool session id names, e.g. `t-1a2b3c4d`.
pub fn session_task_id(session_id: &str) -> Option<&str> {
    let rest = session_id.strip_prefix(SESSION_PREFIX)?;
    let id = rest.get(..10)?;
    let hex = id.strip_prefix("t-")?;
    (hex.len() == 8 && hex.bytes().all(|b| b.is_ascii_hexdigit()) && rest[10..].starts_with('-')).then_some(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pool_session_ids_name_their_task() {
        assert_eq!(session_task_id("pool-t-1a2b3c4d-a0-ff00"), Some("t-1a2b3c4d"));
        assert!(is_evaluator_session_id("pool-t-1a2b3c4d-eval-a1-ff00"));
        assert!(!is_evaluator_session_id("pool-t-1a2b3c4d-a1-ff00"));
        for no in ["pool-", "pool-t-xyz-a1", "worker-1", "pool-t-1a2b3c4dd-a1", "pool-t-1a2b3c4d"] {
            assert_eq!(session_task_id(no), None, "{no}");
        }
    }
}
