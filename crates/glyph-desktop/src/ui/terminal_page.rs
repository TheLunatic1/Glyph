use crate::theme::{
    brand_button, dark_800_bg, dark_card, dark_input, dark_pick_list, dark_scrollable,
    ghost_icon_button, rgba, secondary_button, BRAND_300, BRAND_400, BRAND_500, DARK_600, DARK_700,
    DARK_800, DARK_900, FONT_MONO, FONT_MONO_BOLD, RED_400, TEXT_LIGHT, TEXT_MUTED, TEXT_SECONDARY,
};
use crate::ui::hint::tip;
use crate::ui::icons;
use glyph_core::models::{CommandSnippet, SecretSummary};
use glyph_core::ssh::{ShellHandle, SshSession};
use glyph_terminal::{
    CompiledHighlightRule, SessionRecorder, TerminalCanvas, TerminalEmulator, TerminalEvent,
    TerminalThemeId,
};
use iced::widget::{
    button, canvas, column, container, mouse_area, pick_list, row, scrollable, space, stack, text,
    text_input,
};
use iced::{alignment, Border, Element, Length};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BroadcastMode {
    #[default]
    Off,
    Tabs,
    AllWindows,
}

impl BroadcastMode {
    /// Every mode, in the order the picker lists them.
    pub const ALL: [BroadcastMode; 3] = [Self::Off, Self::Tabs, Self::AllWindows];

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Broadcast: Off",
            Self::Tabs => "Broadcast: Tabs",
            Self::AllWindows => "Broadcast: All Windows",
        }
    }
}

impl std::fmt::Display for BroadcastMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// Id of the first shell tab of every server window.
pub const MAIN_TAB_ID: &str = "tab-main";
/// Id of the read-only tab that shows what an agent ran.
pub const AGENT_TAB_ID: &str = "tab-agent";

/// A paste that waits for the user's confirmation because it would run
/// commands as soon as it arrives, or reach more than one terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingPaste {
    pub tab_id: String,
    pub text: String,
}

/// Why a paste needs a confirmation, if it does. `bracketed` is whether the
/// program in the terminal asked for bracketed paste (it then receives the text
/// as one block instead of running it line by line).
pub fn paste_warning(text: &str, bracketed: bool, broadcast: BroadcastMode) -> Option<String> {
    let lines = text.trim_end_matches(['\r', '\n']).lines().count();
    let multi_line = lines > 1 || text.ends_with('\n') || text.ends_with('\r');
    let target = match broadcast {
        BroadcastMode::Off => "",
        BroadcastMode::Tabs => " into every tab of this window",
        BroadcastMode::AllWindows => " into every open server window",
    };
    if multi_line && !bracketed {
        Some(format!(
            "Paste {lines} line(s){target}? Each line is run as soon as it arrives."
        ))
    } else if multi_line && broadcast != BroadcastMode::Off {
        Some(format!("Paste {lines} line(s){target}?"))
    } else {
        None
    }
}

/// What clicking a tab in the tab bar does. With a split, clicking either
/// visible tab only moves the keyboard focus; clicking a third tab replaces the
/// pane that has the focus. The two panes never show the same tab.
/// Returns `(active, split, focused)`.
pub fn select_tab(
    active: &str,
    split: Option<&str>,
    focused: &str,
    clicked: &str,
) -> (String, Option<String>, String) {
    match split {
        Some(split_id) if clicked == split_id || clicked == active => (
            active.to_string(),
            Some(split_id.to_string()),
            clicked.to_string(),
        ),
        Some(split_id) if focused == split_id => (
            active.to_string(),
            Some(clicked.to_string()),
            clicked.to_string(),
        ),
        Some(split_id) => (
            clicked.to_string(),
            Some(split_id.to_string()),
            clicked.to_string(),
        ),
        None => (clicked.to_string(), None, clicked.to_string()),
    }
}

#[derive(Debug, Clone)]
pub enum TerminalPageMsg {
    NewTab,
    SelectTab(String),
    CloseTab(String),
    ToggleSplit,
    SelectTheme(TerminalThemeId),
    FontSmaller,
    FontLarger,
    ToggleSearch,
    SearchInput(String),
    SearchNext,
    SearchPrev,
    ClearActive,
    ToggleSnippets,
    ToggleSecrets,
    /// Closes the snippet and secret menus.
    CloseMenus,
    SetBroadcast(BroadcastMode),
    ConfirmPaste,
    CancelPaste,
    DismissNotice,
    ToggleRecording,
    ToggleHighlights,
    ExportPlainLog,
    RunSnippet(String),
    InjectSecret(String),
    CanvasAction(String, TerminalEvent),
}

pub struct TerminalTab {
    pub id: String,
    pub title: String,
    pub emulator: TerminalEmulator,
    pub shell: Option<ShellHandle>,
}

pub struct TerminalPageState {
    pub tabs: Vec<TerminalTab>,
    pub active_tab_id: String,
    pub split_tab_id: Option<String>,
    pub focused_tab_id: String,
    pub font_size: f32,
    pub theme: TerminalThemeId,
    pub show_search: bool,
    pub search_text: String,
    pub show_snippets: bool,
    pub show_secrets: bool,
    pub broadcast_mode: BroadcastMode,
    pub highlights_enabled: bool,
    pub recorders: std::collections::HashMap<String, SessionRecorder>,
    pub startup_sent: bool,
    pub notice: Option<String>,
    /// True while a text box of this page (the find box) has the keyboard, so
    /// the terminal must not also act on the keys.
    pub keys_elsewhere: bool,
    pub pending_paste: Option<PendingPaste>,
    tab_counter: usize,
}

impl Default for TerminalPageState {
    fn default() -> Self {
        let first_id = MAIN_TAB_ID.to_string();
        Self {
            tabs: vec![TerminalTab {
                id: first_id.clone(),
                title: "Terminal 1".to_string(),
                emulator: TerminalEmulator::new(100, 30),
                shell: None,
            }],
            active_tab_id: first_id.clone(),
            split_tab_id: None,
            focused_tab_id: first_id,
            font_size: 14.0,
            theme: TerminalThemeId::GlyphDefault,
            show_search: false,
            search_text: String::new(),
            show_snippets: false,
            show_secrets: false,
            broadcast_mode: BroadcastMode::Off,
            highlights_enabled: true,
            recorders: std::collections::HashMap::new(),
            startup_sent: false,
            notice: None,
            keys_elsewhere: false,
            pending_paste: None,
            tab_counter: 1,
        }
    }
}

impl TerminalPageState {
    /// The tab that toolbar actions (Record, Export, Clear, Find) work on: the
    /// pane that has the keyboard focus when it is visible, else the main pane.
    pub fn target_tab_id(&self) -> String {
        let visible = self.focused_tab_id == self.active_tab_id
            || self.split_tab_id.as_deref() == Some(self.focused_tab_id.as_str());
        if visible && self.tabs.iter().any(|t| t.id == self.focused_tab_id) {
            self.focused_tab_id.clone()
        } else {
            self.active_tab_id.clone()
        }
    }

    /// Closes the find box and clears its matches in every tab.
    pub fn close_search(&mut self) {
        self.show_search = false;
        self.keys_elsewhere = false;
        self.search_text.clear();
        for tab in &mut self.tabs {
            tab.emulator.clear_search();
        }
    }

    /// Escape: drops the innermost open thing. False when nothing was open.
    pub fn close_innermost(&mut self) -> bool {
        if self.pending_paste.take().is_some() {
            return true;
        }
        if self.show_snippets || self.show_secrets {
            self.show_snippets = false;
            self.show_secrets = false;
            return true;
        }
        // Escape is also a key programs in the terminal use: the find box takes
        // it only while it has the keyboard.
        if self.show_search && self.keys_elsewhere {
            self.close_search();
            return true;
        }
        false
    }

    /// Removes a tab and repairs the pane assignments. Returns false when it is
    /// the last tab, which cannot be closed.
    pub fn remove_tab(&mut self, tab_id: &str) -> bool {
        if self.tabs.len() <= 1 || !self.tabs.iter().any(|t| t.id == tab_id) {
            return false;
        }
        self.tabs.retain(|t| t.id != tab_id);
        // Dropping the recorder finishes its file.
        self.recorders.remove(tab_id);
        if self
            .pending_paste
            .as_ref()
            .is_some_and(|p| p.tab_id == tab_id)
        {
            self.pending_paste = None;
        }
        if self.split_tab_id.as_deref() == Some(tab_id) {
            self.split_tab_id = None;
        }
        if self.active_tab_id == tab_id {
            // The other pane of a split becomes the single pane.
            self.active_tab_id = match self.split_tab_id.take() {
                Some(split) => split,
                None => self.tabs.first().map(|t| t.id.clone()).unwrap_or_default(),
            };
        }
        let focus_visible = self.focused_tab_id == self.active_tab_id
            || self.split_tab_id.as_deref() == Some(self.focused_tab_id.as_str());
        if !focus_visible {
            self.focused_tab_id = self.active_tab_id.clone();
        }
        true
    }

    pub fn select_tab(&mut self, tab_id: &str) {
        if !self.tabs.iter().any(|t| t.id == tab_id) {
            return;
        }
        let (active, split, focused) = select_tab(
            &self.active_tab_id,
            self.split_tab_id.as_deref(),
            &self.focused_tab_id,
            tab_id,
        );
        self.active_tab_id = active;
        self.split_tab_id = split;
        self.focused_tab_id = focused;
        self.keys_elsewhere = false;
    }

    pub fn add_tab(&mut self) -> String {
        self.tab_counter += 1;
        let id = format!("tab-{}", self.tab_counter);
        let title = format!("Terminal {}", self.tab_counter);
        self.tabs.push(TerminalTab {
            id: id.clone(),
            title,
            emulator: TerminalEmulator::new(100, 30),
            shell: None,
        });
        self.active_tab_id = id.clone();
        self.focused_tab_id = id.clone();
        id
    }

    /// Feeds output from the session into the tab's emulator and sends the emulator's
    /// answers to terminal queries (cursor position, device attributes, colours) back to
    /// the same shell.
    pub fn feed_output(&mut self, tab_id: &str, bytes: &[u8]) {
        let theme = self.theme;
        if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab_id) {
            tab.emulator.set_theme(theme);
            let replies = tab.emulator.feed_remote(bytes);
            if !replies.is_empty() {
                if let Some(shell) = &tab.shell {
                    shell.write(replies);
                }
            }
        }
    }

    /// Ids of the tabs backed by a remote shell (every tab but the agent's log).
    pub fn shell_tab_ids(&self) -> Vec<String> {
        self.tabs
            .iter()
            .filter(|t| t.id != AGENT_TAB_ID)
            .map(|t| t.id.clone())
            .collect()
    }

    pub fn mark_closed(&mut self, tab_id: &str) {
        if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab_id) {
            tab.shell = None;
            tab.emulator
                .feed_bytes(b"\r\n\x1b[33m[Session closed]\x1b[0m\r\n");
        }
    }

    pub fn active_tab_mut(&mut self) -> Option<&mut TerminalTab> {
        let target = self.target_tab_id();
        self.tabs.iter_mut().find(|t| t.id == target)
    }

    pub fn resize_pane(&mut self, tab_id: &str, cols: usize, rows: usize) {
        if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab_id) {
            if tab.emulator.resize(cols, rows) {
                if let Some(shell) = &tab.shell {
                    shell.resize(cols as u32, rows as u32);
                }
                if let Some(rec) = self.recorders.get_mut(tab_id) {
                    rec.record_resize(cols as u32, rows as u32);
                }
            }
        }
    }

    pub fn send_input(&self, tab_id: &str, bytes: Vec<u8>) {
        if let Some(tab) = self.tabs.iter().find(|t| t.id == tab_id) {
            if let Some(shell) = &tab.shell {
                shell.write(bytes);
            }
        }
    }

    pub fn set_shell(&mut self, tab_id: &str, shell: ShellHandle) {
        if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab_id) {
            let cols = tab.emulator.cols() as u32;
            let rows = tab.emulator.rows() as u32;
            shell.resize(cols, rows);
            tab.shell = Some(shell);
        }
    }

    pub fn ensure_agent_tab(&mut self) -> &mut TerminalTab {
        if !self.tabs.iter().any(|t| t.id == AGENT_TAB_ID) {
            let mut emu = TerminalEmulator::new(100, 30);
            emu.feed_bytes(b"\x1b[36m[MCP Agent Terminal]\x1b[0m\r\n");
            self.tabs.push(TerminalTab {
                id: AGENT_TAB_ID.to_string(),
                title: "AI Agent".to_string(),
                emulator: emu,
                shell: None,
            });
            // Shown once, when the agent first acts. Later output is appended without
            // pulling the user away from the tab they are working in.
            self.active_tab_id = AGENT_TAB_ID.to_string();
            self.focused_tab_id = AGENT_TAB_ID.to_string();
        }
        self.tabs
            .iter_mut()
            .find(|t| t.id == AGENT_TAB_ID)
            .expect("agent tab just inserted")
    }

    pub fn append_agent_command(&mut self, command: &str) {
        let tab = self.ensure_agent_tab();
        let formatted = format!("\r\n\x1b[36m[MCP Agent]\x1b[0m \x1b[33m$ {command}\x1b[0m\r\n");
        tab.emulator.feed_bytes(formatted.as_bytes());
    }

    pub fn append_agent_output(&mut self, output: &str) {
        let tab = self.ensure_agent_tab();
        let normalized = output.replace("\r\n", "\n").replace('\n', "\r\n");
        let mut bytes = normalized.into_bytes();
        if !bytes.ends_with(b"\n") {
            bytes.extend_from_slice(b"\r\n");
        }
        tab.emulator.feed_bytes(&bytes);
    }
}

pub fn view<'a>(
    state: &'a TerminalPageState,
    snippets: &'a [CommandSnippet],
    secrets: &'a [SecretSummary],
    highlight_rules: &'a [CompiledHighlightRule],
    keyboard_blocked: bool,
) -> Element<'a, TerminalPageMsg> {
    let palette = state.theme.palette();
    let bg_color = palette.background;
    // The terminal acts on keys only while nothing else in the window owns them.
    let terminal_has_keys =
        !keyboard_blocked && !state.keys_elsewhere && state.pending_paste.is_none();
    let target_tab = state.target_tab_id();

    // ── Row 1 Toolbar (Horizontally Scrollable, Zero Clipping/Overlap) ─────────
    let snippets_btn = button(
        row![
            icons::zap(14.0, TEXT_LIGHT),
            text("Snippets").size(12).color(TEXT_LIGHT),
            icons::chevron_down(14.0, TEXT_SECONDARY),
        ]
        .spacing(5)
        .align_y(alignment::Vertical::Center),
    )
    .padding([5, 10])
    .style(secondary_button)
    .on_press(TerminalPageMsg::ToggleSnippets);

    let secrets_btn = button(
        row![
            icons::lock(14.0, TEXT_LIGHT),
            text("Secrets").size(12).color(TEXT_LIGHT),
            icons::chevron_down(14.0, TEXT_SECONDARY),
        ]
        .spacing(5)
        .align_y(alignment::Vertical::Center),
    )
    .padding([5, 10])
    .style(secondary_button)
    .on_press(TerminalPageMsg::ToggleSecrets);

    let bcast_color = match state.broadcast_mode {
        BroadcastMode::Off => TEXT_SECONDARY,
        BroadcastMode::Tabs => crate::theme::YELLOW_400,
        BroadcastMode::AllWindows => RED_400,
    };
    // A picker, so that Off is always one choice away and "All Windows" is
    // never passed through on the way to it.
    let bcast_btn = row![
        icons::radio(14.0, bcast_color),
        pick_list(
            BroadcastMode::ALL.as_slice(),
            Some(state.broadcast_mode),
            TerminalPageMsg::SetBroadcast,
        )
        .text_size(12)
        .padding([4, 8])
        .width(Length::Fixed(190.0))
        .style(dark_pick_list),
    ]
    .spacing(5)
    .align_y(alignment::Vertical::Center);

    let is_recording = state.recorders.contains_key(&target_tab);
    let rec_btn = button(
        row![
            icons::circle_dot(
                14.0,
                if is_recording {
                    RED_400
                } else {
                    TEXT_SECONDARY
                }
            ),
            text(if is_recording { "Rec .cast" } else { "Record" })
                .size(12)
                .color(if is_recording { RED_400 } else { TEXT_LIGHT }),
        ]
        .spacing(5)
        .align_y(alignment::Vertical::Center),
    )
    .padding([5, 10])
    .style(if is_recording {
        crate::theme::danger_ghost_button
    } else {
        secondary_button
    })
    .on_press(TerminalPageMsg::ToggleRecording);

    let hl_btn = button(
        row![
            icons::highlighter(
                14.0,
                if state.highlights_enabled {
                    iced::Color::WHITE
                } else {
                    TEXT_SECONDARY
                }
            ),
            text("Highlights")
                .size(12)
                .color(if state.highlights_enabled {
                    iced::Color::WHITE
                } else {
                    TEXT_SECONDARY
                }),
        ]
        .spacing(5)
        .align_y(alignment::Vertical::Center),
    )
    .padding([5, 10])
    .style(if state.highlights_enabled {
        brand_button
    } else {
        ghost_icon_button
    })
    .on_press(TerminalPageMsg::ToggleHighlights);

    let export_log_btn = button(
        row![
            icons::file_down(14.0, TEXT_LIGHT),
            text("Export .log").size(12).color(TEXT_LIGHT),
        ]
        .spacing(5)
        .align_y(alignment::Vertical::Center),
    )
    .padding([5, 10])
    .style(secondary_button)
    .on_press(TerminalPageMsg::ExportPlainLog);

    let split_active = state.split_tab_id.is_some();
    let split_btn = button(
        row![
            icons::columns(
                14.0,
                if split_active {
                    iced::Color::WHITE
                } else {
                    TEXT_SECONDARY
                }
            ),
            text("Split").size(12).color(if split_active {
                iced::Color::WHITE
            } else {
                TEXT_SECONDARY
            }),
        ]
        .spacing(5)
        .align_y(alignment::Vertical::Center),
    )
    .padding([5, 10])
    .style(if split_active {
        brand_button
    } else {
        ghost_icon_button
    })
    .on_press(TerminalPageMsg::ToggleSplit);

    let search_btn = tip(
        button(icons::search(
            15.0,
            if state.show_search {
                iced::Color::WHITE
            } else {
                TEXT_SECONDARY
            },
        ))
        .padding(6)
        .style(if state.show_search {
            brand_button
        } else {
            ghost_icon_button
        })
        .on_press(TerminalPageMsg::ToggleSearch),
        "Find in terminal",
    );

    let clear_btn = tip(
        button(icons::trash(15.0, RED_400))
            .padding(6)
            .style(ghost_icon_button)
            .on_press(TerminalPageMsg::ClearActive),
        "Clear the focused terminal",
    );

    let toolbar = container(
        scrollable(
            row![
                snippets_btn,
                secrets_btn,
                v_divider(),
                bcast_btn,
                rec_btn,
                hl_btn,
                export_log_btn,
                v_divider(),
                split_btn,
                search_btn,
                clear_btn,
            ]
            .spacing(6)
            .align_y(alignment::Vertical::Center),
        )
        .horizontal()
        .width(Length::Fill)
        .style(dark_scrollable),
    )
    .width(Length::Fill)
    .padding([6, 12])
    .style(|_| container::Style {
        background: Some(iced::Background::Color(DARK_800)),
        border: Border {
            color: DARK_700,
            width: 1.0,
            ..Default::default()
        },
        snap: true,
        ..Default::default()
    });

    // ── Row 2: Tabs on Left + Theme & Font Controls on Right ──────────────────
    let theme_picker = pick_list(
        TerminalThemeId::ALL.as_slice(),
        Some(state.theme),
        TerminalPageMsg::SelectTheme,
    )
    .text_size(11)
    .padding([4, 8])
    .width(Length::Fixed(130.0))
    .style(dark_pick_list);

    let font_controls = row![
        tip(
            button(icons::minus(13.0, TEXT_SECONDARY))
                .padding(4)
                .style(ghost_icon_button)
                .on_press(TerminalPageMsg::FontSmaller),
            "Smaller text",
        ),
        text(format!("{}pt", state.font_size as i32))
            .size(11)
            .font(FONT_MONO)
            .color(TEXT_SECONDARY),
        tip(
            button(icons::plus(13.0, TEXT_SECONDARY))
                .padding(4)
                .style(ghost_icon_button)
                .on_press(TerminalPageMsg::FontLarger),
            "Larger text",
        ),
    ]
    .spacing(3)
    .align_y(alignment::Vertical::Center);

    let mut tab_row = row![].spacing(6).align_y(alignment::Vertical::Center);
    for tab in &state.tabs {
        // The pane with the keyboard is drawn as the active tab; the other pane
        // of a split is drawn dimmer.
        let visible =
            state.active_tab_id == tab.id || state.split_tab_id.as_deref() == Some(tab.id.as_str());
        let is_active = visible && target_tab == tab.id;
        let is_split = visible && !is_active;
        let id_select = tab.id.clone();
        let id_close = tab.id.clone();

        let mut inner = row![text(&tab.title)
            .size(12)
            .color(if is_active || is_split {
                BRAND_300
            } else {
                TEXT_SECONDARY
            })
            .wrapping(text::Wrapping::None),]
        .spacing(6)
        .align_y(alignment::Vertical::Center);

        if state.tabs.len() > 1 {
            inner = inner.push(
                button(icons::x_close(11.0, TEXT_SECONDARY))
                    .padding(2)
                    .style(ghost_icon_button)
                    .on_press(TerminalPageMsg::CloseTab(id_close)),
            );
        }

        let tab_btn = button(inner)
            .padding([5, 10])
            .style(move |_, status| {
                let bg = if is_active {
                    rgba(BRAND_500, 0.22)
                } else if is_split {
                    rgba(BRAND_500, 0.12)
                } else if matches!(status, button::Status::Hovered) {
                    DARK_700
                } else {
                    iced::Color::TRANSPARENT
                };
                button::Style {
                    background: Some(iced::Background::Color(bg)),
                    text_color: if is_active { BRAND_300 } else { TEXT_SECONDARY },
                    border: Border {
                        color: if is_active {
                            rgba(BRAND_500, 0.45)
                        } else {
                            iced::Color::TRANSPARENT
                        },
                        width: if is_active { 1.0 } else { 0.0 },
                        radius: 6.0.into(),
                    },
                    snap: true,
                    ..Default::default()
                }
            })
            .on_press(TerminalPageMsg::SelectTab(id_select));

        tab_row = tab_row.push(tab_btn);
    }

    tab_row = tab_row.push(tip(
        button(icons::square_plus(16.0, TEXT_MUTED))
            .padding(5)
            .style(ghost_icon_button)
            .on_press(TerminalPageMsg::NewTab),
        "New terminal tab",
    ));

    let tab_bar = container(
        row![
            scrollable(tab_row)
                .horizontal()
                .width(Length::Fill)
                .style(dark_scrollable),
            v_divider(),
            icons::palette(13.0, TEXT_SECONDARY),
            theme_picker,
            font_controls,
        ]
        .spacing(8)
        .align_y(alignment::Vertical::Center),
    )
    .width(Length::Fill)
    .padding([5, 12])
    .style(|_| container::Style {
        background: Some(iced::Background::Color(DARK_900)),
        border: Border {
            color: DARK_700,
            width: 1.0,
            ..Default::default()
        },
        snap: true,
        ..Default::default()
    });

    // ── Terminal Pane(s) ──────────────────────────────────────────────────────
    let active_tab = state
        .tabs
        .iter()
        .find(|t| t.id == state.active_tab_id)
        .or_else(|| state.tabs.first());

    let primary_pane: Element<'a, TerminalPageMsg> = if let Some(tab) = active_tab {
        let tid = tab.id.clone();
        let focused = terminal_has_keys && target_tab == tab.id;
        Element::from(
            canvas(TerminalCanvas {
                emulator: &tab.emulator,
                theme: state.theme,
                font_size: state.font_size,
                font: FONT_MONO,
                bold_font: FONT_MONO_BOLD,
                italic_font: None,
                focused,
                highlight_rules,
                highlights_enabled: state.highlights_enabled,
            })
            .width(Length::Fill)
            .height(Length::Fill),
        )
        .map(move |ev| TerminalPageMsg::CanvasAction(tid.clone(), ev))
    } else {
        space().width(Length::Fill).height(Length::Fill).into()
    };

    let pane_area: Element<'a, TerminalPageMsg> = if let Some(split_id) = &state.split_tab_id {
        if let Some(split_tab) = state.tabs.iter().find(|t| &t.id == split_id) {
            let tid2 = split_tab.id.clone();
            let focused2 = terminal_has_keys && target_tab == split_tab.id;
            let secondary = Element::from(
                canvas(TerminalCanvas {
                    emulator: &split_tab.emulator,
                    theme: state.theme,
                    font_size: state.font_size,
                    font: FONT_MONO,
                    bold_font: FONT_MONO_BOLD,
                    italic_font: None,
                    focused: focused2,
                    highlight_rules,
                    highlights_enabled: state.highlights_enabled,
                })
                .width(Length::Fill)
                .height(Length::Fill),
            )
            .map(move |ev| TerminalPageMsg::CanvasAction(tid2.clone(), ev));

            row![
                container(primary_pane)
                    .width(Length::FillPortion(1))
                    .height(Length::Fill),
                container(text(""))
                    .width(Length::Fixed(1.0))
                    .height(Length::Fill)
                    .style(dark_800_bg),
                container(secondary)
                    .width(Length::FillPortion(1))
                    .height(Length::Fill),
            ]
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
        } else {
            primary_pane
        }
    } else {
        primary_pane
    };

    let mut overlays: Vec<Element<'a, TerminalPageMsg>> = vec![container(pane_area)
        .width(Length::Fill)
        .height(Length::Fill)
        .style(move |_| container::Style {
            background: Some(iced::Background::Color(bg_color)),
            snap: true,
            ..Default::default()
        })
        .into()];

    if state.show_search {
        let search_box = container(
            row![
                text_input("Find...", &state.search_text)
                    .id(crate::ui::focus::TERMINAL_SEARCH_INPUT)
                    .on_input(TerminalPageMsg::SearchInput)
                    .on_submit(TerminalPageMsg::SearchNext)
                    .size(13)
                    .width(Length::Fixed(180.0))
                    .style(dark_input),
                button(icons::arrow_up(14.0, TEXT_SECONDARY))
                    .padding(6)
                    .style(ghost_icon_button)
                    .on_press(TerminalPageMsg::SearchPrev),
                button(icons::arrow_down(14.0, TEXT_SECONDARY))
                    .padding(6)
                    .style(ghost_icon_button)
                    .on_press(TerminalPageMsg::SearchNext),
                button(icons::x_close(14.0, TEXT_SECONDARY))
                    .padding(6)
                    .style(ghost_icon_button)
                    .on_press(TerminalPageMsg::ToggleSearch),
            ]
            .spacing(4)
            .align_y(alignment::Vertical::Center),
        )
        .padding(6)
        .style(|_| container::Style {
            background: Some(iced::Background::Color(DARK_800)),
            border: Border {
                color: DARK_600,
                width: 1.0,
                radius: 8.0.into(),
            },
            snap: true,
            ..Default::default()
        });

        overlays.push(
            container(search_box)
                .width(Length::Fill)
                .align_x(alignment::Horizontal::Right)
                .padding(12)
                .into(),
        );
    }

    // A click anywhere outside an open menu closes it.
    if state.show_snippets || state.show_secrets {
        overlays.push(
            mouse_area(container(space()).width(Length::Fill).height(Length::Fill))
                .on_press(TerminalPageMsg::CloseMenus)
                .into(),
        );
    }

    if state.show_snippets {
        let mut menu = column![].spacing(2);
        if snippets.is_empty() {
            menu = menu.push(
                text("No commands saved. Use the Commands tab!")
                    .size(12)
                    .color(TEXT_SECONDARY),
            );
        } else {
            for s in snippets {
                let cmd = s.cmd.clone();
                menu = menu.push(
                    button(text(&s.name).size(13).color(TEXT_LIGHT))
                        .width(Length::Fill)
                        .padding([7, 12])
                        .style(ghost_icon_button)
                        .on_press(TerminalPageMsg::RunSnippet(cmd)),
                );
            }
        }
        overlays.push(menu_card("Snippets", menu));
    }

    if state.show_secrets {
        let mut menu = column![].spacing(2);
        if secrets.is_empty() {
            menu = menu.push(
                text("Vault is empty. Add secrets in the Secrets tab!")
                    .size(12)
                    .color(TEXT_SECONDARY),
            );
        } else {
            for s in secrets {
                let sid = s.id.clone();
                menu = menu.push(
                    button(
                        row![
                            text(&s.name).size(13).color(TEXT_LIGHT),
                            space().width(Length::Fill),
                            text("INJECT")
                                .size(10)
                                .font(FONT_MONO_BOLD)
                                .color(BRAND_400),
                        ]
                        .align_y(alignment::Vertical::Center),
                    )
                    .width(Length::Fill)
                    .padding([7, 12])
                    .style(ghost_icon_button)
                    .on_press(TerminalPageMsg::InjectSecret(sid)),
                );
            }
        }
        overlays.push(menu_card("Secrets: type into the focused terminal", menu));
    }

    let stacked = stack(overlays).width(Length::Fill).height(Length::Fill);

    let mut page_col = column![toolbar, tab_bar]
        .width(Length::Fill)
        .height(Length::Fill);

    if state.broadcast_mode != BroadcastMode::Off {
        let bcast_banner = container(
            row![
                icons::radio(14.0, iced::Color::WHITE),
                text(match state.broadcast_mode {
                    BroadcastMode::Tabs => {
                        "BROADCAST INPUT ACTIVE — Keystrokes & pastes fan out to ALL tabs in this window."
                    }
                    BroadcastMode::AllWindows => {
                        "GLOBAL BROADCAST ACTIVE — Keystrokes & pastes fan out across ALL open server windows."
                    }
                    BroadcastMode::Off => "",
                })
                .size(11)
                .font(FONT_MONO_BOLD)
                .color(iced::Color::WHITE),
                space().width(Length::Fill),
                button(text("Turn off").size(11).color(iced::Color::WHITE))
                    .padding([2, 10])
                    .style(secondary_button)
                    .on_press(TerminalPageMsg::SetBroadcast(BroadcastMode::Off)),
            ]
            .spacing(8)
            .align_y(alignment::Vertical::Center),
        )
        .width(Length::Fill)
        .padding([5, 12])
        .style(move |_| container::Style {
            background: Some(iced::Background::Color(if state.broadcast_mode == BroadcastMode::AllWindows {
                crate::theme::RED_600
            } else {
                crate::theme::YELLOW_500
            })),
            snap: true,
            ..Default::default()
        });
        page_col = page_col.push(bcast_banner);
    }

    if let Some(msg) = &state.notice {
        page_col = page_col.push(
            container(
                row![
                    text(msg).size(11).color(crate::theme::GREEN_400),
                    space().width(Length::Fill),
                    tip(
                        button(icons::x_close(11.0, TEXT_SECONDARY))
                            .padding(2)
                            .style(ghost_icon_button)
                            .on_press(TerminalPageMsg::DismissNotice),
                        "Dismiss",
                    ),
                ]
                .spacing(8)
                .align_y(alignment::Vertical::Center),
            )
            .width(Length::Fill)
            .padding([4, 12])
            .style(dark_800_bg),
        );
    }

    if let Some(paste) = &state.pending_paste {
        let bracketed = state
            .tabs
            .iter()
            .find(|t| t.id == paste.tab_id)
            .is_some_and(|t| t.emulator.bracketed_paste_mode());
        let question = paste_warning(&paste.text, bracketed, state.broadcast_mode)
            .unwrap_or_else(|| "Paste the clipboard text?".to_string());
        page_col = page_col.push(
            container(
                row![
                    icons::radio(14.0, crate::theme::YELLOW_400),
                    text(question).size(12).color(TEXT_LIGHT),
                    space().width(Length::Fill),
                    button(text("Paste").size(12))
                        .padding([4, 12])
                        .style(brand_button)
                        .on_press(TerminalPageMsg::ConfirmPaste),
                    button(text("Cancel").size(12))
                        .padding([4, 12])
                        .style(secondary_button)
                        .on_press(TerminalPageMsg::CancelPaste),
                ]
                .spacing(8)
                .align_y(alignment::Vertical::Center),
            )
            .width(Length::Fill)
            .padding([6, 12])
            .style(dark_800_bg),
        );
    }

    page_col.push(stacked).into()
}

/// A dropdown under the toolbar: a title, a close button and a list that
/// scrolls when it is longer than the space it has.
fn menu_card<'a>(
    title: &'a str,
    items: iced::widget::Column<'a, TerminalPageMsg>,
) -> Element<'a, TerminalPageMsg> {
    let header = row![
        text(title).size(11).color(TEXT_SECONDARY),
        space().width(Length::Fill),
        tip(
            button(icons::x_close(12.0, TEXT_SECONDARY))
                .padding(3)
                .style(ghost_icon_button)
                .on_press(TerminalPageMsg::CloseMenus),
            "Close (Esc)",
        ),
    ]
    .align_y(alignment::Vertical::Center);
    container(
        container(
            column![
                header,
                scrollable(items)
                    .height(Length::Shrink)
                    .style(dark_scrollable),
            ]
            .spacing(4),
        )
        .width(Length::Fixed(300.0))
        .max_height(340.0)
        .padding(6)
        .style(dark_card),
    )
    .padding([8, 16])
    .into()
}

fn v_divider<'a, Message: 'a>() -> Element<'a, Message> {
    container(text(""))
        .width(Length::Fixed(1.0))
        .height(Length::Fixed(22.0))
        .style(|_| container::Style {
            background: Some(iced::Background::Color(DARK_700)),
            snap: true,
            ..Default::default()
        })
        .into()
}

pub fn spawn_open_shell(
    session: SshSession,
    tab_id: String,
    cols: u32,
    rows: u32,
    window_id: iced::window::Id,
    gate: glyph_core::ssh::OutputGate,
) {
    let bus = crate::app::app_bus_sender();
    tokio::spawn(async move {
        let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel();
        let tab_clone = tab_id.clone();
        let bus_forward = bus.clone();
        tokio::spawn(async move {
            while let Some(ev) = ev_rx.recv().await {
                let _ = bus_forward.send(crate::app::BusEvent::Session(window_id, ev));
            }
        });

        // The window acknowledges output as it renders it, so a flood of output slows
        // the remote command down instead of piling up in memory.
        match session
            .open_shell_gated(tab_id, cols, rows, ev_tx, Some(gate))
            .await
        {
            Ok(handle) => {
                let _ = bus.send(crate::app::BusEvent::ShellOpened {
                    window_id,
                    tab_id: tab_clone,
                    handle,
                });
            }
            Err(e) => {
                let msg = format!("\r\n\x1b[31mFailed to open shell: {e}\x1b[0m\r\n");
                let _ = bus.send(crate::app::BusEvent::Session(
                    window_id,
                    glyph_core::ssh::SessionEvent::Shell(glyph_core::ssh::ShellEvent::Data {
                        tab_id: tab_clone,
                        bytes: msg.into_bytes(),
                    }),
                ));
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state_with_tabs(n: usize) -> TerminalPageState {
        let mut st = TerminalPageState::default();
        for _ in 1..n {
            st.add_tab();
        }
        st.active_tab_id = MAIN_TAB_ID.to_string();
        st.focused_tab_id = MAIN_TAB_ID.to_string();
        st
    }

    #[test]
    fn clicking_the_split_tab_only_moves_focus() {
        // Before the fix this made both panes show the split tab.
        let (active, split, focused) = select_tab("a", Some("b"), "a", "b");
        assert_eq!(
            (active.as_str(), split.as_deref(), focused.as_str()),
            ("a", Some("b"), "b")
        );
        let (active, split, focused) = select_tab("a", Some("b"), "b", "a");
        assert_eq!(
            (active.as_str(), split.as_deref(), focused.as_str()),
            ("a", Some("b"), "a")
        );
    }

    #[test]
    fn a_third_tab_replaces_the_focused_pane() {
        let (active, split, focused) = select_tab("a", Some("b"), "b", "c");
        assert_eq!(
            (active.as_str(), split.as_deref(), focused.as_str()),
            ("a", Some("c"), "c")
        );
        let (active, split, focused) = select_tab("a", Some("b"), "a", "c");
        assert_eq!(
            (active.as_str(), split.as_deref(), focused.as_str()),
            ("c", Some("b"), "c")
        );
        let (active, split, focused) = select_tab("a", None, "a", "c");
        assert_eq!(
            (active.as_str(), split.as_deref(), focused.as_str()),
            ("c", None, "c")
        );
    }

    #[test]
    fn panes_never_show_the_same_tab() {
        for focused in ["a", "b"] {
            for clicked in ["a", "b", "c"] {
                let (active, split, _) = select_tab("a", Some("b"), focused, clicked);
                assert_ne!(Some(active.as_str()), split.as_deref());
            }
        }
    }

    #[test]
    fn toolbar_actions_follow_the_focused_pane() {
        let mut st = state_with_tabs(2);
        let other = st.tabs[1].id.clone();
        assert_eq!(st.target_tab_id(), MAIN_TAB_ID);
        st.split_tab_id = Some(other.clone());
        st.focused_tab_id = other.clone();
        assert_eq!(st.target_tab_id(), other);
        // A focus left on a tab that is not shown falls back to the main pane.
        st.split_tab_id = None;
        assert_eq!(st.target_tab_id(), MAIN_TAB_ID);
    }

    #[test]
    fn closing_the_main_pane_keeps_the_split_tab_visible() {
        let mut st = state_with_tabs(3);
        let second = st.tabs[1].id.clone();
        st.split_tab_id = Some(second.clone());
        assert!(st.remove_tab(MAIN_TAB_ID));
        assert_eq!(st.active_tab_id, second);
        assert_eq!(st.split_tab_id, None);
        assert_eq!(st.focused_tab_id, second);
    }

    #[test]
    fn closing_the_split_tab_returns_focus_to_the_main_pane() {
        let mut st = state_with_tabs(2);
        let second = st.tabs[1].id.clone();
        st.split_tab_id = Some(second.clone());
        st.focused_tab_id = second.clone();
        assert!(st.remove_tab(&second));
        assert_eq!(st.split_tab_id, None);
        assert_eq!(st.focused_tab_id, MAIN_TAB_ID);
        // The last tab stays.
        assert!(!st.remove_tab(MAIN_TAB_ID));
        assert_eq!(st.tabs.len(), 1);
    }

    #[test]
    fn closing_a_background_tab_leaves_the_panes_alone() {
        let mut st = state_with_tabs(3);
        let second = st.tabs[1].id.clone();
        let third = st.tabs[2].id.clone();
        st.split_tab_id = Some(second.clone());
        st.focused_tab_id = second.clone();
        assert!(st.remove_tab(&third));
        assert_eq!(st.active_tab_id, MAIN_TAB_ID);
        assert_eq!(st.split_tab_id, Some(second.clone()));
        assert_eq!(st.focused_tab_id, second);
    }

    #[test]
    fn paste_asks_only_when_it_could_run_commands_or_fan_out() {
        assert_eq!(paste_warning("ls", false, BroadcastMode::Off), None);
        assert_eq!(paste_warning("ls", false, BroadcastMode::AllWindows), None);
        assert_eq!(paste_warning("a\nb", true, BroadcastMode::Off), None);
        assert!(paste_warning("a\nb", false, BroadcastMode::Off)
            .is_some_and(|m| m.contains("2 line(s)")));
        // A single line that ends in a newline runs too.
        assert!(paste_warning("rm -rf x\n", false, BroadcastMode::Off).is_some());
        assert!(paste_warning("a\nb", true, BroadcastMode::Tabs)
            .is_some_and(|m| m.contains("every tab")));
        assert!(paste_warning("a\nb", false, BroadcastMode::AllWindows)
            .is_some_and(|m| m.contains("every open server window")));
    }

    #[test]
    fn escape_closes_one_thing_at_a_time() {
        let mut st = TerminalPageState::default();
        assert!(!st.close_innermost());
        st.show_search = true;
        st.keys_elsewhere = true;
        st.show_snippets = true;
        assert!(st.close_innermost());
        assert!(st.show_search && !st.show_snippets);
        assert!(st.close_innermost());
        assert!(!st.show_search);
        // With the keyboard in the terminal, Escape belongs to the remote program.
        st.show_search = true;
        st.keys_elsewhere = false;
        assert!(!st.close_innermost());
    }
}
