//! Tooltips for buttons that show only an icon.

use crate::theme::{DARK_600, DARK_800, TEXT_LIGHT};
use iced::widget::{container, text, tooltip};
use iced::{Border, Element};

/// Wraps `content` so that hovering it shows `label` below it.
pub fn tip<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    label: &'a str,
) -> Element<'a, Message> {
    tip_at(content, label, tooltip::Position::Bottom)
}

/// Like [`tip`], with the side the label appears on.
pub fn tip_at<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    label: &'a str,
    position: tooltip::Position,
) -> Element<'a, Message> {
    tooltip(
        content,
        container(text(label).size(11).color(TEXT_LIGHT))
            .padding([4, 8])
            .style(|_| container::Style {
                background: Some(iced::Background::Color(DARK_800)),
                border: Border {
                    color: DARK_600,
                    width: 1.0,
                    radius: 6.0.into(),
                },
                snap: true,
                ..Default::default()
            }),
        position,
    )
    .gap(4)
    .into()
}
