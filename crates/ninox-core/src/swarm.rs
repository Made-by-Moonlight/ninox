//! The Swarm view's snapshot: one serialisable picture of the fleet (zones,
//! worker cards, threads, hub, rail) with the layout computed server-side so
//! every client draws the same thing.
//!
//! [`build_snapshot`] is pure over a [`SnapshotInput`]; [`load_input`] reads
//! today's data from the store. Task-list progress (step n of m) comes in
//! through [`ProgressSource`] so the `session_tasks` table can replace
//! [`NoProgress`] without touching the builder.

use crate::store::{Store, ThreadMessage, ThreadSummary, UserRequestRow};
use crate::types::{ActivityState, GateCheck, Orchestrator, Session, SessionStatus};
use anyhow::Result;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

pub const DAY_MS: i64 = 86_400_000;
/// Threads older than this are not drawn.
pub const THREAD_WINDOW_MS: i64 = 7 * DAY_MS;
/// A thread with a message inside this window counts as "talking".
pub const TALKING_WINDOW_MS: i64 = 3_600_000;
/// A worker unchanged for this long is stale.
pub const STALE_AFTER_MS: i64 = DAY_MS;
const HOUR_MS: i64 = 3_600_000;
/// A pair's message count moving across a multiple of this re-orders zones.
const REORDER_BUCKET: u32 = 5;
const DISPLAY_NAME_MAX: usize = 32;
const COORDINATOR_MIN_ZONES: usize = 4;
const RING_ZONES: usize = 3;
const COMPLETED_KEPT: usize = 50;
const LABEL_MAX_CHARS: usize = 80;

// ── adapters ────────────────────────────────────────────────────────────────

/// A session's mirrored task list, reduced to what the view shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskProgress {
    pub in_progress: Option<String>,
    pub done:        u32,
    pub total:       u32,
}

/// Where step n of m comes from.
pub trait ProgressSource {
    fn progress(&self, session_id: &str) -> Option<TaskProgress>;
}

/// No task lists are recorded yet: cards fall back to the note or the
/// activity state.
pub struct NoProgress;

impl ProgressSource for NoProgress {
    fn progress(&self, _: &str) -> Option<TaskProgress> {
        None
    }
}

// ── input ───────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default)]
pub struct SnapshotInput {
    pub now:              i64,
    pub orchestrators:    Vec<Orchestrator>,
    pub sessions:         Vec<Session>,
    pub archived:         HashSet<String>,
    pub threads:          Vec<ThreadSummary>,
    pub thread_messages:  HashMap<(String, String), Vec<ThreadMessage>>,
    pub open_requests:    Vec<UserRequestRow>,
    pub answered_requests: Vec<UserRequestRow>,
}

pub fn load_input(store: &Store, now: i64) -> Result<SnapshotInput> {
    let threads = store.thread_summaries(now - THREAD_WINDOW_MS)?;
    let mut thread_messages = HashMap::new();
    for t in &threads {
        thread_messages.insert((t.a_id.clone(), t.b_id.clone()), store.thread_messages(&t.a_id, &t.b_id)?);
    }
    Ok(SnapshotInput {
        now,
        orchestrators: store.list_orchestrators()?,
        sessions: store.list_sessions()?,
        archived: store.archived_tree_ids()?,
        threads,
        thread_messages,
        open_requests: store.open_user_requests(None)?,
        answered_requests: store.answered_user_requests(now - DAY_MS)?,
    })
}

// ── output ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Snapshot {
    pub generated_at: i64,
    pub header:       Header,
    pub hub:          Hub,
    /// Coordinators, drawn in a band above the zones.
    pub band:         Vec<Zone>,
    /// Zones in placement order.
    pub zones:        Vec<Zone>,
    pub threads:      Vec<ThreadView>,
    /// Latest cross-tree messages, newest first.
    pub hub_messages: Vec<HubMessage>,
    pub rail:         Rail,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Header {
    pub in_progress:     u32,
    pub threads_talking: u32,
    pub need_decision:   u32,
    pub issues:          u32,
    pub completed_today: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Hub {
    pub latest: Option<Landing>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Landing {
    pub session_id: String,
    /// "PR merged: ci-apt-followup", "report sent: ncu profiling".
    pub text:       String,
    pub at:         i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Zone {
    pub id:           String,
    pub name:         String,
    pub display_name: String,
    /// Index into the 8-colour zone palette.
    pub color:        u8,
    pub coordinator:  bool,
    /// Connected group, 0 = busiest; `None` for orchestrators with no threads.
    pub group:        Option<u32>,
    /// Position in placement order.
    pub slot:         u32,
    /// Columns wide, 1 to 3, by worker count.
    pub span:         u8,
    /// Placed on the ring around the hub rather than in a full-width row.
    pub ring:         bool,
    /// The orchestrator's own in-progress task.
    pub plan_step:    Option<String>,
    /// Done over total task steps across live workers, 0 to 100.
    pub percent:      Option<u8>,
    pub percent_kind: Option<ProgressKind>,
    pub workers:      Vec<Card>,
    pub threads:      Vec<ZoneThread>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CardState {
    NeedsYou,
    Issue,
    Review,
    Working,
    Idle,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Card {
    pub id:           String,
    pub name:         String,
    pub display_name: String,
    /// Worker type name; `None` for plain implementors.
    pub worker_type:  Option<String>,
    pub state:        CardState,
    pub status_line:  String,
    pub step:         Option<Step>,
    /// 0 to 1: task steps when a task list exists, else the PR lifecycle
    /// stage; `None` when neither is known.
    pub progress:     Option<f32>,
    pub progress_kind: Option<ProgressKind>,
    /// Milliseconds since the last change, when over a day, in whole hours.
    pub stale_ms:     Option<i64>,
}

/// What a progress value measures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgressKind {
    /// Task-list steps done over total.
    Steps,
    /// How far through the PR lifecycle the worker is (no task list yet).
    Lifecycle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Step {
    pub done:  u32,
    pub total: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ZoneThread {
    pub other_id:           String,
    pub other_display_name: String,
    pub count:              u32,
    /// The topic, else the latest message.
    pub label:              String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ThreadView {
    pub a_id:    String,
    pub b_id:    String,
    pub a_to_b:  u32,
    pub b_to_a:  u32,
    pub last_at: i64,
    pub topic:   Option<String>,
    pub label:   String,
    pub talking: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HubMessage {
    pub a_id:         String,
    pub b_id:         String,
    pub from_session: String,
    pub to_session:   String,
    pub text:         String,
    pub at:           i64,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct Rail {
    pub needs_decision:    Vec<RailEntry>,
    pub issues:            Vec<RailEntry>,
    pub completed:         Vec<RailEntry>,
    pub decisions_made:    Vec<RailEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RailKind {
    /// A `ninox user-request` escalation.
    UserRequest,
    /// A worker blocked on a permission prompt or question.
    Blocked,
    CiFailed,
    Conflict,
    Interrupted,
    Stale,
    Completed,
    Answer,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RailEntry {
    pub id:         String,
    pub kind:       RailKind,
    /// The session whose terminal an entry opens.
    pub session_id: String,
    pub zone_id:    Option<String>,
    pub title:      String,
    pub detail:     Option<String>,
    pub evidence:   Vec<String>,
    pub at:         i64,
}

// ── names and colours ───────────────────────────────────────────────────────

/// The name without its leading `[...]` tags and no length cap (a name that
/// is only tags keeps the first tag's text).
pub fn bare_name(name: &str) -> String {
    let mut rest = name.trim();
    let mut first_tag = None;
    while let Some(after) = rest.strip_prefix('[') {
        let Some(end) = after.find(']') else { break };
        first_tag.get_or_insert(after[..end].trim().to_string());
        rest = after[end + 1..].trim_start();
    }
    if rest.is_empty() {
        rest = first_tag.as_deref().unwrap_or("");
    }
    rest.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Drops leading `[...]` tags, then keeps whole words up to 32 characters.
/// A name that is only tags keeps the first tag's text; one over-long word
/// is cut with an ellipsis.
pub fn display_name(name: &str) -> String {
    let mut rest = name.trim();
    let mut first_tag = None;
    while let Some(after) = rest.strip_prefix('[') {
        let Some(end) = after.find(']') else { break };
        first_tag.get_or_insert(after[..end].trim().to_string());
        rest = after[end + 1..].trim_start();
    }
    if rest.is_empty() {
        rest = first_tag.as_deref().unwrap_or("");
    }
    let mut out = String::new();
    for word in rest.split_whitespace() {
        let extra = if out.is_empty() { 0 } else { 1 };
        if out.chars().count() + extra + word.chars().count() > DISPLAY_NAME_MAX {
            if out.is_empty() {
                out = word.chars().take(DISPLAY_NAME_MAX - 1).collect::<String>() + "…";
            } else {
                while out.chars().count() >= DISPLAY_NAME_MAX {
                    match out.rsplit_once(' ') {
                        Some((head, _)) => out = head.to_string(),
                        None => out = out.chars().take(DISPLAY_NAME_MAX - 1).collect(),
                    }
                }
                out.push('…');
            }
            break;
        }
        if extra == 1 {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

/// Stable palette index for an orchestrator id (FNV-1a, 8 colours).
pub fn zone_color(id: &str) -> u8 {
    let mut h: u32 = 0x811c_9dc5;
    for b in id.bytes() {
        h ^= b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    (h % 8) as u8
}

fn truncate(s: &str, max: usize) -> String {
    let one_line = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() <= max {
        one_line
    } else {
        one_line.chars().take(max - 1).collect::<String>() + "…"
    }
}

fn age(ms: i64) -> String {
    let m = ms.max(0) / 60_000;
    match m {
        0 => "just now".into(),
        1..=59 => format!("{m}m"),
        60..=1439 => format!("{}h", m / 60),
        _ => format!("{}d", m / 1440),
    }
}

// ── status line ─────────────────────────────────────────────────────────────

/// What a session says it is doing: blocked reason, then its note, then the
/// in-progress task step, then how long it has been idle, then a dim
/// placeholder. Keep in step with the task-list hook's shared function.
pub fn status_line(s: &Session, progress: Option<&TaskProgress>, now: i64) -> String {
    let note = s.activity_note.as_deref().map(str::trim).filter(|n| !n.is_empty());
    if s.activity == ActivityState::Blocked {
        return match note {
            Some(n) => truncate(n, LABEL_MAX_CHARS),
            None => "Waiting for you".into(),
        };
    }
    if let Some(n) = note {
        return truncate(n, LABEL_MAX_CHARS);
    }
    if let Some(p) = progress {
        if let Some(text) = p.in_progress.as_deref().filter(|t| !t.trim().is_empty()) {
            let n = (p.done + 1).min(p.total.max(1));
            return truncate(&format!("step {n}/{} · {text}", p.total.max(1)), LABEL_MAX_CHARS);
        }
    }
    if s.activity == ActivityState::Idle {
        return format!("Idle {}", age(now - s.activity_since.unwrap_or(s.started_at)));
    }
    "No current task recorded".into()
}

// ── layout ──────────────────────────────────────────────────────────────────

/// Zone order, computed from the thread graph.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Layout {
    pub coordinators: Vec<String>,
    pub order:        Vec<String>,
    /// Group index per zone in `order`; `None` for orchestrators with no threads.
    pub groups:       BTreeMap<String, u32>,
}

/// What [`layout_for`] remembers so the order only changes when the thread
/// graph changes meaningfully.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutMemory {
    signature: (BTreeSet<String>, BTreeMap<(String, String), u32>),
    layout:    Layout,
}

/// Deterministic zone ordering: coordinators first (anyone talking to more
/// than half the other zones, once there are four or more), the rest grouped
/// by weighted label propagation, each group chained heaviest pair first,
/// groups busiest first, thread-less zones last. `parents` places a
/// sub-orchestrator right after its parent.
pub fn compute_layout(zones: &[String], edges: &[(String, String, u32)], parents: &HashMap<String, String>) -> Layout {
    let ids: BTreeSet<&str> = zones.iter().map(String::as_str).collect();
    let mut adj: BTreeMap<&str, BTreeMap<&str, u32>> = ids.iter().map(|i| (*i, BTreeMap::new())).collect();
    for (a, b, w) in edges {
        if a != b && ids.contains(a.as_str()) && ids.contains(b.as_str()) {
            *adj.get_mut(a.as_str()).unwrap().entry(b.as_str()).or_default() += w;
            *adj.get_mut(b.as_str()).unwrap().entry(a.as_str()).or_default() += w;
        }
    }
    let weight = |id: &str| adj[id].values().sum::<u32>();

    let mut coordinators: Vec<&str> = if ids.len() >= COORDINATOR_MIN_ZONES {
        ids.iter().copied().filter(|i| adj[i].len() * 2 > ids.len() - 1).collect()
    } else {
        Vec::new()
    };
    coordinators.sort_by(|a, b| weight(b).cmp(&weight(a)).then(a.cmp(b)));
    let coord: HashSet<&str> = coordinators.iter().copied().collect();

    let rest: Vec<&str> = ids.iter().copied().filter(|i| !coord.contains(i)).collect();
    let mut label: BTreeMap<&str, &str> = rest.iter().map(|i| (*i, *i)).collect();
    for _ in 0..16 {
        let mut changed = false;
        for &n in &rest {
            let mut score: BTreeMap<&str, u32> = BTreeMap::new();
            for (&m, &w) in &adj[n] {
                if let Some(&l) = label.get(m) {
                    *score.entry(l).or_default() += w;
                }
            }
            let best = score.iter().max_by(|x, y| x.1.cmp(y.1).then(y.0.cmp(x.0))).map(|(l, _)| *l);
            if let Some(best) = best {
                if label[n] != best {
                    label.insert(n, best);
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }

    let mut groups: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for &n in &rest {
        groups.entry(label[n]).or_default().push(n);
    }
    let mut threaded: Vec<Vec<&str>> = Vec::new();
    let mut loose: Vec<&str> = Vec::new();
    for (_, members) in groups {
        if members.len() == 1 && members.iter().all(|m| adj[m].keys().all(|o| coord.contains(o)) && weight(m) == 0) {
            loose.push(members[0]);
        } else {
            threaded.push(members);
        }
    }
    let group_weight = |g: &[&str]| g.iter().map(|m| weight(m)).sum::<u32>();
    threaded.sort_by(|a, b| group_weight(b).cmp(&group_weight(a)).then(a.iter().min().cmp(&b.iter().min())));

    let mut order: Vec<String> = coordinators.iter().map(|s| s.to_string()).collect();
    let band = order.len();
    let mut group_of = BTreeMap::new();
    for (gi, members) in threaded.iter().enumerate() {
        for m in chain(members, &adj) {
            group_of.insert(m.to_string(), gi as u32);
            order.push(m.to_string());
        }
    }
    order.extend(loose.iter().map(|s| s.to_string()));

    // A sub-orchestrator sits right after its parent and earlier siblings,
    // with its own sub-orchestrators directly after it (depth-first).
    let base: Vec<String> = order[band..].to_vec();
    let present: BTreeSet<&str> = base.iter().map(String::as_str).collect();
    let mut children: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for z in &base {
        if let Some(parent) = parents.get(z).map(String::as_str).filter(|p| present.contains(p)) {
            children.entry(parent).or_default().push(z);
        }
    }
    fn emit<'a>(z: &'a str, children: &BTreeMap<&'a str, Vec<&'a str>>, seen: &mut BTreeSet<&'a str>, out: &mut Vec<String>) {
        if !seen.insert(z) {
            return;
        }
        out.push(z.to_string());
        for c in children.get(z).into_iter().flatten() {
            emit(c, children, seen, out);
        }
    }
    let mut placed: Vec<String> = Vec::with_capacity(base.len());
    let mut seen = BTreeSet::new();
    for z in &base {
        if !parents.get(z).is_some_and(|p| present.contains(p.as_str())) {
            emit(z, &children, &mut seen, &mut placed);
        }
    }
    for z in &base {
        emit(z, &children, &mut seen, &mut placed);
    }
    order.truncate(band);
    order.extend(placed);

    Layout { coordinators: coordinators.iter().map(|s| s.to_string()).collect(), order, groups: group_of }
}

/// Orders one group as a chain: start at its busiest member, then keep
/// appending the unplaced member with the heaviest link to the chain's tail
/// (ties: heaviest link to any placed member, then id).
fn chain<'a>(members: &[&'a str], adj: &BTreeMap<&'a str, BTreeMap<&'a str, u32>>) -> Vec<&'a str> {
    let set: BTreeSet<&str> = members.iter().copied().collect();
    let w = |a: &str, b: &str| adj[a].get(b).copied().unwrap_or(0);
    let total = |a: &str| adj[a].iter().filter(|(k, _)| set.contains(*k)).map(|(_, v)| *v).sum::<u32>();
    let mut left: Vec<&str> = members.to_vec();
    left.sort_by(|a, b| total(b).cmp(&total(a)).then(a.cmp(b)));
    let mut out = vec![left.remove(0)];
    while !left.is_empty() {
        let tail = *out.last().unwrap();
        let (i, _) = left
            .iter()
            .enumerate()
            .max_by(|(_, x), (_, y)| {
                let to_any = |n: &str| out.iter().map(|o| w(o, n)).sum::<u32>();
                w(tail, x).cmp(&w(tail, y)).then(to_any(x).cmp(&to_any(y))).then(y.cmp(x))
            })
            .unwrap();
        out.push(left.remove(i));
    }
    out
}

/// Re-orders only when the zone set changes or a pair's message count
/// crosses a multiple of [`REORDER_BUCKET`]; otherwise returns the previous
/// layout, with any newly appeared zone appended.
pub fn layout_for(
    memory: &mut Option<LayoutMemory>,
    zones: &[String],
    edges: &[(String, String, u32)],
    parents: &HashMap<String, String>,
) -> Layout {
    let signature = (
        zones.iter().cloned().collect::<BTreeSet<_>>(),
        edges.iter().map(|(a, b, w)| ((a.clone(), b.clone()), w / REORDER_BUCKET)).collect::<BTreeMap<_, _>>(),
    );
    if let Some(m) = memory {
        if m.signature == signature {
            return m.layout.clone();
        }
    }
    let layout = compute_layout(zones, edges, parents);
    *memory = Some(LayoutMemory { signature, layout: layout.clone() });
    layout
}

// ── building ────────────────────────────────────────────────────────────────

/// Coarse progress from where the worker's PR is, for workers with no task
/// list: spawned, working, PR open, in review, mergeable.
pub fn lifecycle_fraction(status: &SessionStatus) -> Option<f32> {
    Some(match status {
        SessionStatus::Spawning => 0.05,
        SessionStatus::Working => 0.2,
        SessionStatus::PrOpen | SessionStatus::CiFailed => 0.5,
        SessionStatus::ReviewPending => 0.7,
        SessionStatus::Mergeable => 0.9,
        SessionStatus::AwaitingReview => 0.95,
        _ => return None,
    })
}

fn is_implementor(s: &Session) -> bool {
    s.worker_type.as_deref().is_none_or(|t| t.eq_ignore_ascii_case("implementor"))
}

fn completed_at(s: &Session) -> Option<i64> {
    s.completion_outcome.as_ref().map(|o| o.completed_at).or(s.terminal_at).or(s.merged_at)
}

/// A worker waiting on its orchestrator's review (`AwaitingReview`) has
/// reported but not landed: it stays on the map until finalized.
fn has_landed(s: &Session) -> bool {
    s.status != SessionStatus::AwaitingReview && (s.completion_outcome.is_some() || s.status == SessionStatus::Done)
}

fn landing_verb(s: &Session) -> &'static str {
    match s.worker_type.as_deref().map(str::to_ascii_lowercase).as_deref() {
        Some("researcher") => "report sent",
        Some("evaluator") => "review sent",
        _ if s.pr_number.is_some() => "PR merged",
        _ => "completed",
    }
}

pub fn build_snapshot(input: &SnapshotInput, progress: &dyn ProgressSource, memory: &mut Option<LayoutMemory>) -> Snapshot {
    let now = input.now;
    let orch_ids: HashSet<&str> = input.orchestrators.iter().map(|o| o.id.as_str()).collect();
    let visible: Vec<&Orchestrator> =
        input.orchestrators.iter().filter(|o| !input.archived.contains(&o.id)).collect();
    let by_id: HashMap<&str, &Session> = input.sessions.iter().map(|s| (s.id.as_str(), s)).collect();
    let name_of = |id: &str| -> String {
        input.orchestrators.iter().find(|o| o.id == id).map(|o| o.name.clone()).unwrap_or_else(|| id.to_string())
    };

    let zone_ids: Vec<String> = visible.iter().map(|o| o.id.clone()).collect();
    let zone_set: HashSet<&str> = zone_ids.iter().map(String::as_str).collect();
    let parents: HashMap<String, String> = visible
        .iter()
        .filter_map(|o| by_id.get(o.id.as_str()).and_then(|s| s.orchestrator_id.clone()).map(|p| (o.id.clone(), p)))
        .filter(|(c, p)| c != p && zone_set.contains(p.as_str()))
        .collect();
    let threads: Vec<&ThreadSummary> =
        input.threads.iter().filter(|t| zone_set.contains(t.a_id.as_str()) && zone_set.contains(t.b_id.as_str())).collect();
    let edges: Vec<(String, String, u32)> = threads.iter().map(|t| (t.a_id.clone(), t.b_id.clone(), t.total())).collect();
    let layout = layout_for(memory, &zone_ids, &edges, &parents);

    // Only an explicit topic labels a thread; message text stays in the drawer.
    let label_for = |t: &ThreadSummary| -> String { t.topic.clone().unwrap_or_default() };

    let mut rail = Rail::default();
    let mut zones_by_id: HashMap<String, Zone> = HashMap::new();
    let mut header = Header { in_progress: 0, threads_talking: 0, need_decision: 0, issues: 0, completed_today: 0 };
    let mut landings: Vec<Landing> = Vec::new();

    for o in &visible {
        let mut cards = Vec::new();
        let (mut done, mut total) = (0u32, 0u32);
        let (mut life_sum, mut life_n) = (0.0_f32, 0u32);
        let mut workers: Vec<&Session> = input
            .sessions
            .iter()
            .filter(|s| s.orchestrator_id.as_deref() == Some(o.id.as_str()) && !orch_ids.contains(s.id.as_str()))
            .collect();
        workers.sort_by(|a, b| a.started_at.cmp(&b.started_at).then(a.id.cmp(&b.id)));
        for s in workers {
            if matches!(s.status, SessionStatus::Terminated) && s.completion_outcome.is_none() {
                continue;
            }
            if has_landed(s) {
                let at = completed_at(s).unwrap_or(s.started_at);
                if now - at < DAY_MS {
                    header.completed_today += 1;
                }
                let kind_label = landing_verb(s);
                let detail = s.completion_outcome.as_ref().map(|c| c.summary.clone());
                landings.push(Landing { session_id: s.id.clone(), text: format!("{kind_label}: {}", display_name(&s.name)), at });
                rail.completed.push(RailEntry {
                    id: format!("completed:{}", s.id),
                    kind: RailKind::Completed,
                    session_id: s.id.clone(),
                    zone_id: Some(o.id.clone()),
                    title: display_name(&s.name),
                    detail,
                    evidence: s.completion_outcome.as_ref().map(|c| c.evidence.clone()).unwrap_or_default(),
                    at,
                });
                continue;
            }
            let p = progress.progress(&s.id);
            if let Some(p) = &p {
                done += p.done;
                total += p.total;
            }
            let line = status_line(s, p.as_ref(), now);
            let last_change = s.activity_since.unwrap_or(s.started_at).max(s.gate_status.as_ref().map_or(0, |g| g.since));
            let stale = s.activity != ActivityState::Working
                && s.status != SessionStatus::AwaitingReview
                && now - last_change > STALE_AFTER_MS;
            let ci_failed = s.status == SessionStatus::CiFailed;
            let conflict = s.gate_status.as_ref().is_some_and(|g| g.mergeable == GateCheck::Failing);
            let interrupted = s.status == SessionStatus::Interrupted;
            let blocked = s.activity == ActivityState::Blocked;
            let state = if blocked {
                CardState::NeedsYou
            } else if ci_failed || conflict || interrupted || stale {
                CardState::Issue
            } else if s.status == SessionStatus::AwaitingReview {
                CardState::Review
            } else if s.activity == ActivityState::Working {
                CardState::Working
            } else {
                CardState::Idle
            };
            let entry = |kind, title: String, detail: Option<String>, at: i64| RailEntry {
                id: format!("{}:{}", serde_json::to_string(&kind).unwrap_or_default().trim_matches('"'), s.id),
                kind,
                session_id: s.id.clone(),
                zone_id: Some(o.id.clone()),
                title,
                detail,
                evidence: Vec::new(),
                at,
            };
            let name = display_name(&s.name);
            if blocked {
                rail.needs_decision.push(entry(RailKind::Blocked, name.clone(), Some(line.clone()), s.activity_since.unwrap_or(s.started_at)));
            }
            let issue = if interrupted {
                Some((RailKind::Interrupted, "Session was interrupted".to_string()))
            } else if ci_failed {
                Some((RailKind::CiFailed, "CI is failing".to_string()))
            } else if conflict {
                Some((RailKind::Conflict, "PR has a merge conflict".to_string()))
            } else if stale && !blocked {
                Some((RailKind::Stale, format!("Idle {}", age(now - last_change))))
            } else {
                None
            };
            if let Some((kind, detail)) = issue {
                rail.issues.push(entry(kind, name.clone(), Some(detail), last_change));
            }
            if state == CardState::Working {
                header.in_progress += 1;
            }
            let steps = p.as_ref().filter(|p| p.total > 0);
            let (progress, progress_kind) = match steps {
                Some(p) => (Some((p.done as f32 / p.total as f32).clamp(0.0, 1.0)), Some(ProgressKind::Steps)),
                None => match lifecycle_fraction(&s.status) {
                    Some(f) => (Some(f), Some(ProgressKind::Lifecycle)),
                    None => (None, None),
                },
            };
            if steps.is_none() {
                if let Some(f) = progress {
                    life_sum += f;
                    life_n += 1;
                }
            }
            cards.push(Card {
                id: s.id.clone(),
                name: s.name.clone(),
                display_name: name,
                worker_type: s.worker_type.clone().filter(|_| !is_implementor(s)),
                state,
                status_line: line,
                step: steps.map(|p| Step { done: p.done, total: p.total }),
                progress,
                progress_kind,
                stale_ms: (stale && !blocked).then_some((now - last_change) / HOUR_MS * HOUR_MS),
            });
        }
        let own = by_id.get(o.id.as_str()).and_then(|s| progress.progress(&s.id));
        zones_by_id.insert(
            o.id.clone(),
            Zone {
                id: o.id.clone(),
                name: o.name.clone(),
                display_name: display_name(&o.name),
                color: zone_color(&o.id),
                coordinator: layout.coordinators.contains(&o.id),
                group: layout.groups.get(&o.id).copied(),
                slot: 0,
                span: (cards.len().div_ceil(3)).clamp(1, 3) as u8,
                ring: false,
                plan_step: own.and_then(|p| p.in_progress),
                percent: if let Some(pct) = (done * 100).checked_div(total) {
                    Some(pct.min(100) as u8)
                } else {
                    (life_n > 0).then(|| (life_sum / life_n as f32 * 100.0).round() as u8)
                },
                percent_kind: if total > 0 {
                    Some(ProgressKind::Steps)
                } else {
                    (life_n > 0).then_some(ProgressKind::Lifecycle)
                },
                workers: cards,
                threads: Vec::new(),
            },
        );
    }

    let mut thread_views = Vec::new();
    for t in &threads {
        let label = label_for(t);
        let talking = now - t.last_at < TALKING_WINDOW_MS;
        if talking {
            header.threads_talking += 1;
        }
        for (me, other) in [(&t.a_id, &t.b_id), (&t.b_id, &t.a_id)] {
            if let Some(z) = zones_by_id.get_mut(me) {
                z.threads.push(ZoneThread {
                    other_id: other.clone(),
                    other_display_name: display_name(&name_of(other)),
                    count: t.total(),
                    label: label.clone(),
                });
            }
        }
        thread_views.push(ThreadView {
            a_id: t.a_id.clone(),
            b_id: t.b_id.clone(),
            a_to_b: t.a_to_b,
            b_to_a: t.b_to_a,
            last_at: t.last_at,
            topic: t.topic.clone(),
            label,
            talking,
        });
    }

    let mut hub_messages: Vec<HubMessage> = threads
        .iter()
        .flat_map(|t| {
            input.thread_messages.get(&(t.a_id.clone(), t.b_id.clone())).into_iter().flatten().map(|m| HubMessage {
                a_id: t.a_id.clone(),
                b_id: t.b_id.clone(),
                from_session: m.from_session.clone(),
                to_session: m.to_session.clone(),
                text: m.text.clone(),
                at: m.at,
            })
        })
        .collect();
    hub_messages.sort_by(|a, b| b.at.cmp(&a.at).then(a.a_id.cmp(&b.a_id)));
    hub_messages.truncate(20);

    let in_view = |session: &str| zone_for(input, session).is_some_and(|z| zone_set.contains(z.as_str()));
    for r in input.open_requests.iter().filter(|r| in_view(&r.requester_session_id)) {
        rail.needs_decision.push(RailEntry {
            id: format!("request:{}", r.id),
            kind: RailKind::UserRequest,
            session_id: r.requester_session_id.clone(),
            zone_id: zone_for(input, &r.requester_session_id),
            title: truncate(&r.prompt, LABEL_MAX_CHARS),
            detail: None,
            evidence: Vec::new(),
            at: r.created_at,
        });
    }
    for r in input.answered_requests.iter().filter(|r| r.answer.is_some() && in_view(&r.requester_session_id)) {
        rail.decisions_made.push(RailEntry {
            id: format!("answer:{}", r.id),
            kind: RailKind::Answer,
            session_id: r.requester_session_id.clone(),
            zone_id: zone_for(input, &r.requester_session_id),
            title: truncate(&r.prompt, LABEL_MAX_CHARS),
            detail: r.answer.clone(),
            evidence: Vec::new(),
            at: r.answered_at.unwrap_or(r.created_at),
        });
    }
    for list in [&mut rail.needs_decision, &mut rail.issues] {
        list.sort_by(|a, b| a.at.cmp(&b.at).then(a.id.cmp(&b.id)));
    }
    for list in [&mut rail.completed, &mut rail.decisions_made] {
        list.sort_by(|a, b| b.at.cmp(&a.at).then(a.id.cmp(&b.id)));
    }
    rail.completed.truncate(COMPLETED_KEPT);
    header.need_decision = rail.needs_decision.len() as u32;
    header.issues = rail.issues.len() as u32;
    landings.sort_by(|a, b| b.at.cmp(&a.at).then(a.session_id.cmp(&b.session_id)));

    let mut band = Vec::new();
    let mut zones = Vec::new();
    for (slot, id) in layout.coordinators.iter().chain(layout.order.iter().skip(layout.coordinators.len())).enumerate() {
        let Some(mut z) = zones_by_id.remove(id) else { continue };
        z.slot = slot as u32;
        if z.coordinator {
            band.push(z);
        } else {
            z.ring = zones.len() < RING_ZONES;
            zones.push(z);
        }
    }

    Snapshot {
        generated_at: now,
        header,
        hub: Hub { latest: landings.into_iter().next() },
        band,
        zones,
        threads: thread_views,
        hub_messages,
        rail,
    }
}

fn zone_for(input: &SnapshotInput, session_id: &str) -> Option<String> {
    if input.orchestrators.iter().any(|o| o.id == session_id) {
        return Some(session_id.to_string());
    }
    input.sessions.iter().find(|s| s.id == session_id).and_then(|s| s.orchestrator_id.clone())
}

/// Convenience for callers holding a store.
pub fn snapshot_from_store(
    store: &Store,
    progress: &dyn ProgressSource,
    memory: &mut Option<LayoutMemory>,
    now: i64,
) -> Result<Snapshot> {
    Ok(build_snapshot(&load_input(store, now)?, progress, memory))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::test_session;
    use crate::types::CompletionOutcome;

    const NOW: i64 = 100 * DAY_MS;

    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn edge(a: &str, b: &str, w: u32) -> (String, String, u32) {
        (a.into(), b.into(), w)
    }

    fn orch(id: &str) -> Orchestrator {
        Orchestrator { id: id.into(), name: id.into(), created_at: 1 }
    }

    fn layout(zones: &[&str], edges: &[(String, String, u32)]) -> Layout {
        compute_layout(&ids(zones), edges, &HashMap::new())
    }

    #[test]
    fn display_name_cuts_whole_words_and_bare_name_keeps_everything() {
        let n = display_name("All production offline inference services managed by Widgets");
        assert_eq!(n, "All production offline…");
        assert_eq!(bare_name("[2026-Q4] All production offline inference services"), "All production offline inference services");
    }

    #[test]
    fn display_name_with_an_ellipsis_stays_within_the_cap() {
        let n = display_name("aaaaaaaaaaaaaaaa bbbbbbbbbbbbbbbb cccc dddd");
        assert!(n.chars().count() <= DISPLAY_NAME_MAX, "{n}");
        assert!(n.ends_with('…'));
    }

    #[test]
    fn display_name_drops_tags_and_keeps_whole_words() {
        assert_eq!(display_name("[PROJ-6077] kueue migration of the batch fleet to the new cluster"), "kueue migration of the batch…");
        assert_eq!(display_name("[a][b] plain name"), "plain name");
        assert_eq!(display_name("[only-a-tag]"), "only-a-tag");
        assert_eq!(display_name(&"x".repeat(50)).chars().count(), 32);
        assert_eq!(display_name("  short  "), "short");
    }

    #[test]
    fn zone_color_is_stable_and_in_range() {
        assert_eq!(zone_color("orch-1"), zone_color("orch-1"));
        assert!((0..200).all(|i| zone_color(&format!("o{i}")) < 8));
        assert!((0..8).any(|i| zone_color(&format!("o{i}")) != zone_color("o0")));
    }

    #[test]
    fn coordinator_talks_to_more_than_half_of_the_others() {
        let l = layout(&["hub", "a", "b", "c", "d"], &[edge("a", "hub", 3), edge("b", "hub", 3), edge("c", "hub", 3)]);
        assert_eq!(l.coordinators, ["hub"]);
        assert!(!l.order.is_empty() && l.order[0] == "hub");
    }

    #[test]
    fn two_talking_zones_are_not_coordinators() {
        let l = layout(&["a", "b"], &[edge("a", "b", 9)]);
        assert!(l.coordinators.is_empty());
        let l = layout(&["a", "b", "c"], &[edge("a", "b", 9), edge("b", "c", 9)]);
        assert!(l.coordinators.is_empty(), "fewer than four zones never has a coordinator");
    }

    #[test]
    fn talkers_group_together_and_the_busiest_group_goes_first() {
        let edges = [edge("a", "b", 2), edge("c", "d", 20), edge("d", "e", 10)];
        let l = layout(&["a", "b", "c", "d", "e", "z"], &edges);
        assert_eq!(l.order, ["d", "c", "e", "a", "b", "z"].map(String::from), "chain heaviest pair first; thread-less last");
        assert_eq!(l.groups["c"], 0);
        assert_eq!(l.groups["a"], 1);
        assert!(!l.groups.contains_key("z"));
    }

    #[test]
    fn layout_is_deterministic_regardless_of_input_order() {
        let edges = [edge("a", "b", 4), edge("b", "c", 4), edge("c", "d", 4), edge("e", "f", 1)];
        let one = layout(&["a", "b", "c", "d", "e", "f"], &edges);
        let two = layout(&["f", "e", "d", "c", "b", "a"], &edges);
        assert_eq!(one, two);
    }

    #[test]
    fn nested_sub_orchestrators_stay_under_their_parents() {
        let parents: HashMap<String, String> =
            [("child".to_string(), "p".to_string()), ("grand".to_string(), "child".to_string()), ("sub2".to_string(), "p".to_string())].into();
        let l = compute_layout(&ids(&["grand", "a", "child", "p", "sub2", "q"]), &[edge("a", "q", 9)], &parents);
        let at = |x: &str| l.order.iter().position(|o| o == x).unwrap();
        assert_eq!(at("child"), at("p") + 1);
        assert_eq!(at("grand"), at("child") + 1, "{:?}", l.order);
        assert_eq!(at("sub2"), at("grand") + 1, "{:?}", l.order);
    }

    #[test]
    fn sub_orchestrator_sits_after_its_parent() {
        let parents: HashMap<String, String> = [("sub".to_string(), "p".to_string())].into();
        let l = compute_layout(&ids(&["a", "p", "sub", "q"]), &[edge("a", "q", 9)], &parents);
        let pos = |id: &str| l.order.iter().position(|o| o == id).unwrap();
        assert_eq!(pos("sub"), pos("p") + 1);
    }

    #[test]
    fn order_holds_until_a_pair_crosses_a_threshold() {
        let zones = ids(&["a", "b", "c"]);
        let none = HashMap::new();
        let mut mem = None;
        let first = layout_for(&mut mem, &zones, &[edge("a", "b", 1), edge("b", "c", 4)], &none);
        // Counts move, but no pair crosses a multiple of 5: the previous order stands.
        let same = layout_for(&mut mem, &zones, &[edge("a", "b", 3), edge("b", "c", 4)], &none);
        assert_eq!(first, same);
        // a-b crosses 5 and becomes the heaviest: order is recomputed.
        let moved = layout_for(&mut mem, &zones, &[edge("a", "b", 12), edge("b", "c", 4)], &none);
        assert_ne!(first.order, moved.order);
        assert_eq!(&moved.order[..2], ["b", "a"], "busiest zone first, its heaviest partner next");
    }

    #[test]
    fn a_new_zone_triggers_a_reorder() {
        let none = HashMap::new();
        let mut mem = None;
        layout_for(&mut mem, &ids(&["a", "b"]), &[], &none);
        let l = layout_for(&mut mem, &ids(&["a", "b", "c"]), &[], &none);
        assert_eq!(l.order.len(), 3);
    }

    fn session(id: &str, orch_id: &str) -> Session {
        let mut s = test_session(id, Some(orch_id));
        s.started_at = NOW - 1_000;
        s
    }

    fn input(sessions: Vec<Session>) -> SnapshotInput {
        SnapshotInput { now: NOW, orchestrators: vec![orch("o1"), orch("o2")], sessions, ..Default::default() }
    }

    #[test]
    fn status_line_precedence() {
        let mut s = session("w", "o1");
        s.activity = ActivityState::Idle;
        s.activity_since = Some(NOW - 14 * 60_000);
        let p = TaskProgress { in_progress: Some("Record typed prompts".into()), done: 2, total: 9 };
        assert_eq!(status_line(&s, None, NOW), "Idle 14m");
        assert_eq!(status_line(&s, Some(&p), NOW), "step 3/9 · Record typed prompts");
        s.activity_note = Some("rebasing".into());
        assert_eq!(status_line(&s, Some(&p), NOW), "rebasing");
        s.activity = ActivityState::Blocked;
        s.activity_note = Some("Waiting for your approval: kubectl apply".into());
        assert_eq!(status_line(&s, Some(&p), NOW), "Waiting for your approval: kubectl apply");
        s.activity = ActivityState::Unknown;
        s.activity_note = None;
        assert_eq!(status_line(&s, None, NOW), "No current task recorded");
    }

    #[test]
    fn cards_rail_and_header_are_derived_from_sessions() {
        let mut blocked = session("blocked", "o1");
        blocked.activity = ActivityState::Blocked;
        blocked.activity_note = Some("Waiting for your approval: rm".into());
        let mut ci = session("ci", "o1");
        ci.status = SessionStatus::CiFailed;
        let mut working = session("busy", "o2");
        working.activity = ActivityState::Working;
        let mut done = session("done", "o2");
        done.status = SessionStatus::Done;
        done.pr_number = Some(7);
        done.completion_outcome = Some(CompletionOutcome { summary: "shipped".into(), evidence: vec!["https://x/7".into()], completed_at: NOW - 60_000 });
        let mut snap_input = input(vec![blocked, ci, working, done]);
        snap_input.open_requests = vec![];
        let snap = build_snapshot(&snap_input, &NoProgress, &mut None);

        let all: Vec<&Zone> = snap.band.iter().chain(&snap.zones).collect();
        assert_eq!(all.len(), 2);
        let o2 = all.iter().find(|z| z.id == "o2").unwrap();
        assert_eq!(o2.workers.len(), 1, "a landed worker leaves the map");
        assert_eq!(o2.workers[0].state, CardState::Working);
        let o1 = all.iter().find(|z| z.id == "o1").unwrap();
        assert!(o1.workers.iter().any(|c| c.id == "blocked" && c.state == CardState::NeedsYou));
        assert!(o1.workers.iter().any(|c| c.id == "ci" && c.state == CardState::Issue));
        assert_eq!(
            snap.header,
            Header { in_progress: 1, threads_talking: 0, need_decision: 1, issues: 1, completed_today: 1 }
        );
        assert_eq!(snap.rail.needs_decision[0].session_id, "blocked");
        assert_eq!(snap.rail.issues[0].kind, RailKind::CiFailed);
        assert_eq!(snap.rail.completed[0].evidence, ["https://x/7"]);
        assert_eq!(snap.hub.latest.as_ref().unwrap().text, "PR merged: done");
    }

    #[test]
    fn stale_workers_are_issues_but_working_ones_are_not() {
        let mut idle = session("idle", "o1");
        idle.activity = ActivityState::Idle;
        idle.activity_since = Some(NOW - 5 * DAY_MS);
        let mut working = session("busy", "o1");
        working.activity = ActivityState::Working;
        working.activity_since = Some(NOW - 5 * DAY_MS);
        let snap = build_snapshot(&input(vec![idle, working]), &NoProgress, &mut None);
        assert_eq!(snap.rail.issues.len(), 1);
        assert_eq!(snap.rail.issues[0].kind, RailKind::Stale);
        let z = snap.band.iter().chain(&snap.zones).find(|z| z.id == "o1").unwrap();
        assert_eq!(z.workers.iter().find(|c| c.id == "idle").unwrap().stale_ms, Some(5 * DAY_MS));
        assert_eq!(z.workers.iter().find(|c| c.id == "idle").unwrap().status_line, "Idle 5d");
    }

    struct Fixed;
    impl ProgressSource for Fixed {
        fn progress(&self, id: &str) -> Option<TaskProgress> {
            match id {
                "w1" => Some(TaskProgress { in_progress: Some("a".into()), done: 1, total: 4 }),
                "w2" => Some(TaskProgress { in_progress: None, done: 3, total: 4 }),
                "o1" => Some(TaskProgress { in_progress: Some("Phase 2".into()), done: 0, total: 3 }),
                _ => None,
            }
        }
    }

    #[test]
    fn zone_percent_sums_done_over_total_of_live_workers() {
        let mut o1 = test_session("o1", None);
        o1.name = "o1".into();
        let snap = build_snapshot(&input(vec![o1, session("w1", "o1"), session("w2", "o1")]), &Fixed, &mut None);
        let z = snap.band.iter().chain(&snap.zones).find(|z| z.id == "o1").unwrap();
        assert_eq!(z.percent, Some(50));
        assert_eq!(z.plan_step.as_deref(), Some("Phase 2"));
        assert_eq!(z.workers[0].step, Some(Step { done: 1, total: 4 }));
    }

    #[test]
    fn threads_show_only_an_explicit_topic_and_are_listed_in_both_zones() {
        let mut i = input(vec![]);
        i.threads = vec![
            ThreadSummary { a_id: "o1".into(), b_id: "o2".into(), a_to_b: 2, b_to_a: 1, last_at: NOW - 60_000, topic: None },
        ];
        i.thread_messages.insert(
            ("o1".into(), "o2".into()),
            vec![ThreadMessage { from_session: "o1".into(), to_session: "o2".into(), text: "can you  drain\nqueue-x?".into(), at: NOW - 60_000 }],
        );
        let snap = build_snapshot(&i, &NoProgress, &mut None);
        assert_eq!(snap.header.threads_talking, 1);
        assert_eq!(snap.threads[0].label, "", "message text never becomes a label");
        let z = snap.zones.iter().find(|z| z.id == "o1").unwrap();
        assert_eq!((z.threads[0].other_id.as_str(), z.threads[0].count), ("o2", 3));
        i.threads[0].topic = Some("queue drain".into());
        let snap = build_snapshot(&i, &NoProgress, &mut None);
        assert_eq!(snap.threads[0].label, "queue drain");
        assert_eq!(snap.hub_messages.len(), 1);
    }

    #[test]
    fn snapshot_order_is_stable_across_rebuilds() {
        let mut mem = None;
        let mut i = input(vec![]);
        i.orchestrators = ["a", "b", "c"].map(orch).to_vec();
        i.threads = vec![ThreadSummary { a_id: "b".into(), b_id: "c".into(), a_to_b: 1, b_to_a: 0, last_at: NOW, topic: None }];
        let order = |s: &Snapshot| s.zones.iter().map(|z| z.id.clone()).collect::<Vec<_>>();
        let first = order(&build_snapshot(&i, &NoProgress, &mut mem));
        i.threads[0].a_to_b = 3;
        i.now += 60_000;
        assert_eq!(order(&build_snapshot(&i, &NoProgress, &mut mem)), first);
    }

    #[test]
    fn archived_orchestrators_are_left_out() {
        let mut i = input(vec![session("w", "o1")]);
        i.archived = ["o1".to_string(), "w".to_string()].into();
        let snap = build_snapshot(&i, &NoProgress, &mut None);
        assert_eq!(snap.zones.len() + snap.band.len(), 1);
    }

    #[test]
    fn an_orchestrator_that_is_its_own_parent_does_not_panic() {
        let mut o1 = test_session("o1", Some("o1"));
        o1.started_at = NOW;
        let snap = build_snapshot(&input(vec![o1]), &NoProgress, &mut None);
        assert_eq!(snap.zones.len() + snap.band.len(), 2);
    }

    #[test]
    fn a_worker_is_at_most_one_issue_and_a_blocked_one_is_not_stale() {
        let mut both = session("both", "o1");
        both.status = SessionStatus::CiFailed;
        both.gate_status = Some(crate::types::GateStatus {
            ci: GateCheck::Failing, review: GateCheck::Unknown, mergeable: GateCheck::Failing, since: NOW - 5 * DAY_MS,
        });
        both.activity = ActivityState::Idle;
        both.activity_since = Some(NOW - 5 * DAY_MS);
        let mut blocked = session("blocked", "o1");
        blocked.activity = ActivityState::Blocked;
        blocked.activity_since = Some(NOW - 5 * DAY_MS);
        let snap = build_snapshot(&input(vec![both, blocked]), &NoProgress, &mut None);
        assert_eq!(snap.rail.issues.len(), 1);
        assert_eq!(snap.rail.issues[0].kind, RailKind::CiFailed);
        assert_eq!(snap.header.issues, 1);
        assert_eq!(snap.rail.needs_decision.len(), 1);
    }

    #[test]
    fn stale_age_is_bucketed_so_the_snapshot_settles() {
        let mut idle = session("idle", "o1");
        idle.activity = ActivityState::Idle;
        idle.activity_since = Some(NOW - 5 * DAY_MS);
        let card = |now: i64| {
            let mut i = input(vec![idle.clone()]);
            i.now = now;
            build_snapshot(&i, &NoProgress, &mut None).zones.remove(0).workers.remove(0).stale_ms
        };
        assert_eq!(card(NOW), card(NOW + 59 * 60_000));
    }

    #[test]
    fn a_terminated_session_that_completed_still_shows_as_completed() {
        let mut s = session("done", "o1");
        s.status = SessionStatus::Terminated;
        s.completion_outcome = Some(CompletionOutcome { summary: "ok".into(), evidence: vec![], completed_at: NOW - 1 });
        let snap = build_snapshot(&input(vec![s]), &NoProgress, &mut None);
        assert_eq!(snap.rail.completed.len(), 1);
        assert_eq!(snap.header.completed_today, 1);
    }

    #[test]
    fn a_worker_awaiting_review_stays_on_the_map() {
        let mut s = session("rev", "o1");
        s.status = SessionStatus::AwaitingReview;
        s.completion_outcome = Some(CompletionOutcome { summary: "done".into(), evidence: vec![], completed_at: NOW - 1 });
        let snap = build_snapshot(&input(vec![s]), &NoProgress, &mut None);
        assert!(snap.rail.completed.is_empty());
        assert_eq!(snap.zones.iter().chain(&snap.band).find(|z| z.id == "o1").unwrap().workers[0].state, CardState::Review);
    }

    #[test]
    fn landing_text_follows_the_worker_type_not_a_default_merge() {
        let land = |ty: Option<&str>, pr: Option<u64>| {
            let mut s = session("w", "o1");
            s.status = SessionStatus::Done;
            s.worker_type = ty.map(Into::into);
            s.pr_number = pr;
            build_snapshot(&input(vec![s]), &NoProgress, &mut None).hub.latest.unwrap().text
        };
        assert_eq!(land(None, Some(3)), "PR merged: w");
        assert_eq!(land(None, None), "completed: w");
        assert_eq!(land(Some("Researcher"), None), "report sent: w");
        assert_eq!(land(Some("evaluator"), Some(9)), "review sent: w");
    }

    #[test]
    fn a_worker_waiting_on_review_is_not_stale() {
        let mut s = session("rev", "o1");
        s.status = SessionStatus::AwaitingReview;
        s.activity = ActivityState::Idle;
        s.activity_since = Some(NOW - 5 * DAY_MS);
        let snap = build_snapshot(&input(vec![s]), &NoProgress, &mut None);
        assert!(snap.rail.issues.is_empty());
        assert_eq!(snap.zones.iter().chain(&snap.band).find(|z| z.id == "o1").unwrap().workers[0].state, CardState::Review);
    }

    #[test]
    fn progress_falls_back_to_the_pr_lifecycle_when_there_is_no_task_list() {
        let mut open = session("open", "o1");
        open.status = SessionStatus::PrOpen;
        let working = session("w", "o1");
        let snap = build_snapshot(&input(vec![open, working]), &NoProgress, &mut None);
        let z = snap.zones.iter().chain(&snap.band).find(|z| z.id == "o1").unwrap();
        let by = |id: &str| z.workers.iter().find(|c| c.id == id).unwrap();
        assert_eq!((by("open").progress, by("open").progress_kind), (Some(0.5), Some(ProgressKind::Lifecycle)));
        assert_eq!(by("w").progress, Some(0.2));
        assert_eq!((z.percent, z.percent_kind), (Some(35), Some(ProgressKind::Lifecycle)));
    }

    #[test]
    fn task_steps_win_over_the_lifecycle() {
        let snap = build_snapshot(&input(vec![session("w1", "o1")]), &Fixed, &mut None);
        let z = snap.zones.iter().chain(&snap.band).find(|z| z.id == "o1").unwrap();
        assert_eq!((z.workers[0].progress, z.workers[0].progress_kind), (Some(0.25), Some(ProgressKind::Steps)));
        assert_eq!(z.percent_kind, Some(ProgressKind::Steps));
    }

    #[test]
    fn answered_requests_become_decisions_made() {
        let mut i = input(vec![session("w", "o1")]);
        i.answered_requests = vec![UserRequestRow {
            id: "r1".into(),
            requester_session_id: "w".into(),
            prompt: "Use blue or green?".into(),
            mode: crate::types::UserRequestMode::Async,
            status: crate::types::UserRequestStatus::Answered,
            answer: Some("green".into()),
            answered_at: Some(NOW - 1),
            answer_delivered_at: None,
            created_at: NOW - 100,
        }];
        let snap = build_snapshot(&i, &NoProgress, &mut None);
        assert_eq!(snap.rail.decisions_made[0].detail.as_deref(), Some("green"));
        assert_eq!(snap.rail.decisions_made[0].zone_id.as_deref(), Some("o1"));
    }
}
