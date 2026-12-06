//! The second step of a delete: the question and its two buttons, shown in
//! place of the button that was clicked. Nothing that cannot be undone runs
//! on a single click.

use crate::theme::{danger_button, secondary_button, FONT_UI_SEMIBOLD, RED_400, TEXT_LIGHT};
use iced::widget::{button, row, text};
use iced::{alignment, Color, Element};

/// `question` followed by a red `yes_label` button and a Cancel button.
pub fn confirm_row<'a, Message: Clone + 'a>(
    question: impl text::IntoFragment<'a>,
    yes_label: &'a str,
    yes: Message,
    no: Message,
) -> Element<'a, Message> {
    row![
        text(question).size(11).color(RED_400),
        button(
            text(yes_label)
                .size(11)
                .font(FONT_UI_SEMIBOLD)
                .color(Color::WHITE),
        )
        .padding([5, 10])
        .style(danger_button)
        .on_press(yes),
        button(text("Cancel").size(11).color(TEXT_LIGHT))
            .padding([5, 10])
            .style(secondary_button)
            .on_press(no),
    ]
    .spacing(6)
    .align_y(alignment::Vertical::Center)
    .into()
}

/// One pending "really delete?" per list: the id of the item whose delete
/// button was clicked. Clicking delete on another item moves the question.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PendingDelete(Option<String>);

impl PendingDelete {
    /// First click: ask about this item.
    pub fn ask(&mut self, id: impl Into<String>) {
        self.0 = Some(id.into());
    }

    /// True while the question is shown for this item.
    pub fn is_asking(&self, id: &str) -> bool {
        self.0.as_deref() == Some(id)
    }

    /// Second click: true only when the question was shown for exactly this
    /// item, so a stale or forged message deletes nothing. Clears the question.
    pub fn confirm(&mut self, id: &str) -> bool {
        let ok = self.is_asking(id);
        if ok {
            self.0 = None;
        }
        ok
    }

    /// Cancel / Escape. Returns whether a question was open.
    pub fn cancel(&mut self) -> bool {
        self.0.take().is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delete_needs_the_question_first() {
        let mut p = PendingDelete::default();
        // A delete message without the question does nothing.
        assert!(!p.confirm("a"));
        p.ask("a");
        assert!(p.is_asking("a") && !p.is_asking("b"));
        // Confirming a different item than the one asked about does nothing.
        assert!(!p.confirm("b"));
        assert!(p.is_asking("a"));
        assert!(p.confirm("a"));
        // It is spent: a repeated message does not delete again.
        assert!(!p.confirm("a"));
    }

    #[test]
    fn asking_about_another_item_moves_the_question() {
        let mut p = PendingDelete::default();
        p.ask("a");
        p.ask("b");
        assert!(!p.confirm("a"));
        assert!(p.confirm("b"));
    }

    #[test]
    fn cancel_reports_whether_something_was_open() {
        let mut p = PendingDelete::default();
        assert!(!p.cancel());
        p.ask("a");
        assert!(p.cancel());
        assert!(!p.confirm("a"));
    }
}
