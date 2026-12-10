//! The task state machine as a pure table.

use super::task::TaskState::{self, *};

/// Every legal `(from, to)` edge. Anything else is rejected.
const EDGES: &[(TaskState, TaskState)] = &[
    (Waiting, Ready),
    (Ready, Claimed),
    (Claimed, Working),
    (Claimed, Ready),
    (Working, Evaluating),
    (Working, WaitingOnChildren),
    (Working, Blocked),
    (Working, Ready),
    (WaitingOnChildren, Ready),
    (Evaluating, InMergeQueue),
    (Evaluating, Ready),
    (Evaluating, Blocked),
    (InMergeQueue, Landed),
    (InMergeQueue, Ready),
    (Blocked, Ready),
];

pub fn can_transition(from: TaskState, to: TaskState) -> bool {
    EDGES.contains(&(from, to))
}

pub fn transition_error(from: TaskState, to: TaskState) -> anyhow::Error {
    anyhow::anyhow!("illegal task transition {} -> {}", from.as_str(), to.as_str())
}

/// Edges that send work back for another attempt.
pub fn is_retry_edge(from: TaskState, to: TaskState) -> bool {
    to == Ready && matches!(from, Working | Evaluating | InMergeQueue)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_listed_transition_is_allowed() {
        for (f, t) in EDGES {
            assert!(can_transition(*f, *t), "{f:?}->{t:?}");
        }
    }

    #[test]
    fn unlisted_transitions_are_rejected() {
        assert!(!can_transition(Landed, Ready));
        assert!(!can_transition(Ready, Working));
        assert!(!can_transition(Working, Landed));
        assert!(!can_transition(Waiting, Claimed));
        let msg = transition_error(Landed, Ready).to_string();
        assert!(msg.contains("landed -> ready"), "{msg}");
    }

    #[test]
    fn retry_edges_are_the_ones_that_bump_attempt() {
        assert!(is_retry_edge(Working, Ready));
        assert!(is_retry_edge(InMergeQueue, Ready));
        assert!(!is_retry_edge(Claimed, Ready));
        assert!(!is_retry_edge(WaitingOnChildren, Ready));
        assert!(!is_retry_edge(Blocked, Ready));
    }
}
