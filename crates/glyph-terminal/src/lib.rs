pub mod emulator;
pub mod highlights;
pub mod mouse;
pub mod recorder;
pub mod themes;
pub mod widget;

pub use emulator::{encode_iced_key, encode_paste, SelectionKind, TerminalEmulator};
pub use highlights::{
    compile_highlight_rules, compute_line_highlights, highlights_by_column, CompiledHighlightRule,
};
pub use mouse::{encode_mouse_report, MouseAction, MouseButton};
pub use recorder::{default_logs_dir, export_plain_log, SessionRecorder};
pub use themes::{TerminalPalette, TerminalThemeId};
pub use widget::{TerminalCanvas, TerminalEvent};
