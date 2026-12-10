//! The confirm behind a fleet's "Archive…" button: what will stop, and which
//! PRs stay open, before `Engine::archive_orchestrator` runs.

use iced::widget::{column, container, row, scrollable, text, Space};
use iced::{Alignment, Background, Border, Color, Element, Length};
use ninox_core::events::ArchivePlan;

use super::restore_modal::modal_button;
use super::shell::tokens;
use crate::app::Message;
use crate::style::SANS;

#[derive(Debug, Clone)]
pub struct ArchiveModal {
    pub id:      String,
    pub name:    String,
    /// `None` until the plan is read.
    pub plan:    Option<Result<ArchivePlan, String>>,
    pub running: bool,
    pub outcome: Option<Result<String, String>>,
}

impl ArchiveModal {
    pub fn new(id: String, name: String) -> Self {
        Self { id, name, plan: None, running: false, outcome: None }
    }

    pub fn ready_plan(&self) -> Option<&ArchivePlan> {
        self.plan.as_ref().and_then(|p| p.as_ref().ok())
    }

    pub fn stops(&self) -> bool {
        self.ready_plan().is_some_and(ArchivePlan::needs_stop)
    }

    pub fn title(&self) -> String {
        format!("{} {}?", if self.stops() { "Stop and archive" } else { "Archive" }, self.name)
    }

    pub fn confirm_label(&self) -> &'static str {
        if self.stops() { "Stop and archive" } else { "Archive" }
    }
}

fn body(modal: &ArchiveModal) -> Element<'_, Message> {
    let mut rows = column![].spacing(8);
    match &modal.plan {
        None => rows = rows.push(text("Reading the fleet…").size(12.5).font(SANS).color(tokens::DIM)),
        Some(Err(e)) => rows = rows.push(text(e.clone()).size(12.5).font(SANS).color(tokens::RED)),
        Some(Ok(plan)) => {
            rows = rows.push(
                text("Archiving hides the fleet from the Fleet tab. Nothing is deleted: rows, transcripts, plans and worktrees stay, and you can read it or revive it from Archived.")
                    .size(11.5)
                    .font(SANS)
                    .color(tokens::DIM),
            );
            if plan.needs_stop() {
                rows = rows.push(text("These live sessions will stop:").size(12.5).font(SANS).color(tokens::TEXT));
                for s in &plan.live {
                    rows = rows.push(text(format!("  {}", s.name)).size(12.5).font(SANS).color(tokens::AMBER));
                }
                for id in &plan.queued {
                    rows = rows.push(text(format!("  {id} (queued; cancelled)")).size(12.5).font(SANS).color(tokens::AMBER));
                }
            }
            if !plan.open_prs.is_empty() {
                rows = rows.push(text("Open PRs stay tracked (nothing is merged or closed):").size(12.5).font(SANS).color(tokens::TEXT));
                for (_, pr) in &plan.open_prs {
                    rows = rows.push(text(format!("  {} — {}", pr.label(), pr.title)).size(12.5).font(SANS).color(tokens::DIM));
                }
            }
        }
    }
    scrollable(rows).height(Length::Shrink).into()
}

fn footer(modal: &ArchiveModal) -> Element<'_, Message> {
    if let Some(outcome) = &modal.outcome {
        let (msg, color) = match outcome {
            Ok(msg) => (msg.clone(), tokens::GREEN),
            Err(e) => (format!("Archive failed: {e}"), tokens::RED),
        };
        return row![
            text(msg).size(12).font(SANS).color(color).width(Length::Fill),
            modal_button("Close".into(), tokens::TEXT, false, Some(Message::ArchiveClose)),
        ]
        .spacing(12)
        .align_y(Alignment::Center)
        .into();
    }
    let idle = !modal.running;
    row![
        Space::with_width(Length::Fill),
        modal_button("Cancel".into(), tokens::TEXT, false, idle.then_some(Message::ArchiveClose)),
        modal_button(
            if modal.running { "Archiving…".into() } else { modal.confirm_label().into() },
            tokens::TEAL,
            true,
            (idle && modal.ready_plan().is_some()).then_some(Message::ArchiveConfirm),
        ),
    ]
    .spacing(10)
    .align_y(Alignment::Center)
    .into()
}

pub fn archive_modal(modal: &ArchiveModal) -> Element<'_, Message> {
    let header = container(text(modal.title()).size(15).font(SANS).color(tokens::TEXT))
        .padding([16, 20])
        .width(Length::Fill)
        .style(|_| container::Style { background: Some(Background::Color(tokens::PANEL2)), ..Default::default() });
    let card = container(column![
        header,
        container(body(modal)).padding([16, 20]).max_height(420.0),
        container(footer(modal)).padding([12, 20]),
    ])
    .width(Length::Fixed(520.0))
    .style(|_| container::Style {
        background: Some(Background::Color(tokens::PANEL)),
        border: Border { color: tokens::BORDER, width: 1.0, radius: 8.0.into() },
        ..Default::default()
    });
    container(card)
        .center_x(Length::Fill)
        .center_y(Length::Fill)
        .style(|_| container::Style { background: Some(Background::Color(Color { a: 0.6, ..Color::BLACK })), ..Default::default() })
        .into()
}
