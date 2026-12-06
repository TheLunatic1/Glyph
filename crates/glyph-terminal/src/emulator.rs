use crate::themes::TerminalThemeId;
use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Boundary, Column, Direction, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::search::{Match, RegexSearch};
use alacritty_terminal::term::test::TermSize;
use alacritty_terminal::term::{Config, RenderableContent, Term, TermMode};
use alacritty_terminal::vte::ansi::{Color as AnsiColor, NamedColor, Processor, Rgb};
use iced::keyboard::key::Named;
use iced::keyboard::{Key, Modifiers};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

static NEXT_EMULATOR_ID: AtomicU64 = AtomicU64::new(1);

/// Collects the events alacritty raises while parsing output, so the emulator can turn
/// them into replies for the remote side after each chunk.
#[derive(Clone, Default)]
pub struct TermEventSink {
    events: Arc<Mutex<Vec<Event>>>,
}

impl EventListener for TermEventSink {
    fn send_event(&self, event: Event) {
        // Clipboard requests (OSC 52) are deliberately not collected: output from a remote
        // host must not be able to read or replace the local clipboard.
        if matches!(
            event,
            Event::PtyWrite(_)
                | Event::ColorRequest(..)
                | Event::TextAreaSizeRequest(_)
                | Event::Title(_)
                | Event::ResetTitle
                | Event::Bell
        ) {
            if let Ok(mut events) = self.events.lock() {
                events.push(event);
            }
        }
    }
}

/// How a mouse selection grows from the cell where it started.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SelectionKind {
    /// Character by character.
    #[default]
    Simple,
    /// Whole words (double-click).
    Word,
    /// Whole lines (triple-click).
    Line,
}

pub struct TerminalEmulator {
    pub(crate) term: Term<TermEventSink>,
    sink: TermEventSink,
    processor: Processor,
    cols: usize,
    rows: usize,
    pub search_query: String,
    pub active_match: Option<Match>,
    id: u64,
    generation: u64,
    replies: Vec<u8>,
    title: Option<String>,
    bell_pending: bool,
    theme: TerminalThemeId,
}

impl TerminalEmulator {
    pub fn new(cols: usize, rows: usize) -> Self {
        let cols = cols.max(10);
        let rows = rows.max(4);
        let size = TermSize::new(cols, rows);
        let config = Config {
            scrolling_history: 10_000,
            ..Config::default()
        };
        let sink = TermEventSink::default();
        let term = Term::new(config, &size, sink.clone());
        Self {
            term,
            sink,
            processor: Processor::new(),
            cols,
            rows,
            search_query: String::new(),
            active_match: None,
            id: NEXT_EMULATOR_ID.fetch_add(1, Ordering::Relaxed),
            generation: 0,
            replies: Vec::new(),
            title: None,
            bell_pending: false,
            theme: TerminalThemeId::default(),
        }
    }

    pub fn cols(&self) -> usize {
        self.cols
    }

    pub fn rows(&self) -> usize {
        self.rows
    }

    /// `(emulator id, change counter)`. The pair changes whenever anything that affects
    /// what is drawn has changed, so a renderer can keep its last frame while it is equal.
    pub fn render_key(&self) -> (u64, u64) {
        (self.id, self.generation)
    }

    fn touch(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }

    /// Feeds text that Glyph itself generated (banners, notices, agent output). Terminal
    /// queries inside it are not answered.
    pub fn feed_bytes(&mut self, bytes: &[u8]) {
        self.advance(bytes);
        self.replies.clear();
    }

    /// Feeds output received from the remote side and returns the bytes the terminal must
    /// send back: cursor position reports, device attributes, colour and size reports.
    /// The caller writes them to the same session the output came from.
    #[must_use = "the returned bytes are the terminal's answers and must be sent to the session"]
    pub fn feed_remote(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.advance(bytes);
        std::mem::take(&mut self.replies)
    }

    fn advance(&mut self, bytes: &[u8]) {
        self.processor.advance(&mut self.term, bytes);
        self.touch();

        let events = match self.sink.events.lock() {
            Ok(mut guard) => std::mem::take(&mut *guard),
            Err(_) => return,
        };
        for event in events {
            match event {
                Event::PtyWrite(text) => self.replies.extend_from_slice(text.as_bytes()),
                Event::ColorRequest(index, format) => {
                    let rgb = self.query_color(index);
                    self.replies.extend_from_slice(format(rgb).as_bytes());
                }
                Event::TextAreaSizeRequest(format) => {
                    let size = WindowSize {
                        num_lines: self.rows.min(u16::MAX as usize) as u16,
                        num_cols: self.cols.min(u16::MAX as usize) as u16,
                        cell_width: 8,
                        cell_height: 18,
                    };
                    self.replies.extend_from_slice(format(size).as_bytes());
                }
                Event::Title(title) => self.title = Some(title),
                Event::ResetTitle => self.title = None,
                Event::Bell => self.bell_pending = true,
                _ => {}
            }
        }
    }

    /// Colour reported for an OSC 4/10/11/12 query: the value the application set, or else
    /// the colour of the active theme.
    fn query_color(&self, index: usize) -> Rgb {
        if let Some(rgb) = self.term.colors()[index] {
            return rgb;
        }
        let palette = self.theme.palette();
        let color = match index {
            0..=255 => palette.resolve(AnsiColor::Indexed(index as u8), self.term.colors(), false),
            i if i == NamedColor::Background as usize => palette.background,
            i if i == NamedColor::Cursor as usize => palette.cursor,
            _ => palette.foreground,
        };
        let channel = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
        Rgb {
            r: channel(color.r),
            g: channel(color.g),
            b: channel(color.b),
        }
    }

    /// Theme used to answer colour queries. Call it when the displayed theme changes.
    pub fn set_theme(&mut self, theme: TerminalThemeId) {
        self.theme = theme;
    }

    /// Window title set by the remote application (OSC 0/2), if any.
    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    /// Returns `true` once after the remote side rang the bell.
    pub fn take_bell(&mut self) -> bool {
        std::mem::take(&mut self.bell_pending)
    }

    pub fn resize(&mut self, cols: usize, rows: usize) -> bool {
        let cols = cols.max(10);
        let rows = rows.max(4);
        if cols == self.cols && rows == self.rows {
            return false;
        }
        self.cols = cols;
        self.rows = rows;
        let size = TermSize::new(cols, rows);
        self.term.resize(size);
        self.touch();
        true
    }

    pub fn clear(&mut self) {
        self.processor
            .advance(&mut self.term, b"\x1b[3J\x1b[2J\x1b[H");
        self.term.selection = None;
        self.touch();
    }

    pub fn scroll_display(&mut self, lines: i32) {
        if lines != 0 {
            self.term.scroll_display(Scroll::Delta(lines));
            self.touch();
        }
    }

    pub fn start_selection(&mut self, viewport_col: usize, viewport_row: usize) {
        self.start_selection_with(SelectionKind::Simple, viewport_col, viewport_row);
    }

    pub fn start_selection_with(
        &mut self,
        kind: SelectionKind,
        viewport_col: usize,
        viewport_row: usize,
    ) {
        let point = self.viewport_point(viewport_col, viewport_row);
        let ty = match kind {
            SelectionKind::Simple => SelectionType::Simple,
            SelectionKind::Word => SelectionType::Semantic,
            SelectionKind::Line => SelectionType::Lines,
        };
        let mut selection = Selection::new(ty, point, Side::Left);
        if kind != SelectionKind::Simple {
            selection.update(point, Side::Right);
        }
        self.term.selection = Some(selection);
        self.touch();
    }

    pub fn update_selection(&mut self, viewport_col: usize, viewport_row: usize) {
        let point = self.viewport_point(viewport_col, viewport_row);
        if let Some(sel) = &mut self.term.selection {
            sel.update(point, Side::Right);
        }
        self.touch();
    }

    pub fn clear_selection(&mut self) {
        if self.term.selection.take().is_some() {
            self.touch();
        }
    }

    pub fn selected_text(&self) -> Option<String> {
        self.term.selection_to_string().filter(|s| !s.is_empty())
    }

    fn viewport_point(&self, col: usize, row: usize) -> Point {
        let offset = self.term.grid().display_offset();
        let c = Column(col.min(self.cols.saturating_sub(1)));
        let r = row.min(self.rows.saturating_sub(1));
        alacritty_terminal::term::viewport_to_point(offset, Point::new(r, c))
    }

    /// Modes the remote application has switched on (mouse reporting, bracketed paste,
    /// alternate screen, ...).
    pub fn mode(&self) -> TermMode {
        *self.term.mode()
    }

    pub fn app_cursor_mode(&self) -> bool {
        self.term.mode().contains(TermMode::APP_CURSOR)
    }

    pub fn bracketed_paste_mode(&self) -> bool {
        self.term.mode().contains(TermMode::BRACKETED_PASTE)
    }

    /// The application asked for mouse events (any of the click, drag or motion modes).
    pub fn mouse_reporting(&self) -> bool {
        self.term.mode().intersects(TermMode::MOUSE_MODE)
    }

    pub fn alt_screen(&self) -> bool {
        self.term.mode().contains(TermMode::ALT_SCREEN)
    }

    /// Bytes to send for pasted `text`. Line breaks become carriage returns, as if typed.
    /// When the application enabled bracketed paste (mode 2004) the text is wrapped in
    /// `ESC[200~ ... ESC[201~` so a shell inserts it instead of running it line by line;
    /// escape and Ctrl+C characters are removed first so the pasted text cannot close the
    /// bracket early.
    pub fn paste_bytes(&self, text: &str) -> Vec<u8> {
        encode_paste(text, self.bracketed_paste_mode())
    }

    /// Arrow-key bytes for a wheel movement of `lines` (positive = up) when the alternate
    /// screen is showing and the application left "alternate scroll" on, which is how
    /// pagers and editors without mouse support are scrolled. `None` when the wheel should
    /// scroll the local scrollback instead.
    pub fn alternate_scroll_bytes(&self, lines: i32) -> Option<Vec<u8>> {
        let mode = self.term.mode();
        if lines == 0
            || mode.intersects(TermMode::MOUSE_MODE)
            || !mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL)
        {
            return None;
        }
        let dir = if lines > 0 { b'A' } else { b'B' };
        let one = cursor_seq(dir, Modifiers::empty(), self.app_cursor_mode());
        Some(one.repeat(lines.unsigned_abs().min(100) as usize))
    }

    pub fn renderable(&self) -> RenderableContent<'_> {
        self.term.renderable_content()
    }

    /// Moves the search to `query`. While the query is being typed (it differs from the
    /// previous call) the current match is kept if it still matches; otherwise the search
    /// steps to the next match (`forward`) or the previous one, wrapping around the buffer.
    pub fn search(&mut self, query: &str, forward: bool) -> bool {
        let query_changed = query != self.search_query;
        self.search_query = query.to_string();
        self.touch();
        if query.is_empty() {
            self.active_match = None;
            return false;
        }
        let escaped = escape_regex_literal(query);
        let Ok(mut dfas) = RegexSearch::new(&escaped) else {
            self.active_match = None;
            return false;
        };

        // The stored match may point outside the grid after a resize or a cleared
        // scrollback, and stepping from the first or last cell must wrap instead of leaving
        // the grid: an out-of-range origin makes alacritty index past its storage.
        let origin = match self.active_match.as_ref() {
            Some(m) => {
                let start = m.start().grid_clamp(&self.term, Boundary::Grid);
                if query_changed {
                    start
                } else if forward {
                    start.add(&self.term, Boundary::None, 1)
                } else {
                    start.sub(&self.term, Boundary::None, 1)
                }
            }
            None => Point::new(Line(0), Column(0)),
        };

        let dir = if forward {
            Direction::Right
        } else {
            Direction::Left
        };

        let found = self
            .term
            .search_next(&mut dfas, origin, dir, Side::Left, None);

        if let Some(ref m) = found {
            self.term.scroll_to_point(*m.start());
        }
        self.active_match = found.clone();
        found.is_some()
    }

    pub fn clear_search(&mut self) {
        self.search_query.clear();
        self.active_match = None;
        self.touch();
    }

    pub fn is_in_active_match(&self, point: Point) -> bool {
        self.active_match
            .as_ref()
            .is_some_and(|m| point >= *m.start() && point <= *m.end())
    }

    /// Reads visible screen text lines (helpful for tests and accessibility).
    pub fn visible_lines(&self) -> Vec<String> {
        self.visible_rows_with_columns()
            .into_iter()
            .map(|(line, _)| line)
            .collect()
    }

    /// Visible text per row together with the grid column of every character, with
    /// trailing blanks removed. A double-width character occupies two columns but is one
    /// character, so the column list is what maps a character offset back to the grid.
    pub fn visible_rows_with_columns(&self) -> Vec<(String, Vec<usize>)> {
        let mut rows: Vec<(String, Vec<usize>)> = vec![(String::new(), Vec::new()); self.rows];
        let content = self.term.renderable_content();
        let offset = content.display_offset as i32;
        for indexed in content.display_iter {
            if indexed.cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }
            let row = indexed.point.line.0 + offset;
            if row >= 0 && (row as usize) < self.rows {
                let (text, columns) = &mut rows[row as usize];
                text.push(indexed.cell.c);
                columns.push(indexed.point.column.0);
            }
        }
        for (text, columns) in &mut rows {
            let kept = text.trim_end().chars().count();
            text.truncate(text.trim_end().len());
            columns.truncate(kept);
        }
        rows
    }

    /// Exports the entire terminal scrollback plus visible screen text as plain UTF-8 lines.
    pub fn all_text(&self) -> String {
        let grid = self.term.grid();
        let top = grid.topmost_line();
        let bottom = grid.bottommost_line();
        let raw = self.term.bounds_to_string(
            Point::new(top, Column(0)),
            Point::new(bottom, Column(self.cols.saturating_sub(1))),
        );
        let trimmed: Vec<&str> = raw.lines().map(str::trim_end).collect();
        // Strip trailing completely empty lines
        let end = trimmed
            .iter()
            .rposition(|l| !l.is_empty())
            .map(|i| i + 1)
            .unwrap_or(0);
        trimmed[..end].join("\n")
    }

    /// 1-based cursor `(row, col)`, as an ANSI cursor position report would give it.
    pub fn cursor_position_1based(&self) -> (usize, usize) {
        let pt = self.term.grid().cursor.point;
        let row = (pt.line.0.max(0) as usize) + 1;
        let col = pt.column.0 + 1;
        (row, col)
    }
}

/// See [`TerminalEmulator::paste_bytes`].
pub fn encode_paste(text: &str, bracketed: bool) -> Vec<u8> {
    let normalized = text.replace("\r\n", "\r").replace('\n', "\r");
    if !bracketed {
        return normalized.into_bytes();
    }
    let filtered: String = normalized
        .chars()
        .filter(|c| !matches!(c, '\x1b' | '\x03'))
        .collect();
    let mut out = Vec::with_capacity(filtered.len() + 12);
    out.extend_from_slice(b"\x1b[200~");
    out.extend_from_slice(filtered.as_bytes());
    out.extend_from_slice(b"\x1b[201~");
    out
}

fn escape_regex_literal(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for ch in input.chars() {
        if matches!(
            ch,
            '\\' | '.' | '+' | '*' | '?' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '^' | '$'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Converts an Iced key event into xterm/VT100 wire bytes.
pub fn encode_iced_key(
    key: &Key,
    modifiers: Modifiers,
    text: Option<&str>,
    app_cursor: bool,
) -> Option<Vec<u8>> {
    let ctrl = modifiers.control();
    let alt = modifiers.alt();
    let shift = modifiers.shift();

    if let Key::Named(named) = key {
        let bytes: Option<Vec<u8>> = match named {
            Named::Enter => Some(vec![b'\r']),
            Named::Backspace => Some(if alt { vec![0x1b, 0x7f] } else { vec![0x7f] }),
            Named::Tab => Some(if shift {
                b"\x1b[Z".to_vec()
            } else {
                vec![b'\t']
            }),
            Named::Escape => Some(vec![0x1b]),
            Named::Space => {
                if ctrl {
                    Some(vec![0x00])
                } else if alt {
                    Some(vec![0x1b, b' '])
                } else {
                    Some(vec![b' '])
                }
            }
            Named::ArrowUp => Some(cursor_seq(b'A', modifiers, app_cursor)),
            Named::ArrowDown => Some(cursor_seq(b'B', modifiers, app_cursor)),
            Named::ArrowRight => Some(cursor_seq(b'C', modifiers, app_cursor)),
            Named::ArrowLeft => Some(cursor_seq(b'D', modifiers, app_cursor)),
            Named::Home => Some(if app_cursor {
                b"\x1bOH".to_vec()
            } else {
                b"\x1b[H".to_vec()
            }),
            Named::End => Some(if app_cursor {
                b"\x1bOF".to_vec()
            } else {
                b"\x1b[F".to_vec()
            }),
            Named::Insert => Some(b"\x1b[2~".to_vec()),
            Named::Delete => Some(b"\x1b[3~".to_vec()),
            Named::PageUp => Some(b"\x1b[5~".to_vec()),
            Named::PageDown => Some(b"\x1b[6~".to_vec()),
            Named::F1 => Some(b"\x1bOP".to_vec()),
            Named::F2 => Some(b"\x1bOQ".to_vec()),
            Named::F3 => Some(b"\x1bOR".to_vec()),
            Named::F4 => Some(b"\x1bOS".to_vec()),
            Named::F5 => Some(b"\x1b[15~".to_vec()),
            Named::F6 => Some(b"\x1b[17~".to_vec()),
            Named::F7 => Some(b"\x1b[18~".to_vec()),
            Named::F8 => Some(b"\x1b[19~".to_vec()),
            Named::F9 => Some(b"\x1b[20~".to_vec()),
            Named::F10 => Some(b"\x1b[21~".to_vec()),
            Named::F11 => Some(b"\x1b[23~".to_vec()),
            Named::F12 => Some(b"\x1b[24~".to_vec()),
            _ => None,
        };
        if bytes.is_some() {
            return bytes;
        }
    }

    if let Key::Character(c_str) = key {
        let mut ch_iter = c_str.chars();
        if let Some(ch) = ch_iter.next() {
            if ctrl {
                let lower = ch.to_ascii_lowercase();
                let code = match lower {
                    'a'..='z' => Some((lower as u8) - b'a' + 1),
                    '[' => Some(0x1b),
                    '\\' => Some(0x1c),
                    ']' => Some(0x1d),
                    '^' | '6' => Some(0x1e),
                    '_' | '-' => Some(0x1f),
                    '@' | '2' => Some(0x00),
                    _ => None,
                };
                if let Some(byte) = code {
                    return Some(if alt { vec![0x1b, byte] } else { vec![byte] });
                }
            }
        }
    }

    if let Some(txt) = text {
        if !txt.is_empty() && !ctrl {
            let mut out = Vec::new();
            if alt {
                out.push(0x1b);
            }
            out.extend_from_slice(txt.as_bytes());
            return Some(out);
        }
    }

    if let Key::Character(c_str) = key {
        if !ctrl {
            let mut out = Vec::new();
            if alt {
                out.push(0x1b);
            }
            out.extend_from_slice(c_str.as_bytes());
            return Some(out);
        }
    }

    None
}

fn cursor_seq(dir: u8, mods: Modifiers, app_cursor: bool) -> Vec<u8> {
    let mod_code =
        1 + u8::from(mods.shift()) + (u8::from(mods.alt()) * 2) + (u8::from(mods.control()) * 4);
    if mod_code > 1 {
        format!("\x1b[1;{mod_code}{}", dir as char).into_bytes()
    } else if app_cursor {
        vec![0x1b, b'O', dir]
    } else {
        vec![0x1b, b'[', dir]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ansi_parsing_and_visible_lines() {
        let mut emu = TerminalEmulator::new(40, 10);
        emu.feed_bytes(b"\x1b[32mHello Glyph\x1b[0m\r\nSecond line");
        let lines = emu.visible_lines();
        assert_eq!(lines[0], "Hello Glyph");
        assert_eq!(lines[1], "Second line");
        assert_eq!(emu.cursor_position_1based(), (2, 12));
        let all = emu.all_text();
        assert!(all.contains("Hello Glyph"));
        assert!(all.contains("Second line"));
    }

    #[test]
    fn resize_and_search_work() {
        let mut emu = TerminalEmulator::new(40, 5);
        emu.feed_bytes(b"line1 alpha\r\nline2 beta\r\nline3 alpha\r\n");
        assert!(emu.search("beta", true));
        assert!(emu.active_match.is_some());
        assert!(emu.resize(80, 24));
        assert_eq!(emu.cols(), 80);
        assert_eq!(emu.rows(), 24);
    }

    fn match_start(emu: &TerminalEmulator) -> (i32, usize) {
        let m = emu.active_match.as_ref().expect("active match");
        (m.start().line.0, m.start().column.0)
    }

    #[test]
    fn search_in_fresh_session_with_match_at_top_left_does_not_panic() {
        // No scrollback, and the only match starts in the very first cell: the state a
        // login banner leaves a new session in. Typing a query calls search(.., false)
        // once per keystroke.
        let mut emu = TerminalEmulator::new(40, 6);
        emu.feed_bytes(b"Last login: Mon Jan  1 00:00:00 2026");
        assert!(emu.search("L", false));
        assert_eq!(match_start(&emu), (0, 0));
        assert!(emu.search("La", false));
        assert_eq!(match_start(&emu), (0, 0));
        assert!(emu.search("Las", false));
        assert_eq!(match_start(&emu), (0, 0));

        // Previous and next from the only match wrap back onto it.
        assert!(emu.search("Las", false));
        assert_eq!(match_start(&emu), (0, 0));
        assert!(emu.search("Las", true));
        assert_eq!(match_start(&emu), (0, 0));

        // A query that no longer matches clears the match without panicking.
        assert!(!emu.search("Lasz", false));
        assert!(emu.active_match.is_none());
    }

    #[test]
    fn search_next_from_bottom_right_cell_wraps() {
        let mut emu = TerminalEmulator::new(10, 4);
        // Fill the grid so the last cell of the bottom line holds a match, without
        // scrolling: "x" at (0,0) and at (3,9).
        emu.feed_bytes(b"x\x1b[4;10Hx");
        assert!(emu.search("x", true));
        let first = match_start(&emu);
        assert!(emu.search("x", true));
        let second = match_start(&emu);
        assert_ne!(first, second);
        assert!([first, second].contains(&(3, 9)));
        assert!([first, second].contains(&(0, 0)));
        // Step again in both directions from each end.
        for forward in [true, true, false, false, false] {
            assert!(emu.search("x", forward));
        }
    }

    #[test]
    fn search_steps_through_matches_and_wraps_in_both_directions() {
        let mut emu = TerminalEmulator::new(20, 5);
        emu.feed_bytes(b"alpha\r\nbeta\r\nalpha\r\ngamma alpha");
        assert!(emu.search("alpha", true));
        let mut seen = vec![match_start(&emu)];
        for _ in 0..3 {
            assert!(emu.search("alpha", true));
            seen.push(match_start(&emu));
        }
        assert_eq!(seen, vec![(0, 0), (2, 0), (3, 6), (0, 0)]);
        assert!(emu.search("alpha", false));
        assert_eq!(match_start(&emu), (3, 6));
    }

    #[test]
    fn search_survives_resize_and_clear_with_a_stale_match() {
        let mut emu = TerminalEmulator::new(80, 6);
        emu.feed_bytes(b"\x1b[1;70Hneedle\x1b[6;1Hneedle");
        assert!(emu.search("needle", true));
        assert!(emu.search("needle", true));
        // The stored match now points at columns that no longer exist.
        emu.resize(20, 4);
        emu.search("needle", true);
        emu.search("needle", false);
        // Clearing moves or drops lines under the stored match as well.
        emu.clear();
        emu.search("needle", true);
        emu.search("needle", false);
        emu.search("needl", false);
    }

    #[test]
    fn search_with_scrollback_does_not_panic() {
        let mut emu = TerminalEmulator::new(20, 4);
        for i in 0..50 {
            emu.feed_bytes(format!("row {i} hit\r\n").as_bytes());
        }
        for forward in [false, false, true, true, true] {
            assert!(emu.search("hit", forward));
        }
        for _ in 0..120 {
            assert!(emu.search("hit", false));
        }
    }

    #[test]
    fn answers_cursor_position_and_device_attribute_queries() {
        let mut emu = TerminalEmulator::new(40, 10);
        let reply = emu.feed_remote(b"ab\r\ncd\x1b[6n");
        assert_eq!(reply, b"\x1b[2;3R");

        let reply = emu.feed_remote(b"\x1b[c");
        assert!(
            reply.starts_with(b"\x1b[?") && reply.ends_with(b"c"),
            "unexpected DA1 reply: {:?}",
            String::from_utf8_lossy(&reply)
        );

        // Device status "OK".
        assert_eq!(emu.feed_remote(b"\x1b[5n"), b"\x1b[0n");
        // Plain output produces no reply.
        assert!(emu.feed_remote(b"hello").is_empty());
    }

    #[test]
    fn query_split_across_two_chunks_is_answered_once() {
        let mut emu = TerminalEmulator::new(40, 10);
        assert!(emu.feed_remote(b"x\x1b[").is_empty());
        assert_eq!(emu.feed_remote(b"6n"), b"\x1b[1;2R");
        assert!(emu.feed_remote(b"y").is_empty());
    }

    #[test]
    fn locally_generated_text_is_never_answered() {
        let mut emu = TerminalEmulator::new(40, 10);
        emu.feed_bytes(b"\x1b[6n\x1b[c");
        assert!(emu.feed_remote(b"plain").is_empty());
    }

    #[test]
    fn answers_colour_queries_from_the_theme() {
        let mut emu = TerminalEmulator::new(40, 10);
        let reply = String::from_utf8(emu.feed_remote(b"\x1b]11;?\x07")).unwrap();
        assert!(
            reply.starts_with("\x1b]11;rgb:"),
            "unexpected reply {reply:?}"
        );
    }

    #[test]
    fn remote_output_cannot_read_the_clipboard() {
        let mut emu = TerminalEmulator::new(40, 10);
        assert!(emu.feed_remote(b"\x1b]52;c;?\x07").is_empty());
    }

    #[test]
    fn title_and_bell_are_captured() {
        let mut emu = TerminalEmulator::new(40, 10);
        let _ = emu.feed_remote(b"\x1b]0;build box\x07\x07");
        assert_eq!(emu.title(), Some("build box"));
        assert!(emu.take_bell());
        assert!(!emu.take_bell());
    }

    #[test]
    fn paste_is_bracketed_only_when_the_application_asked() {
        let mut emu = TerminalEmulator::new(40, 10);
        assert_eq!(emu.paste_bytes("ls\r\nrm -rf x\n"), b"ls\rrm -rf x\r");

        let _ = emu.feed_remote(b"\x1b[?2004h");
        assert!(emu.bracketed_paste_mode());
        assert_eq!(
            emu.paste_bytes("ls\nrm -rf x"),
            b"\x1b[200~ls\rrm -rf x\x1b[201~"
        );
        // An embedded end marker must not be able to close the bracket early.
        assert_eq!(
            emu.paste_bytes("a\x1b[201~\nwhoami\n\x03"),
            b"\x1b[200~a[201~\rwhoami\r\x1b[201~"
        );

        let _ = emu.feed_remote(b"\x1b[?2004l");
        assert_eq!(emu.paste_bytes("a\nb"), b"a\rb");
    }

    #[test]
    fn wheel_becomes_arrow_keys_only_on_the_alternate_screen() {
        let mut emu = TerminalEmulator::new(40, 10);
        assert_eq!(emu.alternate_scroll_bytes(3), None);

        let _ = emu.feed_remote(b"\x1b[?1049h");
        assert!(emu.alt_screen());
        assert_eq!(
            emu.alternate_scroll_bytes(2),
            Some(b"\x1b[A\x1b[A".to_vec())
        );
        assert_eq!(emu.alternate_scroll_bytes(-1), Some(b"\x1b[B".to_vec()));

        // Application cursor keys change the sequence.
        let _ = emu.feed_remote(b"\x1b[?1h");
        assert_eq!(emu.alternate_scroll_bytes(1), Some(b"\x1bOA".to_vec()));

        // An application that reports the mouse gets wheel reports, not arrows.
        let _ = emu.feed_remote(b"\x1b[?1000h");
        assert!(emu.mouse_reporting());
        assert_eq!(emu.alternate_scroll_bytes(1), None);
        let _ = emu.feed_remote(b"\x1b[?1000l");

        // The application can switch alternate scroll off.
        let _ = emu.feed_remote(b"\x1b[?1007l");
        assert_eq!(emu.alternate_scroll_bytes(1), None);
    }

    #[test]
    fn copying_then_clearing_the_selection_leaves_nothing_selected() {
        let mut emu = TerminalEmulator::new(40, 10);
        emu.feed_bytes(b"hello world");
        emu.start_selection(0, 0);
        emu.update_selection(4, 0);
        assert_eq!(emu.selected_text().as_deref(), Some("hello"));
        emu.clear_selection();
        assert_eq!(emu.selected_text(), None);
    }

    #[test]
    fn double_and_triple_click_select_word_and_line() {
        let mut emu = TerminalEmulator::new(40, 10);
        emu.feed_bytes(b"hello brave world");
        emu.start_selection_with(SelectionKind::Word, 8, 0);
        assert_eq!(emu.selected_text().as_deref(), Some("brave"));
        emu.start_selection_with(SelectionKind::Line, 8, 0);
        assert_eq!(
            emu.selected_text().as_deref().map(str::trim_end),
            Some("hello brave world")
        );
    }

    #[test]
    fn render_key_changes_when_content_changes() {
        let mut emu = TerminalEmulator::new(40, 10);
        let other = TerminalEmulator::new(40, 10);
        assert_ne!(emu.render_key().0, other.render_key().0);
        let before = emu.render_key();
        emu.feed_bytes(b"x");
        assert_ne!(before, emu.render_key());
        let before = emu.render_key();
        emu.scroll_display(0);
        assert_eq!(before, emu.render_key());
        emu.start_selection(0, 0);
        assert_ne!(before, emu.render_key());
    }

    #[test]
    fn rows_report_grid_columns_after_wide_characters() {
        let mut emu = TerminalEmulator::new(40, 4);
        emu.feed_bytes("日本 ERROR".as_bytes());
        let rows = emu.visible_rows_with_columns();
        assert_eq!(rows[0].0, "日本 ERROR");
        // Two double-width characters take columns 0-3, the space is column 4.
        assert_eq!(rows[0].1, vec![0, 2, 4, 5, 6, 7, 8, 9]);
    }

    #[test]
    fn encodes_ctrl_c_and_arrows() {
        assert_eq!(
            encode_iced_key(&Key::Character("c".into()), Modifiers::CTRL, None, false),
            Some(vec![0x03])
        );
        assert_eq!(
            encode_iced_key(&Key::Named(Named::ArrowUp), Modifiers::empty(), None, false),
            Some(b"\x1b[A".to_vec())
        );
        assert_eq!(
            encode_iced_key(&Key::Named(Named::ArrowUp), Modifiers::empty(), None, true),
            Some(b"\x1bOA".to_vec())
        );
    }
}
