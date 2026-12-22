use crate::theme::{
    brand_button, danger_button, dark_card, dark_input, dark_scrollable, glass_panel, pill_badge,
    rgba, secondary_button, BRAND_300, BRAND_400, BRAND_500, DARK_700, FONT_MONO, FONT_MONO_BOLD,
    FONT_UI_BOLD, FONT_UI_SEMIBOLD, GREEN_400, GREEN_500, RED_400, TEXT_LIGHT, TEXT_MUTED,
    TEXT_PRIMARY, TEXT_SECONDARY, YELLOW_400,
};
use crate::ui::icons;
use glyph_core::vnc_setup::{Mode, Plan, Probe, Running, StepKind};
use glyph_vnc::{vnc_viewport, VncClientHandle, VncFrame, VncUiEvent};
use iced::widget::{button, column, container, row, scrollable, space, text, text_input};
use iced::{alignment, Background, Border, Color, Element, Length};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub struct VncPageState {
    pub host: String,
    pub port: String,
    pub password: String,
    pub show_password: bool,
    pub connecting: bool,
    pub connected: bool,
    pub desktop_name: String,
    pub width: u16,
    pub height: u16,
    pub fit_to_window: bool,
    pub focused: bool,
    pub frame: Option<Arc<VncFrame>>,
    pub handle: Option<VncClientHandle>,
    pub server_clipboard: Option<String>,
    pub error: Option<String>,
    /// Where Start VNC is: finding out what the server has, asking, or working.
    pub setup: VncSetup,
    /// Stops waiting for a step that is running.
    pub setup_cancel: Option<CancellationToken>,
    /// A VNC server Glyph started for this window: stopped on Disconnect and
    /// when the window closes.
    pub started: Option<StartedServer>,
}

/// The Start VNC flow.
#[derive(Debug, Clone, Default)]
pub enum VncSetup {
    #[default]
    Idle,
    Probing,
    /// What can be offered, for the user to choose from.
    Choosing {
        plan: Box<Plan>,
        running: Vec<Running>,
        offer: usize,
    },
    /// Installing, updating or starting.
    Working {
        title: String,
        output: String,
    },
}

/// A server Glyph started, by its folder on the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartedServer {
    pub dir: String,
    pub use_sudo: bool,
}

impl Default for VncPageState {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: "5900".to_string(),
            password: String::new(),
            show_password: false,
            connecting: false,
            connected: false,
            desktop_name: String::new(),
            width: 0,
            height: 0,
            fit_to_window: true,
            focused: true,
            frame: None,
            handle: None,
            server_clipboard: None,
            error: None,
            setup: VncSetup::Idle,
            setup_cancel: None,
            started: None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum VncPageMsg {
    HostChanged(String),
    PortChanged(String),
    PasswordChanged(String),
    ToggleShowPassword,
    Connect,
    Disconnect,
    ToggleFit,
    SendCtrlAltDel,
    SendLocalClipboard,
    CopyRemoteClipboard,
    RefreshFrame,
    Viewport(VncUiEvent),
    /// Find out what the server has and what Glyph can start there.
    StartVnc,
    SetupProbed(Result<Box<Probe>, String>),
    ChooseOffer(usize),
    /// Run the chosen offer's steps, with or without its updates, then start it.
    RunOffer {
        with_updates: bool,
    },
    /// The step that is running now.
    SetupStep(String),
    /// The last lines a step printed.
    SetupOutput(String),
    SetupStarted {
        dir: String,
        port: u16,
        use_sudo: bool,
    },
    SetupFailed(String),
    /// Close the panel, or stop waiting for a step.
    CancelSetup,
    ConnectRunning(usize),
    StopRunning(usize),
    SetupStopped(Result<(), String>),
}

/// `keyboard_blocked`: a dialog or the palette is open over the page, so keys
/// must not be sent to the remote desktop.
pub fn view<'a>(st: &'a VncPageState, keyboard_blocked: bool) -> Element<'a, VncPageMsg> {
    let header = row![
        container(icons::monitor(20.0, BRAND_400))
            .padding(10)
            .style(|_| container::Style {
                background: Some(Background::Color(rgba(BRAND_500, 0.14))),
                border: Border {
                    color: rgba(BRAND_500, 0.3),
                    width: 1.0,
                    radius: 10.0.into(),
                },
                snap: true,
                ..Default::default()
            }),
        column![
            text("VNC Remote Desktop (over SSH)")
                .size(20)
                .font(FONT_UI_BOLD)
                .color(TEXT_PRIMARY),
            text("RFB 3.8 encrypted end-to-end inside SSH direct-tcpip")
                .size(12)
                .color(TEXT_SECONDARY),
        ]
        .spacing(2),
        space().width(Length::Fill),
        if st.connected {
            container(
                text(format!(
                    "{}  ({}x{})",
                    if st.desktop_name.is_empty() {
                        "Connected"
                    } else {
                        st.desktop_name.as_str()
                    },
                    st.width,
                    st.height
                ))
                .size(11)
                .font(FONT_MONO_BOLD)
                .color(GREEN_400),
            )
            .padding([4, 10])
            .style(pill_badge(
                rgba(GREEN_500, 0.14),
                rgba(GREEN_500, 0.35),
                GREEN_400,
            ))
        } else {
            container(text("Disconnected").size(11).color(TEXT_MUTED))
                .padding([4, 10])
                .style(pill_badge(DARK_700, DARK_700, TEXT_MUTED))
        },
    ]
    .spacing(12)
    .align_y(alignment::Vertical::Center);

    let connect_bar = if st.connected {
        container(
            row![
                button(
                    row![
                        icons::maximize_2(13.0, TEXT_LIGHT),
                        text(if st.fit_to_window {
                            "Fit: ON"
                        } else {
                            "Scale: 1:1"
                        })
                        .size(12)
                        .color(TEXT_LIGHT),
                    ]
                    .spacing(5)
                    .align_y(alignment::Vertical::Center),
                )
                .padding([7, 12])
                .style(secondary_button)
                .on_press(VncPageMsg::ToggleFit),
                button(
                    row![
                        icons::keyboard(13.0, TEXT_LIGHT),
                        text("Ctrl+Alt+Del").size(12).color(TEXT_LIGHT),
                    ]
                    .spacing(5)
                    .align_y(alignment::Vertical::Center),
                )
                .padding([7, 12])
                .style(secondary_button)
                .on_press(VncPageMsg::SendCtrlAltDel),
                button(
                    row![
                        icons::clipboard(13.0, TEXT_LIGHT),
                        text("Paste Clipboard").size(12).color(TEXT_LIGHT),
                    ]
                    .spacing(5)
                    .align_y(alignment::Vertical::Center),
                )
                .padding([7, 12])
                .style(secondary_button)
                .on_press(VncPageMsg::SendLocalClipboard),
                crate::ui::hint::tip(
                    button(icons::refresh_cw(14.0, TEXT_LIGHT))
                        .padding([7, 10])
                        .style(secondary_button)
                        .on_press(VncPageMsg::RefreshFrame),
                    "Redraw the remote screen",
                ),
                space().width(Length::Fill),
                button(
                    row![
                        icons::unlink(14.0, Color::WHITE),
                        text("Disconnect")
                            .size(12)
                            .font(FONT_UI_SEMIBOLD)
                            .color(Color::WHITE),
                    ]
                    .spacing(6)
                    .align_y(alignment::Vertical::Center),
                )
                .padding([7, 14])
                .style(danger_button)
                .on_press(VncPageMsg::Disconnect),
            ]
            .spacing(8)
            .align_y(alignment::Vertical::Center),
        )
        .width(Length::Fill)
        .padding(12)
        .style(glass_panel)
    } else {
        let connect_btn = button(
            row![
                icons::plug(14.0, Color::WHITE),
                text(if st.connecting {
                    "Connecting..."
                } else {
                    "Connect VNC"
                })
                .size(12)
                .font(FONT_UI_SEMIBOLD)
                .color(Color::WHITE),
            ]
            .spacing(6)
            .align_y(alignment::Vertical::Center),
        )
        .padding([9, 16])
        .style(brand_button);

        container(
            row![
                text_input("Target Host (127.0.0.1)", &st.host)
                    .on_input(VncPageMsg::HostChanged)
                    .padding([8, 10])
                    .size(13)
                    .font(FONT_MONO)
                    .width(Length::FillPortion(2))
                    .style(dark_input),
                text_input("Port (5900)", &st.port)
                    .on_input(VncPageMsg::PortChanged)
                    .padding([8, 10])
                    .size(13)
                    .font(FONT_MONO)
                    .width(Length::Fixed(105.0))
                    .style(dark_input),
                text_input("VNC Password (optional)", &st.password)
                    .secure(!st.show_password)
                    .on_input(VncPageMsg::PasswordChanged)
                    .on_submit(VncPageMsg::Connect)
                    .padding([8, 10])
                    .size(13)
                    .width(Length::FillPortion(2))
                    .style(dark_input),
                crate::ui::hint::tip(
                    button(if st.show_password {
                        icons::eye_off(14.0, TEXT_SECONDARY)
                    } else {
                        icons::eye(14.0, TEXT_SECONDARY)
                    })
                    .padding([8, 10])
                    .style(secondary_button)
                    .on_press(VncPageMsg::ToggleShowPassword),
                    if st.show_password {
                        "Hide password"
                    } else {
                        "Show password"
                    },
                ),
                if st.connecting {
                    connect_btn
                } else {
                    connect_btn.on_press(VncPageMsg::Connect)
                },
                start_vnc_button(st),
            ]
            .spacing(8)
            .align_y(alignment::Vertical::Center),
        )
        .width(Length::Fill)
        .padding(12)
        .style(glass_panel)
    };

    let mut body = column![header, connect_bar].spacing(12).padding(20);

    if let Some(err) = &st.error {
        body = body.push(
            container(text(err).size(12).color(RED_400))
                .width(Length::Fill)
                .padding([8, 12])
                .style(dark_card),
        );
    }

    if let Some(clip) = &st.server_clipboard {
        if !clip.is_empty() {
            body = body.push(
                container(
                    row![
                        icons::clipboard(13.0, BRAND_300),
                        text("Remote clipboard received")
                            .size(12)
                            .color(TEXT_SECONDARY),
                        space().width(Length::Fill),
                        button(text("Copy to Local").size(11).color(BRAND_300))
                            .padding([4, 10])
                            .style(secondary_button)
                            .on_press(VncPageMsg::CopyRemoteClipboard),
                    ]
                    .spacing(8)
                    .align_y(alignment::Vertical::Center),
                )
                .width(Length::Fill)
                .padding([6, 12])
                .style(dark_card),
            );
        }
    }

    let viewport_box: Element<'a, VncPageMsg> = if let Some(frame) = &st.frame {
        let canvas_el = vnc_viewport(frame, st.fit_to_window, st.focused && !keyboard_blocked)
            .map(VncPageMsg::Viewport);
        if st.fit_to_window {
            container(canvas_el)
                .width(Length::Fill)
                .height(Length::Fill)
                .style(dark_card)
                .into()
        } else {
            container(
                scrollable(canvas_el)
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .style(dark_scrollable),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .style(dark_card)
            .into()
        }
    } else if !matches!(st.setup, VncSetup::Idle) {
        container(
            scrollable(setup_panel(st).padding(20))
                .width(Length::Fill)
                .height(Length::Fill)
                .style(dark_scrollable),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .style(dark_card)
        .into()
    } else {
        container(
            column![
                icons::monitor(42.0, TEXT_MUTED),
                text("No Active VNC Display")
                    .size(15)
                    .font(FONT_MONO_BOLD)
                    .color(TEXT_PRIMARY),
                text("Start VNC finds out what this Linux server has, shows what it would install, and starts a VNC server that only this connection can reach. If a VNC server already runs on the server, enter its port and click Connect VNC.")
                    .size(12)
                    .color(TEXT_SECONDARY),
                start_vnc_button(st),
            ]
            .spacing(10)
            .align_x(alignment::Horizontal::Center),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .center_x(Length::Fill)
        .center_y(Length::Fill)
        .padding(32)
        .style(dark_card)
        .into()
    };

    body = body.push(viewport_box);
    body.width(Length::Fill).height(Length::Fill).into()
}

fn start_vnc_button(st: &VncPageState) -> Element<'_, VncPageMsg> {
    let busy = st.connecting || !matches!(st.setup, VncSetup::Idle);
    let btn = button(
        row![
            icons::play(13.0, TEXT_LIGHT),
            text("Start VNC").size(12).color(TEXT_LIGHT),
        ]
        .spacing(6)
        .align_y(alignment::Vertical::Center),
    )
    .padding([9, 14])
    .style(secondary_button);
    crate::ui::hint::tip(
        if busy {
            btn
        } else {
            btn.on_press(VncPageMsg::StartVnc)
        },
        "Set up and start a VNC server on this server, then connect",
    )
}

fn heading(label: &str) -> Element<'_, VncPageMsg> {
    text(label)
        .size(13)
        .font(FONT_UI_SEMIBOLD)
        .color(TEXT_PRIMARY)
        .into()
}

fn note(label: String, color: Color) -> Element<'static, VncPageMsg> {
    text(label).size(12).color(color).into()
}

fn command_box(command: &str) -> Element<'_, VncPageMsg> {
    container(text(command).size(12).font(FONT_MONO).color(TEXT_LIGHT))
        .width(Length::Fill)
        .padding([6, 10])
        .style(|_| container::Style {
            background: Some(Background::Color(DARK_700)),
            border: Border {
                radius: 6.0.into(),
                ..Default::default()
            },
            ..Default::default()
        })
        .into()
}

fn cancel_button(label: &str) -> Element<'_, VncPageMsg> {
    button(text(label).size(12).color(TEXT_LIGHT))
        .padding([8, 14])
        .style(secondary_button)
        .on_press(VncPageMsg::CancelSetup)
        .into()
}

fn primary_button(label: &str, msg: VncPageMsg) -> Element<'_, VncPageMsg> {
    button(
        text(label)
            .size(12)
            .font(FONT_UI_SEMIBOLD)
            .color(Color::WHITE),
    )
    .padding([8, 16])
    .style(brand_button)
    .on_press(msg)
    .into()
}

/// What Start VNC shows: progress, or the choices with the exact commands.
fn setup_panel(st: &VncPageState) -> iced::widget::Column<'_, VncPageMsg> {
    match &st.setup {
        VncSetup::Idle => column![],
        VncSetup::Probing => column![
            heading("Finding out what this server has..."),
            note(
                "Glyph reads the system name, the package manager, which VNC programs are installed and who is signed in. Nothing is changed.".into(),
                TEXT_SECONDARY,
            ),
            cancel_button("Cancel"),
        ]
        .spacing(10),
        VncSetup::Working { title, output } => column![
            heading(title),
            if output.is_empty() {
                note("Waiting for the server...".into(), TEXT_MUTED)
            } else {
                command_box(output)
            },
            note(
                "Installs keep running on the server if this window closes or you stop waiting.".into(),
                TEXT_MUTED,
            ),
            cancel_button("Stop waiting"),
        ]
        .spacing(10),
        VncSetup::Choosing {
            plan,
            running,
            offer,
        } => choosing_panel(plan, running, *offer),
    }
}

fn choosing_panel<'a>(
    plan: &'a Plan,
    running: &'a [Running],
    chosen: usize,
) -> iced::widget::Column<'a, VncPageMsg> {
    let mut col = column![
        heading("Start VNC"),
        note(format!("Server: {}", plan.system), TEXT_SECONDARY),
    ]
    .spacing(10);

    for (i, r) in running.iter().enumerate() {
        let what = if r.mode == "share" {
            "A screen Glyph shared earlier is still running"
        } else {
            "A desktop Glyph opened earlier is still running"
        };
        col = col.push(
            container(
                row![
                    icons::monitor(16.0, GREEN_400),
                    column![
                        text(what)
                            .size(12)
                            .font(FONT_UI_SEMIBOLD)
                            .color(TEXT_PRIMARY),
                        text(format!("Port {}, for {}", r.port, r.user))
                            .size(11)
                            .color(TEXT_SECONDARY),
                    ]
                    .spacing(2),
                    space().width(Length::Fill),
                    primary_button("Connect", VncPageMsg::ConnectRunning(i)),
                    button(text("Stop it").size(12).color(TEXT_LIGHT))
                        .padding([8, 14])
                        .style(secondary_button)
                        .on_press(VncPageMsg::StopRunning(i)),
                ]
                .spacing(10)
                .align_y(alignment::Vertical::Center),
            )
            .width(Length::Fill)
            .padding(12)
            .style(glass_panel),
        );
    }

    if let Some(why) = &plan.blocked {
        col = col.push(note(why.clone(), YELLOW_400));
        return col.push(cancel_button("Close"));
    }

    for (i, o) in plan.offers.iter().enumerate() {
        let selected = i == chosen;
        let marker = if selected {
            icons::circle_dot(15.0, BRAND_300)
        } else {
            icons::radio(15.0, TEXT_MUTED)
        };
        let mut card = column![row![
            marker,
            column![
                text(&o.title)
                    .size(13)
                    .font(FONT_UI_SEMIBOLD)
                    .color(TEXT_PRIMARY),
                text(&o.detail).size(12).color(TEXT_SECONDARY),
            ]
            .spacing(2),
        ]
        .spacing(10)
        .align_y(alignment::Vertical::Center)]
        .spacing(8);
        if selected {
            if let Some(w) = &o.warning {
                card = card.push(note(w.clone(), YELLOW_400));
            }
            if !o.install.is_empty() {
                card = card.push(note(
                    if plan.use_sudo {
                        "Glyph will run, with sudo:".into()
                    } else {
                        "Glyph will run:".into()
                    },
                    TEXT_SECONDARY,
                ));
                for step in &o.install {
                    card = card.push(text(&step.title).size(12).color(TEXT_LIGHT));
                    card = card.push(command_box(&step.command));
                }
            }
            if !o.update.is_empty() {
                card = card.push(note("An update is available:".into(), TEXT_SECONDARY));
                for step in &o.update {
                    let title = if step.kind == StepKind::SystemUpgrade {
                        format!("{} (this updates every package)", step.title)
                    } else {
                        step.title.clone()
                    };
                    card = card.push(text(title).size(12).color(TEXT_LIGHT));
                    card = card.push(command_box(&step.command));
                }
            }
        }
        let body = container(card)
            .width(Length::Fill)
            .padding(12)
            .style(move |t| {
                let mut s = glass_panel(t);
                if selected {
                    s.border.color = rgba(BRAND_500, 0.6);
                }
                s
            });
        col = col.push(
            button(body)
                .padding(0)
                .style(|_, _| button::Style::default())
                .on_press(VncPageMsg::ChooseOffer(i)),
        );
    }

    for n in &plan.notes {
        col = col.push(note(n.clone(), TEXT_MUTED));
    }

    let mut actions = row![].spacing(8).align_y(alignment::Vertical::Center);
    if let Some(o) = plan.offers.get(chosen) {
        let start = match (&o.mode, o.install.is_empty()) {
            (_, false) => "Install and start",
            (Mode::ShareScreen { .. }, true) => "Share the screen",
            (Mode::Separate { .. }, true) => "Open the desktop",
        };
        if o.update.is_empty() {
            actions = actions.push(primary_button(
                start,
                VncPageMsg::RunOffer {
                    with_updates: false,
                },
            ));
        } else {
            actions = actions.push(primary_button(
                "Update and start",
                VncPageMsg::RunOffer { with_updates: true },
            ));
            actions = actions.push(
                button(text("Not now, just start").size(12).color(TEXT_LIGHT))
                    .padding([8, 14])
                    .style(secondary_button)
                    .on_press(VncPageMsg::RunOffer {
                        with_updates: false,
                    }),
            );
        }
    }
    actions = actions.push(cancel_button("Cancel"));
    col.push(actions)
}
