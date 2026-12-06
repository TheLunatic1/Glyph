use crate::theme::{
    brand_button, danger_button, danger_ghost_button, dark_card, dark_input, dark_pick_list,
    dark_scrollable, dark_text_editor, ghost_icon_button, glass_panel, modal_card, pill_badge,
    rgba, secondary_button, truncate_ellipsis, BRAND_300, BRAND_400, BRAND_500, DARK_700, DARK_800,
    DARK_900, FONT_MONO, FONT_MONO_BOLD, FONT_UI_SEMIBOLD, GREEN_400, GREEN_500, RED_400, RED_500,
    TEXT_LIGHT, TEXT_MUTED, TEXT_PRIMARY, TEXT_SECONDARY, YELLOW_400,
};
use crate::ui::hint::tip;
use crate::ui::icons;
use directories::BaseDirs;
use glyph_core::sftp::{
    format_permissions_octal, join_remote_path, SftpEntry, SftpProgress, TransferKind,
};
use iced::widget::{
    button, column, container, mouse_area, pick_list, row, scrollable, space, stack, text,
    text_editor, text_input,
};
use iced::{alignment, window, Background, Border, Color, Element, Length};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SftpSortCol {
    Name,
    Permissions,
    Size,
}

#[derive(Debug, Clone)]
pub struct SftpClipboard {
    pub path: String,
    pub name: String,
    pub is_copy: bool,
}

#[derive(Debug, Clone)]
pub enum SftpPrompt {
    NewFolder,
    NewFile,
    Rename {
        old_path: String,
    },
    Chmod {
        path: String,
    },
    ConfirmDelete {
        path: String,
        name: String,
        is_dir: bool,
    },
}

pub struct SftpEditorState {
    pub path: String,
    pub content: text_editor::Content,
    pub dirty: bool,
    pub saving: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DualPaneMode {
    #[default]
    Off,
    LocalFs,
    RemoteServer(window::Id),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePaneOption {
    pub window_id: Option<window::Id>,
    pub label: String,
}

impl std::fmt::Display for RemotePaneOption {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.label)
    }
}

#[derive(Debug, Clone)]
pub struct LocalFsEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferStatus {
    /// Waiting for one of the [`MAX_PARALLEL_TRANSFERS`] slots.
    Pending,
    Active,
    Done,
    Cancelled,
    Failed(String),
}

impl TransferStatus {
    /// Still waiting or running, so it can be cancelled and must not be cleared.
    pub fn is_open(&self) -> bool {
        matches!(self, Self::Pending | Self::Active)
    }
}

/// How many transfers of one window run at the same time. The rest wait in
/// the order they were added.
pub const MAX_PARALLEL_TRANSFERS: usize = 3;

/// Path that stands for the list of drives in the local pane (Windows).
pub const DRIVES_ROOT: &str = "__DRIVES__";

/// Waits for a free transfer slot. `None` when the transfer was cancelled
/// while it waited; it must then not start.
pub async fn transfer_slot(
    slots: std::sync::Arc<tokio::sync::Semaphore>,
    cancel: &tokio_util::sync::CancellationToken,
) -> Option<tokio::sync::OwnedSemaphorePermit> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => None,
        permit = slots.acquire_owned() => permit.ok(),
    }
}

/// `(waiting, running, finished)` counts of a transfer list.
pub fn queue_counts(queue: &[QueuedTransfer]) -> (usize, usize, usize) {
    let waiting = queue
        .iter()
        .filter(|q| q.status == TransferStatus::Pending)
        .count();
    let running = queue
        .iter()
        .filter(|q| q.status == TransferStatus::Active)
        .count();
    (waiting, running, queue.len() - waiting - running)
}

/// Splits dropped paths into files to upload and the names of everything
/// else (folders, vanished paths), which is not uploaded.
pub fn split_dropped(paths: Vec<PathBuf>) -> (Vec<PathBuf>, Vec<String>) {
    let mut files = Vec::new();
    let mut skipped = Vec::new();
    for p in paths {
        if p.is_file() {
            files.push(p);
        } else {
            skipped.push(
                p.file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| p.display().to_string()),
            );
        }
    }
    (files, skipped)
}

/// Message shown when something dropped on the window was not uploaded.
pub fn skipped_drop_message(skipped: &[String]) -> Option<String> {
    match skipped {
        [] => None,
        [one] => Some(format!(
            "\"{one}\" was not uploaded: folders cannot be uploaded by dropping them. Drop the files inside it instead."
        )),
        many => Some(format!(
            "{} dropped items were not uploaded (folders cannot be uploaded by dropping them): {}",
            many.len(),
            many.join(", ")
        )),
    }
}

// Fixed column widths of the remote file list.
const PERMS_W: f32 = 105.0;
const SIZE_W: f32 = 95.0;
const SIZE_W_DUAL: f32 = 80.0;
const ACTIONS_W: f32 = 190.0;

/// Width left for the file name in a list `pane_inner` pixels wide. With two
/// panes the permissions and the action buttons move to a second line, so the
/// name only shares its line with the size. The view lets the name fill what
/// the fixed columns leave; this is that arithmetic, kept for the test that
/// guards the column widths.
#[cfg(test)]
fn name_room(pane_inner: f32, dual: bool) -> f32 {
    let fixed = if dual {
        SIZE_W_DUAL
    } else {
        PERMS_W + SIZE_W + ACTIONS_W
    };
    (pane_inner - fixed).max(0.0)
}

#[derive(Debug, Clone)]
pub struct QueuedTransfer {
    pub id: String,
    pub kind: TransferKind,
    pub filename: String,
    pub subtitle: String,
    pub transferred: u64,
    pub total: u64,
    pub status: TransferStatus,
}

pub fn list_local_dir(raw_path: &str) -> Result<(String, Vec<LocalFsEntry>), String> {
    // "Drives" is what older builds stored as the path of the drive list.
    #[cfg(target_os = "windows")]
    if raw_path == DRIVES_ROOT || raw_path == "Drives" {
        let mut drives = Vec::new();
        for ch in b'A'..=b'Z' {
            let letter = ch as char;
            let root = format!("{letter}:\\");
            if std::path::Path::new(&root).exists() {
                drives.push(LocalFsEntry {
                    name: format!("{letter}:"),
                    path: root,
                    is_dir: true,
                    size: 0,
                });
            }
        }
        // The sentinel is returned as the path, so that Refresh and Up list the
        // drives again instead of trying to open a folder called "Drives".
        return Ok((DRIVES_ROOT.to_string(), drives));
    }

    let resolved: PathBuf = if raw_path.trim().is_empty() {
        BaseDirs::new()
            .map(|b| b.home_dir().to_path_buf())
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("/"))
    } else {
        PathBuf::from(raw_path)
    };

    let rd = std::fs::read_dir(&resolved)
        .map_err(|e| format!("Cannot open {}: {e}", resolved.display()))?;
    let mut entries = Vec::new();
    for item in rd.flatten() {
        let name = item.file_name().to_string_lossy().to_string();
        let meta = item.metadata().ok();
        let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
        let size = if is_dir {
            0
        } else {
            meta.map(|m| m.len()).unwrap_or(0)
        };
        entries.push(LocalFsEntry {
            name,
            path: item.path().display().to_string(),
            is_dir,
            size,
        });
    }
    entries.sort_by(|a, b| match (a.is_dir, b.is_dir) {
        (true, false) => std::cmp::Ordering::Less,
        (false, true) => std::cmp::Ordering::Greater,
        _ => a
            .name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase()),
    });
    Ok((resolved.display().to_string(), entries))
}

pub fn local_parent_path(current: &str) -> String {
    if current == "Drives" || current == DRIVES_ROOT {
        return DRIVES_ROOT.to_string();
    }
    let p = std::path::Path::new(current);
    match p.parent() {
        Some(par) if !par.as_os_str().is_empty() => par.display().to_string(),
        _ => {
            #[cfg(target_os = "windows")]
            {
                "__DRIVES__".to_string()
            }
            #[cfg(not(target_os = "windows"))]
            {
                "/".to_string()
            }
        }
    }
}

pub struct SftpPageState {
    pub opened: bool,
    pub current_path: String,
    pub entries: Vec<SftpEntry>,
    pub sort_col: SftpSortCol,
    pub sort_asc: bool,
    pub loading: bool,
    pub drag_hover: bool,
    pub copied_path: bool,
    pub clipboard: Option<SftpClipboard>,
    pub prompt: Option<SftpPrompt>,
    pub prompt_input: String,
    pub editor: Option<SftpEditorState>,
    pub transfer: Option<SftpProgress>,
    pub dual_pane: DualPaneMode,
    pub local_path: String,
    pub local_entries: Vec<LocalFsEntry>,
    pub local_error: Option<String>,
    pub local_loading: bool,
    pub remote_peer_path: String,
    pub remote_peer_entries: Vec<SftpEntry>,
    pub remote_peer_loading: bool,
    pub transfer_queue: Vec<QueuedTransfer>,
    /// Limits how many transfers of this window run at once.
    pub transfer_slots: std::sync::Arc<tokio::sync::Semaphore>,
    pub show_queue: bool,
    pub status: Option<String>,
    pub error: Option<String>,
}

impl SftpPageState {
    /// Escape: closes the inline prompt. False when none was open.
    pub fn close_innermost(&mut self) -> bool {
        if self.prompt.take().is_some() {
            self.prompt_input.clear();
            return true;
        }
        false
    }

    /// The other server's window is gone: fall back to the local pane and say so.
    pub fn peer_closed(&mut self, peer: window::Id) -> bool {
        if self.dual_pane != DualPaneMode::RemoteServer(peer) {
            return false;
        }
        self.dual_pane = DualPaneMode::LocalFs;
        self.remote_peer_entries.clear();
        self.remote_peer_loading = false;
        self.remote_peer_path = "/".to_string();
        self.error = Some(
            "The other server's window was closed. The right pane shows this computer again."
                .to_string(),
        );
        true
    }
}

impl Default for SftpPageState {
    fn default() -> Self {
        Self {
            opened: false,
            current_path: "/".to_string(),
            entries: Vec::new(),
            sort_col: SftpSortCol::Name,
            sort_asc: true,
            loading: false,
            drag_hover: false,
            copied_path: false,
            clipboard: None,
            prompt: None,
            prompt_input: String::new(),
            editor: None,
            transfer: None,
            dual_pane: DualPaneMode::Off,
            // Listed off the UI thread the first time the local pane is shown.
            local_path: String::new(),
            local_entries: Vec::new(),
            local_error: None,
            local_loading: false,
            remote_peer_path: "/".to_string(),
            remote_peer_entries: Vec::new(),
            remote_peer_loading: false,
            transfer_queue: Vec::new(),
            transfer_slots: std::sync::Arc::new(tokio::sync::Semaphore::new(
                MAX_PARALLEL_TRANSFERS,
            )),
            show_queue: false,
            status: None,
            error: None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum SftpPageMsg {
    OpenRoot,
    Navigate(String),
    GoUp,
    Refresh,
    CopyCurrentPath,
    ToggleSort(SftpSortCol),

    OpenEntry(String, bool),
    DownloadFile(String, String),
    UploadPickFiles,

    ToggleDualPane,
    SelectRightPane(RemotePaneOption),
    LocalGoUp,
    LocalNavigate(String),
    LocalRefresh,
    LocalUploadFile(PathBuf),
    DownloadToLocalPane(String, String),
    PeerGoUp,
    PeerNavigate(String),
    PeerRefresh,
    CopyLeftToPeer(String, String),
    CopyPeerToLeft(String, String),
    ToggleQueueDrawer,
    CancelTransfer(String),
    ClearCompletedTransfers,

    CopyItem(SftpEntry),
    CutItem(SftpEntry),
    PasteClipboard,

    OpenNewFolderPrompt,
    OpenNewFilePrompt,
    OpenRenamePrompt(String, String),
    OpenChmodPrompt(String, u32),
    OpenDeletePrompt(String, String, bool),
    PromptInputChanged(String),
    PromptSubmit,
    PromptCancel,

    EditorAction(text_editor::Action),
    EditorSave,
    EditorClose,
    DismissTransfer,
}

pub fn view<'a>(
    st: &'a SftpPageState,
    peer_servers: Vec<(window::Id, String)>,
) -> Element<'a, SftpPageMsg> {
    if !st.opened {
        return view_landing(st.loading, st.error.as_deref());
    }

    if let Some(editor) = &st.editor {
        return view_editor(editor, st.error.as_deref(), st.status.as_deref());
    }

    let up_btn = tip(
        button(icons::arrow_up(15.0, TEXT_LIGHT))
            .padding([7, 10])
            .style(secondary_button)
            .on_press(SftpPageMsg::GoUp),
        "Parent folder",
    );

    let breadcrumb_bar = build_breadcrumbs(&st.current_path, st.copied_path);

    let mut actions = row![].spacing(6).align_y(alignment::Vertical::Center);
    if st.clipboard.is_some() {
        actions = actions.push(
            button(
                row![
                    icons::clipboard(13.0, BRAND_300),
                    text("Paste").size(12).color(BRAND_300),
                ]
                .spacing(5)
                .align_y(alignment::Vertical::Center),
            )
            .padding([7, 10])
            .style(secondary_button)
            .on_press(SftpPageMsg::PasteClipboard),
        );
    }

    let dual_active = st.dual_pane != DualPaneMode::Off;
    let (waiting, running, _) = queue_counts(&st.transfer_queue);
    let queue_label = if waiting > 0 {
        format!("Queue ({running} running, {waiting} waiting)")
    } else if running > 0 {
        format!("Queue ({running} running)")
    } else {
        format!("Queue ({})", st.transfer_queue.len())
    };

    actions = actions
        .push(
            button(
                row![
                    icons::arrow_right_left(
                        14.0,
                        if dual_active { Color::WHITE } else { BRAND_300 }
                    ),
                    text("Dual Pane").size(12).color(if dual_active {
                        Color::WHITE
                    } else {
                        BRAND_300
                    }),
                ]
                .spacing(5)
                .align_y(alignment::Vertical::Center),
            )
            .padding([7, 10])
            .style(if dual_active {
                brand_button
            } else {
                secondary_button
            })
            .on_press(SftpPageMsg::ToggleDualPane),
        )
        .push(
            button(text(queue_label).size(12).color(if st.show_queue {
                Color::WHITE
            } else {
                TEXT_LIGHT
            }))
            .padding([7, 10])
            .style(if st.show_queue {
                brand_button
            } else {
                secondary_button
            })
            .on_press(SftpPageMsg::ToggleQueueDrawer),
        )
        .push(
            button(
                row![
                    icons::folder_plus(14.0, TEXT_LIGHT),
                    text("Folder").size(12).color(TEXT_LIGHT),
                ]
                .spacing(5)
                .align_y(alignment::Vertical::Center),
            )
            .padding([7, 10])
            .style(secondary_button)
            .on_press(SftpPageMsg::OpenNewFolderPrompt),
        )
        .push(
            button(
                row![
                    icons::file_plus(14.0, TEXT_LIGHT),
                    text("File").size(12).color(TEXT_LIGHT),
                ]
                .spacing(5)
                .align_y(alignment::Vertical::Center),
            )
            .padding([7, 10])
            .style(secondary_button)
            .on_press(SftpPageMsg::OpenNewFilePrompt),
        )
        .push(
            button(
                row![
                    icons::upload(14.0, Color::WHITE),
                    text("Upload")
                        .size(12)
                        .font(FONT_UI_SEMIBOLD)
                        .color(Color::WHITE),
                ]
                .spacing(5)
                .align_y(alignment::Vertical::Center),
            )
            .padding([7, 12])
            .style(brand_button)
            .on_press(SftpPageMsg::UploadPickFiles),
        )
        .push(tip(
            button(icons::refresh_cw(14.0, TEXT_LIGHT))
                .padding([7, 10])
                .style(secondary_button)
                .on_press(SftpPageMsg::Refresh),
            "Reload this folder",
        ));

    let top_bar = container(
        column![
            row![up_btn, breadcrumb_bar]
                .spacing(10)
                .align_y(alignment::Vertical::Center),
            row![space().width(Length::Fill), actions].align_y(alignment::Vertical::Center),
        ]
        .spacing(8),
    )
    .width(Length::Fill)
    .padding(12)
    .style(glass_panel);

    let mut content = column![top_bar].spacing(12).padding(20);

    if let Some(prompt) = &st.prompt {
        content = content.push(view_prompt_bar(prompt, &st.prompt_input));
    }

    if let Some(err) = &st.error {
        content = content.push(
            container(
                row![
                    icons::alert_triangle(14.0, RED_400),
                    text(err).size(12).color(RED_400),
                ]
                .spacing(8)
                .align_y(alignment::Vertical::Center),
            )
            .width(Length::Fill)
            .padding([8, 12])
            .style(|_| container::Style {
                background: Some(Background::Color(rgba(RED_500, 0.12))),
                border: Border {
                    color: rgba(RED_500, 0.35),
                    width: 1.0,
                    radius: 8.0.into(),
                },
                snap: true,
                ..Default::default()
            }),
        );
    }

    if let Some(msg) = &st.status {
        content = content.push(
            container(
                row![
                    icons::check(14.0, GREEN_400),
                    text(msg).size(12).color(GREEN_400),
                ]
                .spacing(8)
                .align_y(alignment::Vertical::Center),
            )
            .width(Length::Fill)
            .padding([8, 12])
            .style(|_| container::Style {
                background: Some(Background::Color(rgba(GREEN_500, 0.12))),
                border: Border {
                    color: rgba(GREEN_500, 0.35),
                    width: 1.0,
                    radius: 8.0.into(),
                },
                snap: true,
                ..Default::default()
            }),
        );
    }

    // With two panes each list is half as wide: the name then only shares its
    // line with the size, and permissions and actions sit on a second line.
    let head_row = if dual_active {
        row![
            sort_header_btn(
                "Name",
                SftpSortCol::Name,
                st.sort_col,
                st.sort_asc,
                Length::Fill
            ),
            sort_header_btn(
                "Permissions",
                SftpSortCol::Permissions,
                st.sort_col,
                st.sort_asc,
                Length::Shrink
            ),
            sort_header_btn(
                "Size",
                SftpSortCol::Size,
                st.sort_col,
                st.sort_asc,
                Length::Fixed(SIZE_W_DUAL)
            ),
        ]
    } else {
        row![
            sort_header_btn(
                "Name",
                SftpSortCol::Name,
                st.sort_col,
                st.sort_asc,
                Length::FillPortion(5)
            ),
            sort_header_btn(
                "Permissions",
                SftpSortCol::Permissions,
                st.sort_col,
                st.sort_asc,
                Length::Fixed(PERMS_W)
            ),
            sort_header_btn(
                "Size",
                SftpSortCol::Size,
                st.sort_col,
                st.sort_asc,
                Length::Fixed(SIZE_W)
            ),
            text("Actions")
                .size(11)
                .font(FONT_MONO_BOLD)
                .color(TEXT_MUTED)
                .width(Length::Fixed(ACTIONS_W)),
        ]
    };
    let table_head = container(head_row.align_y(alignment::Vertical::Center))
        .width(Length::Fill)
        .padding([8, 12])
        .style(|_| container::Style {
            background: Some(Background::Color(DARK_800)),
            border: Border {
                color: DARK_700,
                width: 1.0,
                radius: 8.0.into(),
            },
            snap: true,
            ..Default::default()
        });

    let mut sorted: Vec<&SftpEntry> = st.entries.iter().collect();
    sorted.sort_by(|a, b| cmp_entries(a, b, st.sort_col, st.sort_asc));

    let mut list_col = column![].spacing(4);
    if st.loading {
        list_col = list_col.push(
            container(
                text("Loading directory listing...")
                    .size(12)
                    .color(TEXT_MUTED),
            )
            .width(Length::Fill)
            .padding(24)
            .align_x(alignment::Horizontal::Center),
        );
    } else if sorted.is_empty() {
        list_col = list_col.push(
            container(
                column![
                    icons::folder_open(32.0, TEXT_MUTED),
                    text("This directory is empty")
                        .size(13)
                        .color(TEXT_SECONDARY),
                    text("Drag & drop local files here to upload via SFTP")
                        .size(11)
                        .color(TEXT_MUTED),
                ]
                .spacing(6)
                .align_x(alignment::Horizontal::Center),
            )
            .width(Length::Fill)
            .padding(32)
            .align_x(alignment::Horizontal::Center),
        );
    } else {
        for entry in sorted {
            list_col = list_col.push(view_entry_row(entry, st.dual_pane));
        }
    }

    let table_box = container(
        column![
            table_head,
            scrollable(list_col)
                .height(Length::Fill)
                .style(dark_scrollable),
        ]
        .spacing(8),
    )
    .width(Length::Fill)
    .height(Length::Fill)
    .padding(12)
    .style(|_| container::Style {
        background: Some(Background::Color(DARK_800)),
        border: Border {
            color: DARK_700,
            width: 1.0,
            radius: 12.0.into(),
        },
        snap: true,
        ..Default::default()
    });

    if st.dual_pane != DualPaneMode::Off {
        let right_box = view_right_pane(st, &peer_servers);
        content = content.push(
            row![table_box, right_box]
                .spacing(12)
                .width(Length::Fill)
                .height(Length::Fill),
        );
    } else {
        content = content.push(table_box);
    }

    if st.show_queue {
        content = content.push(view_transfer_queue(&st.transfer_queue));
    } else if let Some(tr) = &st.transfer {
        content = content.push(view_transfer_toast(tr));
    }

    let base: Element<'a, SftpPageMsg> = content.width(Length::Fill).height(Length::Fill).into();

    if st.drag_hover {
        let overlay = container(
            container(
                column![
                    icons::upload(40.0, BRAND_300),
                    text(format!("Drop files to upload to {}", st.current_path))
                        .size(16)
                        .font(FONT_MONO_BOLD)
                        .color(TEXT_PRIMARY),
                ]
                .spacing(10)
                .align_x(alignment::Horizontal::Center),
            )
            .padding(32)
            .style(modal_card),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .center_x(Length::Fill)
        .center_y(Length::Fill)
        .style(|_| container::Style {
            background: Some(Background::Color(rgba(BRAND_500, 0.18))),
            border: Border {
                color: BRAND_400,
                width: 2.0,
                radius: 12.0.into(),
            },
            snap: true,
            ..Default::default()
        });
        stack![base, overlay]
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    } else {
        base
    }
}

fn view_landing<'a>(loading: bool, error: Option<&'a str>) -> Element<'a, SftpPageMsg> {
    let mut inner = column![
        container(icons::folder_open(42.0, BRAND_400))
            .padding(18)
            .style(|_| container::Style {
                background: Some(Background::Color(rgba(BRAND_500, 0.14))),
                border: Border {
                    color: rgba(BRAND_500, 0.35),
                    width: 1.0,
                    radius: 16.0.into(),
                },
                snap: true,
                ..Default::default()
            }),
        text("File Explorer")
            .size(22)
            .font(FONT_MONO_BOLD)
            .color(TEXT_PRIMARY),
        text("Click to open root directory over SFTP")
            .size(13)
            .color(TEXT_SECONDARY),
        button(
            row![
                icons::folder(15.0, Color::WHITE),
                text(if loading { "Opening..." } else { "Browse /" })
                    .size(13)
                    .font(FONT_MONO_BOLD)
                    .color(Color::WHITE),
            ]
            .spacing(8)
            .align_y(alignment::Vertical::Center),
        )
        .padding([10, 22])
        .style(brand_button)
        .on_press(SftpPageMsg::OpenRoot),
    ]
    .spacing(12)
    .align_x(alignment::Horizontal::Center);

    if let Some(err) = error {
        inner = inner.push(text(err).size(12).color(RED_400));
    }

    container(container(inner).padding(36).style(glass_panel))
        .width(Length::Fill)
        .height(Length::Fill)
        .center_x(Length::Fill)
        .center_y(Length::Fill)
        .into()
}

fn build_breadcrumbs<'a>(current_path: &'a str, copied: bool) -> Element<'a, SftpPageMsg> {
    let mut crumbs = row![
        button(text("/").size(12).font(FONT_MONO_BOLD).color(BRAND_300),)
            .padding([4, 8])
            .style(secondary_button)
            .on_press(SftpPageMsg::Navigate("/".to_string()))
    ]
    .spacing(4)
    .align_y(alignment::Vertical::Center);

    let mut acc = String::new();
    for seg in current_path.split('/').filter(|s| !s.is_empty()) {
        acc = join_remote_path(&acc, seg);
        let target = acc.clone();
        crumbs = crumbs.push(text("/").size(12).color(TEXT_MUTED)).push(
            button(text(seg).size(12).font(FONT_MONO).color(TEXT_LIGHT))
                .padding([4, 7])
                .style(ghost_icon_button)
                .on_press(SftpPageMsg::Navigate(target)),
        );
    }

    container(
        row![
            container(
                scrollable(crumbs)
                    .horizontal()
                    .width(Length::Fill)
                    .style(dark_scrollable),
            )
            .width(Length::Fill)
            .clip(true),
            button(
                row![
                    if copied {
                        icons::check(12.0, GREEN_400)
                    } else {
                        icons::copy(12.0, TEXT_SECONDARY)
                    },
                    text(if copied { "Copied" } else { "Copy" })
                        .size(11)
                        .color(if copied { GREEN_400 } else { TEXT_SECONDARY })
                        .wrapping(text::Wrapping::None),
                ]
                .spacing(4)
                .align_y(alignment::Vertical::Center),
            )
            .padding([4, 8])
            .style(ghost_icon_button)
            .on_press(SftpPageMsg::CopyCurrentPath),
        ]
        .spacing(8)
        .align_y(alignment::Vertical::Center),
    )
    .width(Length::Fill)
    .padding([4, 10])
    .style(|_| container::Style {
        background: Some(Background::Color(DARK_900)),
        border: Border {
            color: DARK_700,
            width: 1.0,
            radius: 8.0.into(),
        },
        snap: true,
        ..Default::default()
    })
    .into()
}

fn view_prompt_bar<'a>(prompt: &'a SftpPrompt, input: &'a str) -> Element<'a, SftpPageMsg> {
    match prompt {
        SftpPrompt::ConfirmDelete { name, is_dir, .. } => container(
            row![
                icons::alert_triangle(16.0, RED_400),
                text(format!(
                    "Delete {} \"{}\" permanently?",
                    if *is_dir { "directory" } else { "file" },
                    name
                ))
                .size(13)
                .color(TEXT_PRIMARY),
                space().width(Length::Fill),
                button(text("Cancel").size(12).color(TEXT_LIGHT))
                    .padding([6, 12])
                    .style(secondary_button)
                    .on_press(SftpPageMsg::PromptCancel),
                button(
                    text("Delete")
                        .size(12)
                        .font(FONT_MONO_BOLD)
                        .color(Color::WHITE)
                )
                .padding([6, 14])
                .style(danger_button)
                .on_press(SftpPageMsg::PromptSubmit),
            ]
            .spacing(10)
            .align_y(alignment::Vertical::Center),
        )
        .width(Length::Fill)
        .padding([10, 14])
        .style(modal_card)
        .into(),
        _ => {
            let (label, placeholder) = match prompt {
                SftpPrompt::NewFolder => ("New Folder Name:", "e.g. backups"),
                SftpPrompt::NewFile => ("New File Name:", "e.g. .env"),
                SftpPrompt::Rename { .. } => ("Rename To:", "New filename"),
                SftpPrompt::Chmod { .. } => ("Octal Mode (chmod):", "e.g. 755 or 644"),
                SftpPrompt::ConfirmDelete { .. } => unreachable!(),
            };
            container(
                row![
                    text(label).size(12).font(FONT_MONO_BOLD).color(TEXT_LIGHT),
                    text_input(placeholder, input)
                        .id(crate::ui::focus::SFTP_PROMPT_INPUT)
                        .on_input(SftpPageMsg::PromptInputChanged)
                        .on_submit(SftpPageMsg::PromptSubmit)
                        .padding([7, 10])
                        .size(12)
                        .font(FONT_MONO)
                        .width(Length::Fill)
                        .style(dark_input),
                    button(text("Cancel").size(12).color(TEXT_LIGHT))
                        .padding([6, 12])
                        .style(secondary_button)
                        .on_press(SftpPageMsg::PromptCancel),
                    button(
                        text("Apply")
                            .size(12)
                            .font(FONT_MONO_BOLD)
                            .color(Color::WHITE)
                    )
                    .padding([6, 14])
                    .style(brand_button)
                    .on_press(SftpPageMsg::PromptSubmit),
                ]
                .spacing(10)
                .align_y(alignment::Vertical::Center),
            )
            .width(Length::Fill)
            .padding([10, 14])
            .style(modal_card)
            .into()
        }
    }
}

fn sort_header_btn<'a>(
    label: &'static str,
    col: SftpSortCol,
    active: SftpSortCol,
    asc: bool,
    width: Length,
) -> Element<'a, SftpPageMsg> {
    let mut r = row![text(label)
        .size(11)
        .font(FONT_MONO_BOLD)
        .color(if active == col { BRAND_300 } else { TEXT_MUTED })]
    .spacing(4)
    .align_y(alignment::Vertical::Center);
    if active == col {
        r = r.push(if asc {
            icons::arrow_up(11.0, BRAND_300)
        } else {
            icons::arrow_down(11.0, BRAND_300)
        });
    }
    button(r)
        .padding([2, 4])
        .width(width)
        .style(|_, _| button::Style {
            background: None,
            snap: true,
            ..Default::default()
        })
        .on_press(SftpPageMsg::ToggleSort(col))
        .into()
}

fn view_entry_row<'a>(entry: &'a SftpEntry, dual_pane: DualPaneMode) -> Element<'a, SftpPageMsg> {
    let path = entry.path.clone();
    let name = entry.filename.clone();
    let is_dir = entry.is_dir;
    let octal = format_permissions_octal(entry.permissions);

    let icon = if is_dir {
        icons::folder(16.0, BRAND_400)
    } else {
        icons::file_text(16.0, TEXT_SECONDARY)
    };

    let mut name_row = row![
        icon,
        container(
            text(truncate_ellipsis(&entry.filename, 36))
                .size(12)
                .font(FONT_MONO)
                .color(if is_dir { TEXT_PRIMARY } else { TEXT_LIGHT })
                .wrapping(text::Wrapping::None),
        )
        .width(Length::Fill)
        .clip(true),
    ]
    .spacing(8)
    .align_y(alignment::Vertical::Center);
    if entry.is_symlink {
        name_row = name_row.push(
            container(text("link").size(9).color(YELLOW_400))
                .padding([1, 5])
                .style(pill_badge(
                    rgba(YELLOW_400, 0.12),
                    rgba(YELLOW_400, 0.3),
                    YELLOW_400,
                )),
        );
    }

    let dual = dual_pane != DualPaneMode::Off;
    let name_btn = button(name_row)
        .padding([4, 6])
        .width(if dual {
            Length::Fill
        } else {
            Length::FillPortion(5)
        })
        .clip(true)
        .style(|_, status| {
            let bg = match status {
                button::Status::Hovered => rgba(BRAND_500, 0.08),
                _ => Color::TRANSPARENT,
            };
            button::Style {
                background: Some(Background::Color(bg)),
                border: Border {
                    radius: 6.0.into(),
                    ..Default::default()
                },
                snap: true,
                ..Default::default()
            }
        })
        .on_press(SftpPageMsg::OpenEntry(path.clone(), is_dir));

    let perms_btn = button(
        container(text(octal).size(11).font(FONT_MONO).color(TEXT_SECONDARY))
            .padding([2, 7])
            .style(|_| container::Style {
                background: Some(Background::Color(DARK_800)),
                border: Border {
                    color: DARK_700,
                    width: 1.0,
                    radius: 6.0.into(),
                },
                snap: true,
                ..Default::default()
            }),
    )
    .width(if dual {
        Length::Shrink
    } else {
        Length::Fixed(PERMS_W)
    })
    .padding(0)
    .style(|_, _| button::Style {
        background: None,
        snap: true,
        ..Default::default()
    })
    .on_press(SftpPageMsg::OpenChmodPrompt(
        path.clone(),
        entry.permissions,
    ));
    let perms_btn = tip(perms_btn, "Change permissions");

    let size_str = if is_dir {
        "--".to_string()
    } else {
        format_bytes(entry.size)
    };

    let mut act_row = row![].spacing(4).width(if dual {
        Length::Shrink
    } else {
        Length::Fixed(ACTIONS_W)
    });
    if !is_dir {
        if dual_pane == DualPaneMode::LocalFs {
            act_row = act_row.push(
                button(text("-> Local").size(10).color(BRAND_300))
                    .padding([4, 6])
                    .style(secondary_button)
                    .on_press(SftpPageMsg::DownloadToLocalPane(path.clone(), name.clone())),
            );
        } else if matches!(dual_pane, DualPaneMode::RemoteServer(_)) {
            act_row = act_row.push(
                button(text("-> Peer").size(10).color(BRAND_300))
                    .padding([4, 6])
                    .style(secondary_button)
                    .on_press(SftpPageMsg::CopyLeftToPeer(path.clone(), name.clone())),
            );
        }
        act_row = act_row
            .push(tip(
                button(icons::edit(13.0, BRAND_400))
                    .padding(5)
                    .style(ghost_icon_button)
                    .on_press(SftpPageMsg::OpenEntry(path.clone(), false)),
                "Edit as text",
            ))
            .push(tip(
                button(icons::download(13.0, GREEN_400))
                    .padding(5)
                    .style(ghost_icon_button)
                    .on_press(SftpPageMsg::DownloadFile(path.clone(), name.clone())),
                "Download...",
            ));
    }
    act_row = act_row
        .push(tip(
            button(icons::copy(13.0, TEXT_SECONDARY))
                .padding(5)
                .style(ghost_icon_button)
                .on_press(SftpPageMsg::CopyItem(entry.clone())),
            "Copy (then Paste in another folder)",
        ))
        .push(tip(
            button(icons::scissors(13.0, TEXT_SECONDARY))
                .padding(5)
                .style(ghost_icon_button)
                .on_press(SftpPageMsg::CutItem(entry.clone())),
            "Cut (then Paste to move)",
        ))
        .push(tip(
            button(icons::sliders(13.0, TEXT_SECONDARY))
                .padding(5)
                .style(ghost_icon_button)
                .on_press(SftpPageMsg::OpenRenamePrompt(path.clone(), name.clone())),
            "Rename",
        ))
        .push(tip(
            button(icons::trash(13.0, RED_400))
                .padding(5)
                .style(danger_ghost_button)
                .on_press(SftpPageMsg::OpenDeletePrompt(path, name, is_dir)),
            "Delete",
        ));

    let size_el = text(size_str)
        .size(11)
        .font(FONT_MONO)
        .color(TEXT_MUTED)
        .width(Length::Fixed(if dual { SIZE_W_DUAL } else { SIZE_W }));
    let body: Element<'a, SftpPageMsg> = if dual {
        column![
            row![name_btn, size_el].align_y(alignment::Vertical::Center),
            row![perms_btn, space().width(Length::Fill), act_row]
                .spacing(6)
                .align_y(alignment::Vertical::Center),
        ]
        .spacing(2)
        .into()
    } else {
        row![name_btn, perms_btn, size_el, act_row]
            .align_y(alignment::Vertical::Center)
            .into()
    };

    mouse_area(
        container(body)
            .width(Length::Fill)
            .padding([6, 10])
            .style(|_| container::Style {
                background: Some(Background::Color(DARK_900)),
                border: Border {
                    color: DARK_700,
                    width: 1.0,
                    radius: 8.0.into(),
                },
                snap: true,
                ..Default::default()
            }),
    )
    .into()
}

fn view_editor<'a>(
    ed: &'a SftpEditorState,
    error: Option<&'a str>,
    status: Option<&'a str>,
) -> Element<'a, SftpPageMsg> {
    let save_btn = button(
        row![
            icons::save(14.0, Color::WHITE),
            text(if ed.saving {
                "Saving..."
            } else if cfg!(target_os = "macos") {
                "Save (Cmd+S)"
            } else {
                "Save (Ctrl+S)"
            })
            .size(12)
            .font(FONT_MONO_BOLD)
            .color(Color::WHITE),
        ]
        .spacing(6)
        .align_y(alignment::Vertical::Center),
    )
    .padding([7, 14])
    .style(brand_button);
    let save_btn = if ed.saving {
        save_btn
    } else {
        save_btn.on_press(SftpPageMsg::EditorSave)
    };

    let header = container(
        row![
            button(
                row![
                    icons::arrow_left(14.0, TEXT_LIGHT),
                    text("Back").size(12).color(TEXT_LIGHT),
                ]
                .spacing(5)
                .align_y(alignment::Vertical::Center),
            )
            .padding([7, 12])
            .style(secondary_button)
            .on_press(SftpPageMsg::EditorClose),
            icons::file_text(16.0, BRAND_400),
            text(&ed.path)
                .size(13)
                .font(FONT_MONO_BOLD)
                .color(TEXT_PRIMARY),
            if ed.dirty {
                container(text("Modified").size(10).color(YELLOW_400))
                    .padding([2, 8])
                    .style(pill_badge(
                        rgba(YELLOW_400, 0.14),
                        rgba(YELLOW_400, 0.35),
                        YELLOW_400,
                    ))
            } else {
                container(text("Saved").size(10).color(GREEN_400))
                    .padding([2, 8])
                    .style(pill_badge(
                        rgba(GREEN_500, 0.14),
                        rgba(GREEN_500, 0.35),
                        GREEN_400,
                    ))
            },
            space().width(Length::Fill),
            save_btn,
        ]
        .spacing(10)
        .align_y(alignment::Vertical::Center),
    )
    .width(Length::Fill)
    .padding(12)
    .style(glass_panel);

    let mut col = column![header].spacing(12).padding(20);

    if let Some(err) = error {
        col = col.push(
            container(text(err).size(12).color(RED_400))
                .width(Length::Fill)
                .padding([8, 12])
                .style(dark_card),
        );
    }
    if let Some(msg) = status {
        col = col.push(
            container(text(msg).size(12).color(GREEN_400))
                .width(Length::Fill)
                .padding([8, 12])
                .style(dark_card),
        );
    }

    let editor_widget = text_editor(&ed.content)
        .font(FONT_MONO)
        .size(13.0)
        .height(Length::Fill)
        .padding(14)
        .style(dark_text_editor)
        .on_action(SftpPageMsg::EditorAction);

    col = col.push(
        container(editor_widget)
            .width(Length::Fill)
            .height(Length::Fill),
    );

    col.width(Length::Fill).height(Length::Fill).into()
}

fn view_right_pane<'a>(
    st: &'a SftpPageState,
    peer_servers: &[(window::Id, String)],
) -> Element<'a, SftpPageMsg> {
    let mut pane_choices = vec![RemotePaneOption {
        window_id: None,
        label: "Local Computer".to_string(),
    }];
    for (wid, label) in peer_servers {
        pane_choices.push(RemotePaneOption {
            window_id: Some(*wid),
            label: format!("Server: {label}"),
        });
    }
    let selected_opt = match st.dual_pane {
        DualPaneMode::RemoteServer(wid) => pane_choices
            .iter()
            .find(|o| o.window_id == Some(wid))
            .cloned()
            .or_else(|| pane_choices.first().cloned()),
        _ => pane_choices.first().cloned(),
    };

    let is_peer = matches!(st.dual_pane, DualPaneMode::RemoteServer(_));
    let up_msg = if is_peer {
        SftpPageMsg::PeerGoUp
    } else {
        SftpPageMsg::LocalGoUp
    };
    let refresh_msg = if is_peer {
        SftpPageMsg::PeerRefresh
    } else {
        SftpPageMsg::LocalRefresh
    };

    let header = row![
        pick_list(pane_choices, selected_opt, SftpPageMsg::SelectRightPane)
            .text_size(12)
            .padding([5, 10])
            .style(dark_pick_list),
        tip(
            button(icons::arrow_up(14.0, TEXT_LIGHT))
                .padding([6, 8])
                .style(secondary_button)
                .on_press(up_msg),
            "Parent folder",
        ),
        tip(
            button(icons::refresh_cw(14.0, TEXT_LIGHT))
                .padding([6, 8])
                .style(secondary_button)
                .on_press(refresh_msg),
            "Reload this folder",
        ),
    ]
    .spacing(6)
    .align_y(alignment::Vertical::Center);

    let path_label = if is_peer {
        st.remote_peer_path.as_str()
    } else if st.local_path == DRIVES_ROOT {
        "Drives"
    } else {
        st.local_path.as_str()
    };

    // The window of the other server can close while this pane shows it.
    let peer_missing = matches!(
        st.dual_pane,
        DualPaneMode::RemoteServer(w) if !peer_servers.iter().any(|(p, _)| *p == w)
    );

    let mut list_col = column![].spacing(4);
    if peer_missing {
        list_col = list_col.push(
            container(
                text("The other server's window is closed. Pick another source above.")
                    .size(12)
                    .color(YELLOW_400),
            )
            .padding(20)
            .width(Length::Fill)
            .align_x(alignment::Horizontal::Center),
        );
    } else if is_peer {
        if st.remote_peer_loading {
            list_col = list_col.push(
                container(
                    text("Loading peer server files...")
                        .size(12)
                        .color(TEXT_MUTED),
                )
                .padding(20)
                .width(Length::Fill)
                .align_x(alignment::Horizontal::Center),
            );
        } else if st.remote_peer_entries.is_empty() {
            list_col = list_col.push(
                container(text("Empty directory").size(12).color(TEXT_SECONDARY))
                    .padding(20)
                    .width(Length::Fill)
                    .align_x(alignment::Horizontal::Center),
            );
        } else {
            for entry in &st.remote_peer_entries {
                let p = entry.path.clone();
                let n = entry.filename.clone();
                let is_dir = entry.is_dir;
                let mut r = row![
                    button(
                        row![
                            if is_dir {
                                icons::folder(14.0, BRAND_400)
                            } else {
                                icons::file_text(14.0, TEXT_SECONDARY)
                            },
                            text(truncate_ellipsis(&entry.filename, 30))
                                .size(12)
                                .font(FONT_MONO)
                                .color(if is_dir { TEXT_PRIMARY } else { TEXT_LIGHT })
                                .wrapping(text::Wrapping::None),
                        ]
                        .spacing(7)
                        .align_y(alignment::Vertical::Center),
                    )
                    .padding([4, 6])
                    .width(Length::Fill)
                    .style(|_, _| button::Style {
                        background: None,
                        snap: true,
                        ..Default::default()
                    })
                    .on_press_maybe(is_dir.then(|| SftpPageMsg::PeerNavigate(p.clone()))),
                    text(if is_dir {
                        "--".to_string()
                    } else {
                        format_bytes(entry.size)
                    })
                    .size(11)
                    .font(FONT_MONO)
                    .color(TEXT_MUTED)
                    .width(Length::Fixed(72.0)),
                ]
                .spacing(6)
                .align_y(alignment::Vertical::Center);

                if !is_dir {
                    r = r.push(
                        button(text("<- Copy").size(10).color(GREEN_400))
                            .padding([4, 7])
                            .style(secondary_button)
                            .on_press(SftpPageMsg::CopyPeerToLeft(p, n)),
                    );
                }

                list_col = list_col.push(container(r).width(Length::Fill).padding([6, 10]).style(
                    |_| container::Style {
                        background: Some(Background::Color(DARK_900)),
                        border: Border {
                            color: DARK_700,
                            width: 1.0,
                            radius: 8.0.into(),
                        },
                        snap: true,
                        ..Default::default()
                    },
                ));
            }
        }
    } else if st.local_loading {
        list_col = list_col.push(
            container(text("Loading local files...").size(12).color(TEXT_MUTED))
                .padding(20)
                .width(Length::Fill)
                .align_x(alignment::Horizontal::Center),
        );
    } else if let Some(err) = &st.local_error {
        list_col = list_col.push(text(err).size(12).color(RED_400));
    } else {
        for entry in &st.local_entries {
            let p = entry.path.clone();
            let is_dir = entry.is_dir;
            let mut r = row![
                button(
                    row![
                        if is_dir {
                            icons::folder(14.0, BRAND_400)
                        } else {
                            icons::file_text(14.0, TEXT_SECONDARY)
                        },
                        text(truncate_ellipsis(&entry.name, 30))
                            .size(12)
                            .font(FONT_MONO)
                            .color(if is_dir { TEXT_PRIMARY } else { TEXT_LIGHT })
                            .wrapping(text::Wrapping::None),
                    ]
                    .spacing(7)
                    .align_y(alignment::Vertical::Center),
                )
                .padding([4, 6])
                .width(Length::Fill)
                .style(|_, _| button::Style {
                    background: None,
                    snap: true,
                    ..Default::default()
                })
                .on_press_maybe(is_dir.then(|| SftpPageMsg::LocalNavigate(p.clone()))),
                text(if is_dir {
                    "--".to_string()
                } else {
                    format_bytes(entry.size)
                })
                .size(11)
                .font(FONT_MONO)
                .color(TEXT_MUTED)
                .width(Length::Fixed(72.0)),
            ]
            .spacing(6)
            .align_y(alignment::Vertical::Center);

            if !is_dir {
                r = r.push(
                    button(text("<- Upload").size(10).color(GREEN_400))
                        .padding([4, 7])
                        .style(secondary_button)
                        .on_press(SftpPageMsg::LocalUploadFile(PathBuf::from(p))),
                );
            }

            list_col = list_col.push(container(r).width(Length::Fill).padding([6, 10]).style(
                |_| container::Style {
                    background: Some(Background::Color(DARK_900)),
                    border: Border {
                        color: DARK_700,
                        width: 1.0,
                        radius: 8.0.into(),
                    },
                    snap: true,
                    ..Default::default()
                },
            ));
        }
    }

    container(
        column![
            header,
            text(truncate_ellipsis(path_label, 52))
                .size(11)
                .font(FONT_MONO)
                .color(TEXT_SECONDARY),
            scrollable(list_col)
                .height(Length::Fill)
                .style(dark_scrollable),
        ]
        .spacing(8),
    )
    .width(Length::Fill)
    .height(Length::Fill)
    .padding(12)
    .style(|_| container::Style {
        background: Some(Background::Color(DARK_800)),
        border: Border {
            color: DARK_700,
            width: 1.0,
            radius: 12.0.into(),
        },
        snap: true,
        ..Default::default()
    })
    .into()
}

fn view_transfer_queue<'a>(queue: &'a [QueuedTransfer]) -> Element<'a, SftpPageMsg> {
    let (waiting, running, finished) = queue_counts(queue);
    let mut list = column![].spacing(6);
    if queue.is_empty() {
        list = list.push(text("No transfers yet.").size(11).color(TEXT_MUTED));
    }
    // Every transfer is listed, newest first; the list scrolls.
    for q in queue.iter().rev() {
        let kind_lbl = match q.kind {
            TransferKind::Upload => "Upload",
            TransferKind::Download => "Download",
            TransferKind::RemoteCopy => "Peer Copy",
        };
        let (status_lbl, status_color) = match &q.status {
            TransferStatus::Pending => ("Waiting".to_string(), TEXT_SECONDARY),
            TransferStatus::Active => {
                let pct = if q.total > 0 {
                    ((q.transferred as f64 / q.total as f64) * 100.0).min(100.0) as u16
                } else {
                    0
                };
                (format!("{pct}%"), BRAND_300)
            }
            TransferStatus::Done => ("Done".to_string(), GREEN_400),
            TransferStatus::Cancelled => ("Cancelled".to_string(), YELLOW_400),
            TransferStatus::Failed(err) => (truncate_ellipsis(err, 28), RED_400),
        };
        let mut r = row![
            text(format!(
                "[{kind_lbl}] {} ({})",
                truncate_ellipsis(&q.filename, 24),
                q.subtitle
            ))
            .size(11)
            .font(FONT_MONO)
            .color(TEXT_LIGHT)
            .width(Length::Fill),
            text(status_lbl)
                .size(11)
                .font(FONT_MONO)
                .color(status_color),
        ]
        .spacing(8)
        .align_y(alignment::Vertical::Center);

        if q.status.is_open() {
            r = r.push(
                button(text("Cancel").size(10).color(RED_400))
                    .padding([3, 7])
                    .style(danger_ghost_button)
                    .on_press(SftpPageMsg::CancelTransfer(q.id.clone())),
            );
        }
        list = list.push(r);
    }

    container(
        column![
            row![
                text("SFTP Transfer Queue")
                    .size(12)
                    .font(FONT_MONO_BOLD)
                    .color(TEXT_PRIMARY),
                text(format!(
                    "{running} running, {waiting} waiting, {finished} finished (up to {MAX_PARALLEL_TRANSFERS} at a time)"
                ))
                .size(11)
                .color(TEXT_SECONDARY)
                .width(Length::Fill),
                button(text("Clear Finished").size(11).color(TEXT_LIGHT))
                    .padding([4, 8])
                    .style(secondary_button)
                    .on_press(SftpPageMsg::ClearCompletedTransfers),
                tip(
                    button(icons::x_close(12.0, TEXT_MUTED))
                        .padding(3)
                        .style(ghost_icon_button)
                        .on_press(SftpPageMsg::ToggleQueueDrawer),
                    "Hide the queue",
                ),
            ]
            .spacing(8)
            .align_y(alignment::Vertical::Center),
            container(scrollable(list).style(dark_scrollable)).max_height(170.0),
        ]
        .spacing(8),
    )
    .width(Length::Fill)
    .padding(12)
    .style(modal_card)
    .into()
}

fn view_transfer_toast<'a>(tr: &'a SftpProgress) -> Element<'a, SftpPageMsg> {
    let pct = tr
        .transferred
        .saturating_mul(100)
        .checked_div(tr.total)
        .unwrap_or(100)
        .min(100) as u16;
    let label = match tr.kind {
        TransferKind::Upload => "Uploading",
        TransferKind::Download => "Downloading",
        TransferKind::RemoteCopy => "Copying",
    };

    let fill_p = pct.max(1);
    let rem_p = 100u16
        .saturating_sub(fill_p)
        .max(if fill_p == 100 { 0 } else { 1 });

    let mut bar_row = row![container(space().width(Length::Fill).height(6.0))
        .width(Length::FillPortion(fill_p))
        .style(|_| container::Style {
            background: Some(Background::Color(BRAND_500)),
            border: Border {
                radius: 4.0.into(),
                ..Default::default()
            },
            snap: true,
            ..Default::default()
        })];
    if rem_p > 0 {
        bar_row = bar_row.push(space().width(Length::FillPortion(rem_p)));
    }

    container(
        column![
            row![
                text(format!("{label} {}", tr.filename))
                    .size(12)
                    .font(FONT_MONO_BOLD)
                    .color(TEXT_PRIMARY),
                space().width(Length::Fill),
                text(format!(
                    "{pct}%  ({} / {})",
                    format_bytes(tr.transferred),
                    format_bytes(tr.total)
                ))
                .size(11)
                .font(FONT_MONO)
                .color(TEXT_SECONDARY),
                button(icons::x_close(12.0, TEXT_MUTED))
                    .padding(3)
                    .style(ghost_icon_button)
                    .on_press(SftpPageMsg::DismissTransfer),
            ]
            .spacing(8)
            .align_y(alignment::Vertical::Center),
            container(bar_row)
                .width(Length::Fill)
                .style(|_| container::Style {
                    background: Some(Background::Color(DARK_700)),
                    border: Border {
                        radius: 4.0.into(),
                        ..Default::default()
                    },
                    snap: true,
                    ..Default::default()
                }),
        ]
        .spacing(6),
    )
    .width(Length::Fill)
    .padding(12)
    .style(modal_card)
    .into()
}

fn cmp_entries(a: &SftpEntry, b: &SftpEntry, col: SftpSortCol, asc: bool) -> std::cmp::Ordering {
    match (a.is_dir, b.is_dir) {
        (true, false) => return std::cmp::Ordering::Less,
        (false, true) => return std::cmp::Ordering::Greater,
        _ => {}
    }
    let ord = match col {
        SftpSortCol::Name => a
            .filename
            .to_ascii_lowercase()
            .cmp(&b.filename.to_ascii_lowercase()),
        SftpSortCol::Permissions => a.permissions.cmp(&b.permissions),
        SftpSortCol::Size => a.size.cmp(&b.size),
    };
    if asc {
        ord
    } else {
        ord.reverse()
    }
}

fn format_bytes(b: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let f = b as f64;
    if f >= GB {
        format!("{:.1} GB", f / GB)
    } else if f >= MB {
        format!("{:.1} MB", f / MB)
    } else if f >= KB {
        format!("{:.1} KB", f / KB)
    } else {
        format!("{b} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::sync::Semaphore;
    use tokio_util::sync::CancellationToken;

    fn queued(status: TransferStatus) -> QueuedTransfer {
        QueuedTransfer {
            id: "t".into(),
            kind: TransferKind::Upload,
            filename: "f".into(),
            subtitle: String::new(),
            transferred: 0,
            total: 1,
            status,
        }
    }

    #[test]
    fn names_get_room_with_two_panes_at_the_default_window_size() {
        // 1280 px window: about 456 px inside each of the two lists.
        let pane = 456.0;
        // The old single-line layout left 456 - 105 - 95 - 220 = 36 px.
        assert!(name_room(pane, true) >= 300.0);
        assert_eq!(name_room(pane, true), pane - SIZE_W_DUAL);
        assert_eq!(
            name_room(1000.0, false),
            1000.0 - PERMS_W - SIZE_W - ACTIONS_W
        );
        assert_eq!(name_room(10.0, false), 0.0);
    }

    #[test]
    fn queue_counts_split_waiting_running_finished() {
        let q = vec![
            queued(TransferStatus::Pending),
            queued(TransferStatus::Pending),
            queued(TransferStatus::Active),
            queued(TransferStatus::Done),
            queued(TransferStatus::Cancelled),
            queued(TransferStatus::Failed("x".into())),
        ];
        assert_eq!(queue_counts(&q), (2, 1, 3));
        assert!(TransferStatus::Pending.is_open() && TransferStatus::Active.is_open());
        assert!(!TransferStatus::Done.is_open() && !TransferStatus::Cancelled.is_open());
    }

    #[tokio::test]
    async fn only_the_allowed_number_of_transfers_hold_a_slot() {
        let slots = Arc::new(Semaphore::new(MAX_PARALLEL_TRANSFERS));
        let cancel = CancellationToken::new();
        let mut held = Vec::new();
        for _ in 0..MAX_PARALLEL_TRANSFERS {
            held.push(
                transfer_slot(slots.clone(), &cancel)
                    .await
                    .expect("free slot"),
            );
        }
        // The next one waits...
        let waiting = tokio::spawn({
            let slots = slots.clone();
            let cancel = cancel.clone();
            async move { transfer_slot(slots, &cancel).await.is_some() }
        });
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
        // ...until a running transfer ends.
        held.pop();
        assert!(waiting.await.expect("task"));
    }

    #[tokio::test]
    async fn a_waiting_transfer_can_be_cancelled_before_it_starts() {
        let slots = Arc::new(Semaphore::new(1));
        let running = CancellationToken::new();
        let _held = transfer_slot(slots.clone(), &running)
            .await
            .expect("free slot");
        let cancel = CancellationToken::new();
        let waiting = tokio::spawn({
            let slots = slots.clone();
            let cancel = cancel.clone();
            async move { transfer_slot(slots, &cancel).await.is_none() }
        });
        tokio::task::yield_now().await;
        cancel.cancel();
        assert!(waiting.await.expect("task"));
        // The cancelled waiter took no slot.
        assert_eq!(slots.available_permits(), 0);
        drop(_held);
        assert_eq!(slots.available_permits(), 1);
    }

    #[test]
    fn dropped_folders_are_reported_not_ignored() {
        let dir = std::env::temp_dir().join(format!("glyph-drop-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).expect("create dir");
        let file = dir.join("a.txt");
        std::fs::write(&file, b"x").expect("write file");
        let (files, skipped) = split_dropped(vec![file.clone(), dir.join("sub")]);
        assert_eq!(files, vec![file]);
        assert_eq!(skipped, vec!["sub".to_string()]);
        assert!(skipped_drop_message(&skipped).is_some_and(|m| m.contains("\"sub\"")));
        assert_eq!(skipped_drop_message(&[]), None);
        assert!(skipped_drop_message(&["a".into(), "b".into()])
            .is_some_and(|m| m.starts_with("2 dropped items")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn drive_list_survives_refresh_and_up() {
        // Up from the drive list, in either spelling, stays on the drive list.
        assert_eq!(local_parent_path(DRIVES_ROOT), DRIVES_ROOT);
        assert_eq!(local_parent_path("Drives"), DRIVES_ROOT);
        #[cfg(target_os = "windows")]
        {
            // The listing reports the sentinel as its path, so Refresh works.
            let (path, _) = list_local_dir(DRIVES_ROOT).expect("drive list");
            assert_eq!(path, DRIVES_ROOT);
            let (again, drives) = list_local_dir(&path).expect("refresh");
            assert_eq!(again, DRIVES_ROOT);
            assert!(!drives.is_empty());
            assert_eq!(local_parent_path("C:\\"), DRIVES_ROOT);
        }
    }

    #[test]
    fn closing_the_peer_window_falls_back_to_the_local_pane() {
        let peer = window::Id::unique();
        let mut st = SftpPageState {
            dual_pane: DualPaneMode::RemoteServer(peer),
            ..Default::default()
        };
        assert!(!st.peer_closed(window::Id::unique()));
        assert_eq!(st.dual_pane, DualPaneMode::RemoteServer(peer));
        assert!(st.peer_closed(peer));
        assert_eq!(st.dual_pane, DualPaneMode::LocalFs);
        assert!(st.error.is_some());
    }

    #[test]
    fn escape_closes_the_prompt() {
        let mut st = SftpPageState::default();
        assert!(!st.close_innermost());
        st.prompt = Some(SftpPrompt::NewFolder);
        st.prompt_input = "x".into();
        assert!(st.close_innermost());
        assert!(st.prompt.is_none() && st.prompt_input.is_empty());
    }
}
