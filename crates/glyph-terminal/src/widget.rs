use crate::emulator::{encode_iced_key, SelectionKind, TerminalEmulator};
use crate::highlights::{compute_line_highlights, highlights_by_column, CompiledHighlightRule};
use crate::mouse::{encode_mouse_report, MouseAction, MouseButton};
use crate::themes::TerminalThemeId;
use alacritty_terminal::index::Point;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::vte::ansi::{Color as AnsiColor, CursorShape, NamedColor};
use iced::keyboard::key::Named;
use iced::keyboard::{self, Key, Modifiers};
use iced::mouse;
use iced::widget::canvas::{self, Action, Event, Frame, Geometry, Path, Program, Text};
use iced::{alignment, Color, Font, Pixels, Point as IcedPoint, Rectangle, Renderer, Size, Theme};
use std::cell::{Cell, RefCell};
use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};

/// Two presses on the same cell within this time count as a double (then triple) click.
const MULTI_CLICK_INTERVAL: Duration = Duration::from_millis(400);
/// Upper bound on wheel reports sent for one wheel event.
const MAX_WHEEL_REPORTS: u32 = 10;
/// Highlight results are cached per line of text; the cache is dropped when it grows past this.
const HIGHLIGHT_CACHE_MAX_LINES: usize = 2048;

/// What the terminal widget asks the application to do.
///
/// Keyboard and mouse bindings:
/// - `Ctrl+C` copies when text is selected and otherwise sends the interrupt character.
///   The handler of [`TerminalEvent::CopyText`] must clear the selection so the next
///   `Ctrl+C` interrupts.
/// - `Ctrl+Shift+C` / `Ctrl+Shift+V` / `Ctrl+Shift+F` (`Cmd+C/V/F` on macOS) always mean
///   copy, paste and search.
/// - Plain `Ctrl+V` pastes and plain `Ctrl+F` opens search at a shell prompt; while a
///   full-screen program (alternate screen) is running they are sent to that program.
/// - `Shift+Insert` and `Shift+Right-click` paste. A plain right-click copies the selection
///   if there is one and never pastes.
/// - `Shift+PageUp` / `Shift+PageDown` scroll the local scrollback.
/// - When the remote program asked for mouse events they are sent to it; hold `Shift` to
///   select text locally instead.
#[derive(Debug, Clone)]
pub enum TerminalEvent {
    Input(Vec<u8>),
    /// Bytes produced by the mouse for the program running in this terminal (mouse reports,
    /// or arrow keys for the wheel on the alternate screen). They belong to this terminal
    /// only and must not be broadcast to other sessions.
    MouseInput(Vec<u8>),
    /// Pointer-motion reports for the program running in this terminal. Like
    /// [`TerminalEvent::MouseInput`] they belong to this terminal only, but moving the
    /// pointer must not take keyboard focus: handlers forward the bytes and nothing else.
    MouseMotion(Vec<u8>),
    Resized {
        cols: usize,
        rows: usize,
    },
    CopyText(String),
    PasteRequested,
    ToggleSearch,
    FocusRequested,
    StartSelection {
        col: usize,
        row: usize,
        kind: SelectionKind,
    },
    UpdateSelection {
        col: usize,
        row: usize,
    },
    /// Scroll the local scrollback by this many lines (positive = towards older output).
    WheelScroll(i32),
}

pub struct TerminalCanvas<'a> {
    pub emulator: &'a TerminalEmulator,
    pub theme: TerminalThemeId,
    pub font_size: f32,
    pub font: Font,
    pub bold_font: Font,
    /// Face for italic text. `None` draws italic cells upright: asking the text renderer
    /// for an italic style of a family that has no italic face makes it substitute an
    /// unrelated (often proportional) font.
    pub italic_font: Option<Font>,
    pub focused: bool,
    pub highlight_rules: &'a [CompiledHighlightRule],
    pub highlights_enabled: bool,
}

#[derive(Default)]
struct HighlightCache {
    rules_fingerprint: u64,
    lines: HashMap<String, Vec<Option<Color>>>,
}

#[derive(Default)]
pub struct TerminalCanvasState {
    last_cols: usize,
    last_rows: usize,
    dragging: bool,
    drag_start: Option<(usize, usize)>,
    modifiers: Modifiers,
    /// Button whose press was reported to the remote program and is still held.
    reported_button: Option<MouseButton>,
    last_report_cell: Option<(usize, usize)>,
    last_click: Option<(Instant, (usize, usize), u8)>,
    /// Last drawn frame, reused until `frame_key` changes.
    cache: canvas::Cache,
    frame_key: Cell<u64>,
    highlight_cache: RefCell<HighlightCache>,
}

impl<'a> TerminalCanvas<'a> {
    fn cell_metrics(&self) -> (f32, f32) {
        let w = (self.font_size * 0.602).max(4.0);
        let h = (self.font_size * 1.32).ceil().max(8.0);
        (w, h)
    }

    fn grid_for_bounds(&self, bounds: Rectangle) -> (usize, usize) {
        let (cw, ch) = self.cell_metrics();
        let pad = 8.0;
        let usable_w = (bounds.width - pad * 2.0).max(cw * 10.0);
        let usable_h = (bounds.height - pad * 2.0).max(ch * 4.0);
        let cols = ((usable_w / cw).floor() as usize).max(10);
        let rows = ((usable_h / ch).floor() as usize).max(4);
        (cols, rows)
    }

    fn pos_to_cell(&self, pos: IcedPoint) -> (usize, usize) {
        let (cw, ch) = self.cell_metrics();
        let pad = 8.0;
        let col = ((pos.x - pad).max(0.0) / cw).floor() as usize;
        let row = ((pos.y - pad).max(0.0) / ch).floor() as usize;
        (col, row)
    }

    /// Cell under `pos`, limited to the emulator's grid (for mouse reports).
    fn pos_to_grid_cell(&self, pos: IcedPoint) -> (usize, usize) {
        let (col, row) = self.pos_to_cell(pos);
        (
            col.min(self.emulator.cols().saturating_sub(1)),
            row.min(self.emulator.rows().saturating_sub(1)),
        )
    }

    fn rules_fingerprint(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        for rule in self.highlight_rules {
            rule.regex.as_str().hash(&mut hasher);
            for channel in [rule.color.r, rule.color.g, rule.color.b, rule.color.a] {
                channel.to_bits().hash(&mut hasher);
            }
        }
        hasher.finish()
    }

    /// Changes whenever anything that affects the drawn frame changes.
    fn frame_key(&self, rules_fingerprint: u64) -> u64 {
        let mut hasher = DefaultHasher::new();
        self.emulator.render_key().hash(&mut hasher);
        (self.theme as u8).hash(&mut hasher);
        self.font_size.to_bits().hash(&mut hasher);
        self.font.hash(&mut hasher);
        self.bold_font.hash(&mut hasher);
        self.italic_font.hash(&mut hasher);
        self.focused.hash(&mut hasher);
        self.highlights_enabled.hash(&mut hasher);
        rules_fingerprint.hash(&mut hasher);
        // Never 0, which is the "nothing drawn yet" value of the state.
        hasher.finish() | 1
    }

    fn row_highlights(
        &self,
        state: &TerminalCanvasState,
        rules_fingerprint: u64,
    ) -> Vec<Vec<Option<Color>>> {
        if !self.highlights_enabled || self.highlight_rules.is_empty() {
            return Vec::new();
        }
        let mut cache = state.highlight_cache.borrow_mut();
        if cache.rules_fingerprint != rules_fingerprint
            || cache.lines.len() > HIGHLIGHT_CACHE_MAX_LINES
        {
            cache.lines.clear();
            cache.rules_fingerprint = rules_fingerprint;
        }
        let total_columns = self.emulator.cols();
        self.emulator
            .visible_rows_with_columns()
            .into_iter()
            .map(|(line, columns)| {
                if line.is_empty() {
                    return Vec::new();
                }
                let by_char = cache
                    .lines
                    .entry(line)
                    .or_insert_with_key(|line| compute_line_highlights(line, self.highlight_rules));
                highlights_by_column(by_char, &columns, total_columns)
            })
            .collect()
    }

    fn paint(&self, frame: &mut Frame, size: Size, row_highlights: &[Vec<Option<Color>>]) {
        let palette = self.theme.palette();
        let (cw, ch) = self.cell_metrics();
        let pad = 8.0;

        // Background fill
        frame.fill_rectangle(IcedPoint::ORIGIN, size, palette.background);

        let content = self.emulator.renderable();
        let offset = content.display_offset as i32;
        let visible_rows = self.emulator.rows() as i32;
        let visible_cols = self.emulator.cols() as i32;

        for indexed in content.display_iter {
            let point: Point = indexed.point;
            let row = point.line.0 + offset;
            if row < 0 || row >= visible_rows {
                continue;
            }
            let col = point.column.0 as i32;
            if col < 0 || col >= visible_cols {
                continue;
            }

            let cell = indexed.cell;
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }

            let cell_x = pad + col as f32 * cw;
            let cell_y = pad + row as f32 * ch;
            let cell_w = if cell.flags.contains(Flags::WIDE_CHAR) {
                cw * 2.0
            } else {
                cw
            };

            let dim = cell.flags.contains(Flags::DIM);
            let bold = cell.flags.contains(Flags::BOLD);
            let mut fg = palette.resolve(cell.fg, content.colors, bold && !dim);
            if matches!(cell.fg, AnsiColor::Named(NamedColor::Foreground)) {
                if let Some(hl_color) = row_highlights
                    .get(row as usize)
                    .and_then(|cols| cols.get(col as usize))
                    .copied()
                    .flatten()
                {
                    fg = hl_color;
                }
            }
            let mut bg = palette.resolve(cell.bg, content.colors, false);
            if dim {
                fg = dim_towards(fg, bg);
            }

            if cell.flags.contains(Flags::INVERSE) {
                std::mem::swap(&mut fg, &mut bg);
            }

            let is_selected = content.selection.as_ref().is_some_and(|sel| {
                sel.contains_cell(&indexed, content.cursor.point, content.cursor.shape)
            });

            let is_search_match = self.emulator.is_in_active_match(point);

            // Cell background (only draw when different from terminal bg or highlighted)
            if is_search_match {
                frame.fill_rectangle(
                    IcedPoint::new(cell_x, cell_y),
                    Size::new(cell_w, ch),
                    Color::from_rgba8(250, 204, 21, 0.38),
                );
            } else if is_selected {
                frame.fill_rectangle(
                    IcedPoint::new(cell_x, cell_y),
                    Size::new(cell_w, ch),
                    palette.selection,
                );
            } else if bg != palette.background {
                frame.fill_rectangle(IcedPoint::new(cell_x, cell_y), Size::new(cell_w, ch), bg);
            }

            if !cell.flags.contains(Flags::HIDDEN) {
                if let Some(content) = cell_text(cell.c, cell.zerowidth()) {
                    let font = match self.italic_font {
                        Some(italic) if cell.flags.contains(Flags::ITALIC) => italic,
                        _ if bold => self.bold_font,
                        _ => self.font,
                    };
                    frame.fill_text(Text {
                        content,
                        position: IcedPoint::new(cell_x, cell_y + 1.0),
                        color: fg,
                        size: Pixels(self.font_size),
                        font,
                        align_x: iced::alignment::Horizontal::Left.into(),
                        align_y: alignment::Vertical::Top,
                        ..Text::default()
                    });
                }
            }

            if cell.flags.intersects(Flags::ALL_UNDERLINES) {
                frame.fill_rectangle(
                    IcedPoint::new(cell_x, cell_y + ch - 2.0),
                    Size::new(cell_w, 1.0),
                    fg,
                );
            }
            if cell.flags.contains(Flags::STRIKEOUT) {
                frame.fill_rectangle(
                    IcedPoint::new(cell_x, cell_y + ch * 0.5),
                    Size::new(cell_w, 1.0),
                    fg,
                );
            }
        }

        // Cursor rendering
        if content.cursor.shape != CursorShape::Hidden {
            let cur_row = content.cursor.point.line.0 + offset;
            let cur_col = content.cursor.point.column.0 as i32;
            if cur_row >= 0 && cur_row < visible_rows && cur_col >= 0 && cur_col < visible_cols {
                let cx = pad + cur_col as f32 * cw;
                let cy = pad + cur_row as f32 * ch;
                if self.focused {
                    match content.cursor.shape {
                        CursorShape::Beam => {
                            frame.fill_rectangle(
                                IcedPoint::new(cx, cy),
                                Size::new(2.0, ch),
                                palette.cursor,
                            );
                        }
                        CursorShape::Underline => {
                            frame.fill_rectangle(
                                IcedPoint::new(cx, cy + ch - 2.0),
                                Size::new(cw, 2.0),
                                palette.cursor,
                            );
                        }
                        _ => {
                            let c_color = Color {
                                a: 0.72,
                                ..palette.cursor
                            };
                            frame.fill_rectangle(
                                IcedPoint::new(cx, cy),
                                Size::new(cw, ch),
                                c_color,
                            );
                        }
                    }
                } else {
                    frame.stroke(
                        &Path::rectangle(IcedPoint::new(cx, cy), Size::new(cw, ch)),
                        canvas::Stroke::default()
                            .with_color(palette.cursor)
                            .with_width(1.0),
                    );
                }
            }
        }
    }

    fn mouse_report(
        &self,
        state: &TerminalCanvasState,
        button: MouseButton,
        action: MouseAction,
        cell: (usize, usize),
    ) -> Option<Vec<u8>> {
        encode_mouse_report(
            self.emulator.mode(),
            button,
            action,
            state.modifiers,
            cell.0,
            cell.1,
        )
    }
}

/// Text drawn for one cell: the base character followed by any combining or zero-width
/// characters stored with it (accents, variation selectors, joiners). `None` for a blank.
fn cell_text(base: char, zerowidth: Option<&[char]>) -> Option<String> {
    let extra = zerowidth.unwrap_or(&[]);
    let blank = base == ' ' || base == '\0';
    if blank && extra.is_empty() {
        return None;
    }
    let mut text = String::with_capacity(base.len_utf8() + extra.len() * 3);
    text.push(if base == '\0' { ' ' } else { base });
    text.extend(extra);
    Some(text)
}

/// Faint (SGR 2) text: the foreground moved part of the way to the background.
fn dim_towards(fg: Color, bg: Color) -> Color {
    let mix = |f: f32, b: f32| f * 0.6 + b * 0.4;
    Color {
        r: mix(fg.r, bg.r),
        g: mix(fg.g, bg.g),
        b: mix(fg.b, bg.b),
        a: fg.a,
    }
}

fn report_button(button: mouse::Button) -> Option<MouseButton> {
    match button {
        mouse::Button::Left => Some(MouseButton::Left),
        mouse::Button::Middle => Some(MouseButton::Middle),
        mouse::Button::Right => Some(MouseButton::Right),
        _ => None,
    }
}

/// What a key press means before it is encoded for the remote side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shortcut {
    Copy,
    /// Copy if there is a selection, otherwise let the key through (Ctrl+C interrupts).
    CopyOrSend,
    Paste,
    Search,
    ScrollPageUp,
    ScrollPageDown,
}

fn classify_shortcut(
    key: &Key,
    modifiers: Modifiers,
    alt_screen: bool,
    macos: bool,
) -> Option<Shortcut> {
    if modifiers.shift() && !modifiers.control() && !modifiers.alt() {
        match key {
            Key::Named(Named::Insert) => return Some(Shortcut::Paste),
            Key::Named(Named::PageUp) if !alt_screen => return Some(Shortcut::ScrollPageUp),
            Key::Named(Named::PageDown) if !alt_screen => return Some(Shortcut::ScrollPageDown),
            _ => {}
        }
    }

    let Key::Character(c) = key else {
        return None;
    };
    let command = if macos {
        modifiers.logo()
    } else {
        modifiers.control()
    };
    if !command || modifiers.alt() {
        return None;
    }
    // Ctrl+Shift+<key> (Cmd+<key> on macOS) is always the terminal's own shortcut.
    let explicit = macos || modifiers.shift();
    if c.eq_ignore_ascii_case("c") {
        Some(if explicit {
            Shortcut::Copy
        } else {
            Shortcut::CopyOrSend
        })
    } else if c.eq_ignore_ascii_case("v") && (explicit || !alt_screen) {
        Some(Shortcut::Paste)
    } else if c.eq_ignore_ascii_case("f") && (explicit || !alt_screen) {
        Some(Shortcut::Search)
    } else {
        None
    }
}

impl<'a> Program<TerminalEvent> for TerminalCanvas<'a> {
    type State = TerminalCanvasState;

    fn draw(
        &self,
        state: &Self::State,
        renderer: &Renderer,
        _theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        // The frame is rebuilt only when the emulator or the display settings changed;
        // redraws caused by the rest of the window reuse the cached geometry.
        let rules_fingerprint = self.rules_fingerprint();
        let key = self.frame_key(rules_fingerprint);
        if state.frame_key.get() != key {
            state.cache.clear();
            state.frame_key.set(key);
        }
        let geometry = state.cache.draw(renderer, bounds.size(), |frame| {
            let row_highlights = self.row_highlights(state, rules_fingerprint);
            self.paint(frame, bounds.size(), &row_highlights);
        });
        vec![geometry]
    }

    fn update(
        &self,
        state: &mut Self::State,
        event: &Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Option<Action<TerminalEvent>> {
        // Detect container resize cleanly on layout/window ticks without swallowing mouse/key input
        if !matches!(event, Event::Mouse(_) | Event::Keyboard(_))
            && bounds.width > 24.0
            && bounds.height > 24.0
        {
            let (cols, rows) = self.grid_for_bounds(bounds);
            if cols != state.last_cols || rows != state.last_rows {
                state.last_cols = cols;
                state.last_rows = rows;
                return Some(Action::publish(TerminalEvent::Resized { cols, rows }));
            }
        }

        match event {
            Event::Mouse(mouse_event) => {
                // Shift always keeps the mouse for local selection, as in xterm.
                let reporting = self.emulator.mouse_reporting() && !state.modifiers.shift();
                match mouse_event {
                    mouse::Event::ButtonPressed(button) => {
                        let pos = cursor.position_in(bounds)?;
                        if reporting {
                            let button = report_button(*button)?;
                            let cell = self.pos_to_grid_cell(pos);
                            state.reported_button = Some(button);
                            state.last_report_cell = Some(cell);
                            let event =
                                match self.mouse_report(state, button, MouseAction::Press, cell) {
                                    Some(bytes) => TerminalEvent::MouseInput(bytes),
                                    None => TerminalEvent::FocusRequested,
                                };
                            return Some(Action::publish(event).and_capture());
                        }
                        match button {
                            mouse::Button::Left => {
                                let (col, row) = self.pos_to_cell(pos);
                                let now = Instant::now();
                                let clicks = match state.last_click {
                                    Some((at, cell, count))
                                        if cell == (col, row)
                                            && now.duration_since(at) <= MULTI_CLICK_INTERVAL =>
                                    {
                                        count % 3 + 1
                                    }
                                    _ => 1,
                                };
                                state.last_click = Some((now, (col, row), clicks));
                                let kind = match clicks {
                                    2 => SelectionKind::Word,
                                    3 => SelectionKind::Line,
                                    _ => SelectionKind::Simple,
                                };
                                state.dragging = true;
                                state.drag_start = Some((col, row));
                                return Some(
                                    Action::publish(TerminalEvent::StartSelection {
                                        col,
                                        row,
                                        kind,
                                    })
                                    .and_capture(),
                                );
                            }
                            mouse::Button::Right => {
                                // Pasting runs whatever is on the clipboard, so it needs a
                                // deliberate gesture: Shift+Right-click. A plain right-click
                                // only copies.
                                if state.modifiers.shift() {
                                    return Some(
                                        Action::publish(TerminalEvent::PasteRequested)
                                            .and_capture(),
                                    );
                                }
                                let event = match self.emulator.selected_text() {
                                    Some(sel) => TerminalEvent::CopyText(sel),
                                    None => TerminalEvent::FocusRequested,
                                };
                                return Some(Action::publish(event).and_capture());
                            }
                            _ => {}
                        }
                    }
                    mouse::Event::ButtonReleased(button) => {
                        if *button == mouse::Button::Left {
                            state.dragging = false;
                        }
                        if let Some(held) = state.reported_button {
                            if report_button(*button) == Some(held) {
                                state.reported_button = None;
                                let cell = cursor
                                    .position_in(bounds)
                                    .map(|pos| self.pos_to_grid_cell(pos))
                                    .or(state.last_report_cell)?;
                                let bytes =
                                    self.mouse_report(state, held, MouseAction::Release, cell)?;
                                return Some(
                                    Action::publish(TerminalEvent::MouseInput(bytes)).and_capture(),
                                );
                            }
                        }
                    }
                    mouse::Event::CursorMoved { .. } if reporting => {
                        let pos = cursor.position_in(bounds)?;
                        let cell = self.pos_to_grid_cell(pos);
                        if state.last_report_cell == Some(cell) {
                            return None;
                        }
                        state.last_report_cell = Some(cell);
                        let button = state.reported_button.unwrap_or(MouseButton::None);
                        let bytes = self.mouse_report(state, button, MouseAction::Motion, cell)?;
                        return Some(Action::publish(TerminalEvent::MouseMotion(bytes)));
                    }
                    mouse::Event::CursorMoved { .. } if state.dragging => {
                        if let Some(pos) = cursor.position_in(bounds) {
                            let (col, row) = self.pos_to_cell(pos);
                            if state.drag_start != Some((col, row)) {
                                state.drag_start = Some((col, row));
                                return Some(
                                    Action::publish(TerminalEvent::UpdateSelection { col, row })
                                        .and_capture(),
                                );
                            }
                        }
                    }
                    mouse::Event::WheelScrolled { delta } if cursor.is_over(bounds) => {
                        let lines = match delta {
                            mouse::ScrollDelta::Lines { y, .. } => (*y * 3.0).round() as i32,
                            mouse::ScrollDelta::Pixels { y, .. } => (*y / 16.0).round() as i32,
                        };
                        if lines == 0 {
                            return None;
                        }
                        if reporting {
                            let cell = cursor
                                .position_in(bounds)
                                .map(|pos| self.pos_to_grid_cell(pos))?;
                            let button = if lines > 0 {
                                MouseButton::WheelUp
                            } else {
                                MouseButton::WheelDown
                            };
                            let one = self.mouse_report(state, button, MouseAction::Press, cell)?;
                            let count = lines.unsigned_abs().min(MAX_WHEEL_REPORTS) as usize;
                            return Some(
                                Action::publish(TerminalEvent::MouseInput(one.repeat(count)))
                                    .and_capture(),
                            );
                        }
                        let event = match self.emulator.alternate_scroll_bytes(lines) {
                            Some(bytes) if !state.modifiers.shift() => {
                                TerminalEvent::MouseInput(bytes)
                            }
                            _ => TerminalEvent::WheelScroll(lines),
                        };
                        return Some(Action::publish(event).and_capture());
                    }
                    _ => {}
                }
            }
            Event::Keyboard(keyboard::Event::ModifiersChanged(modifiers)) => {
                state.modifiers = *modifiers;
            }
            Event::Keyboard(keyboard::Event::KeyPressed {
                key,
                modified_key: _,
                modifiers,
                text,
                ..
            }) if self.focused => {
                state.modifiers = *modifiers;
                let shortcut = classify_shortcut(
                    key,
                    *modifiers,
                    self.emulator.alt_screen(),
                    cfg!(target_os = "macos"),
                );
                match shortcut {
                    Some(Shortcut::Copy) => {
                        return Some(match self.emulator.selected_text() {
                            Some(sel) => {
                                Action::publish(TerminalEvent::CopyText(sel)).and_capture()
                            }
                            None => Action::capture(),
                        });
                    }
                    Some(Shortcut::CopyOrSend) => {
                        if let Some(sel) = self.emulator.selected_text() {
                            return Some(
                                Action::publish(TerminalEvent::CopyText(sel)).and_capture(),
                            );
                        }
                    }
                    Some(Shortcut::Paste) => {
                        return Some(Action::publish(TerminalEvent::PasteRequested).and_capture());
                    }
                    Some(Shortcut::Search) => {
                        return Some(Action::publish(TerminalEvent::ToggleSearch).and_capture());
                    }
                    Some(page @ (Shortcut::ScrollPageUp | Shortcut::ScrollPageDown)) => {
                        let page_lines = self.emulator.rows().saturating_sub(1).max(1) as i32;
                        let lines = if page == Shortcut::ScrollPageUp {
                            page_lines
                        } else {
                            -page_lines
                        };
                        return Some(
                            Action::publish(TerminalEvent::WheelScroll(lines)).and_capture(),
                        );
                    }
                    None => {}
                }

                if let Some(bytes) = encode_iced_key(
                    key,
                    *modifiers,
                    text.as_deref(),
                    self.emulator.app_cursor_mode(),
                ) {
                    return Some(Action::publish(TerminalEvent::Input(bytes)).and_capture());
                }
            }
            _ => {}
        }

        None
    }

    fn mouse_interaction(
        &self,
        _state: &Self::State,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> mouse::Interaction {
        if cursor.is_over(bounds) {
            mouse::Interaction::Text
        } else {
            mouse::Interaction::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ch(c: &str) -> Key {
        Key::Character(c.into())
    }

    #[test]
    fn ctrl_c_copies_only_with_a_selection_and_ctrl_shift_c_always_copies() {
        // Plain Ctrl+C: the widget copies when text is selected, otherwise sends 0x03.
        assert_eq!(
            classify_shortcut(&ch("c"), Modifiers::CTRL, false, false),
            Some(Shortcut::CopyOrSend)
        );
        assert_eq!(
            classify_shortcut(&ch("C"), Modifiers::CTRL | Modifiers::SHIFT, false, false),
            Some(Shortcut::Copy)
        );
        // macOS uses Cmd; Ctrl+C there is always the interrupt key.
        assert_eq!(
            classify_shortcut(&ch("c"), Modifiers::LOGO, false, true),
            Some(Shortcut::Copy)
        );
        assert_eq!(
            classify_shortcut(&ch("c"), Modifiers::CTRL, false, true),
            None
        );
    }

    #[test]
    fn ctrl_v_and_ctrl_f_reach_full_screen_programs() {
        for (key, shortcut) in [("v", Shortcut::Paste), ("f", Shortcut::Search)] {
            // At a shell prompt the plain shortcut keeps its meaning.
            assert_eq!(
                classify_shortcut(&ch(key), Modifiers::CTRL, false, false),
                Some(shortcut)
            );
            // On the alternate screen it is sent to the program (vim, less).
            assert_eq!(
                classify_shortcut(&ch(key), Modifiers::CTRL, true, false),
                None
            );
            // The Shift form always works.
            assert_eq!(
                classify_shortcut(&ch(key), Modifiers::CTRL | Modifiers::SHIFT, true, false),
                Some(shortcut)
            );
        }
    }

    #[test]
    fn shift_insert_pastes_and_shift_page_keys_scroll_locally() {
        let shift = Modifiers::SHIFT;
        assert_eq!(
            classify_shortcut(&Key::Named(Named::Insert), shift, false, false),
            Some(Shortcut::Paste)
        );
        assert_eq!(
            classify_shortcut(&Key::Named(Named::PageUp), shift, false, false),
            Some(Shortcut::ScrollPageUp)
        );
        assert_eq!(
            classify_shortcut(&Key::Named(Named::PageDown), shift, false, false),
            Some(Shortcut::ScrollPageDown)
        );
        // No scrollback on the alternate screen: the key goes to the program.
        assert_eq!(
            classify_shortcut(&Key::Named(Named::PageUp), shift, true, false),
            None
        );
        assert_eq!(
            classify_shortcut(&Key::Named(Named::PageUp), Modifiers::empty(), false, false),
            None
        );
    }

    #[test]
    fn other_keys_are_not_shortcuts() {
        assert_eq!(
            classify_shortcut(&ch("a"), Modifiers::CTRL, false, false),
            None
        );
        assert_eq!(
            classify_shortcut(&ch("c"), Modifiers::empty(), false, false),
            None
        );
        assert_eq!(
            classify_shortcut(&ch("c"), Modifiers::CTRL | Modifiers::ALT, false, false),
            None
        );
    }

    #[test]
    fn cell_text_keeps_combining_and_zero_width_characters() {
        assert_eq!(cell_text(' ', None), None);
        assert_eq!(cell_text('a', None).as_deref(), Some("a"));
        assert_eq!(
            cell_text('e', Some(&['\u{301}'])).as_deref(),
            Some("e\u{301}")
        );
        // Emoji with a variation selector and a zero-width joiner sequence.
        assert_eq!(
            cell_text('\u{2764}', Some(&['\u{fe0f}'])).as_deref(),
            Some("\u{2764}\u{fe0f}")
        );
        assert_eq!(
            cell_text('\u{1f468}', Some(&['\u{200d}', '\u{1f469}'])).as_deref(),
            Some("\u{1f468}\u{200d}\u{1f469}")
        );
    }

    #[test]
    fn dim_text_moves_towards_the_background() {
        let fg = Color::from_rgb(1.0, 1.0, 1.0);
        let bg = Color::from_rgb(0.0, 0.0, 0.0);
        let dimmed = dim_towards(fg, bg);
        assert!(dimmed.r < fg.r && dimmed.r > bg.r);
        assert_eq!(dimmed.a, fg.a);
    }
}
