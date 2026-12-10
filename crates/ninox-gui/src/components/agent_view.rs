//! What the first nav tab shows when `[gui] view` is not `fleet`.
//!
//! The Agents view itself is the session page rendered terminal-only (see
//! `session_detail::session_detail`) beside the tree, so this module only
//! covers the first tab while no session is open: the empty Agents state
//! (nothing to select yet) and the Swarm placeholder.

use iced::widget::{column, container, text};
use iced::{Alignment, Element, Length};
use ninox_core::config::GuiView;

use super::shell::tokens;
use crate::app::{App, Message};
use crate::style::SANS;

pub fn first_tab_placeholder(app: &App) -> Element<'_, Message> {
    let (title, detail) = match app.config.gui.view {
        GuiView::Swarm => ("Swarm view is coming", "Pick a session in the tree to open it."),
        _ => ("No sessions yet", "Spawn a worker or an orchestrator and its terminal opens here."),
    };
    container(
        column![
            text(title).size(15).font(SANS).color(tokens::TEXT),
            text(detail).size(12).font(SANS).color(tokens::DIM),
        ]
        .spacing(6)
        .align_x(Alignment::Center),
    )
    .width(Length::Fill)
    .height(Length::Fill)
    .center_x(Length::Fill)
    .center_y(Length::Fill)
    .into()
}
