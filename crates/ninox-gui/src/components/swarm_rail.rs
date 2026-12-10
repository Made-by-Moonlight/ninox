//! The Swarm view's right rail (what needs a decision, issues, completed work,
//! decisions made), the pinned-entry bar over an opened terminal, and the
//! thread drawer. Entries come from `ninox_core::swarm::Rail`.

use iced::widget::scrollable::{Direction, Scrollbar};
use iced::widget::{button, column, container, row, scrollable, text, text_input, tooltip, Space};
use iced::{Alignment, Background, Border, Color, Element, Length};

use ninox_core::store::ThreadMessage;
use ninox_core::swarm::{RailEntry, RailKind, Snapshot};

use super::shell::tokens;
use crate::app::{App, Message};
use crate::style::{MONO, SANS, SANS_BOLD, SANS_SEMIBOLD};

pub const RAIL_W: f32 = 380.0;

/// Pinned bar's height plus the 8px column spacing below it (button row
/// 3+3 padding, 11.5px text and borders, inside the bar's 6+6 padding).
pub const PINNED_BAR_H: f32 = 44.0;

/// An open thread: the two orchestrators, what was said, what the user sent.
#[derive(Debug, Clone, PartialEq)]
pub struct Drawer {
    pub a_id:     String,
    pub b_id:     String,
    pub messages: Vec<ThreadMessage>,
    pub draft:    String,
    pub sent:     Vec<String>,
}

/// No visible bar and no gutter: wheel and trackpad scroll as usual.
fn hidden_bar() -> Scrollbar {
    Scrollbar::new().width(0).scroller_width(0).margin(0)
}

fn kind_tag(kind: RailKind) -> (&'static str, Color) {
    match kind {
        RailKind::UserRequest => ("user request", tokens::AMBER),
        RailKind::Blocked => ("blocked", tokens::AMBER),
        RailKind::CiFailed => ("CI red", tokens::RED),
        RailKind::Conflict => ("conflict", tokens::RED),
        RailKind::Interrupted => ("interrupted", tokens::RED),
        RailKind::Stale => ("stale", tokens::RED),
        RailKind::Completed => ("done", tokens::GREEN),
        RailKind::Answer => ("answered", tokens::TEAL),
    }
}

fn short_age(ms: i64) -> String {
    let s = (ms / 1000).max(0);
    match s {
        0..=59 => format!("{s} s"),
        60..=3599 => format!("{} min", s / 60),
        3600..=86_399 => format!("{} h", s / 3600),
        _ => format!("{} d", s / 86_400),
    }
}

fn zone_name<'a>(snap: &'a Snapshot, id: &str) -> &'a str {
    snap.band
        .iter()
        .chain(&snap.zones)
        .find(|z| z.id == id)
        .map_or("unknown", |z| z.display_name.as_str())
}

fn entry_row<'a>(snap: &'a Snapshot, e: &'a RailEntry) -> Element<'a, Message> {
    let (label, color) = kind_tag(e.kind);
    let place = e.zone_id.as_deref().map(|z| zone_name(snap, z)).unwrap_or("");
    let body = column![
        row![
            text(label).size(10.5).font(SANS_BOLD).color(color),
            Space::with_width(Length::Fill),
            text(short_age((snap.generated_at - e.at).max(0))).size(11).font(SANS).color(tokens::DIM2),
        ]
        .align_y(Alignment::Center),
        text(e.title.clone()).size(12.5).font(SANS).color(tokens::TEXT),
        text(match &e.detail {
            Some(d) if !place.is_empty() => format!("{place} · {d}"),
            Some(d) => d.clone(),
            None => place.to_string(),
        })
        .size(10.5)
        .font(MONO)
        .color(tokens::DIM),
    ]
    .spacing(2);
    let row_button = button(body)
        .padding([7, 8])
        .width(Length::Fill)
        .on_press(Message::SwarmOpenEntry(e.id.clone()))
        .style(|_t, status| button::Style {
            background: matches!(status, button::Status::Hovered).then(|| Background::Color(tokens::PANEL2)),
            text_color: tokens::TEXT,
            border: Border { radius: 6.0.into(), ..Default::default() },
            ..Default::default()
        });
    if e.kind == RailKind::Blocked {
        return tooltip(row_button, container(text("Answer in the terminal").size(11.5)).padding([3, 8]).style(container::rounded_box), tooltip::Position::Left).into();
    }
    row_button.into()
}

fn section<'a>(snap: &'a Snapshot, title: &'a str, color: Color, entries: &'a [RailEntry], empty: &'a str) -> Element<'a, Message> {
    let mut col = column![row![
        text(title).size(15).font(SANS_SEMIBOLD).color(tokens::TEXT),
        Space::with_width(Length::Fill),
        container(text(entries.len().to_string()).size(11).font(SANS_BOLD).color(color))
            .padding([1, 7])
            .style(move |_| container::Style {
                border: Border { color, width: 1.0, radius: 9.0.into() },
                ..Default::default()
            }),
    ]
    .align_y(Alignment::Center)]
    .spacing(4);
    if entries.is_empty() {
        col = col.push(text(empty).size(11.5).font(SANS).color(tokens::DIM2));
    }
    for e in entries {
        col = col.push(entry_row(snap, e));
    }
    container(col)
        .padding(12)
        .width(Length::Fill)
        .style(|_| container::Style {
            background: Some(Background::Color(tokens::PANEL)),
            border: Border { color: tokens::BORDER, width: 1.0, radius: 10.0.into() },
            ..Default::default()
        })
        .into()
}

/// The rail, or the thread drawer in its place while one is open.
pub fn rail(app: &App) -> Element<'_, Message> {
    let Some(snap) = &app.swarm.snapshot else { return Space::with_width(0).into() };
    let body: Element<Message> = match &app.swarm.drawer {
        Some(d) => drawer(snap, d),
        None => scrollable(
            column![
                section(snap, "Needs a decision", tokens::AMBER, &snap.rail.needs_decision, "Nothing is waiting on you."),
                section(snap, "Issues", tokens::RED, &snap.rail.issues, "No failing CI, conflicts or stalls."),
                section(snap, "Completed", tokens::GREEN, &snap.rail.completed, "Nothing has landed today."),
                section(
                    snap,
                    "Decisions made",
                    tokens::TEAL,
                    &snap.rail.decisions_made,
                    "Decisions an orchestrator records, and your answers, appear here.",
                ),
            ]
            .spacing(10)
            .padding([0, 4]),
        )
        .direction(Direction::Vertical(hidden_bar()))
        .height(Length::Fill)
        .into(),
    };
    container(body).width(Length::Fixed(RAIL_W)).height(Length::Fill).padding([0, 12]).into()
}

/// The zone a drawer message came from: an orchestrator id, or the zone of
/// the worker that sent it.
fn speaker<'a>(snap: &'a Snapshot, d: &Drawer, from: &str) -> &'a str {
    let zone = if from == d.a_id || from == d.b_id {
        Some(from)
    } else {
        snap.band.iter().chain(&snap.zones).find(|z| z.workers.iter().any(|w| w.id == from)).map(|z| z.id.as_str())
    };
    zone.map_or("a worker", |z| zone_name(snap, z))
}

fn drawer<'a>(snap: &'a Snapshot, d: &'a Drawer) -> Element<'a, Message> {
    let (a, b) = (zone_name(snap, &d.a_id), zone_name(snap, &d.b_id));
    let topic = snap.threads.iter().find(|t| (t.a_id == d.a_id && t.b_id == d.b_id) || (t.a_id == d.b_id && t.b_id == d.a_id)).map(|t| t.label.clone()).unwrap_or_default();
    let head = row![
        column![
            text(format!("{a} ↔ {b}")).size(14).font(SANS_SEMIBOLD).color(tokens::TEXT),
            text(topic).size(11.5).font(SANS).color(tokens::RED),
        ]
        .spacing(2),
        Space::with_width(Length::Fill),
        button(text("✕").size(13).color(tokens::DIM))
            .padding([2, 8])
            .on_press(Message::SwarmCloseDrawer)
            .style(|_t, _s| button::Style { background: None, text_color: tokens::DIM, ..Default::default() }),
    ]
    .align_y(Alignment::Start);

    let mut msgs = column![].spacing(8);
    if d.messages.is_empty() {
        msgs = msgs.push(text("No messages between these two yet.").size(11.5).font(SANS).color(tokens::DIM2));
    }
    for m in &d.messages {
        let from = speaker(snap, d, &m.from_session);
        msgs = msgs.push(
            column![
                text(format!("{from} · {} ago", short_age((snap.generated_at - m.at).max(0)))).size(10.5).font(MONO).color(tokens::DIM),
                text(m.text.clone()).size(12.5).font(SANS).color(tokens::TEXT),
            ]
            .spacing(1),
        );
    }
    for s in &d.sent {
        msgs = msgs.push(
            column![
                text("you · to both").size(10.5).font(MONO).color(tokens::TEAL),
                text(s.clone()).size(12.5).font(SANS).color(tokens::TEXT),
            ]
            .spacing(1),
        );
    }

    let send = !d.draft.trim().is_empty();
    let interject = button(text("Interject").size(12).font(SANS).color(if send { tokens::TEAL } else { tokens::DIM2 }))
        .padding([5, 10])
        .on_press_maybe(send.then_some(Message::SwarmInterject))
        .style(|_t, _s| button::Style {
            background: None,
            text_color: tokens::TEAL,
            border: Border { color: tokens::BORDER, width: 1.0, radius: 5.0.into() },
            ..Default::default()
        });
    let concern = tooltip(
        button(text("Raise as concern").size(12).font(SANS).color(tokens::DIM2)).padding([5, 10]).style(|_t, _s| button::Style {
            background: None,
            text_color: tokens::DIM2,
            border: Border { color: tokens::BORDER, width: 1.0, radius: 5.0.into() },
            ..Default::default()
        }),
        text("Coming soon: escalate this thread to the orchestrators as a concern.").size(11.5),
        tooltip::Position::Top,
    );
    let input = text_input("Say something to both orchestrators…", &d.draft)
        .on_input(Message::SwarmDrawerDraft)
        .on_submit(Message::SwarmInterject)
        .size(12.5)
        .padding(7);

    container(
        column![
            head,
            scrollable(msgs).direction(Direction::Vertical(hidden_bar())).height(Length::Fill),
            input,
            row![interject, concern].spacing(8),
        ]
        .spacing(10),
    )
    .padding(12)
    .width(Length::Fill)
    .height(Length::Fill)
    .style(|_| container::Style {
        background: Some(Background::Color(tokens::PANEL)),
        border: Border { color: tokens::BORDER, width: 1.0, radius: 10.0.into() },
        ..Default::default()
    })
    .into()
}

/// What a rail entry offers beyond opening its terminal.
fn actions(app: &App, entry: &RailEntry) -> Vec<(&'static str, Message)> {
    let session = &entry.session_id;
    let pr = app.sessions.get(session).and_then(|s| crate::app::pr_url_for_session(&app.prs, s)).map(Message::OpenUrl);
    let ask = |text: &str| Message::SwarmSend { session_id: session.clone(), text: text.to_string() };
    let mut out: Vec<(&'static str, Message)> = Vec::new();
    match entry.kind {
        RailKind::UserRequest => {
            let id = entry.id.trim_start_matches("request:").to_string();
            out.push(("Approve", Message::AnswerUserRequest { id: id.clone(), answer: "approved".into() }));
            out.push(("Deny", Message::AnswerUserRequest { id, answer: "denied".into() }));
        }
        RailKind::Blocked => {}
        RailKind::CiFailed => {
            out.extend(pr.map(|m| ("Open PR", m)));
            out.push(("Ask worker to fix", ask("CI is failing on your PR. Please look at the failure and fix it.")));
        }
        RailKind::Conflict => {
            out.extend(pr.map(|m| ("Open PR", m)));
            out.push(("Ask worker to rebase", ask("Your PR has a merge conflict. Please rebase it and resolve the conflict.")));
        }
        RailKind::Interrupted => out.push(("Nudge", ask("Your session was interrupted. Please pick up where you left off."))),
        RailKind::Stale => {
            out.push(("Nudge", ask("Status check: this session has been idle for a while. Are you blocked? If so, say what you need.")));
            out.push(("Kill", Message::KillSession(session.clone())));
        }
        RailKind::Completed => out.extend(pr.map(|m| ("Open PR", m))),
        RailKind::Answer => {}
    }
    out
}

/// The entry that was clicked, pinned above the terminal it opened.
pub fn pinned_bar<'a>(app: &'a App, entry: &'a RailEntry) -> Element<'a, Message> {
    let (label, color) = kind_tag(entry.kind);
    let mut bar = row![
        text(label).size(11).font(SANS_BOLD).color(color),
        text(entry.title.clone()).size(12.5).font(SANS).color(tokens::TEXT),
        Space::with_width(Length::Fill),
    ]
    .spacing(10)
    .align_y(Alignment::Center);
    if entry.kind == RailKind::Blocked {
        bar = bar.push(text("Answer in the terminal").size(11.5).font(SANS).color(tokens::DIM));
    }
    for (name, msg) in actions(app, entry) {
        bar = bar.push(quick(name, msg));
    }
    bar = bar.push(quick("Open in Fleet", Message::FleetOpenNode(entry.session_id.clone()))).push(quick("Unpin", Message::SwarmUnpin));
    container(bar)
        .padding([6, 12])
        .width(Length::Fill)
        .style(move |_| container::Style {
            background: Some(Background::Color(tokens::PANEL)),
            border: Border { color, width: 1.0, radius: 6.0.into() },
            ..Default::default()
        })
        .into()
}

fn quick(label: &str, msg: Message) -> Element<'_, Message> {
    button(text(label).size(11.5).font(SANS).color(tokens::TEXT))
        .padding([3, 9])
        .on_press(msg)
        .style(|_t, status| button::Style {
            background: matches!(status, button::Status::Hovered).then(|| Background::Color(tokens::PANEL2)),
            text_color: tokens::TEXT,
            border: Border { color: tokens::BORDER, width: 1.0, radius: 4.0.into() },
            ..Default::default()
        })
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ninox_core::swarm::{Card, CardState, Header, Hub, Rail, Zone};

    #[test]
    fn a_workers_message_is_attributed_to_its_zone() {
        let card = Card {
            id: "w1".into(), name: "w1".into(), display_name: "w1".into(), worker_type: None, state: CardState::Working,
            status_line: String::new(), step: None, progress: None, progress_kind: None, stale_ms: None,
        };
        let zone = |id: &str, workers: Vec<Card>| Zone {
            id: id.into(), name: id.into(), display_name: id.to_uppercase(), color: 0, coordinator: false, group: None, slot: 0, span: 1,
            ring: false, plan_step: None, percent: None, percent_kind: None, workers, threads: vec![],
        };
        let snap = Snapshot {
            generated_at: 0,
            header: Header { in_progress: 0, threads_talking: 0, need_decision: 0, issues: 0, completed_today: 0 },
            hub: Hub { latest: None },
            band: vec![],
            zones: vec![zone("za", vec![card]), zone("zb", vec![])],
            threads: vec![],
            hub_messages: vec![],
            rail: Rail::default(),
        };
        let d = Drawer { a_id: "za".into(), b_id: "zb".into(), messages: vec![], draft: String::new(), sent: vec![] };
        assert_eq!(speaker(&snap, &d, "w1"), "ZA");
        assert_eq!(speaker(&snap, &d, "zb"), "ZB");
        assert_eq!(speaker(&snap, &d, "ghost"), "a worker");
    }
}
