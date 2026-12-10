//! Server-enforced split rules (pure).

use super::task::Task;
use crate::config::PoolConfig;
use serde::{Deserialize, Serialize};

/// A child a worker proposes when it splits its task.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewChild {
    pub title: String,
    #[serde(default)]
    pub context: String,
    #[serde(default)]
    pub acceptance: Vec<String>,
    /// Indices into the same `children` list this child waits for.
    #[serde(default)]
    pub deps_on: Vec<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SplitLimits {
    pub max_depth: u32,
    pub max_children: u32,
    pub max_tree_tasks: u32,
}

impl From<&PoolConfig> for SplitLimits {
    fn from(c: &PoolConfig) -> Self {
        Self { max_depth: c.max_split_depth, max_children: c.max_split_children, max_tree_tasks: c.max_tree_tasks }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SplitError {
    EmptyChildren,
    TooDeep { depth: u32, max: u32 },
    TooManyChildren { count: usize, max: u32 },
    OverBudget { tree: u32, adding: usize, max: u32 },
    UnknownSiblingDep(usize),
    SiblingCycle,
}

impl std::fmt::Display for SplitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyChildren => write!(f, "split needs at least one child"),
            Self::TooDeep { depth, max } => write!(f, "split rejected: depth {depth} exceeds the cap of {max}"),
            Self::TooManyChildren { count, max } => write!(f, "split rejected: {count} children exceeds the cap of {max}"),
            Self::OverBudget { tree, adding, max } => {
                write!(f, "split rejected: {tree} tasks in this tree + {adding} exceeds the budget of {max}")
            }
            Self::UnknownSiblingDep(i) => write!(f, "split rejected: child {i} depends on an unknown sibling"),
            Self::SiblingCycle => write!(f, "split rejected: children depend on each other in a cycle"),
        }
    }
}

impl std::error::Error for SplitError {}

pub fn validate(parent: &Task, tree_task_count: u32, children: &[NewChild], limits: &SplitLimits) -> Result<(), SplitError> {
    if children.is_empty() {
        return Err(SplitError::EmptyChildren);
    }
    let depth = parent.split_depth + 1;
    if depth > limits.max_depth {
        return Err(SplitError::TooDeep { depth, max: limits.max_depth });
    }
    if children.len() > limits.max_children as usize {
        return Err(SplitError::TooManyChildren { count: children.len(), max: limits.max_children });
    }
    if tree_task_count as usize + children.len() > limits.max_tree_tasks as usize {
        return Err(SplitError::OverBudget { tree: tree_task_count, adding: children.len(), max: limits.max_tree_tasks });
    }
    for (i, c) in children.iter().enumerate() {
        if c.deps_on.iter().any(|&d| d >= children.len() || d == i) {
            return Err(SplitError::UnknownSiblingDep(i));
        }
    }
    let mut indegree: Vec<usize> = children.iter().map(|c| c.deps_on.len()).collect();
    let mut ready: Vec<usize> = (0..children.len()).filter(|&i| indegree[i] == 0).collect();
    let mut seen = 0;
    while let Some(n) = ready.pop() {
        seen += 1;
        for (i, c) in children.iter().enumerate() {
            if c.deps_on.contains(&n) {
                indegree[i] -= 1;
                if indegree[i] == 0 {
                    ready.push(i);
                }
            }
        }
    }
    if seen != children.len() {
        return Err(SplitError::SiblingCycle);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pool::task::TaskState;

    fn parent(depth: u32) -> Task {
        Task {
            id: "t-p".into(), ref_: None, title: "p".into(), context: String::new(), acceptance: vec![],
            domain: None, needs: vec![], deps: vec![], parent: None, split_depth: depth, root: "t-p".into(),
            repo: "/r".into(), state: TaskState::Working, owner: None, lease_holder: None,
            lease_expires_at: None, session_id: None, attempt: 0, note: None, stalled: false,
            last_activity_at: 0, created_at: 0, updated_at: 0,
        }
    }
    fn child(deps_on: &[usize]) -> NewChild {
        NewChild { title: "c".into(), context: String::new(), acceptance: vec![], deps_on: deps_on.to_vec() }
    }
    const LIM: SplitLimits = SplitLimits { max_depth: 2, max_children: 3, max_tree_tasks: 6 };

    #[test]
    fn rules() {
        assert_eq!(validate(&parent(0), 1, &[], &LIM), Err(SplitError::EmptyChildren));
        assert!(validate(&parent(1), 1, &[child(&[])], &LIM).is_ok());
        assert!(matches!(validate(&parent(2), 1, &[child(&[])], &LIM), Err(SplitError::TooDeep { .. })));
        assert!(matches!(validate(&parent(0), 1, &[child(&[]), child(&[]), child(&[]), child(&[])], &LIM), Err(SplitError::TooManyChildren { .. })));
        assert!(matches!(validate(&parent(0), 5, &[child(&[]), child(&[])], &LIM), Err(SplitError::OverBudget { .. })));
        assert_eq!(validate(&parent(0), 1, &[child(&[5])], &LIM), Err(SplitError::UnknownSiblingDep(0)));
        assert_eq!(validate(&parent(0), 1, &[child(&[0])], &LIM), Err(SplitError::UnknownSiblingDep(0)));
        assert_eq!(validate(&parent(0), 1, &[child(&[1]), child(&[0])], &LIM), Err(SplitError::SiblingCycle));
        assert!(validate(&parent(0), 1, &[child(&[]), child(&[0])], &LIM).is_ok());
    }
}
