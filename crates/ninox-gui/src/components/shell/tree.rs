//! The v1 shell's collapsible session tree (left column). Ported from the
//! removed `components::sidebar`'s tree data/expand-state logic, restyled
//! with v1 tokens, and grouped by machine per the fleet-overview-ui-vision
//! spec's "Screen skeleton" section ("This machine", then one group per
//! remote machine with its connection state).

use iced::{
    widget::{button, column, container, row, scrollable, text, tooltip, Space},
    Alignment, Background, Border, Element, Length, Padding,
};

use ninox_core::types::{ActivityState, GateCheck, MachineHealth, OrchestratorId, Session, SessionStatus};

use super::tokens;
use crate::components::pr_chip;
use crate::{
    app::{App, Message, View},
    components::lifecycle_status,
    style::MONO,
};

pub(crate) const EXPANDED_WIDTH: f32 = 238.0;
pub(crate) const RAIL_WIDTH: f32 = 44.0;

/// Sessions belonging to no orchestrator and not an orchestrator's own
/// bookkeeping session — the tree's "Standalone" section. Never the
/// prompt-agent singleton either: same exclusion as Fleet's
/// "Unparented sessions" island and the Board's counts
/// (`worker_type::is_prompt_agent_session`), since this is the identical
/// "unparented" predicate applied to a different view of the same data.
pub(crate) fn standalone_sessions(app: &App) -> impl Iterator<Item = &ninox_core::types::Session> {
    app.sessions
        .values()
        .filter(|w| w.orchestrator_id.is_none() && !app.orchestrators.iter().any(|o| o.id == w.id))
        .filter(|w| !ninox_core::worker_type::is_prompt_agent_session(w))
}

/// Clips `s` to at most `max_chars`, whole, with an ellipsis — a tree row
/// pre-truncates its name instead of relying on `Length::Fill` + `clip` +
/// `Wrapping::None` alone to keep it single-line: a long, unbroken
/// orchestrator name (no hyphens to wrap at) still soft-wrapped across
/// several lines in the EXPANDED_WIDTH-wide tree despite `Wrapping::None`
/// (round-1 feedback, item 3), so the row's own natural text width needs to
/// already be small rather than depending on layout alone to clip it.
fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let clipped: String = s.chars().take(max_chars).collect();
        format!("{clipped}…")
    }
}

/// Bounds the row's right-hand meta text (repo name, worker count, …) to a
/// fixed char budget — #254 review carry-over (slice 4 brief item 5c): an
/// unbounded `right` value could grow long enough to squeeze the `Length::
/// Fill` name column below the width its own `truncate_chars(name, 26)` +
/// ellipsis assumed, so the row's `clip(true)` cropped the *already*
/// truncated name and its trailing "…" along with it — reading as a plain,
/// un-ellipsized cut mid-word rather than a clean truncation.
const RIGHT_LABEL_MAX_CHARS: usize = 18;

fn right_label(s: &str) -> String {
    truncate_chars(s, RIGHT_LABEL_MAX_CHARS)
}

/// Approximate advance of one 12px SANS glyph / one 10px MONO glyph, used to
/// budget a row's width without measuring text.
const NAME_CHAR_PX: f32 = 5.8;
const RIGHT_CHAR_PX: f32 = 6.0;
const RETENTION_CHAR_PX: f32 = 5.8;
const SECONDARY_GAP_PX: f32 = 6.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RetentionForm {
    Full,
    Compact,
    Hidden,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LabelPlan {
    show_right: bool,
    retention: RetentionForm,
    name_max_chars: usize,
}

/// "Removing in 4d" -> "4d"; "Removing shortly" -> "<1m".
fn compact_retention(full: &str) -> String {
    full.strip_prefix("Removing in ").map(str::to_string).unwrap_or_else(|| "<1m".to_string())
}

/// Splits a row's `row_px` between the name and its secondary labels. The
/// name has priority: secondaries are dropped in order (full retention,
/// compact retention, right label) until the whole name fits, and the name
/// is only truncated once nothing else is left to drop.
fn row_label_plan(row_px: f32, name: &str, right: Option<&str>, retention: Option<&str>) -> LabelPlan {
    let name_chars = name.chars().count();
    let right_px = right.map_or(0.0, |r| right_label(r).chars().count() as f32 * RIGHT_CHAR_PX + SECONDARY_GAP_PX);
    let candidates: &[(bool, RetentionForm)] = if retention.is_some() {
        &[
            (true, RetentionForm::Full),
            (true, RetentionForm::Compact),
            (true, RetentionForm::Hidden),
            (false, RetentionForm::Hidden),
        ]
    } else {
        &[(true, RetentionForm::Hidden), (false, RetentionForm::Hidden)]
    };
    let mut plan = LabelPlan { show_right: false, retention: RetentionForm::Hidden, name_max_chars: 0 };
    for &(want_right, form) in candidates {
        let show_right = want_right && right.is_some();
        let retention_px = match (form, retention) {
            (RetentionForm::Full, Some(r)) => r.chars().count() as f32 * RETENTION_CHAR_PX + SECONDARY_GAP_PX,
            (RetentionForm::Compact, Some(r)) => {
                compact_retention(r).chars().count() as f32 * RETENTION_CHAR_PX + SECONDARY_GAP_PX
            }
            _ => 0.0,
        };
        let avail = row_px - retention_px - if show_right { right_px } else { 0.0 };
        plan = LabelPlan { show_right, retention: form, name_max_chars: (avail / NAME_CHAR_PX).floor().max(0.0) as usize };
        if name_chars <= plan.name_max_chars {
            break;
        }
    }
    plan
}

const SIDEBAR_LABEL_CHARS: usize = 14;

/// How many PR chips a sidebar row can carry (2, then 1, then 0) without
/// truncating the name. 0 means the row folds to a count chip.
fn pr_chip_budget(row_px: f32, name: &str, prs: &[ninox_core::session_prs::SessionPr]) -> usize {
    if prs.is_empty() {
        return 0;
    }
    let name_px = name.chars().count() as f32 * NAME_CHAR_PX;
    pr_chip::plan(prs, name_px, row_px, 2, SIDEBAR_LABEL_CHARS, None).max_chips()
}

/// Truncates to `max_chars` including the ellipsis, so the result never
/// exceeds the budget.
fn name_for_budget(name: &str, max_chars: usize) -> String {
    pr_chip::ellipsize(name, max_chars)
}

/// Why a session is pinned under "Needs you" — same conditions as the TUI
/// sidebar: a terminal status never needs you.
fn need_reason(s: &Session) -> Option<&'static str> {
    if s.status.is_terminal() {
        return None;
    }
    if s.activity == ActivityState::Blocked {
        return Some("blocked");
    }
    (s.status == SessionStatus::CiFailed).then_some("CI failed")
}

/// "3m", "2h", "1d" since `t_ms`; `None` for a time too early to be real.
fn age_label(now_ms: i64, t_ms: i64) -> Option<String> {
    if t_ms < 1_000_000_000_000 {
        return None;
    }
    let s = ((now_ms - t_ms) / 1000).max(0);
    Some(match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m", s / 60),
        3600..=86_399 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86_400),
    })
}

/// "1 working · 4 idle", falling back to glyphs ("●1 ○4") when the words
/// would not fit the row's right label.
fn group_summary(workers: &[&Session]) -> String {
    let live = |s: &&&Session| !s.status.is_terminal();
    let working = |s: &&&Session| {
        s.activity == ActivityState::Working
            || (s.activity == ActivityState::Unknown && matches!(s.status, SessionStatus::Spawning | SessionStatus::Working))
    };
    let blocked = workers.iter().filter(live).filter(|s| s.activity == ActivityState::Blocked).count();
    let working_n = workers.iter().filter(live).filter(|s| s.activity != ActivityState::Blocked).filter(working).count();
    let ended = workers.iter().filter(|s| s.status.is_terminal()).count();
    let idle = workers.iter().filter(live).count() - blocked - working_n;
    let parts: Vec<(usize, &str, &str)> =
        [(blocked, "blocked", "◉"), (working_n, "working", "●"), (idle, "idle", "○"), (ended, "ended", "⊘")]
            .into_iter()
            .filter(|(n, ..)| *n > 0)
            .collect();
    if parts.is_empty() {
        return "no workers".to_string();
    }
    let long = parts.iter().map(|(n, w, _)| format!("{n} {w}")).collect::<Vec<_>>().join(" · ");
    if long.chars().count() <= RIGHT_LABEL_MAX_CHARS {
        return long;
    }
    parts.iter().map(|(n, _, g)| format!("{g}{n}")).collect::<Vec<_>>().join(" ")
}

/// Most characters of right-hand metadata a session row carries.
const META_MAX_CHARS: usize = 22;

/// Name characters a Needs-you row protects before its reason shortens.
const NEEDS_YOU_NAME_MIN_CHARS: usize = 16;

fn short_reason(reason: &str) -> &str {
    match reason {
        "CI failed" => "CI ✗",
        "blocked" => "!",
        other => other,
    }
}

/// Name characters a row protects from its metadata.
const NAME_MIN_CHARS: usize = 12;

/// A session row's right-hand pieces, most important first, dropped from the
/// back until they fit `META_MAX_CHARS`: why it is pinned (`reason`) or its
/// end state, the PR and CI (`show_pr` — rows with PR chips already carry it),
/// age, cost.
fn row_meta(s: &Session, now_ms: i64, reason: Option<&str>, show_pr: bool) -> Vec<(String, iced::Color)> {
    let mut pieces: Vec<(String, iced::Color)> = Vec::new();
    if let Some(r) = reason {
        pieces.push((r.to_string(), tokens::AMBER));
    } else if s.status.is_terminal() {
        let word = match s.status {
            SessionStatus::Interrupted => "paused",
            SessionStatus::Done => "done",
            _ => "ended",
        };
        pieces.push((word.to_string(), tokens::DIM2));
    }
    if let (true, Some(n)) = (show_pr, s.pr_number) {
        let (glyph, color) = match s.gate_status.as_ref().map(|g| &g.ci) {
            Some(GateCheck::Passing) => (" ✓", tokens::GREEN),
            Some(GateCheck::Failing) => (" ✗", tokens::RED),
            Some(GateCheck::Pending) => (" ◌", tokens::DIM2),
            _ => ("", tokens::DIM),
        };
        pieces.push((format!("#{n}{glyph}"), color));
    }
    let seen = s.activity_since.or((s.started_at > 0).then_some(s.started_at));
    if let Some(age) = seen.and_then(|t| age_label(now_ms, t)) {
        pieces.push((age, tokens::DIM2));
    }
    if s.cost_usd >= 0.005 {
        pieces.push((format!("${:.2}", s.cost_usd), tokens::DIM2));
    }
    let width = |p: &[(String, iced::Color)]| p.iter().map(|(t, _)| t.chars().count()).sum::<usize>() + 2 * p.len().saturating_sub(1);
    while width(&pieces) > META_MAX_CHARS && pieces.len() > 1 {
        pieces.pop();
    }
    pieces
}

/// Sessions pinned under "Needs you": blocked first, then CI failures.
fn needs_you_sessions(app: &App) -> Vec<(&Session, &'static str)> {
    let mut v: Vec<(&Session, &'static str)> = app
        .sessions
        .values()
        .filter(|s| !ninox_core::worker_type::is_prompt_agent_session(s))
        .filter_map(|s| need_reason(s).map(|r| (s, r)))
        .collect();
    v.sort_by(|(a, ra), (b, rb)| (*ra != "blocked").cmp(&(*rb != "blocked")).then_with(|| a.name.cmp(&b.name)));
    v
}

fn unread_badge_text(count: u64) -> String {
    count.min(99).to_string()
}

fn connection_label(health: Option<MachineHealth>) -> &'static str {
    match health {
        Some(MachineHealth::Connected) | None => "connected",
        Some(MachineHealth::Reconnecting) => "reconnecting…",
        Some(MachineHealth::Unreachable) => "unreachable",
        Some(MachineHealth::NeedsRepair) => "needs repair",
    }
}

fn connection_dot_color(health: Option<MachineHealth>) -> iced::Color {
    match health {
        Some(MachineHealth::Connected) | None => tokens::GREEN,
        Some(MachineHealth::Reconnecting) => tokens::AMBER,
        Some(MachineHealth::Unreachable) => tokens::RED,
        Some(MachineHealth::NeedsRepair) => tokens::RED,
    }
}

/// One machine's orchestrators, for grouping — `None` machine id = local.
struct MachineGroup<'a> {
    label: String,
    health: Option<MachineHealth>,
    orchestrators: Vec<&'a ninox_core::types::Orchestrator>,
}

fn group_by_machine(app: &App) -> Vec<MachineGroup<'_>> {
    let health = app.engine.store.machine_health().unwrap_or_default();
    let mut local = MachineGroup { label: "This machine".to_string(), health: None, orchestrators: Vec::new() };
    let mut remote: Vec<MachineGroup> = Vec::new();

    for orch in &app.orchestrators {
        match app.sessions.get(orch.id.as_str()).and_then(|s| s.machine_id.clone()) {
            None => local.orchestrators.push(orch),
            Some(machine_id) => {
                let label = app
                    .config
                    .remote_machines
                    .machines
                    .iter()
                    .find(|m| m.id == machine_id)
                    .map(|m| m.label.clone())
                    .unwrap_or(machine_id.clone());
                let group = match remote.iter_mut().find(|g: &&mut MachineGroup| g.label == label) {
                    Some(g) => g,
                    None => {
                        remote.push(MachineGroup {
                            label,
                            health: health.get(&machine_id).copied(),
                            orchestrators: Vec::new(),
                        });
                        remote.last_mut().expect("just pushed")
                    }
                };
                group.orchestrators.push(orch);
            }
        }
    }

    let mut groups = vec![local];
    groups.extend(remote);
    groups
}

pub fn tree<'a>(app: &'a App, islands: Option<&[ninox_overview::islands::Island]>) -> Element<'a, Message> {
    if app.fleet_nav.tree_collapsed {
        rail(app, islands)
    } else {
        expanded(app, islands)
    }
}

/// The `.rail-btn` icon from `FleetFocused.dc.html`/`FleetAtScale.dc.html`:
/// a panel outline with a divider and a chevron pointing the way the tree
/// will move. Drawn from plain shapes, per `style::GLYPH`'s note on
/// unverified codepoints.
fn panel_icon<'a>(show: bool) -> Element<'a, Message> {
    container(
        row![
            Space::new(4, 0),
            container(Space::new(0, 0)).width(Length::Fixed(1.4)).height(Length::Fill).style(|_| container::Style {
                background: Some(Background::Color(RAIL_BTN_FG)),
                ..Default::default()
            }),
            container(text(if show { "›" } else { "‹" }).size(11).font(crate::style::SANS).color(RAIL_BTN_FG))
                .width(Length::Fill)
                .center_x(Length::Fill)
                .center_y(Length::Fill),
        ]
        .height(Length::Fill),
    )
    .width(Length::Fixed(14.0))
    .height(Length::Fixed(13.0))
    .style(|_| container::Style {
        border: Border { color: RAIL_BTN_FG, width: 1.4, radius: 2.0.into() },
        ..Default::default()
    })
    .into()
}

/// The board's `.rail-btn` icon colour (`#a3aabb`).
const RAIL_BTN_FG: iced::Color = iced::Color { r: 0xa3 as f32 / 255.0, g: 0xaa as f32 / 255.0, b: 0xbb as f32 / 255.0, a: 1.0 };
const RAIL_BTN_SIZE: f32 = 26.0;

/// The `[` shortcut lives only here, never as loose text in the tree.
pub(crate) fn rail_tooltip(collapsed: bool) -> &'static str {
    if collapsed { "Show session tree  [" } else { "Hide session tree  [" }
}

/// The collapsed rail's amber badge: none when nothing needs you, capped at "9+".
pub(crate) fn needs_you_badge(count: usize) -> Option<String> {
    match count {
        0 => None,
        1..=9 => Some(count.to_string()),
        _ => Some("9+".to_string()),
    }
}

/// "N trees · M workers" for the expanded header.
pub(crate) fn header_counts(trees: usize, workers: usize) -> String {
    let plural = |n: usize, one: &str, many: &str| if n == 1 { format!("{n} {one}") } else { format!("{n} {many}") };
    format!("{} · {}", plural(trees, "tree", "trees"), plural(workers, "worker", "workers"))
}

/// The 26px bordered `.rail-btn` that hides or shows the tree, with its
/// shortcut in the tooltip and, collapsed, an amber needs-you badge.
fn rail_button<'a>(collapsed: bool, needs_you: usize) -> Element<'a, Message> {
    let btn = button(container(panel_icon(collapsed)).center_x(Length::Fill).center_y(Length::Fill))
        .on_press(Message::ToggleTreeCollapsed)
        .padding(0)
        .width(Length::Fixed(RAIL_BTN_SIZE))
        .height(Length::Fixed(RAIL_BTN_SIZE))
        .style(|_t, status| button::Style {
            background: matches!(status, button::Status::Hovered).then_some(Background::Color(tokens::PANEL2)),
            border: Border { color: tokens::BORDER, width: 1.0, radius: 6.0.into() },
            ..Default::default()
        });
    let tip = container(text(rail_tooltip(collapsed)).size(11).font(crate::style::SANS).color(tokens::TEXT))
        .padding([5, 8])
        .style(|_| container::Style {
            background: Some(Background::Color(tokens::PANEL2)),
            border: Border { color: tokens::BORDER, width: 1.0, radius: 6.0.into() },
            ..Default::default()
        });
    let position = if collapsed { tooltip::Position::Right } else { tooltip::Position::Bottom };
    let with_tip: Element<Message> = tooltip(btn, tip, position).gap(6).into();
    let Some(badge) = needs_you_badge(needs_you).filter(|_| collapsed) else { return with_tip };
    let badge = container(text(badge).size(9).font(crate::style::SANS_BOLD).color(tokens::BG))
        .padding([0, 4])
        .style(|_| container::Style {
            background: Some(Background::Color(tokens::AMBER)),
            border: Border { radius: 7.0.into(), ..Default::default() },
            ..Default::default()
        });
    iced::widget::stack![
        container(with_tip).padding(Padding { top: 5.0, right: 6.0, bottom: 0.0, left: 0.0 }),
        container(badge).width(Length::Fill).align_x(Alignment::End),
    ]
    .into()
}

fn rail<'a>(app: &'a App, islands: Option<&[ninox_overview::islands::Island]>) -> Element<'a, Message> {
    let needs_you: usize = match islands {
        Some(islands) => islands.iter().map(|i| i.summary.needs_you).sum(),
        None => crate::components::fleet_islands::build_fleet_islands(app).iter().map(|i| i.summary.needs_you).sum(),
    };
    container(column![rail_button(true, needs_you)].align_x(Alignment::Center).padding(Padding { top: 10.0, right: 0.0, bottom: 0.0, left: 0.0 }))
        .width(Length::Fixed(RAIL_WIDTH))
        .height(Length::Fill)
        .style(|_| container::Style {
            background: Some(Background::Color(tokens::PANEL)),
            border: Border { color: tokens::BORDER, width: 0.0, radius: 0.0.into() },
            ..Default::default()
        })
        .into()
}

/// A session row's click target: its session page, with the terminal
/// focused (`Message::NavigateSession`). The Fleet view stays reachable from
/// its own tab, island headers and cards.
/// Where a worker row's name starts, so its status line sits under it.
const STATUS_NAME_INDENT_PX: f32 = 16.0;
/// Sans 10px, on average; rows are cut by characters like the name is.
const STATUS_CHAR_PX: f32 = 5.4;

/// The dimmed one-line status under a live worker's row; clicking it opens
/// the session like its row does. `None` for finished sessions.
pub(crate) fn status_line_row<'a>(app: &'a App, s: &Session, indented: bool, now_ms: i64) -> Option<Element<'a, Message>> {
    if s.status.is_terminal() {
        return None;
    }
    let line = ninox_core::status_line::session_status_line(s, app.session_tasks.get(&s.id), now_ms);
    let left = if indented { 34.0 } else { 14.0 } + STATUS_NAME_INDENT_PX;
    let max = ((EXPANDED_WIDTH - left - 16.0) / STATUS_CHAR_PX).max(8.0) as usize;
    let shown = truncate_chars(&line.text, max);
    let truncated = shown != line.text;
    let label: Element<Message> = text(shown)
        .size(10)
        .font(crate::style::SANS)
        .color(tokens::DIM2)
        .wrapping(iced::widget::text::Wrapping::None)
        .into();
    let button = button(label)
        .on_press(session_select_message(&s.id))
        .style(|_t, _status| button::Style { background: None, text_color: tokens::DIM2, ..Default::default() })
        .padding(Padding { top: 0.0, right: 0.0, bottom: 3.0, left })
        .width(Length::Fill);
    Some(if truncated { hover_tip(button.into(), line.text) } else { button.into() })
}

fn session_select_message(id: &str) -> Message {
    Message::NavigateSession(id.to_string())
}

fn expanded<'a>(app: &'a App, fleet_islands: Option<&[ninox_overview::islands::Island]>) -> Element<'a, Message> {
    let trees = app.orchestrators.len();
    let workers = app
        .sessions
        .values()
        .filter(|s| s.orchestrator_id.is_some() && !app.orchestrators.iter().any(|o| o.id == s.id))
        .count();
    let mut items: Vec<Element<Message>> = vec![
        row![
            text("SESSIONS").size(10.5).font(crate::style::SANS_BOLD).color(tokens::DIM2),
            Space::new(Length::Fill, 0),
            text(header_counts(trees, workers)).size(10).font(crate::style::SANS).color(tokens::DIM2),
            rail_button(false, 0),
        ]
        .spacing(6)
        .align_y(Alignment::Center)
        // Lines up with the tree rows' own left inset ("This machine").
        .padding(Padding { top: 0.0, right: 0.0, bottom: 0.0, left: 10.0 })
        .into(),
        Space::new(0, 10).into(),
    ];

    let now_ms = lifecycle_status::now_millis();
    let needs = needs_you_sessions(app);
    if !needs.is_empty() {
        items.push(
            row![
                container(Space::new(0, 0)).width(6).height(6).style(|_| container::Style {
                    background: Some(Background::Color(tokens::AMBER)),
                    border: Border { radius: 3.0.into(), ..Default::default() },
                    ..Default::default()
                }),
                text("NEEDS YOU").size(10.5).font(crate::style::SANS_BOLD).color(tokens::AMBER),
                Space::new(Length::Fill, 0),
                text(needs.len().to_string()).size(10).font(crate::style::SANS).color(tokens::DIM2),
            ]
            .spacing(6)
            .align_y(Alignment::Center)
            .padding(Padding { top: 0.0, right: 10.0, bottom: 2.0, left: 10.0 })
            .into(),
        );
        for (w, reason) in needs {
            items.push(tree_row(
                app, &w.id, &w.name, "",
                Some(&w.status), app.unread_messages.get(w.id.as_str()).copied().unwrap_or(0), false, false, None, None,
                session_select_message(&w.id),
                false,
                row_meta(w, now_ms, Some(reason), !app.session_prs.contains_key(&w.id)),
            ));
        }
        items.push(Space::new(0, 8).into());
    }

    let mut first_orchestrator = true;
    for group in group_by_machine(app) {
        let is_remote = group.health.is_some() || !matches!(group.label.as_str(), "This machine");
        if is_remote {
            items.push(
                row![
                    container(Space::new(0, 0))
                        .width(Length::Fixed(6.0))
                        .height(Length::Fixed(6.0))
                        .style(move |_| container::Style {
                            background: Some(Background::Color(connection_dot_color(group.health))),
                            border: Border { radius: 3.0.into(), ..Default::default() },
                            ..Default::default()
                        }),
                    Space::new(6, 0),
                    text(format!("REMOTE · {}", group.label)).size(9.5).font(crate::style::SANS).color(tokens::VIOLET_BADGE_FG),
                    Space::new(6, 0),
                    text(connection_label(group.health)).size(9).color(tokens::DIM2),
                ]
                .align_y(Alignment::Center)
                .padding(Padding { top: 10.0, right: 10.0, bottom: 4.0, left: 10.0 })
                .into(),
            );
        } else if group.orchestrators.is_empty() {
            continue;
        } else {
            items.push(
                container(text(group.label.clone()).size(10).color(tokens::DIM2))
                    .padding(Padding { top: 10.0, right: 10.0, bottom: 4.0, left: 10.0 })
                    .into(),
            );
        }

        for orch in &group.orchestrators {
            if !std::mem::take(&mut first_orchestrator) {
                items.push(Space::new(0, 10).into());
            }
            let is_expanded = !app.sidebar.collapsed_orchestrators.contains(orch.id.as_str());
            let mut workers: Vec<_> = app
                .sessions
                .values()
                .filter(|w| w.orchestrator_id.as_deref() == Some(orch.id.as_str()))
                .collect();
            workers.sort_by(|a, b| a.name.cmp(&b.name));
            // "Selecting an orchestrator row highlights it" (round-1
            // feedback, item 3) — true once its island is the selected one,
            // which also covers Esc-return-to-Fleet preserving the
            // selection (`FleetNav`'s own doc comment).
            let fleet_selected = fleet_islands
                .and_then(|islands| ninox_overview::nav::owning_island(islands, &orch.id))
                .is_some_and(|key| app.fleet_nav.selected_island.as_ref() == Some(&key));
            items.push(tree_row(
                app,
                &orch.id,
                &orch.name,
                &group_summary(&workers),
                app.sessions.get(orch.id.as_str()).map(|se| &se.status),
                app.unread_messages.get(orch.id.as_str()).copied().unwrap_or(0),
                true,
                false,
                Some((orch.id.clone(), is_expanded)),
                Some(Message::DeleteAsk(orch.id.clone())),
                session_select_message(&orch.id),
                fleet_selected,
                Vec::new(),
            ));
            if is_expanded {
                for w in workers {
                    items.push(tree_row(
                        app, &w.id, &w.name, "",
                        Some(&w.status), app.unread_messages.get(w.id.as_str()).copied().unwrap_or(0), false, true, None,
                        Some(Message::DeleteAsk(w.id.clone())),
                        session_select_message(&w.id),
                        false,
                        row_meta(w, now_ms, None, !app.session_prs.contains_key(&w.id)),
                    ));
                    items.extend(status_line_row(app, w, true, now_ms));
                }
            }
        }
    }

    let mut standalone: Vec<_> = standalone_sessions(app).collect();
    standalone.sort_by(|a, b| a.name.cmp(&b.name));
    if !standalone.is_empty() {
        items.push(
            container(text("Standalone").size(10).color(tokens::DIM2))
                .padding(Padding { top: 10.0, right: 10.0, bottom: 4.0, left: 10.0 })
                .into(),
        );
    }
    for w in standalone {
        items.push(tree_row(
            app, &w.id, &w.name, "",
            Some(&w.status), app.unread_messages.get(w.id.as_str()).copied().unwrap_or(0), false, false, None,
            Some(Message::DeleteAsk(w.id.clone())),
            session_select_message(&w.id),
            false,
            row_meta(w, now_ms, None, !app.session_prs.contains_key(&w.id)),
        ));
        items.extend(status_line_row(app, w, false, now_ms));
    }

    container(scrollable(column(items).width(Length::Fill)).height(Length::Fill))
        .width(Length::Fixed(EXPANDED_WIDTH))
        .height(Length::Fill)
        .padding(Padding { top: 6.0, right: 0.0, bottom: 0.0, left: 6.0 })
        .style(|_| container::Style {
            background: Some(Background::Color(tokens::PANEL)),
            border: Border { color: tokens::BORDER, width: 0.0, radius: 0.0.into() },
            ..Default::default()
        })
        .into()
}

pub(crate) fn hover_tip<'a>(content: Element<'a, Message>, label: String) -> Element<'a, Message> {
    let tip = container(text(label).size(11).font(crate::style::SANS).color(tokens::TEXT))
        .padding([5, 8])
        .style(|_| container::Style {
            background: Some(Background::Color(tokens::PANEL2)),
            border: Border { color: tokens::BORDER, width: 1.0, radius: 6.0.into() },
            ..Default::default()
        });
    tooltip(content, tip, tooltip::Position::Bottom).gap(6).into()
}

fn name_tooltip<'a>(
    name_cell: container::Container<'a, Message>,
    full_name: String,
    truncated: bool,
) -> Element<'a, Message> {
    if truncated {
        hover_tip(name_cell.into(), full_name)
    } else {
        name_cell.into()
    }
}

#[allow(clippy::too_many_arguments)]
fn tree_row<'a>(
    app: &'a App,
    id: &str,
    name: &'a str,
    right: &str,
    status: Option<&'a SessionStatus>,
    unread: u64,
    bold: bool,
    indented: bool,
    chevron_toggle: Option<(OrchestratorId, bool)>,
    remove: Option<Message>,
    on_select: Message,
    fleet_selected: bool,
    meta: Vec<(String, iced::Color)>,
) -> Element<'a, Message> {
    let is_active = fleet_selected
        || matches!(&app.view, View::SessionDetail { session_id, .. } if session_id == id);
    let dot: Element<Message> = match status {
        Some(st) => {
            let hollow = matches!(st, SessionStatus::Done | SessionStatus::Terminated);
            let base = container(Space::new(0, 0))
                .width(Length::Fixed(8.0))
                .height(Length::Fixed(8.0))
                .style(move |_| container::Style {
                    background: (!hollow).then_some(Background::Color(tokens::status_color(st))),
                    border: Border { color: tokens::status_color(st), width: 1.5, radius: 4.0.into() },
                    ..Default::default()
                })
                .into();
            match app.sessions.get(id) {
                Some(session) => lifecycle_status::with_gate_tooltip(session, base),
                None => base,
            }
        }
        None => Space::new(8, 0).into(),
    };

    let retention_full: Option<String> = status
        .filter(|st| matches!(st, SessionStatus::Done | SessionStatus::Terminated))
        .and_then(|_| app.sessions.get(id))
        .and_then(|session| session.terminal_at)
        .and_then(|terminal_at| {
            lifecycle_status::retention_label(
                terminal_at,
                app.config.session_retention.retention_millis(),
                lifecycle_status::now_millis(),
            )
        });

    // `bold` drives the active/orchestrator-row colour below; the name
    // itself stays regular weight.
    let name_font = crate::style::SANS;
    let left_pad = if indented { 34.0 } else { 14.0 };

    let ended = status.is_some_and(|st| matches!(st, SessionStatus::Done | SessionStatus::Terminated));
    // Everything in the row that isn't the name or its secondary labels:
    // container insets, dot, remove ×, chevron, unread badge, scrollbar.
    let fixed_px = 6.0 + 8.0 + left_pad + 16.0 + 10.0
        + if remove.is_some() { 24.0 } else { 0.0 }
        + if chevron_toggle.is_some() { 26.0 } else { 0.0 }
        + if unread > 0 { 24.0 } else { 0.0 };
    // The name keeps at least `NAME_MIN_CHARS` before metadata, dropped from
    // the back (the first piece, the row's reason or end state, goes last).
    let mut meta = meta;
    let meta_px = |m: &[(String, iced::Color)]| -> f32 {
        m.iter().map(|(t, _)| t.chars().count() as f32 * RIGHT_CHAR_PX + SECONDARY_GAP_PX).sum()
    };
    let needs_you_row = meta.first().is_some_and(|(_, c)| *c == tokens::AMBER);
    let floor_chars = if needs_you_row { NEEDS_YOU_NAME_MIN_CHARS } else { NAME_MIN_CHARS };
    let name_floor_px = name.chars().count().min(floor_chars) as f32 * NAME_CHAR_PX;
    while meta.len() > 1 && EXPANDED_WIDTH - fixed_px - meta_px(&meta) < name_floor_px {
        meta.pop();
    }
    if EXPANDED_WIDTH - fixed_px - meta_px(&meta) < name_floor_px {
        if let Some(first) = meta.first_mut() {
            first.0 = short_reason(&first.0).to_string();
        }
    }
    let fixed_px = fixed_px + meta_px(&meta);
    let right_opt = Some(right).filter(|r| !r.is_empty());
    let session_prs = app.session_prs.get(id).map(Vec::as_slice).unwrap_or_default();
    let chip_max = pr_chip_budget(EXPANDED_WIDTH - fixed_px, name, session_prs);
    // A session with PRs always shows a chip: when two or one don't fit beside
    // the name, it folds to a count chip and the name truncates instead.
    let chips_px = match (session_prs.is_empty(), chip_max) {
        (true, _) => 0.0,
        (false, 0) => pr_chip::count_width_estimate(session_prs) + 6.0,
        (false, max) => pr_chip::width_estimate(session_prs, max, SIDEBAR_LABEL_CHARS) + 6.0,
    };
    let plan = row_label_plan(EXPANDED_WIDTH - fixed_px - chips_px, name, right_opt, retention_full.as_deref());
    let shown_name = name_for_budget(name, plan.name_max_chars);
    let name_truncated = shown_name != name;

    let row_bg = move |hovered: bool| (is_active || hovered).then_some(Background::Color(tokens::PANEL2));

    let mut nav_row_items: Vec<Element<Message>> = vec![
        container(Space::new(0, 0)).width(3).height(Length::Fixed(18.0)).style(move |_| {
            container::Style {
                background: Some(Background::Color(if is_active { tokens::TEAL } else { iced::Color::TRANSPARENT })),
                ..Default::default()
            }
        }).into(),
        Space::new(left_pad - 3.0, 0).into(),
        dot,
        Space::new(8, 0).into(),
        name_tooltip(
            container(
                text(shown_name)
                    .size(12)
                    .font(name_font)
                    .color(if is_active || bold { tokens::TEXT } else if ended { tokens::DIM2 } else { tokens::DIM })
                    .wrapping(iced::widget::text::Wrapping::None),
            )
        .width(Length::Fill)
        // Fixed height, not just `clip(true)` — a Shrink-height container
        // grows to fit a wrapped second line instead of cropping it, so
        // `clip` alone never engages (carry-over from slice 2 round-1
        // feedback item 3: rows still wrapped onto two lines despite
        // `Wrapping::None` + `clip(true)`). Pinning the height is what
        // actually forces a single line.
        .height(Length::Fixed(16.0))
        .align_y(iced::alignment::Vertical::Center)
        .clip(true),
            name.to_string(),
            name_truncated,
        ),
    ];
    if unread > 0 {
        nav_row_items.push(Space::new(6, 0).into());
        nav_row_items.push(
            container(text(unread_badge_text(unread)).size(8).font(crate::style::SANS).color(tokens::BG))
                .padding([1, 4])
                .style(|_| container::Style {
                    background: Some(Background::Color(tokens::TEAL)),
                    border: Border { radius: 7.0.into(), ..Default::default() },
                    ..Default::default()
                })
                .into(),
        );
    }
    let chip = if chip_max > 0 {
        pr_chip::chips(id, session_prs, chip_max, SIDEBAR_LABEL_CHARS, false)
    } else {
        pr_chip::count_chip(id, session_prs)
    };
    if let Some(chip) = chip {
        nav_row_items.push(Space::new(6, 0).into());
        nav_row_items.push(chip);
    }
    if plan.show_right {
        nav_row_items.push(Space::new(6, 0).into());
        nav_row_items.push(
            text(right_label(right))
                .size(10)
                .font(MONO)
                .color(tokens::DIM2)
                .wrapping(iced::widget::text::Wrapping::None)
                .into(),
        );
    }
    for (piece, color) in meta {
        nav_row_items.push(Space::new(SECONDARY_GAP_PX, 0).into());
        nav_row_items.push(
            text(piece).size(10).font(MONO).color(color).wrapping(iced::widget::text::Wrapping::None).into(),
        );
    }
    if let Some(full) = retention_full.as_deref() {
        let badge: Option<Element<Message>> = match plan.retention {
            RetentionForm::Full => {
                Some(text(full.to_string()).size(9.5).font(MONO).color(tokens::DIM2).into())
            }
            RetentionForm::Compact => Some(hover_tip(
                text(compact_retention(full)).size(9.5).font(MONO).color(tokens::DIM2).into(),
                full.to_string(),
            )),
            RetentionForm::Hidden => None,
        };
        if let Some(badge) = badge {
            nav_row_items.push(Space::new(6, 0).into());
            nav_row_items.push(badge);
        }
    }

    let navigate = button(row(nav_row_items).align_y(Alignment::Center))
        .on_press(on_select)
        .style(move |_t, status| button::Style {
            background: row_bg(matches!(status, button::Status::Hovered)),
            text_color: tokens::DIM,
            border: Border::default(),
            ..Default::default()
        })
        .padding(Padding { top: 3.0, right: 0.0, bottom: 3.0, left: 0.0 })
        .width(Length::Fill);

    let mut row_items: Vec<Element<Message>> = vec![navigate.into()];

    if let Some((toggle_id, is_open)) = chevron_toggle {
        row_items.push(Space::new(4, 0).into());
        row_items.push(
            button(text(if is_open { "▼" } else { "▶" }).size(13))
                .on_press(Message::SelectOrchestrator(toggle_id))
                .style(move |_t, status| {
                    let hovered = matches!(status, button::Status::Hovered);
                    button::Style {
                        background: row_bg(hovered),
                        text_color: if hovered { tokens::TEAL } else { tokens::DIM },
                        border: Border::default(),
                        ..Default::default()
                    }
                })
                .padding([2, 4])
                .into(),
        );
    }
    if let Some(remove_msg) = remove {
        row_items.push(
            button(text("×").size(13).color(tokens::DIM2))
                .on_press(remove_msg)
                .style(move |_t, status| button::Style {
                    background: row_bg(matches!(status, button::Status::Hovered)),
                    border: Border::default(),
                    ..Default::default()
                })
                .padding([2, 4])
                .into(),
        );
    }

    container(row(row_items).align_y(Alignment::Center))
        .padding(Padding { top: 0.0, right: 8.0, bottom: 0.0, left: 0.0 })
        .width(Length::Fill)
        .into()
}

#[cfg(test)]
mod tests {
    #[test]
    fn pr_chips_yield_to_the_name_in_a_narrow_row() {
        use ninox_core::{pr_events::CiVerdict, session_prs::{PrState, SessionPr}};
        let pr = |n| SessionPr {
            repo: "o/widgets".into(), number: n, url: String::new(), title: String::new(), state: PrState::Open,
            draft: false, ci: CiVerdict::None, passing: 0, failing: 0, pending: 0,
            changes_requested: false, approved: false, tracked: false,
        };
        let prs = [pr(1), pr(2), pr(3)];
        assert_eq!(super::pr_chip_budget(1000.0, "worker", &prs), 2);
        assert_eq!(super::pr_chip_budget(1000.0, "worker", &[]), 0);
        assert_eq!(super::pr_chip_budget(90.0, "a-name-that-fills-the-row", &prs), 0);
        let one_fits = 6.0 * 5.8 + super::pr_chip::width_estimate(&prs, 1, super::SIDEBAR_LABEL_CHARS) + 6.0;
        assert_eq!(super::pr_chip_budget(one_fits, "worker", &prs), 1);
    }

    use super::*;

    #[test]
    fn the_shortcut_lives_only_in_the_rail_buttons_tooltip() {
        assert_eq!(rail_tooltip(true), "Show session tree  [");
        assert_eq!(rail_tooltip(false), "Hide session tree  [");
    }

    #[test]
    fn the_needs_you_badge_is_absent_at_zero_and_capped() {
        assert_eq!(needs_you_badge(0), None);
        assert_eq!(needs_you_badge(3).as_deref(), Some("3"));
        assert_eq!(needs_you_badge(42).as_deref(), Some("9+"));
    }

    #[test]
    fn the_header_counts_trees_and_workers() {
        assert_eq!(header_counts(19, 69), "19 trees · 69 workers");
        assert_eq!(header_counts(1, 1), "1 tree · 1 worker");
    }

    #[test]
    fn right_label_ellipsizes_a_long_value_instead_of_letting_it_grow_unbounded() {
        let long = "a-very-long-repository-path-that-would-otherwise-squeeze-the-name-column";
        let label = right_label(long);
        assert!(label.chars().count() <= RIGHT_LABEL_MAX_CHARS + 1, "got: {label}");
        assert!(label.ends_with('…'), "got: {label}");
    }

    #[test]
    fn right_label_leaves_a_short_value_alone() {
        assert_eq!(right_label("ninox"), "ninox");
    }

    #[test]
    fn unread_badge_text_caps_at_two_digits() {
        assert_eq!(unread_badge_text(1), "1");
        assert_eq!(unread_badge_text(150), "99");
    }

    #[test]
    fn connection_dot_colors_match_legend() {
        assert_eq!(connection_dot_color(Some(MachineHealth::Connected)), tokens::GREEN);
        assert_eq!(connection_dot_color(Some(MachineHealth::Reconnecting)), tokens::AMBER);
        assert_eq!(connection_dot_color(Some(MachineHealth::Unreachable)), tokens::RED);
        assert_eq!(connection_dot_color(None), tokens::GREEN);
    }

    #[test]
    fn connection_label_text() {
        assert_eq!(connection_label(Some(MachineHealth::Reconnecting)), "reconnecting…");
        assert_eq!(connection_label(Some(MachineHealth::Unreachable)), "unreachable");
        assert_eq!(connection_label(Some(MachineHealth::Connected)), "connected");
    }

    #[test]
    fn orchestrator_and_worker_rows_open_the_session_page() {
        for id in ["o", "w", "solo"] {
            assert!(matches!(session_select_message(id), Message::NavigateSession(got) if got == id));
        }
    }

    const DEFAULT_ROW_PX: f32 = EXPANDED_WIDTH - 90.0;
    const MIN_ROW_PX: f32 = 150.0 - 90.0;
    const LONG_NAMES: [&str; 3] = [
        "v1-orchestrator-pid-identity",
        "v1-proj-5339-gui-parity-b",
        "2026-q4-lo5-r-d-multi-node-workloads-can-be-distributed-across-regions",
    ];

    #[test]
    fn a_short_name_is_never_truncated_and_keeps_the_repo_label() {
        let plan = row_label_plan(DEFAULT_ROW_PX, "v1-ci", Some("ninox"), Some("Removing in 4d"));
        assert!(plan.show_right);
        assert!("v1-ci".len() <= plan.name_max_chars);
    }

    #[test]
    fn with_no_secondaries_the_full_label_shows_when_it_fits() {
        let plan = row_label_plan(400.0, "v1-ci", Some("ninox"), Some("Removing in 4d"));
        assert_eq!((plan.show_right, plan.retention), (true, RetentionForm::Full));
    }

    #[test]
    fn secondaries_drop_before_the_name_is_truncated() {
        for name in LONG_NAMES {
            let plan = row_label_plan(DEFAULT_ROW_PX, name, Some("ninox"), Some("Removing in 4d"));
            let all_dropped = row_label_plan(DEFAULT_ROW_PX, name, None, None);
            if name.chars().count() <= all_dropped.name_max_chars {
                assert!(name.chars().count() <= plan.name_max_chars, "{name} truncated while labels remained");
            } else {
                assert!(!plan.show_right && plan.retention == RetentionForm::Hidden, "{name}");
                assert_eq!(plan.name_max_chars, all_dropped.name_max_chars);
            }
        }
    }

    #[test]
    fn retention_goes_compact_before_it_goes_away() {
        let name = "v1-proj-5339-gui";
        let plan = row_label_plan(DEFAULT_ROW_PX, name, None, Some("Removing in 4d"));
        assert_ne!(plan.retention, RetentionForm::Full);
        assert!(name.chars().count() <= plan.name_max_chars);
    }

    #[test]
    fn a_name_that_fits_exactly_at_minimum_width_gets_no_ellipsis() {
        let budget = row_label_plan(MIN_ROW_PX, "x", None, None).name_max_chars;
        let name: String = "a".repeat(budget);
        let plan = row_label_plan(MIN_ROW_PX, &name, None, None);
        assert_eq!(name_for_budget(&name, plan.name_max_chars), name);
        let one_more = format!("{name}a");
        let plan = row_label_plan(MIN_ROW_PX, &one_more, None, None);
        let shown = name_for_budget(&one_more, plan.name_max_chars);
        assert!(shown.ends_with('…'));
        assert!(shown.chars().count() <= plan.name_max_chars);
    }

    #[test]
    fn the_longest_name_ends_in_an_ellipsis_at_minimum_width() {
        let name = LONG_NAMES[2];
        let plan = row_label_plan(MIN_ROW_PX, name, Some("ninox"), Some("Removing in 4d"));
        assert!(!plan.show_right && plan.retention == RetentionForm::Hidden);
        assert!(name_for_budget(name, plan.name_max_chars).ends_with('…'));
    }

    #[test]
    fn the_repo_label_outlasts_the_retention_label() {
        let (name, right, retention) = ("v1-proj-5339-gui", Some("ninox"), Some("Removing in 4d"));
        let plan = row_label_plan(DEFAULT_ROW_PX, name, right, retention);
        assert!(plan.show_right || plan.retention == RetentionForm::Hidden, "repo dropped while retention remained: {plan:?}");
    }

    #[test]
    fn compact_retention_strips_the_prefix() {
        assert_eq!(compact_retention("Removing in 4d"), "4d");
        assert_eq!(compact_retention("Removing shortly"), "<1m");
    }


    fn sess(id: &str, status: SessionStatus, activity: ActivityState) -> Session {
        Session { id: id.into(), name: id.into(), status, activity, ..crate::app::tests::pr_session(None, None, "o/r") }
    }

    #[test]
    fn a_long_reason_shortens_only_after_the_other_pieces_are_shed() {
        assert_eq!(short_reason("CI failed"), "CI ✗");
        assert_eq!(short_reason("ended"), "ended");
    }

    #[test]
    fn needs_you_is_blocked_activity_or_a_ci_failure_never_an_ended_session() {
        assert_eq!(need_reason(&sess("a", SessionStatus::Working, ActivityState::Blocked)), Some("blocked"));
        assert_eq!(need_reason(&sess("a", SessionStatus::CiFailed, ActivityState::Idle)), Some("CI failed"));
        assert_eq!(need_reason(&sess("a", SessionStatus::Terminated, ActivityState::Blocked)), None);
        assert_eq!(need_reason(&sess("a", SessionStatus::Working, ActivityState::Working)), None);
    }

    #[test]
    fn group_summary_counts_working_idle_blocked_and_ended() {
        let w = sess("w", SessionStatus::Working, ActivityState::Working);
        let i = sess("i", SessionStatus::Working, ActivityState::Idle);
        let e = sess("e", SessionStatus::Terminated, ActivityState::Idle);
        assert_eq!(group_summary(&[&w, &i, &i, &i, &i]), "1 working · 4 idle");
        assert_eq!(group_summary(&[]), "no workers");
        assert_eq!(group_summary(&[&i, &e]), "1 idle · 1 ended");
        let b = sess("b", SessionStatus::Working, ActivityState::Blocked);
        assert_eq!(group_summary(&[&b, &w, &i, &e]), "◉1 ●1 ○1 ⊘1", "glyphs when the words would not fit");
    }

    #[test]
    fn age_label_picks_the_largest_unit_and_rejects_implausible_times() {
        let now = 1_793_302_252_000;
        assert_eq!(age_label(now, now - 61_000).as_deref(), Some("1m"));
        assert_eq!(age_label(now, now - 3 * 3_600_000).as_deref(), Some("3h"));
        assert_eq!(age_label(now, now - 2 * 86_400_000).as_deref(), Some("2d"));
        assert_eq!(age_label(now, 0), None);
    }

    #[test]
    fn row_meta_leads_with_the_reason_then_pr_age_and_cost_and_sheds_from_the_back() {
        let now = 1_793_302_252_000;
        let mut s = sess("w", SessionStatus::CiFailed, ActivityState::Idle);
        s.pr_number = Some(400);
        s.started_at = now - 120_000;
        s.cost_usd = 8.87;
        let text = |m: Vec<(String, iced::Color)>| m.into_iter().map(|(t, _)| t).collect::<Vec<_>>();
        assert_eq!(text(row_meta(&s, now, Some("CI failed"), true)), ["CI failed", "#400", "2m"], "cost is shed first");
        assert_eq!(text(row_meta(&s, now, None, false)), ["2m", "$8.87"], "chips carry the PR");
        s.status = SessionStatus::Terminated;
        assert_eq!(text(row_meta(&s, now, None, false))[0], "ended");
    }
}
