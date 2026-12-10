//! A session's mirrored task list (the "doing" line source).
//!
//! Claude Code's task-list tools reach ninox through a PostToolUse hook:
//! `TodoWrite` carries the whole list on every call, while
//! `TaskCreate`/`TaskUpdate` are incremental and are folded into the stored
//! list here. The result lives in the `session_tasks` row
//! (see `store_tasks.rs`).

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    #[default]
    Pending,
    InProgress,
    Completed,
}

impl TaskStatus {
    fn parse(s: &str) -> Self {
        match s {
            "in_progress" => Self::InProgress,
            "completed" => Self::Completed,
            _ => Self::Pending,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskItem {
    /// The harness task id; only incremental tools (`TaskCreate`/`TaskUpdate`) have one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub text: String,
    pub status: TaskStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskList {
    pub items: Vec<TaskItem>,
    /// Text of the first in-progress item.
    pub in_progress: Option<String>,
    pub done: u32,
    pub total: u32,
    pub updated_at: i64,
}

impl TaskList {
    pub fn from_items(items: Vec<TaskItem>, updated_at: i64) -> Self {
        let in_progress = items.iter().find(|i| i.status == TaskStatus::InProgress).map(|i| i.text.clone());
        let done = items.iter().filter(|i| i.status == TaskStatus::Completed).count() as u32;
        let total = items.len() as u32;
        Self { items, in_progress, done, total, updated_at }
    }

    /// 1-based position of the in-progress step ("step 3/9"): completed
    /// items plus this one.
    pub fn current_step(&self) -> u32 {
        (self.done + 1).min(self.total.max(1))
    }
}

/// A recorded task-list transition, for consumers (event log) that react to
/// progress.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskListChange {
    pub old: Option<TaskList>,
    pub new: TaskList,
}

impl TaskListChange {
    /// How many more items are completed than before.
    pub fn steps_completed(&self) -> u32 {
        self.new.done.saturating_sub(self.old.as_ref().map_or(0, |o| o.done))
    }

    /// Items completed in `new` that weren't completed in `old`. Matched by
    /// harness id when present, else by text.
    pub fn newly_completed(&self) -> Vec<&TaskItem> {
        let was_done = |item: &TaskItem| {
            self.old.as_ref().is_some_and(|o| {
                o.items.iter().any(|p| {
                    p.status == TaskStatus::Completed
                        && if item.id.is_some() { p.id == item.id } else { p.text == item.text }
                })
            })
        };
        self.new.items.iter().filter(|i| i.status == TaskStatus::Completed && !was_done(i)).collect()
    }
}

/// One task-list tool call, parsed from a hook payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskOp {
    Replace(Vec<TaskItem>),
    Create { id: Option<String>, text: String },
    Update { id: String, status: Option<TaskStatus>, text: Option<String>, deleted: bool },
}

/// Parse a PostToolUse payload for `TodoWrite`/`TaskCreate`/`TaskUpdate`;
/// `None` for any other tool or an unrecognised shape.
pub fn parse_hook_payload(input: &str) -> Option<TaskOp> {
    let v: Value = serde_json::from_str(input).ok()?;
    let name = v.get("tool_name")?.as_str()?;
    let tool_input = v.get("tool_input")?;
    match name {
        "TodoWrite" => {
            let todos = tool_input.get("todos")?.as_array()?;
            let items = todos
                .iter()
                .filter_map(|t| {
                    let text = t.get("content").or_else(|| t.get("subject"))?.as_str()?.trim();
                    if text.is_empty() {
                        return None;
                    }
                    let status = TaskStatus::parse(t.get("status").and_then(Value::as_str).unwrap_or(""));
                    Some(TaskItem { id: None, text: text.to_string(), status })
                })
                .collect();
            Some(TaskOp::Replace(items))
        }
        "TaskCreate" => {
            let text = tool_input.get("subject")?.as_str()?.trim().to_string();
            if text.is_empty() {
                return None;
            }
            Some(TaskOp::Create { id: v.get("tool_response").and_then(created_task_id), text })
        }
        "TaskUpdate" => {
            let id = scalar_string(tool_input.get("taskId")?)?;
            let raw_status = tool_input.get("status").and_then(Value::as_str);
            Some(TaskOp::Update {
                id,
                deleted: raw_status == Some("deleted"),
                status: raw_status.filter(|s| *s != "deleted").map(TaskStatus::parse),
                text: tool_input
                    .get("subject")
                    .and_then(Value::as_str)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty()),
            })
        }
        _ => None,
    }
}

fn scalar_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// The new task's id from a `TaskCreate` response. The response shape is not
/// a documented contract, so this accepts an object (`task.id`, `id`,
/// `taskId`) or free text containing `#<n>`; `None` lets the caller number
/// it sequentially.
fn created_task_id(resp: &Value) -> Option<String> {
    match resp {
        Value::Object(_) => resp
            .pointer("/task/id")
            .or_else(|| resp.get("id"))
            .or_else(|| resp.get("taskId"))
            .and_then(scalar_string)
            .or_else(|| resp.get("content").and_then(created_task_id))
            .or_else(|| resp.get("text").and_then(created_task_id)),
        Value::Array(a) => a.iter().find_map(created_task_id),
        Value::String(s) => {
            let rest = &s[s.find('#')? + 1..];
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            (!digits.is_empty()).then_some(digits)
        }
        _ => None,
    }
}

/// Fold `op` into `old`. `None` when the op changes nothing (an update to an
/// unknown task, or an identical list), so the caller skips the write.
pub fn apply_op(old: Option<&TaskList>, op: TaskOp, now: i64) -> Option<TaskList> {
    let mut items = old.map(|o| o.items.clone()).unwrap_or_default();
    match op {
        TaskOp::Replace(new_items) => items = new_items,
        TaskOp::Create { id, text } => {
            let id = id.unwrap_or_else(|| next_id(&items));
            if items.iter().any(|i| i.id.as_deref() == Some(id.as_str())) {
                return None;
            }
            items.push(TaskItem { id: Some(id), text, status: TaskStatus::Pending });
        }
        TaskOp::Update { id, status, text, deleted } => {
            let pos = items.iter().position(|i| i.id.as_deref() == Some(id.as_str()))?;
            if deleted {
                items.remove(pos);
            } else {
                if let Some(s) = status {
                    items[pos].status = s;
                }
                if let Some(t) = text {
                    items[pos].text = t;
                }
            }
        }
    }
    if old.is_some_and(|o| o.items == items) {
        return None;
    }
    Some(TaskList::from_items(items, now))
}

fn next_id(items: &[TaskItem]) -> String {
    let max = items.iter().filter_map(|i| i.id.as_deref()?.parse::<u64>().ok()).max().unwrap_or(0);
    (max + 1).to_string()
}

/// The `TaskCreate` response shape isn't a documented contract, so the first
/// one a process sees is logged at debug (structure only, never content) to
/// let the id parsing in [`created_task_id`] be confirmed later.
fn log_create_response_shape(input: &str) {
    static LOGGED: std::sync::Once = std::sync::Once::new();
    let Ok(v) = serde_json::from_str::<Value>(input) else { return };
    if v.get("tool_name").and_then(Value::as_str) != Some("TaskCreate") {
        return;
    }
    LOGGED.call_once(|| {
        let shape = describe_shape(v.get("tool_response").unwrap_or(&Value::Null));
        tracing::debug!(%shape, "TaskCreate tool_response");
    });
}

fn describe_shape(v: &Value) -> String {
    match v {
        Value::Object(m) => format!("object{{{}}}", m.iter().map(|(k, v)| format!("{k}:{}", describe_shape(v))).collect::<Vec<_>>().join(",")),
        Value::Array(a) => format!("array[{}]<{}>", a.len(), a.first().map_or(String::new(), describe_shape)),
        Value::String(s) => format!("string(len={})", s.chars().count()),
        Value::Number(_) => "number".into(),
        Value::Bool(_) => "bool".into(),
        Value::Null => "null".into(),
    }
}

/// Parse a hook payload, fold it into the stored list and persist the
/// result. `Ok(None)` when the payload isn't a task-list call or changes
/// nothing.
pub fn record_hook_payload(
    store: &crate::store::Store,
    session_id: &str,
    input: &str,
    now: i64,
) -> anyhow::Result<Option<TaskListChange>> {
    log_create_response_shape(input);
    let Some(op) = parse_hook_payload(input) else { return Ok(None) };
    store.update_session_tasks(session_id, |old| apply_op(old, op, now))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn payload(tool: &str, input: Value, response: Value) -> String {
        json!({"tool_name": tool, "tool_input": input, "tool_response": response}).to_string()
    }

    fn item(id: Option<&str>, text: &str, status: TaskStatus) -> TaskItem {
        TaskItem { id: id.map(String::from), text: text.into(), status }
    }

    #[test]
    fn todowrite_replaces_the_whole_list() {
        let p = payload(
            "TodoWrite",
            json!({"todos": [
                {"content": "Read brief", "status": "completed", "activeForm": "Reading"},
                {"content": "Write hook", "status": "in_progress", "activeForm": "Writing"},
                {"content": "Ship", "status": "pending", "activeForm": "Shipping"},
            ]}),
            json!({}),
        );
        let list = apply_op(None, parse_hook_payload(&p).unwrap(), 5).unwrap();
        assert_eq!((list.done, list.total), (1, 3));
        assert_eq!(list.in_progress.as_deref(), Some("Write hook"));
        assert_eq!(list.current_step(), 2);
        assert_eq!(list.updated_at, 5);
    }

    #[test]
    fn todowrite_skips_blank_items_and_unknown_status_is_pending() {
        let p = payload("TodoWrite", json!({"todos": [{"content": " ", "status": "pending"}, {"content": "x", "status": "weird"}]}), json!({}));
        let TaskOp::Replace(items) = parse_hook_payload(&p).unwrap() else { panic!() };
        assert_eq!(items, vec![item(None, "x", TaskStatus::Pending)]);
    }

    #[test]
    fn taskcreate_takes_id_from_object_or_text_response_else_sequential() {
        for resp in [json!({"task": {"id": "7"}}), json!({"id": 7}), json!("Task #7 created successfully: A"), json!([{"type": "text", "text": "x"}, {"content": "Task #7 created"}]), json!([{"type": "text", "text": "Task #7 created successfully"}])] {
            let p = payload("TaskCreate", json!({"subject": "A", "description": "d"}), resp.clone());
            let TaskOp::Create { id, text } = parse_hook_payload(&p).unwrap() else { panic!() };
            assert_eq!(id.as_deref(), Some("7"), "{resp}");
            assert_eq!(text, "A");
        }
        let p = payload("TaskCreate", json!({"subject": "B"}), json!({}));
        let first = item(Some("1"), "A", TaskStatus::Pending);
        let old = TaskList::from_items(vec![first], 1);
        let list = apply_op(Some(&old), parse_hook_payload(&p).unwrap(), 2).unwrap();
        assert_eq!(list.items[1].id.as_deref(), Some("2"));
    }

    #[test]
    fn taskupdate_changes_status_text_and_deletes() {
        let old = TaskList::from_items(vec![item(Some("1"), "A", TaskStatus::Pending), item(Some("2"), "B", TaskStatus::Pending)], 1);
        let start = payload("TaskUpdate", json!({"taskId": "1", "status": "in_progress"}), json!({}));
        let l1 = apply_op(Some(&old), parse_hook_payload(&start).unwrap(), 2).unwrap();
        assert_eq!(l1.in_progress.as_deref(), Some("A"));

        let done = payload("TaskUpdate", json!({"taskId": 1, "status": "completed", "subject": "A2"}), json!({}));
        let l2 = apply_op(Some(&l1), parse_hook_payload(&done).unwrap(), 3).unwrap();
        assert_eq!((l2.done, l2.total, l2.items[0].text.as_str()), (1, 2, "A2"));

        let del = payload("TaskUpdate", json!({"taskId": "2", "status": "deleted"}), json!({}));
        let l3 = apply_op(Some(&l2), parse_hook_payload(&del).unwrap(), 4).unwrap();
        assert_eq!(l3.total, 1);
    }

    #[test]
    fn unchanged_or_unknown_ops_write_nothing() {
        let old = TaskList::from_items(vec![item(Some("1"), "A", TaskStatus::Pending)], 1);
        let unknown = payload("TaskUpdate", json!({"taskId": "9", "status": "completed"}), json!({}));
        assert!(apply_op(Some(&old), parse_hook_payload(&unknown).unwrap(), 2).is_none());
        let same = TaskOp::Replace(old.items.clone());
        assert!(apply_op(Some(&old), same, 2).is_none());
        let dup = TaskOp::Create { id: Some("1".into()), text: "A".into() };
        assert!(apply_op(Some(&old), dup, 2).is_none());
    }

    #[test]
    fn other_tools_and_garbage_are_ignored() {
        assert!(parse_hook_payload(&payload("Bash", json!({"command": "ls"}), json!({}))).is_none());
        assert!(parse_hook_payload("not json").is_none());
        assert!(parse_hook_payload(&payload("TodoWrite", json!({}), json!({}))).is_none());
    }

    #[test]
    fn response_shape_description_has_structure_but_no_content() {
        let v = json!([{"type": "text", "text": "secret task #4"}]);
        assert_eq!(describe_shape(&v), "array[1]<object{type:string(len=4),text:string(len=14)}>");
        assert_eq!(describe_shape(&json!({"task": {"id": 3}})), "object{task:object{id:number}}");
    }

    #[test]
    fn steps_completed_counts_only_increases() {
        let a = TaskList::from_items(vec![item(None, "x", TaskStatus::Completed), item(None, "y", TaskStatus::Pending)], 1);
        let b = TaskList::from_items(vec![item(None, "x", TaskStatus::Completed), item(None, "y", TaskStatus::Completed)], 2);
        assert_eq!(TaskListChange { old: Some(a.clone()), new: b.clone() }.steps_completed(), 1);
        assert_eq!(TaskListChange { old: Some(b.clone()), new: a.clone() }.steps_completed(), 0);
        assert_eq!(TaskListChange { old: None, new: b.clone() }.steps_completed(), 2);
        let texts: Vec<_> = TaskListChange { old: Some(a), new: b }.newly_completed().iter().map(|i| i.text.clone()).collect();
        assert_eq!(texts, ["y"]);
    }

    #[test]
    fn record_hook_payload_persists_and_reports_the_change() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::store::Store::open(dir.path().join("t.db")).unwrap();
        let todo = |status: &str| {
            payload("TodoWrite", json!({"todos": [{"content": "a", "status": status}, {"content": "b", "status": "pending"}]}), json!({}))
        };
        let first = record_hook_payload(&store, "s1", &todo("in_progress"), 10).unwrap().unwrap();
        assert!(first.old.is_none());
        assert_eq!(first.steps_completed(), 0);

        let second = record_hook_payload(&store, "s1", &todo("completed"), 20).unwrap().unwrap();
        assert_eq!(second.old.as_ref().unwrap().updated_at, 10);
        assert_eq!(second.steps_completed(), 1);

        assert!(record_hook_payload(&store, "s1", &todo("completed"), 30).unwrap().is_none(), "identical list is not rewritten");
        let stored = store.session_tasks("s1").unwrap().unwrap();
        assert_eq!((stored.done, stored.total, stored.updated_at), (1, 2, 20));
        assert_eq!(store.all_session_tasks().unwrap().len(), 1);
        assert!(store.session_tasks("other").unwrap().is_none());
        store.delete_session("s1").unwrap();
        assert!(store.session_tasks("s1").unwrap().is_none(), "deleting a session drops its task list");
    }
}
