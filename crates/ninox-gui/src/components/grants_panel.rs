//! The orchestrator page's Grants tab: the user approvals forwarded to its
//! workers, with the full prompt and audit trail on expand and a Revoke
//! button. All text comes from `ninox_core::grants_view`, already sanitised.

use iced::{
    widget::{button, column, container, row, scrollable, text, Space},
    Background, Border, Element, Length,
};
use ninox_core::grants_view::{format_age, format_span, GrantDetail, GrantRow, GrantStatus};

use crate::{
    app::{App, Message},
    components::{session_detail::STAGE_PAD_L, shell::tokens},
    style::{MONO, SANS, SANS_SEMIBOLD},
};

/// One inset on every side of the list, the same as the Terminal tab's left stage padding.
const INSET: f32 = STAGE_PAD_L;
/// Space above and below the divider between two grants.
const ROW_GAP: f32 = 10.0;
/// Space inside the expanded card, on every side.
const CARD_PAD: f32 = 12.0;
/// Space between a field's label and its value.
const FIELD_GAP: f32 = 2.0;
/// Space between the fields in the card.
const CARD_FIELD_GAP: f32 = 8.0;

fn status_color(status: GrantStatus) -> iced::Color {
    match status {
        GrantStatus::Active => tokens::GREEN,
        GrantStatus::AwaitingConfirm => tokens::AMBER,
        GrantStatus::Expired => tokens::DIM2,
        GrantStatus::Revoked => tokens::RED,
    }
}

/// `typed 5m ago`, `2h left`: the two time facts a row shows.
pub fn timing_line(row: &GrantRow, now: i64) -> String {
    let typed = row.typed_at.map_or_else(|| "typed at an unknown time".to_string(), |t| format!("typed {}", format_age(now - t)));
    match row.expires_in {
        Some(left) => format!("{typed} · {} left", format_span(left)),
        None => typed,
    }
}

fn pill<'a>(label: String, color: iced::Color) -> Element<'a, Message> {
    text(label).size(10.5).font(SANS_SEMIBOLD).color(color).into()
}

fn grant_row<'a>(row_data: &'a GrantRow, now: i64) -> Element<'a, Message> {
    let patterns = if row_data.patterns.is_empty() { "message only".to_string() } else { row_data.patterns.join(", ") };
    let revoke: Option<Element<Message>> = row_data.status.revocable().then(|| {
        button(text("Revoke").size(11.5).font(SANS).color(tokens::RED))
            .on_press(Message::GrantRevoke(row_data.id.clone()))
            .padding([3, 10])
            .style(|_, _| button::Style {
                background: None,
                border: Border { color: tokens::RED, width: 1.0, radius: 5.0.into() },
                ..Default::default()
            })
            .into()
    });
    let head = row![
        pill(row_data.status.label().to_uppercase(), status_color(row_data.status)),
        text(row_data.worker_label()).size(12.5).font(SANS_SEMIBOLD).color(tokens::TEXT),
        Space::with_width(Length::Fill),
        text(format!("{} auto-allowed", row_data.uses)).size(11).font(SANS).color(tokens::DIM),
    ]
    .extend(revoke)
    .spacing(10)
    .align_y(iced::Alignment::Center);
    let toggle = button(
        column![
            head,
            text(format!("\"{}\"", row_data.quote)).size(12).font(SANS).color(tokens::TEXT),
            text(patterns).size(11).font(MONO).color(tokens::DIM),
            text(timing_line(row_data, now)).size(11).font(SANS).color(tokens::DIM2),
        ]
        .spacing(4),
    )
    .on_press(Message::GrantToggle(row_data.id.clone()))
    .padding(0)
    .width(Length::Fill)
    .style(|_, _| button::Style { background: None, ..Default::default() });
    toggle.into()
}

fn detail_block<'a>(d: &'a GrantDetail, now: i64) -> Element<'a, Message> {
    let mut items: Vec<Element<Message>> = Vec::new();
    let line = |label: &'static str, value: &'a str| -> Element<'a, Message> {
        column![
            text(label.to_uppercase()).size(9.5).font(SANS).color(tokens::DIM2),
            text(value).size(12).font(SANS).color(tokens::TEXT),
        ]
        .spacing(FIELD_GAP)
        .into()
    };
    if d.row.worker_name.is_some() {
        items.push(line("Worker id", &d.row.worker));
    }
    match &d.full_prompt {
        Some(p) => items.push(line("The user's full message", p)),
        None => items.push(line("The user's full message", "no longer stored")),
    }
    if let Some(q) = &d.preceding_question {
        items.push(line("The question it answered", q));
    }
    if let Some(n) = &d.note {
        items.push(line("Orchestrator's note (not the user's words)", n));
    }
    let mut audit: Vec<Element<Message>> = vec![
        text("AUDIT: CALLS AUTO-ALLOWED UNDER THIS GRANT").size(9.5).font(SANS).color(tokens::DIM2).into(),
    ];
    if d.audit.is_empty() {
        audit.push(text("none").size(12).font(SANS).color(tokens::DIM).into());
    } else {
        for u in &d.audit {
            let via = if u.answered_open_dialog { " · answered an open dialog" } else { "" };
            audit.push(
                row![
                    text(format_age(now - u.at)).size(11).font(MONO).color(tokens::DIM2),
                    text(&u.tool).size(11.5).font(SANS_SEMIBOLD).color(tokens::TEXT),
                    text(format!("{}{via}", u.input)).size(11.5).font(MONO).color(tokens::DIM),
                ]
                .spacing(10)
                .into(),
            );
        }
    }
    items.push(column(audit).spacing(FIELD_GAP).into());
    container(column(items).spacing(CARD_FIELD_GAP))
        .width(Length::Fill)
        .padding(CARD_PAD)
        .style(|_| container::Style {
            background: Some(Background::Color(tokens::PANEL2)),
            border: Border { color: tokens::BORDER, width: 1.0, radius: 6.0.into() },
            ..Default::default()
        })
        .into()
}

fn divider<'a>() -> Element<'a, Message> {
    container(Space::new(Length::Fill, Length::Fixed(1.0)))
        .style(|_| container::Style { background: Some(Background::Color(tokens::BORDER)), ..Default::default() })
        .into()
}

pub fn grants_panel<'a>(app: &'a App, orchestrator_id: &str) -> Element<'a, Message> {
    let now = ninox_core::prompt_anchor::now_secs();
    let mine: Vec<&GrantRow> = app.grants.iter().filter(|g| g.orchestrator == orchestrator_id).collect();
    let mut items: Vec<Element<Message>> = vec![
        text("USER APPROVALS FORWARDED TO WORKERS").size(9.5).font(SANS).color(tokens::DIM2).into(),
    ];
    if let Some(err) = &app.grant_error {
        items.push(text(err.as_str()).size(12).font(SANS).color(tokens::RED).into());
    }
    if mine.is_empty() {
        items.push(text("No grants yet").size(12.5).font(SANS).color(tokens::DIM).into());
    }
    for (i, g) in mine.iter().enumerate() {
        if i > 0 {
            items.push(divider());
        }
        let open = app.grant_open.as_deref() == Some(g.id.as_str());
        items.push(grant_row(g, now));
        if open {
            if let Some(d) = app.grant_detail.as_ref().filter(|d| d.row.id == g.id) {
                items.push(detail_block(d, now));
            }
        }
    }
    container(
        scrollable(container(column(items).spacing(ROW_GAP)).width(Length::Fill).padding(INSET))
            .height(Length::Fill),
    )
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ninox_core::grants_view::GrantStatus;

    fn row(expires_in: Option<i64>, typed_at: Option<i64>) -> GrantRow {
        GrantRow {
            id: "g1".into(), set_id: "u1".into(), orchestrator: "o".into(), worker: "w".into(), worker_name: None,
            status: GrantStatus::Active, quote: "go".into(), typed_at, patterns: vec![],
            created_at: 0, expires_at: 0, expires_in, uses: 0,
        }
    }

    #[test]
    fn a_row_shows_the_worker_name_and_falls_back_to_its_id() {
        let mut r = row(None, None);
        assert_eq!(r.worker_label(), "w");
        r.worker_name = Some("docs worker".into());
        assert_eq!(r.worker_label(), "docs worker");
    }

    #[test]
    fn the_timing_line_says_when_typed_and_how_long_is_left() {
        assert_eq!(timing_line(&row(Some(7200), Some(700)), 1000), "typed 5m ago · 2h left");
        assert_eq!(timing_line(&row(None, Some(940)), 1000), "typed 60s ago");
        assert_eq!(timing_line(&row(None, None), 1000), "typed at an unknown time");
    }
}
