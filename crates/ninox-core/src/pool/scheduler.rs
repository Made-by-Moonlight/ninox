//! Which queued tasks get the free worker slots (pure).

use super::task::{Task, TaskState};
use std::collections::{HashMap, HashSet};

/// Ids of `claimed` tasks to start now, at most `free_slots` of them. Only
/// tasks whose deps have all landed qualify (`landed` is the set of landed
/// task ids). Oldest first, but fair across owners: each pick goes to the
/// owner currently running the fewest tasks.
pub fn pick_launches(
    claimed: &[Task],
    landed: &HashSet<String>,
    free_slots: usize,
    running_by_owner: &HashMap<String, usize>,
) -> Vec<String> {
    let mut running = running_by_owner.clone();
    let mut pool: Vec<&Task> = claimed
        .iter()
        .filter(|t| t.state == TaskState::Claimed && t.deps.iter().all(|d| landed.contains(d)))
        .collect();
    pool.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
    let mut picked = Vec::new();
    while picked.len() < free_slots && !pool.is_empty() {
        let idx = (0..pool.len())
            .min_by_key(|&i| (running.get(owner_of(pool[i])).copied().unwrap_or(0), i))
            .expect("pool is non-empty");
        let t = pool.remove(idx);
        *running.entry(owner_of(t).to_string()).or_insert(0) += 1;
        picked.push(t.id.clone());
    }
    picked
}

fn owner_of(t: &Task) -> &str {
    t.owner.as_deref().unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(id: &str, owner: &str, at: i64, deps: &[&str], state: TaskState) -> Task {
        Task {
            id: id.into(), ref_: None, title: id.into(), context: String::new(), acceptance: vec![], domain: None,
            needs: vec![], deps: deps.iter().map(|s| s.to_string()).collect(), parent: None, split_depth: 0,
            root: id.into(), repo: "/r".into(), state, owner: Some(owner.into()), lease_holder: None,
            lease_expires_at: None, session_id: None, attempt: 0, note: None, stalled: false,
            last_activity_at: 0, created_at: at, updated_at: 0,
        }
    }
    fn landed(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn picks_only_claimed_tasks_with_landed_deps() {
        let tasks = [
            t("a", "o", 1, &[], TaskState::Claimed),
            t("b", "o", 2, &["x"], TaskState::Claimed),
            t("c", "o", 3, &[], TaskState::Ready),
            t("d", "o", 4, &["x"], TaskState::Claimed),
        ];
        assert_eq!(pick_launches(&tasks, &landed(&["x"]), 10, &HashMap::new()), ["a", "b", "d"]);
        assert_eq!(pick_launches(&tasks, &landed(&[]), 10, &HashMap::new()), ["a"]);
    }

    #[test]
    fn never_exceeds_free_slots_and_zero_slots_picks_nothing() {
        let tasks = [t("a", "o", 1, &[], TaskState::Claimed), t("b", "o", 2, &[], TaskState::Claimed)];
        assert_eq!(pick_launches(&tasks, &landed(&[]), 1, &HashMap::new()), ["a"]);
        assert!(pick_launches(&tasks, &landed(&[]), 0, &HashMap::new()).is_empty());
    }

    #[test]
    fn fair_across_owners_by_running_count() {
        let tasks = [
            t("a1", "A", 1, &[], TaskState::Claimed),
            t("a2", "A", 2, &[], TaskState::Claimed),
            t("b1", "B", 3, &[], TaskState::Claimed),
        ];
        let running = HashMap::from([("A".to_string(), 2usize)]);
        assert_eq!(pick_launches(&tasks, &landed(&[]), 1, &running), ["b1"], "B runs nothing, so it goes first");
        assert_eq!(pick_launches(&tasks, &landed(&[]), 3, &HashMap::new()), ["a1", "b1", "a2"], "alternates once counts tie");
    }
}
