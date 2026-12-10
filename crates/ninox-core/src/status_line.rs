//! The one-line "what is this session doing" text shared by every view.

use crate::idle_workers::format_duration;
use crate::session_tasks::TaskList;
use crate::types::{ActivityState, Session};
use crate::worker_status::hook_blocked_reason;
use serde::Serialize;

/// Idle this long with a step still in progress reads as a stall.
const STALL_AFTER_MS: i64 = 5 * 60_000;

pub const NO_TASK_TEXT: &str = "No current task recorded";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusLineKind {
    /// Waiting on the user (permission, question, plan, or a self-declared block).
    Blocked,
    /// An operator/agent `worker-status --note`.
    Note,
    /// The in-progress item of the task list.
    Step,
    Idle,
    /// Nothing recorded; render dim.
    None,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StatusLine {
    pub kind: StatusLineKind,
    pub text: String,
}

/// Precedence: blocked-on-user reason, then a `worker-status --note`, then
/// the in-progress task as "step 3/9 · <text>", then "Idle 14m", else
/// [`NO_TASK_TEXT`]. `now_ms` is epoch milliseconds.
pub fn session_status_line(session: &Session, tasks: Option<&TaskList>, now_ms: i64) -> StatusLine {
    // One line: task text and notes are free-form and may contain newlines.
    let flat = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let note = session.activity_note.as_deref().map(flat).filter(|n| !n.is_empty());
    let note = note.as_deref();
    let line = |kind, text: String| StatusLine { kind, text };

    if session.activity == ActivityState::Blocked {
        let text = hook_blocked_reason(note).or_else(|| note.map(str::to_string)).unwrap_or_else(|| "Blocked".into());
        return line(StatusLineKind::Blocked, text);
    }
    if let Some(note) = note.filter(|n| hook_blocked_reason(Some(n)).is_none()) {
        return line(StatusLineKind::Note, note.to_string());
    }
    if let Some(tasks) = tasks {
        if let Some(text) = &tasks.in_progress {
            let step = format!("step {}/{} · {}", tasks.current_step(), tasks.total, flat(text));
            // A stopped session with an unfinished step is a stall; show both.
            if let (ActivityState::Idle, Some(since)) = (session.activity, session.activity_since) {
                let idle_ms = now_ms - since;
                if idle_ms >= STALL_AFTER_MS {
                    return line(StatusLineKind::Idle, format!("Idle {} · {step}", format_duration(idle_ms)));
                }
            }
            return line(StatusLineKind::Step, step);
        }
    }
    if session.activity == ActivityState::Idle {
        let text = match session.activity_since {
            Some(since) => format!("Idle {}", format_duration(now_ms - since)),
            None => "Idle".into(),
        };
        return line(StatusLineKind::Idle, text);
    }
    line(StatusLineKind::None, NO_TASK_TEXT.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_tasks::{TaskItem, TaskStatus};

    fn session(activity: ActivityState, note: Option<&str>, since: Option<i64>) -> Session {
        Session {
            id: "s".into(), orchestrator_id: None, name: "s".into(),
            repo: "o/r".into(), status: crate::types::SessionStatus::Working,
            agent_type: "claude-code".into(), cost_usd: 0.0, started_at: 0,
            pr_number: None, pr_id: None,
            workspace_path: None, pid: None,
            model: None, observed_model: None, context_tokens: None, brain_reads: Vec::new(), brain_write: None,
            context_used_pct: None, context_total_tokens: None, context_window_size: None,
            claude_session_id: None, summary: None, terminal_at: None,
            gate_status: None, merged_at: None,
            activity, activity_note: note.map(String::from), activity_since: since,
            machine_id: None,
            worker_type: None,
            success_criteria: Vec::new(),
            completion_outcome: None,
            self_completed_at: None,
            cleanup_result: None, cleanup_at: None,
        }
    }

    fn tasks() -> TaskList {
        let items = (1..=9)
            .map(|n| TaskItem {
                id: None,
                text: format!("task {n}"),
                status: match n {
                    1 | 2 => TaskStatus::Completed,
                    3 => TaskStatus::InProgress,
                    _ => TaskStatus::Pending,
                },
            })
            .collect();
        TaskList::from_items(items, 0)
    }

    const NOW: i64 = 100 * 60_000;

    #[test]
    fn blocked_permission_beats_note_and_task() {
        let s = session(ActivityState::Blocked, Some("[awaiting] permission: Bash `kubectl apply -f x.yaml`"), Some(0));
        let l = session_status_line(&s, Some(&tasks()), NOW);
        assert_eq!((l.kind, l.text.as_str()), (StatusLineKind::Blocked, "Waiting for your approval: kubectl apply -f x.yaml"));
    }

    #[test]
    fn non_bash_permission_names_the_tool() {
        let s = session(ActivityState::Blocked, Some("[awaiting] permission: Edit `src/main.rs`"), None);
        assert_eq!(session_status_line(&s, None, NOW).text, "Waiting for your approval: Edit src/main.rs");
    }

    #[test]
    fn questions_and_plans_have_their_own_reason() {
        let q = session(ActivityState::Blocked, Some("[awaiting] input: AskUserQuestion"), None);
        let p = session(ActivityState::Blocked, Some("[awaiting] input: ExitPlanMode"), None);
        assert_eq!(session_status_line(&q, None, NOW).text, "Waiting for your answer");
        assert_eq!(session_status_line(&p, None, NOW).text, "Waiting for your plan approval");
    }

    #[test]
    fn explicit_block_shows_its_note_else_blocked() {
        let with = session(ActivityState::Blocked, Some("waiting on review of #12"), None);
        let without = session(ActivityState::Blocked, None, None);
        let l = session_status_line(&with, Some(&tasks()), NOW);
        assert_eq!((l.kind, l.text.as_str()), (StatusLineKind::Blocked, "waiting on review of #12"));
        assert_eq!(session_status_line(&without, None, NOW).text, "Blocked");
    }

    #[test]
    fn multi_line_task_text_and_notes_collapse_to_one_line() {
        let mut t = tasks();
        t.in_progress = Some("line one\n  line two".into());
        let s = session(ActivityState::Working, None, None);
        assert_eq!(session_status_line(&s, Some(&t), NOW).text, "step 3/9 · line one line two");
        let n = session(ActivityState::Working, Some("a\nb"), None);
        assert_eq!(session_status_line(&n, None, NOW).text, "a b");
    }

    #[test]
    fn note_beats_task() {
        let s = session(ActivityState::Working, Some("implementing X"), Some(0));
        let l = session_status_line(&s, Some(&tasks()), NOW);
        assert_eq!((l.kind, l.text.as_str()), (StatusLineKind::Note, "implementing X"));
    }

    #[test]
    fn stale_hook_awaiting_note_is_not_shown_as_a_note_once_unblocked() {
        let s = session(ActivityState::Working, Some("[awaiting] permission: Bash `ls`"), None);
        assert_eq!(session_status_line(&s, Some(&tasks()), NOW).kind, StatusLineKind::Step);
    }

    #[test]
    fn in_progress_task_is_step_n_of_m() {
        let s = session(ActivityState::Working, None, Some(0));
        let l = session_status_line(&s, Some(&tasks()), NOW);
        assert_eq!((l.kind, l.text.as_str()), (StatusLineKind::Step, "step 3/9 · task 3"));
    }

    #[test]
    fn a_stalled_idle_session_shows_idle_and_its_unfinished_step() {
        let idle = session(ActivityState::Idle, None, Some(NOW - 14 * 60_000));
        let l = session_status_line(&idle, Some(&tasks()), NOW);
        assert_eq!((l.kind, l.text.as_str()), (StatusLineKind::Idle, "Idle 14m · step 3/9 · task 3"));
    }

    #[test]
    fn a_briefly_idle_session_still_shows_just_the_step() {
        let idle = session(ActivityState::Idle, None, Some(NOW - 4 * 60_000));
        let l = session_status_line(&idle, Some(&tasks()), NOW);
        assert_eq!((l.kind, l.text.as_str()), (StatusLineKind::Step, "step 3/9 · task 3"));
        let no_since = session(ActivityState::Idle, None, None);
        assert_eq!(session_status_line(&no_since, Some(&tasks()), NOW).kind, StatusLineKind::Step);
    }

    #[test]
    fn idle_without_a_task_shows_its_duration() {
        let idle = session(ActivityState::Idle, None, Some(NOW - 14 * 60_000));
        let l = session_status_line(&idle, None, NOW);
        assert_eq!((l.kind, l.text.as_str()), (StatusLineKind::Idle, "Idle 14m"));
    }

    #[test]
    fn nothing_recorded_is_the_dim_placeholder() {
        for s in [session(ActivityState::Unknown, None, None), session(ActivityState::Working, None, None)] {
            let l = session_status_line(&s, None, NOW);
            assert_eq!((l.kind, l.text.as_str()), (StatusLineKind::None, NO_TASK_TEXT));
        }
        let all_done = TaskList::from_items(vec![TaskItem { id: None, text: "x".into(), status: TaskStatus::Completed }], 0);
        let w = session(ActivityState::Working, None, None);
        assert_eq!(session_status_line(&w, Some(&all_done), NOW).kind, StatusLineKind::None);
    }
}
