//! Task records and their source references.

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    Waiting,
    Ready,
    Claimed,
    Working,
    WaitingOnChildren,
    Evaluating,
    InMergeQueue,
    Landed,
    Blocked,
}

impl TaskState {
    pub const ALL: [TaskState; 9] = [
        Self::Waiting,
        Self::Ready,
        Self::Claimed,
        Self::Working,
        Self::WaitingOnChildren,
        Self::Evaluating,
        Self::InMergeQueue,
        Self::Landed,
        Self::Blocked,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Ready => "ready",
            Self::Claimed => "claimed",
            Self::Working => "working",
            Self::WaitingOnChildren => "waiting_on_children",
            Self::Evaluating => "evaluating",
            Self::InMergeQueue => "in_merge_queue",
            Self::Landed => "landed",
            Self::Blocked => "blocked",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == s)
    }
}

/// A source reference. `key()` is the dedupe key stored in `pool_tasks.ref`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskRef {
    Local { plan: String, slug: String },
    Github { repo: String, number: u64 },
}

impl TaskRef {
    pub fn parse(s: &str) -> Result<Self> {
        let s = s.trim();
        if let Some(rest) = s.strip_prefix("local:") {
            let Some((plan, slug)) = rest.split_once('/') else {
                bail!("local ref must be local:<plan>/<slug>, got {s:?}");
            };
            if plan.is_empty() || slug.is_empty() {
                bail!("local ref must be local:<plan>/<slug>, got {s:?}");
            }
            return Ok(Self::Local { plan: plan.into(), slug: slug.into() });
        }
        if let Some(rest) = s.strip_prefix("github:") {
            let Some((repo, num)) = rest.rsplit_once('#') else {
                bail!("github ref must be github:<org>/<repo>#<n>, got {s:?}");
            };
            let number: u64 = num.parse().map_err(|_| anyhow::anyhow!("bad issue number in {s:?}"))?;
            if repo.split('/').count() != 2 || repo.split('/').any(str::is_empty) {
                bail!("github ref must be github:<org>/<repo>#<n>, got {s:?}");
            }
            return Ok(Self::Github { repo: repo.to_lowercase(), number });
        }
        bail!("unknown ref scheme in {s:?} (supported: local:, github:)")
    }

    pub fn key(&self) -> String {
        match self {
            Self::Local { plan, slug } => format!("local:{plan}/{slug}"),
            Self::Github { repo, number } => format!("github:{repo}#{number}"),
        }
    }
}

/// What a client submits to register a task.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NewTask {
    #[serde(default, rename = "ref")]
    pub ref_: Option<String>,
    pub title: String,
    #[serde(default)]
    pub context: String,
    #[serde(default)]
    pub acceptance: Vec<String>,
    #[serde(default)]
    pub domain: Option<String>,
    #[serde(default)]
    pub needs: Vec<String>,
    #[serde(default)]
    pub deps: Vec<String>,
    pub repo: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    #[serde(rename = "ref")]
    pub ref_: Option<String>,
    pub title: String,
    pub context: String,
    pub acceptance: Vec<String>,
    pub domain: Option<String>,
    pub needs: Vec<String>,
    pub deps: Vec<String>,
    pub parent: Option<String>,
    pub split_depth: u32,
    pub root: String,
    pub repo: String,
    pub state: TaskState,
    pub owner: Option<String>,
    pub lease_holder: Option<String>,
    pub lease_expires_at: Option<i64>,
    pub session_id: Option<String>,
    pub attempt: u32,
    pub note: Option<String>,
    /// Set by the driver when the holder is alive but silent past the stall
    /// window; the orchestrator decides (never auto-released).
    pub stalled: bool,
    pub last_activity_at: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

impl Task {
    /// The git branch every attempt at this task works on.
    pub fn branch(&self) -> String {
        branch_for(&self.id)
    }
}

pub fn branch_for(task_id: &str) -> String {
    format!("pool/{task_id}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refs_parse_and_normalise() {
        assert_eq!(TaskRef::parse("github:Org/Repo#42").unwrap().key(), "github:org/repo#42");
        assert_eq!(TaskRef::parse("local:plan/a-b").unwrap().key(), "local:plan/a-b");
        assert!(TaskRef::parse("local:planonly").is_err());
        assert!(TaskRef::parse("github:org#1").is_err());
        assert!(TaskRef::parse("github:org/repo#x").is_err());
        assert!(TaskRef::parse("bogus:1").is_err());
    }

    #[test]
    fn states_round_trip_through_strings() {
        for s in TaskState::ALL {
            assert_eq!(TaskState::parse(s.as_str()), Some(s));
        }
        assert_eq!(TaskState::parse("nope"), None);
    }

    #[test]
    fn branch_derives_from_task_id() {
        assert_eq!(branch_for("t-abc"), "pool/t-abc");
    }
}
