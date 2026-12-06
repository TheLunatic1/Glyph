//! The command palette (its entries, keyboard navigation and actions) and the
//! quick terminal windows it opens: local shell, serial/UART and Telnet.

use crate::app::{
    app_bus_sender, clipboard_get, clipboard_set, display_server_name, server_window_settings,
    BusEvent, GlyphApp, Message,
};
use crate::ui::host_modals::{HostImportModalState, HostModal, IdentitiesModalState};
use crate::ui::lock_screen::LockScreenState;
use crate::ui::manager::ManagerMsg;
use crate::ui::modals::SettingsTab;
use crate::ui::palette::{filtered_indices, PaletteAction, PaletteItem, PaletteMsg};
use crate::ui::quick_terminal::{
    QuickProtocol, QuickTerminalMsg, QuickTerminalState, QuickTransport,
};
use glyph_core::local_pty::{LocalPtyEvent, LocalPtySession};
use glyph_core::serial::{list_serial_ports, SerialConfig, SerialEvent, SerialSession};
use glyph_core::telnet::{TelnetEvent, TelnetSession};
use glyph_terminal::{export_plain_log, SessionRecorder, TerminalEvent};
use iced::window;

impl GlyphApp {
    pub(crate) fn rebuild_palette(&mut self) {
        let mut items = Vec::new();
        for (&wid, srv) in &self.server_windows {
            items.push(PaletteItem {
                title: format!("Active: {}", display_server_name(&srv.server)),
                subtitle: self.endpoint(&srv.server),
                badge: "Window".to_string(),
                action: PaletteAction::FocusServerWindow(wid),
            });
        }
        for s in &self.servers {
            items.push(PaletteItem {
                title: display_server_name(s),
                // Inherited user, port and tags, so that searching the palette
                // for a group's tag finds the group's hosts.
                subtitle: format!(
                    "{} {}",
                    self.endpoint(s),
                    crate::ui::inherit::effective_tags(s, &self.groups).join(" ")
                ),
                badge: "SSH Host".to_string(),
                action: PaletteAction::ConnectServer(s.id.clone()),
            });
        }
        items.push(PaletteItem {
            title: "Filter: All Hosts".to_string(),
            subtitle: "Clear group filter and show every saved server".to_string(),
            badge: "Group".to_string(),
            action: PaletteAction::FilterGroup(None),
        });
        for g in &self.groups {
            items.push(PaletteItem {
                title: format!("Group: {}", g.name),
                subtitle: g.tags.join(", "),
                badge: "Group".to_string(),
                action: PaletteAction::FilterGroup(Some(g.id.clone())),
            });
        }
        items.push(PaletteItem {
            title: "New Local Terminal".to_string(),
            subtitle: "Open native interactive local shell (PowerShell / Bash)".to_string(),
            badge: "Quick Launch".to_string(),
            action: PaletteAction::OpenLocalTerminal,
        });
        items.push(PaletteItem {
            title: "Open Terminal Mode (TUI)".to_string(),
            subtitle: "Launch interactive Glyph Terminal UI (glyph-cli) in a console window"
                .to_string(),
            badge: "Quick Launch".to_string(),
            action: PaletteAction::OpenTerminalTui,
        });
        items.push(PaletteItem {
            title: "Serial / UART Console".to_string(),
            subtitle: "Connect to COM / ttyUSB / ttyACM hardware console".to_string(),
            badge: "Quick Launch".to_string(),
            action: PaletteAction::OpenSerial,
        });
        items.push(PaletteItem {
            title: "Telnet Client".to_string(),
            subtitle: "Open raw RFC-854 Telnet session".to_string(),
            badge: "Quick Launch".to_string(),
            action: PaletteAction::OpenTelnet,
        });
        items.push(PaletteItem {
            title: "Manage Reusable Identities".to_string(),
            subtitle: "Shared credentials & keys inherited by hosts or groups".to_string(),
            badge: "Vault".to_string(),
            action: PaletteAction::OpenIdentities,
        });
        items.push(PaletteItem {
            title: "Manage SSH Keys".to_string(),
            subtitle: "Generate, import, and deploy keys via ssh-copy-id".to_string(),
            badge: "Vault".to_string(),
            action: PaletteAction::OpenSshKeys,
        });
        items.push(PaletteItem {
            title: "Import / Export Hosts".to_string(),
            subtitle: "OpenSSH ~/.ssh/config, PuTTY .reg, CSV, DigitalOcean, Hetzner, Tailscale"
                .to_string(),
            badge: "Import".to_string(),
            action: PaletteAction::OpenHostImport,
        });
        items.push(PaletteItem {
            title: "Settings: E2EE Vault Sync".to_string(),
            subtitle: "Encrypted sync to a local folder or a WebDAV server".to_string(),
            badge: "Sync".to_string(),
            action: PaletteAction::OpenSyncSettings,
        });
        items.push(PaletteItem {
            title: "Settings & Security".to_string(),
            subtitle: "MCP integrations, App Lock, Highlight Rules, Updates".to_string(),
            badge: "Settings".to_string(),
            action: PaletteAction::OpenSettings,
        });
        items.push(PaletteItem {
            title: "Open Activity Logs".to_string(),
            subtitle: "Inspect live success, info, warning, and error events (Ctrl+Shift+L)"
                .to_string(),
            badge: "Logs".to_string(),
            action: PaletteAction::OpenLogs,
        });
        if self.app_lock_cfg.enabled {
            items.push(PaletteItem {
                title: "Lock Glyph Now".to_string(),
                subtitle: "Hide every window behind the app lock passcode screen".to_string(),
                badge: "Security".to_string(),
                action: PaletteAction::LockVault,
            });
        }
        self.palette.items = items;
    }

    pub(crate) fn handle_palette_msg(&mut self, msg: PaletteMsg) -> iced::Task<Message> {
        match msg {
            PaletteMsg::Noop => iced::Task::none(),
            PaletteMsg::Close => {
                self.palette.open = false;
                self.palette.query.clear();
                self.palette.selected_idx = 0;
                iced::Task::none()
            }
            PaletteMsg::QueryChanged(q) => {
                self.palette.query = q;
                self.palette.selected_idx = 0;
                iced::Task::none()
            }
            PaletteMsg::ActivateSelected => {
                let idx = self.palette.selected_idx;
                self.activate_palette_pos(idx)
            }
            PaletteMsg::ActivateIndex(pos) => self.activate_palette_pos(pos),
        }
    }

    pub(crate) fn handle_palette_nav(&mut self, down: bool) {
        if !self.palette.open {
            return;
        }
        let len = filtered_indices(&self.palette).len();
        self.palette.selected_idx = crate::app::palette_step(self.palette.selected_idx, len, down);
    }

    fn activate_palette_pos(&mut self, pos: usize) -> iced::Task<Message> {
        let matches = filtered_indices(&self.palette);
        let Some(&item_idx) = matches.get(pos) else {
            return iced::Task::none();
        };
        let action = self.palette.items[item_idx].action.clone();
        self.palette.open = false;
        self.palette.query.clear();
        self.palette.selected_idx = 0;

        match action {
            PaletteAction::ConnectServer(sid) => self.start_connect(sid),
            PaletteAction::FocusServerWindow(wid) => self.reveal_server_window(wid),
            PaletteAction::FilterGroup(gid) => {
                self.selected_group_filter = gid;
                self.show_manager_window()
            }
            PaletteAction::OpenLocalTerminal => self.open_quick_terminal(QuickProtocol::LocalShell),
            PaletteAction::OpenTerminalTui => self.handle_manager_msg(ManagerMsg::OpenTerminalTui),
            PaletteAction::OpenSerial => self.open_quick_terminal(QuickProtocol::Serial),
            PaletteAction::OpenTelnet => self.open_quick_terminal(QuickProtocol::Telnet),
            PaletteAction::OpenIdentities => {
                self.host_modal_window = self.manager_window;
                self.host_modal = Some(HostModal::Identities(IdentitiesModalState::default()));
                self.show_manager_window()
            }
            PaletteAction::OpenSshKeys => {
                let task = self.show_manager_window();
                let _ = self.handle_manager_msg(ManagerMsg::OpenSshKeysModal);
                task
            }
            PaletteAction::OpenHostImport => {
                self.host_modal_window = self.manager_window;
                self.host_modal = Some(HostModal::ImportHosts(HostImportModalState::default()));
                self.show_manager_window()
            }
            PaletteAction::OpenSettings => {
                self.open_settings_modal_tab(SettingsTab::Interface);
                self.show_manager_window()
            }
            PaletteAction::OpenSyncSettings => {
                self.open_settings_modal_tab(SettingsTab::Sync);
                self.show_manager_window()
            }
            PaletteAction::OpenLogs => {
                self.logger.open_panel();
                iced::Task::none()
            }
            PaletteAction::LockVault => {
                self.locked = true;
                self.lock_screen = LockScreenState::default();
                iced::Task::none()
            }
        }
    }

    pub(crate) fn open_quick_terminal(&mut self, protocol: QuickProtocol) -> iced::Task<Message> {
        let (wid, open_task) = window::open(server_window_settings());
        let mut st = QuickTerminalState::new(protocol);

        if protocol == QuickProtocol::LocalShell {
            match LocalPtySession::spawn(st.cols, st.rows, None) {
                Ok((handle, mut rx)) => {
                    st.transport = QuickTransport::Local(handle);
                    let bus = app_bus_sender();
                    tokio::spawn(async move {
                        while let Some(ev) = rx.recv().await {
                            match ev {
                                LocalPtyEvent::Data(bytes) => {
                                    let _ = bus.send(BusEvent::QuickTerminalData(wid, bytes));
                                }
                                LocalPtyEvent::Closed(reason) => {
                                    let _ = bus.send(BusEvent::QuickTerminalClosed(wid, reason));
                                    break;
                                }
                            }
                        }
                    });
                }
                Err(e) => {
                    st.error = Some(format!("Failed to launch local shell: {e}"));
                }
            }
        }

        self.quick_windows.insert(wid, st);
        iced::Task::batch([open_task.discard(), window::gain_focus(wid)])
    }

    pub(crate) fn handle_quick_terminal_msg(
        &mut self,
        wid: window::Id,
        msg: QuickTerminalMsg,
    ) -> iced::Task<Message> {
        match msg {
            QuickTerminalMsg::StartDrag => return window::drag(wid),
            QuickTerminalMsg::MinimizeWindow => return window::minimize(wid, true),
            QuickTerminalMsg::MaximizeWindow => return window::toggle_maximize(wid),
            QuickTerminalMsg::CloseWindow => return self.handle_window_close(wid),
            _ => {}
        }

        let Some(qt) = self.quick_windows.get_mut(&wid) else {
            return iced::Task::none();
        };

        match msg {
            QuickTerminalMsg::SelectTheme(t) => qt.theme = t,
            QuickTerminalMsg::FontSmaller => qt.font_size = (qt.font_size - 1.0).max(10.0),
            QuickTerminalMsg::FontLarger => qt.font_size = (qt.font_size + 1.0).min(26.0),
            QuickTerminalMsg::ToggleHighlights => qt.highlights_enabled = !qt.highlights_enabled,
            QuickTerminalMsg::ToggleRecording => {
                if qt.recorder.is_some() {
                    let path = qt
                        .recorder
                        .take()
                        .map(|r| r.path().display().to_string())
                        .unwrap_or_default();
                    qt.status = Some(format!("Saved .cast recording: {path}"));
                } else {
                    match SessionRecorder::start(
                        &qt.title(),
                        u32::from(qt.cols),
                        u32::from(qt.rows),
                    ) {
                        Ok(rec) => {
                            let path = rec.path().display().to_string();
                            qt.recorder = Some(rec);
                            qt.error = None;
                            qt.status = Some(format!("Recording asciinema .cast -> {path}"));
                        }
                        Err(e) => qt.error = Some(format!("Recording failed: {e}")),
                    }
                }
            }
            QuickTerminalMsg::ExportPlainLog => {
                let txt = qt.emulator.all_text();
                match export_plain_log(&qt.title(), &txt) {
                    Ok(path) => {
                        qt.error = None;
                        qt.status = Some(format!("Exported plain log -> {}", path.display()));
                    }
                    Err(e) => qt.error = Some(format!("Log export failed: {e}")),
                }
            }
            QuickTerminalMsg::ToggleSearch => {
                qt.show_search = !qt.show_search;
                if !qt.show_search {
                    qt.search_text.clear();
                    qt.emulator.clear_search();
                }
            }
            QuickTerminalMsg::SearchInput(q) => {
                qt.search_text = q.clone();
                if q.is_empty() {
                    qt.emulator.clear_search();
                } else {
                    qt.emulator.search(&q, false);
                }
            }
            QuickTerminalMsg::SearchNext => {
                if !qt.search_text.is_empty() {
                    qt.emulator.search(&qt.search_text, true);
                }
            }
            QuickTerminalMsg::SearchPrev => {
                if !qt.search_text.is_empty() {
                    qt.emulator.search(&qt.search_text, false);
                }
            }
            QuickTerminalMsg::ClearScreen => qt.emulator.clear(),
            QuickTerminalMsg::ReconnectLocal => {
                qt.transport.close();
                qt.transport = QuickTransport::Disconnected;
                qt.error = None;
                match LocalPtySession::spawn(qt.cols, qt.rows, None) {
                    Ok((handle, mut rx)) => {
                        qt.transport = QuickTransport::Local(handle);
                        let bus = app_bus_sender();
                        tokio::spawn(async move {
                            while let Some(ev) = rx.recv().await {
                                match ev {
                                    LocalPtyEvent::Data(bytes) => {
                                        let _ = bus.send(BusEvent::QuickTerminalData(wid, bytes));
                                    }
                                    LocalPtyEvent::Closed(reason) => {
                                        let _ =
                                            bus.send(BusEvent::QuickTerminalClosed(wid, reason));
                                        break;
                                    }
                                }
                            }
                        });
                    }
                    Err(e) => qt.error = Some(format!("Restart failed: {e}")),
                }
            }
            QuickTerminalMsg::RefreshSerialPorts => {
                qt.serial_ports = list_serial_ports();
                if qt.serial_port_input.is_empty() {
                    if let Some(first) = qt.serial_ports.first() {
                        qt.serial_port_input = first.name.clone();
                    }
                }
            }
            QuickTerminalMsg::SelectSerialPort(p) => qt.serial_port_input = p.name,
            QuickTerminalMsg::SerialPortInput(v) => qt.serial_port_input = v,
            QuickTerminalMsg::SelectBaud(b) => qt.serial_baud = b,
            QuickTerminalMsg::SelectDataBits(b) => qt.serial_data_bits = b,
            QuickTerminalMsg::SelectParity(p) => qt.serial_parity = p,
            QuickTerminalMsg::SelectStopBits(s) => qt.serial_stop_bits = s,
            QuickTerminalMsg::ConnectSerial => {
                qt.transport.close();
                qt.transport = QuickTransport::Disconnected;
                let cfg = SerialConfig {
                    port_name: qt.serial_port_input.clone(),
                    baud_rate: qt.serial_baud,
                    data_bits: qt.serial_data_bits,
                    parity: qt.serial_parity.clone(),
                    stop_bits: qt.serial_stop_bits,
                };
                match SerialSession::open(&cfg) {
                    Ok((handle, mut rx)) => {
                        qt.transport = QuickTransport::Serial(handle);
                        qt.error = None;
                        qt.status = Some(format!(
                            "Connected {} @ {} baud",
                            cfg.port_name, cfg.baud_rate
                        ));
                        let bus = app_bus_sender();
                        tokio::spawn(async move {
                            while let Some(ev) = rx.recv().await {
                                match ev {
                                    SerialEvent::Data(bytes) => {
                                        let _ = bus.send(BusEvent::QuickTerminalData(wid, bytes));
                                    }
                                    SerialEvent::Closed(reason) => {
                                        let _ =
                                            bus.send(BusEvent::QuickTerminalClosed(wid, reason));
                                        break;
                                    }
                                }
                            }
                        });
                    }
                    Err(e) => qt.error = Some(e.to_string()),
                }
            }
            QuickTerminalMsg::TelnetHostInput(v) => qt.telnet_host = v,
            QuickTerminalMsg::TelnetPortInput(v) => qt.telnet_port = v,
            QuickTerminalMsg::ConnectTelnet => {
                let port: u16 = match qt.telnet_port.trim().parse() {
                    Ok(p) if p > 0 => p,
                    _ => {
                        qt.error = Some("Enter a valid Telnet port (1-65535).".to_string());
                        return iced::Task::none();
                    }
                };
                let host = qt.telnet_host.trim().to_string();
                let cols = qt.cols;
                let rows = qt.rows;
                qt.transport.close();
                qt.transport = QuickTransport::Disconnected;
                qt.error = None;
                qt.status = Some(format!("Connecting via Telnet to {host}:{port}..."));
                tokio::spawn(async move {
                    let bus = app_bus_sender();
                    match TelnetSession::connect(&host, port, cols, rows).await {
                        Ok((handle, mut rx)) => {
                            let bus_d = bus.clone();
                            tokio::spawn(async move {
                                while let Some(ev) = rx.recv().await {
                                    match ev {
                                        TelnetEvent::Data(bytes) => {
                                            let _ =
                                                bus_d.send(BusEvent::QuickTerminalData(wid, bytes));
                                        }
                                        TelnetEvent::Closed(reason) => {
                                            let _ = bus_d.send(BusEvent::QuickTerminalClosed(
                                                wid,
                                                Some(reason),
                                            ));
                                            break;
                                        }
                                    }
                                }
                            });
                            let _ = bus.send(BusEvent::QuickTelnetConnected(wid, Ok(handle)));
                        }
                        Err(e) => {
                            let _ =
                                bus.send(BusEvent::QuickTelnetConnected(wid, Err(e.to_string())));
                        }
                    }
                });
            }
            QuickTerminalMsg::DisconnectTransport => {
                qt.transport.close();
                qt.transport = QuickTransport::Disconnected;
                qt.status = Some("Disconnected".to_string());
            }
            QuickTerminalMsg::CanvasAction(ev) => match ev {
                TerminalEvent::Input(bytes) => {
                    qt.emulator.clear_selection();
                    qt.transport.write(bytes);
                }
                TerminalEvent::MouseInput(bytes) => {
                    qt.focused = true;
                    qt.transport.write(bytes);
                }
                TerminalEvent::MouseMotion(bytes) => qt.transport.write(bytes),
                TerminalEvent::Resized { cols, rows } => {
                    if qt.emulator.resize(cols, rows) {
                        qt.cols = cols as u16;
                        qt.rows = rows as u16;
                        qt.transport.resize(qt.cols, qt.rows);
                        if let Some(rec) = &mut qt.recorder {
                            rec.record_resize(u32::from(qt.cols), u32::from(qt.rows));
                        }
                    }
                }
                TerminalEvent::CopyText(txt) => {
                    clipboard_set(txt);
                    qt.emulator.clear_selection();
                }
                TerminalEvent::PasteRequested => {
                    if let Some(txt) = clipboard_get() {
                        qt.transport.write(qt.emulator.paste_bytes(&txt));
                    }
                }
                TerminalEvent::ToggleSearch => qt.show_search = !qt.show_search,
                TerminalEvent::FocusRequested => qt.focused = true,
                TerminalEvent::StartSelection { col, row, kind } => {
                    qt.focused = true;
                    qt.emulator.start_selection_with(kind, col, row);
                }
                TerminalEvent::UpdateSelection { col, row } => {
                    qt.emulator.update_selection(col, row)
                }
                TerminalEvent::WheelScroll(delta) => qt.emulator.scroll_display(delta),
            },
            QuickTerminalMsg::StartDrag
            | QuickTerminalMsg::MinimizeWindow
            | QuickTerminalMsg::MaximizeWindow
            | QuickTerminalMsg::CloseWindow => {}
        }

        iced::Task::none()
    }
}
