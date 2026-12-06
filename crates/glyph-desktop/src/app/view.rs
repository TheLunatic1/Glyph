//! Drawing the windows: the main window, server windows and quick terminals,
//! with the layers (dialogs, palette, activity log) stacked over them.

use super::*;
// Named here because the glob above and the standard prelude both offer a `column!`.
use iced::widget::column;

impl GlyphApp {
    pub(super) fn view(&self, wid: window::Id) -> Element<'_, Message> {
        if self.locked {
            let locked_view =
                crate::ui::lock_screen::view(&self.lock_screen).map(Message::LockScreen);
            return titlebar::with_resize_handles(locked_view, move |dir| {
                Message::WindowDragResize(wid, dir)
            });
        }
        if let Some(qt) = self.quick_windows.get(&wid) {
            let base = crate::ui::quick_terminal::view(
                qt,
                &self.compiled_highlights,
                self.overlay_open(wid),
            )
            .map(move |m| Message::QuickTerminal(wid, m));
            let mut layers: Vec<Element<'_, Message>> = vec![base];
            if self.logger.open {
                layers.push(logger_panel::view(&self.logger).map(Message::Logger));
            }
            if self.palette.open {
                layers.push(crate::ui::palette::view(&self.palette).map(Message::Palette));
            }
            let mut layers = scope_layers(wid, layers, self.palette.open);
            let content = if layers.len() == 1 {
                layers.pop().expect("non-empty")
            } else {
                stack(layers)
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .into()
            };
            return titlebar::with_resize_handles(content, move |dir| {
                Message::WindowDragResize(wid, dir)
            });
        }
        if let Some(srv) = self.server_windows.get(&wid) {
            return self.view_server_window(wid, srv);
        }
        self.view_manager_window(wid)
    }

    fn view_manager_window(&self, wid: window::Id) -> Element<'_, Message> {
        let unread = self.logger.unread_alert_count();
        let title_el =
            titlebar::view("Glyph", true, unread).map(move |m| Message::TitleBar(wid, m));
        let active_servers: Vec<(String, String, String)> = self
            .server_windows
            .values()
            .map(|srv| {
                (
                    srv.server.id.clone(),
                    display_server_name(&srv.server),
                    self.endpoint(&srv.server),
                )
            })
            .collect();
        let base = crate::ui::manager::view(
            &self.servers,
            &self.groups,
            &self.identities,
            &self.ssh_keys,
            &active_servers,
            self.form.as_ref(),
            &self.manager_search,
            self.selected_group_filter.as_deref(),
            self.selected_tag_filter.as_deref(),
            self.app_lock_cfg.enabled,
            self.disconnect_banner.as_deref(),
            self.manager_size.width,
        )
        .map(Message::Manager);

        let mut layers: Vec<Element<'_, Message>> = vec![base];
        if let Some(tmodal) = &self.host_modal {
            if self.host_modal_window.is_none() || self.host_modal_window == Some(wid) {
                layers.push(
                    crate::ui::host_modals::view(
                        tmodal,
                        &self.identities,
                        &self.groups,
                        &self.servers,
                        &self.ssh_keys,
                    )
                    .map(Message::HostModalAction),
                );
            }
        }
        // A reconnect's dialog belongs to the window being reconnected.
        let modal_elsewhere = self.reconnect_dialog_elsewhere();
        if let Some(modal) = self.modal.as_ref().filter(|_| !modal_elsewhere) {
            let overlay = crate::ui::modals::view(
                modal,
                &self.servers,
                &self.groups,
                &self.identities,
                &self.ssh_keys,
                &self.known_hosts,
                &self.updater,
            )
            .map(Message::Modal);
            layers.push(overlay);
        }
        if self.updater.modal_open {
            layers.push(update_modal::view_modal(&self.updater).map(Message::Update));
        }
        if self.logger.open {
            layers.push(logger_panel::view(&self.logger).map(Message::Logger));
        }
        if self.palette.open {
            layers.push(crate::ui::palette::view(&self.palette).map(Message::Palette));
        }
        let mut layers = scope_layers(wid, layers, self.palette.open);

        if self.show_splash {
            let elapsed_ms = self
                .splash_started_at
                .map(|t| t.elapsed().as_millis() as u64)
                .unwrap_or(0);
            layers.push(splash::view(elapsed_ms, self.splash_alpha));
        }

        let body = stack(layers).width(Length::Fill).height(Length::Fill);

        let mut root = column![title_el];
        if let Some(banner) = update_modal::view_banner(&self.updater) {
            root = root.push(banner.map(Message::Update));
        }
        let full = root
            .push(body)
            .width(Length::Fill)
            .height(Length::Fill)
            .into();
        titlebar::with_resize_handles(full, move |dir| Message::WindowDragResize(wid, dir))
    }

    fn view_server_window<'a>(
        &'a self,
        wid: window::Id,
        srv: &'a ServerWindowState,
    ) -> Element<'a, Message> {
        let header_title = format!(
            "Glyph — {} ({}@{})",
            display_server_name(&srv.server),
            self.login_user(&srv.server),
            srv.server.host
        );
        let title_el = titlebar::view(header_title, false, self.logger.unread_alert_count())
            .map(move |m| Message::TitleBar(wid, m));
        let sidebar_el = sidebar::view(srv.active_tab).map(move |m| Message::Sidebar(wid, m));
        // Read once at start: drawing must never wait for the vault lock, which a
        // sync or an import can hold for seconds.
        let enc_avail = self.encryption_available;

        let peer_servers: Vec<(window::Id, String)> = self
            .server_windows
            .iter()
            .filter(|(&other_id, _)| other_id != wid)
            .map(|(&other_id, other)| (other_id, display_server_name(&other.server)))
            .collect();

        // Keys typed into a dialog, the palette or the log panel must not also
        // reach the terminal or the remote desktop underneath.
        let keyboard_blocked = self.overlay_open(wid);
        let main_pane: Element<'a, Message> = match srv.active_tab {
            ServerTab::Dashboard => dashboard::view(
                &srv.dashboard,
                &srv.server,
                &self.endpoint(&srv.server),
                srv.window_size.width,
            )
            .map(move |m| Message::Dashboard(wid, m)),
            ServerTab::Terminal => terminal_page::view(
                &srv.terminal,
                &srv.cached_commands,
                &srv.cached_secrets,
                &self.compiled_highlights,
                keyboard_blocked,
            )
            .map(move |m| Message::Terminal(wid, m)),
            ServerTab::Sftp => {
                sftp_page::view(&srv.sftp, peer_servers).map(move |m| Message::Sftp(wid, m))
            }
            ServerTab::Commands => {
                commands_page::view(&srv.commands, &srv.cached_commands, &self.snippet_packages)
                    .map(move |m| Message::Commands(wid, m))
            }
            ServerTab::Secrets => secrets_page::view(&srv.secrets, &srv.cached_secrets, enc_avail)
                .map(move |m| Message::Secrets(wid, m)),
            ServerTab::Tunnels => tunnels_page::view(&srv.tunnels, &srv.server.saved_tunnels)
                .map(move |m| Message::Tunnels(wid, m)),
            ServerTab::Containers => {
                containers_page::view(&srv.containers).map(move |m| Message::Containers(wid, m))
            }
            ServerTab::Vnc => {
                vnc_page::view(&srv.vnc, keyboard_blocked).map(move |m| Message::Vnc(wid, m))
            }
        };

        let content_row = row![
            sidebar_el,
            container(main_pane)
                .width(Length::Fill)
                .height(Length::Fill)
                .style(dark_900_bg),
        ]
        .width(Length::Fill)
        .height(Length::Fill);

        let mut base_col = column![title_el];
        if let Some(banner) = update_modal::view_banner(&self.updater) {
            base_col = base_col.push(banner.map(Message::Update));
        }
        if let Some(reason) = &srv.disconnected {
            let connecting = matches!(
                &self.pending_connect,
                Some(p) if p.target_window == Some(wid) && !p.cancel.is_cancelled()
            );
            base_col = base_col.push(view_disconnected_banner(wid, reason, connecting));
        }
        let base_window: Element<'a, Message> = base_col
            .push(content_row)
            .width(Length::Fill)
            .height(Length::Fill)
            .into();

        let mut layers: Vec<Element<'a, Message>> = vec![base_window];
        // A reconnect shows its progress, host-key question and errors here, in
        // the window being reconnected.
        if let (Some(modal @ ManagerModal::Connecting(_)), Some(p)) =
            (&self.modal, &self.pending_connect)
        {
            if p.target_window == Some(wid) {
                layers.push(
                    crate::ui::modals::view(
                        modal,
                        &self.servers,
                        &self.groups,
                        &self.identities,
                        &self.ssh_keys,
                        &self.known_hosts,
                        &self.updater,
                    )
                    .map(Message::Modal),
                );
            }
        }
        if let Some(confirm) = &srv.confirm {
            layers.push(view_window_confirm(wid, confirm));
        }
        if let Some(tmodal) = &self.host_modal {
            if self.host_modal_window == Some(wid) {
                layers.push(
                    crate::ui::host_modals::view(
                        tmodal,
                        &self.identities,
                        &self.groups,
                        &self.servers,
                        &self.ssh_keys,
                    )
                    .map(Message::HostModalAction),
                );
            }
        }
        if self.updater.modal_open {
            layers.push(update_modal::view_modal(&self.updater).map(Message::Update));
        }
        if self.logger.open {
            layers.push(logger_panel::view(&self.logger).map(Message::Logger));
        }
        if self.palette.open {
            layers.push(crate::ui::palette::view(&self.palette).map(Message::Palette));
        }
        let mut layers = scope_layers(wid, layers, self.palette.open);
        let content = if layers.len() == 1 {
            layers.pop().expect("non-empty")
        } else {
            stack(layers)
                .width(Length::Fill)
                .height(Length::Fill)
                .into()
        };
        titlebar::with_resize_handles(content, move |dir| Message::WindowDragResize(wid, dir))
    }
}

/// Strip across the top of a server window whose session has ended.
fn view_disconnected_banner<'a>(
    wid: window::Id,
    reason: &'a str,
    connecting: bool,
) -> Element<'a, Message> {
    use crate::theme::{brand_button, pill_badge, rgba, secondary_button, RED_400, RED_500};
    use iced::widget::{button, space, text};
    let reconnect = button(
        text(if connecting {
            "Reconnecting..."
        } else {
            "Reconnect"
        })
        .size(13),
    )
    .padding([6, 14])
    .style(brand_button)
    .on_press_maybe(
        (!connecting).then_some(Message::ServerWindow(wid, ServerWindowMsg::Reconnect)),
    );
    let close = button(text("Close window").size(13))
        .padding([6, 14])
        .style(secondary_button)
        .on_press(Message::ServerWindow(wid, ServerWindowMsg::CloseWindow));
    container(
        row![
            text(format!(
                "Disconnected: {reason}. The terminal history and any open file are still here."
            ))
            .size(13)
            .color(RED_400),
            space().width(Length::Fill),
            reconnect,
            space().width(8),
            close,
        ]
        .align_y(iced::alignment::Vertical::Center),
    )
    .padding([8, 14])
    .width(Length::Fill)
    .style(pill_badge(
        rgba(RED_500, 0.12),
        rgba(RED_500, 0.45),
        RED_400,
    ))
    .into()
}

/// The words of a per-window question: (title, body, primary, secondary).
pub(crate) fn window_confirm_text(
    confirm: &WindowConfirm,
) -> (String, String, &'static str, &'static str) {
    match confirm {
        WindowConfirm::UnsavedEditor { path, then } => (
            "Unsaved changes".to_string(),
            format!(
                "{path} has changes that are not saved to the server. {}",
                match then {
                    EditorFollowUp::CloseEditor => "Closing the file now would lose them.",
                    EditorFollowUp::CloseWindow => "Closing this window now would lose them.",
                    EditorFollowUp::Quit => "Quitting Glyph now would lose them.",
                }
            ),
            "Save",
            "Discard changes",
        ),
        WindowConfirm::OverwriteLocal { local_path, .. } => (
            "File already exists".to_string(),
            format!(
                "{} already exists on this computer. Replace it with the file from the server?",
                local_path.display()
            ),
            "Replace",
            "Keep both",
        ),
    }
}

fn view_window_confirm<'a>(wid: window::Id, confirm: &WindowConfirm) -> Element<'a, Message> {
    use crate::theme::{
        brand_button, danger_button, modal_backdrop, modal_card, secondary_button, FONT_UI_BOLD,
        TEXT_PRIMARY, TEXT_SECONDARY,
    };
    use iced::widget::{button, mouse_area, space, text};
    let (title, body, primary, secondary) = window_confirm_text(confirm);
    // Discarding text is the destructive choice of the unsaved-file question.
    let secondary_btn = button(text(secondary).size(13))
        .padding([8, 14])
        .on_press(Message::WindowConfirm(wid, ConfirmChoice::Secondary));
    let secondary_btn = if matches!(confirm, WindowConfirm::UnsavedEditor { .. }) {
        secondary_btn.style(danger_button)
    } else {
        secondary_btn.style(secondary_button)
    };
    let card = container(
        column![
            text(title).size(17).font(FONT_UI_BOLD).color(TEXT_PRIMARY),
            space().height(8),
            text(body).size(13).color(TEXT_SECONDARY),
            space().height(18),
            row![
                button(text("Cancel").size(13))
                    .padding([8, 14])
                    .style(secondary_button)
                    .on_press(Message::WindowConfirm(wid, ConfirmChoice::Cancel)),
                space().width(Length::Fill),
                secondary_btn,
                space().width(8),
                button(text(primary).size(13))
                    .padding([8, 14])
                    .style(brand_button)
                    .on_press(Message::WindowConfirm(wid, ConfirmChoice::Primary)),
            ],
        ]
        .width(Length::Fill),
    )
    .width(Length::Fixed(460.0))
    .padding(22)
    .style(modal_card);
    // The backdrop swallows clicks so nothing underneath can be pressed.
    mouse_area(
        container(card)
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(iced::alignment::Horizontal::Center)
            .align_y(iced::alignment::Vertical::Center)
            .style(modal_backdrop),
    )
    .on_press(Message::UserActivity)
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsaved_question_says_what_would_be_lost() {
        let (title, body, primary, secondary) =
            window_confirm_text(&WindowConfirm::UnsavedEditor {
                path: "/etc/nginx/nginx.conf".to_string(),
                then: EditorFollowUp::Quit,
            });
        assert_eq!(title, "Unsaved changes");
        assert!(body.contains("/etc/nginx/nginx.conf"));
        assert!(body.contains("Quitting Glyph"));
        assert_eq!((primary, secondary), ("Save", "Discard changes"));
        let (_, body, primary, secondary) = window_confirm_text(&WindowConfirm::OverwriteLocal {
            remote_path: "/srv/a.txt".to_string(),
            local_path: PathBuf::from("a.txt"),
        });
        assert!(body.contains("already exists"));
        assert_eq!((primary, secondary), ("Replace", "Keep both"));
    }

    #[test]
    fn unsaved_question_names_each_follow_up() {
        let body = |then| {
            window_confirm_text(&WindowConfirm::UnsavedEditor {
                path: "f".to_string(),
                then,
            })
            .1
        };
        assert!(body(EditorFollowUp::CloseEditor).contains("Closing the file"));
        assert!(body(EditorFollowUp::CloseWindow).contains("Closing this window"));
        assert!(body(EditorFollowUp::Quit).contains("Quitting Glyph"));
    }
}
