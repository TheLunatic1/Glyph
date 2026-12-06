//! Layers drawn over a window's page (command palette, activity log, dialogs)
//! and the keys that move through or close them: Tab, Escape, Ctrl+S.

use super::*;

impl GlyphApp {
    /// True when something is drawn over the page of this window (palette, log
    /// panel, a dialog, a question). Keys then belong to that layer: the
    /// terminal, the remote desktop and page shortcuts must not see them.
    pub(crate) fn overlay_open(&self, wid: window::Id) -> bool {
        if self.palette.open || self.logger.open || self.updater.modal_open {
            return true;
        }
        if let Some(srv) = self.server_windows.get(&wid) {
            let connecting_here = matches!(
                (&self.modal, &self.pending_connect),
                (Some(ManagerModal::Connecting(_)), Some(p)) if p.target_window == Some(wid)
            );
            return srv.confirm.is_some()
                || connecting_here
                || (self.host_modal.is_some() && self.host_modal_window == Some(wid));
        }
        if self.quick_windows.contains_key(&wid) {
            return false;
        }
        (self.modal.is_some() && !self.reconnect_dialog_elsewhere())
            || (self.host_modal.is_some()
                && (self.host_modal_window.is_none() || self.host_modal_window == Some(wid)))
    }

    /// True when the open dialog is a reconnect's Connecting dialog, which is
    /// drawn in the server window being reconnected, not in the main window.
    pub(crate) fn reconnect_dialog_elsewhere(&self) -> bool {
        matches!(
            (&self.modal, &self.pending_connect),
            (Some(ManagerModal::Connecting(_)), Some(p)) if p.target_window.is_some()
        )
    }

    /// The layer of this window that Tab moves through.
    fn focus_layer(&self, wid: window::Id) -> crate::ui::focus::Layer {
        use crate::ui::focus::Layer;
        if self.palette.open {
            Layer::Palette
        } else if self.overlay_open(wid) {
            Layer::Overlay
        } else {
            Layer::Base
        }
    }

    /// Tab / Shift+Tab: move between the inputs of the top layer of the window.
    /// A focused terminal or remote desktop keeps Tab for itself.
    pub(super) fn handle_focus_step(&mut self, wid: window::Id, forward: bool) -> Task<Message> {
        if self.locked {
            return Task::none();
        }
        let layer = self.focus_layer(wid);
        if layer == crate::ui::focus::Layer::Base {
            if let Some(srv) = self.server_windows.get(&wid) {
                let keys_taken = match srv.active_tab {
                    ServerTab::Terminal => !srv.terminal.keys_elsewhere,
                    ServerTab::Vnc => srv.vnc.connected,
                    ServerTab::Dashboard
                    | ServerTab::Sftp
                    | ServerTab::Commands
                    | ServerTab::Secrets
                    | ServerTab::Tunnels
                    | ServerTab::Containers => false,
                };
                if keys_taken {
                    return Task::none();
                }
            }
            if let Some(qt) = self.quick_windows.get(&wid) {
                if qt.keys_to_terminal() {
                    return Task::none();
                }
            }
        }
        iced::advanced::widget::operate(crate::ui::focus::focus_step(
            crate::ui::focus::scope_id(wid, layer),
            forward,
        ))
    }

    /// Escape closes the innermost thing that is open in the window it was
    /// pressed in, one level per press.
    pub(super) fn handle_escape(&mut self, wid: window::Id) -> Task<Message> {
        if self.palette.open {
            self.palette.open = false;
            self.palette.query.clear();
            return Task::none();
        }
        if self.logger.open {
            self.logger.close_panel();
            return Task::none();
        }
        if self.updater.modal_open {
            if self.updater.stage != UpdateStage::Installing {
                self.updater.modal_open = false;
            }
            return Task::none();
        }
        if let Some(srv) = self.server_windows.get_mut(&wid) {
            if srv.confirm.is_some() {
                return self.handle_window_confirm(wid, ConfirmChoice::Cancel);
            }
            let reconnect_dialog = matches!(
                (&self.modal, &self.pending_connect),
                (Some(ManagerModal::Connecting(_)), Some(p)) if p.target_window == Some(wid)
            );
            if reconnect_dialog {
                self.modal = None;
                return Task::none();
            }
            if self.host_modal.is_some() && self.host_modal_window == Some(wid) {
                return self.escape_host_modal();
            }
            if srv.close_innermost(srv.active_tab) {
                return Task::none();
            }
            return Task::none();
        }
        if self.quick_windows.contains_key(&wid) {
            return Task::none();
        }
        if self.host_modal.is_some() {
            return self.escape_host_modal();
        }
        // A reconnect's dialog is not shown here, so Escape here leaves it alone.
        if self.reconnect_dialog_elsewhere() {
            return Task::none();
        }
        if let Some(modal) = &mut self.modal {
            // A pending "delete?" inside a dialog is dropped before the dialog.
            if !modal.cancel_pending_confirm() {
                self.modal = None;
            }
        }
        Task::none()
    }

    fn escape_host_modal(&mut self) -> Task<Message> {
        if let Some(tm) = &mut self.host_modal {
            if !tm.cancel_pending_confirm() {
                self.host_modal = None;
                self.host_modal_window = None;
            }
        }
        Task::none()
    }

    pub(super) fn toggle_palette(&mut self) -> Task<Message> {
        self.logger.close_panel();
        self.palette.open = !self.palette.open;
        self.palette.query.clear();
        self.palette.selected_idx = 0;
        if self.palette.open {
            self.rebuild_palette();
            // Typing must land in the search box, not in whatever was
            // focused underneath.
            return focus_input(crate::ui::focus::PALETTE_INPUT);
        }
        Task::none()
    }

    pub(super) fn toggle_logger(&mut self) -> Task<Message> {
        self.palette.open = false;
        self.logger.toggle();
        Task::none()
    }

    /// Ctrl/Cmd+S saves the remote file open in the SFTP editor of this window.
    pub(super) fn on_save_shortcut(&mut self, wid: window::Id) -> Task<Message> {
        let editing = self
            .server_windows
            .get(&wid)
            .is_some_and(|srv| srv.active_tab == ServerTab::Sftp && srv.sftp.editor.is_some());
        if editing && !self.overlay_open(wid) {
            return self.handle_sftp_msg(wid, SftpPageMsg::EditorSave);
        }
        Task::none()
    }

    pub(super) fn handle_logger_msg(&mut self, msg: LoggerMsg) -> Task<Message> {
        match msg {
            LoggerMsg::Close => self.logger.close_panel(),
            LoggerMsg::Noop => {}
            LoggerMsg::SetFilter(f) => self.logger.filter = f,
            LoggerMsg::SearchChanged(q) => self.logger.search = q,
            LoggerMsg::ClearLogs => self.logger.clear(),
            LoggerMsg::CopyLogs => {
                let text = self.logger.format_plain_text();
                clipboard_set(text);
                self.logger.status_hint = Some("Copied filtered logs to clipboard.".to_string());
            }
        }
        Task::none()
    }
}

/// Gives keyboard focus to the text input with this id.
pub(crate) fn focus_input(id: &'static str) -> Task<Message> {
    iced::widget::operation::focus(id)
}

/// Wraps one layer of a window so that Tab stays inside it.
fn focus_scope<'a>(
    wid: window::Id,
    layer: crate::ui::focus::Layer,
    content: Element<'a, Message>,
) -> Element<'a, Message> {
    container(content)
        .id(crate::ui::focus::scope_id(wid, layer))
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

/// Marks the layers of a window for Tab traversal: the first is the page, the
/// last is the palette when it is open, everything between is a dialog.
pub(super) fn scope_layers<'a>(
    wid: window::Id,
    layers: Vec<Element<'a, Message>>,
    palette_open: bool,
) -> Vec<Element<'a, Message>> {
    use crate::ui::focus::Layer;
    let last = layers.len().saturating_sub(1);
    layers
        .into_iter()
        .enumerate()
        .map(|(i, layer)| {
            let kind = if i == 0 {
                Layer::Base
            } else if palette_open && i == last {
                Layer::Palette
            } else {
                Layer::Overlay
            };
            focus_scope(wid, kind, layer)
        })
        .collect()
}

/// Next selected row of a list of `len` rows, wrapping at both ends.
pub(crate) fn palette_step(selected: usize, len: usize, down: bool) -> usize {
    if len == 0 {
        return 0;
    }
    let cur = selected.min(len - 1);
    if down {
        (cur + 1) % len
    } else {
        (cur + len - 1) % len
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_selection_wraps_and_survives_a_shrinking_list() {
        assert_eq!(palette_step(0, 3, true), 1);
        assert_eq!(palette_step(2, 3, true), 0);
        assert_eq!(palette_step(0, 3, false), 2);
        assert_eq!(palette_step(1, 3, false), 0);
        assert_eq!(palette_step(0, 0, true), 0);
        assert_eq!(palette_step(5, 0, false), 0);
        // The filter shrank the list under the selection.
        assert_eq!(palette_step(9, 3, true), 0);
        assert_eq!(palette_step(9, 3, false), 1);
        assert_eq!(palette_step(0, 1, true), 0);
        assert_eq!(palette_step(0, 1, false), 0);
    }

    #[test]
    fn palette_steps_visit_every_row_once_per_lap() {
        for len in 1..6usize {
            let mut seen = vec![false; len];
            let mut cur = 0;
            for _ in 0..len {
                cur = palette_step(cur, len, true);
                seen[cur] = true;
            }
            assert!(seen.iter().all(|s| *s), "len {len}");
            assert_eq!(cur, 0, "a full lap down ends where it started");
            for _ in 0..len {
                cur = palette_step(cur, len, false);
            }
            assert_eq!(cur, 0, "a full lap up ends where it started");
        }
    }
}
