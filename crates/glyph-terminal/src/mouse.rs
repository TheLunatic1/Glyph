//! xterm mouse-report encoding (X10/normal, UTF-8 and SGR coordinate formats).

use alacritty_terminal::term::TermMode;
use iced::keyboard::Modifiers;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
    WheelUp,
    WheelDown,
    /// Pointer motion with no button held.
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseAction {
    Press,
    Release,
    Motion,
}

/// Encodes one mouse event for the application running in the terminal, or returns `None`
/// when the application did not ask for this kind of event. `col` and `row` are 0-based
/// viewport cells.
pub fn encode_mouse_report(
    mode: TermMode,
    button: MouseButton,
    action: MouseAction,
    modifiers: Modifiers,
    col: usize,
    row: usize,
) -> Option<Vec<u8>> {
    if !mode.intersects(TermMode::MOUSE_MODE) {
        return None;
    }
    let is_wheel = matches!(button, MouseButton::WheelUp | MouseButton::WheelDown);
    match action {
        MouseAction::Motion => {
            let any_motion = mode.contains(TermMode::MOUSE_MOTION);
            let drag = mode.contains(TermMode::MOUSE_DRAG) && button != MouseButton::None;
            if is_wheel || !(any_motion || drag) {
                return None;
            }
        }
        MouseAction::Release if is_wheel || button == MouseButton::None => return None,
        MouseAction::Press if button == MouseButton::None => return None,
        _ => {}
    }

    let mut code: u32 = match button {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
        MouseButton::None => 3,
        MouseButton::WheelUp => 64,
        MouseButton::WheelDown => 65,
    };
    if action == MouseAction::Motion {
        code += 32;
    }
    if modifiers.shift() {
        code += 4;
    }
    if modifiers.alt() {
        code += 8;
    }
    if modifiers.control() {
        code += 16;
    }

    if mode.contains(TermMode::SGR_MOUSE) {
        let suffix = if action == MouseAction::Release {
            'm'
        } else {
            'M'
        };
        return Some(format!("\x1b[<{code};{};{}{suffix}", col + 1, row + 1).into_bytes());
    }

    // The legacy format has no way to say which button was released.
    if action == MouseAction::Release {
        code = (code & !0b11) | 3;
    }
    let utf8 = mode.contains(TermMode::UTF8_MOUSE);
    let mut out = vec![0x1b, b'[', b'M', (32 + code) as u8];
    push_legacy_coord(&mut out, col, utf8)?;
    push_legacy_coord(&mut out, row, utf8)?;
    Some(out)
}

fn push_legacy_coord(out: &mut Vec<u8>, pos: usize, utf8: bool) -> Option<()> {
    let value = 32 + 1 + pos;
    if value < 128 {
        out.push(value as u8);
        Some(())
    } else if utf8 && value < 0x800 {
        out.push(0xC0 | (value >> 6) as u8);
        out.push(0x80 | (value & 0x3F) as u8);
        Some(())
    } else if !utf8 && value <= 255 {
        out.push(value as u8);
        Some(())
    } else {
        // Position cannot be expressed in this format; xterm drops the event too.
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_is_reported_unless_the_application_asked() {
        assert_eq!(
            encode_mouse_report(
                TermMode::NONE,
                MouseButton::Left,
                MouseAction::Press,
                Modifiers::empty(),
                0,
                0
            ),
            None
        );
    }

    #[test]
    fn sgr_press_release_wheel_and_modifiers() {
        let mode = TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE;
        let enc = |b, a, m| encode_mouse_report(mode, b, a, m, 9, 4);
        assert_eq!(
            enc(MouseButton::Left, MouseAction::Press, Modifiers::empty()),
            Some(b"\x1b[<0;10;5M".to_vec())
        );
        assert_eq!(
            enc(MouseButton::Left, MouseAction::Release, Modifiers::empty()),
            Some(b"\x1b[<0;10;5m".to_vec())
        );
        assert_eq!(
            enc(MouseButton::Right, MouseAction::Press, Modifiers::CTRL),
            Some(b"\x1b[<18;10;5M".to_vec())
        );
        assert_eq!(
            enc(
                MouseButton::WheelDown,
                MouseAction::Press,
                Modifiers::empty()
            ),
            Some(b"\x1b[<65;10;5M".to_vec())
        );
        // Click-only mode does not report motion.
        assert_eq!(
            enc(MouseButton::Left, MouseAction::Motion, Modifiers::empty()),
            None
        );
    }

    #[test]
    fn drag_and_any_motion_modes() {
        let drag = TermMode::MOUSE_DRAG | TermMode::SGR_MOUSE;
        assert_eq!(
            encode_mouse_report(
                drag,
                MouseButton::Left,
                MouseAction::Motion,
                Modifiers::empty(),
                1,
                1
            ),
            Some(b"\x1b[<32;2;2M".to_vec())
        );
        assert_eq!(
            encode_mouse_report(
                drag,
                MouseButton::None,
                MouseAction::Motion,
                Modifiers::empty(),
                1,
                1
            ),
            None
        );
        let any = TermMode::MOUSE_MOTION | TermMode::SGR_MOUSE;
        assert_eq!(
            encode_mouse_report(
                any,
                MouseButton::None,
                MouseAction::Motion,
                Modifiers::empty(),
                1,
                1
            ),
            Some(b"\x1b[<35;2;2M".to_vec())
        );
    }

    #[test]
    fn legacy_format_and_its_coordinate_limits() {
        let mode = TermMode::MOUSE_REPORT_CLICK;
        assert_eq!(
            encode_mouse_report(
                mode,
                MouseButton::Left,
                MouseAction::Press,
                Modifiers::empty(),
                0,
                0
            ),
            Some(vec![0x1b, b'[', b'M', 32, 33, 33])
        );
        assert_eq!(
            encode_mouse_report(
                mode,
                MouseButton::Middle,
                MouseAction::Release,
                Modifiers::empty(),
                2,
                3
            ),
            Some(vec![0x1b, b'[', b'M', 35, 35, 36])
        );
        // Column 300 does not fit in one byte.
        assert_eq!(
            encode_mouse_report(
                mode,
                MouseButton::Left,
                MouseAction::Press,
                Modifiers::empty(),
                300,
                0
            ),
            None
        );
        let utf8 = mode | TermMode::UTF8_MOUSE;
        assert_eq!(
            encode_mouse_report(
                utf8,
                MouseButton::Left,
                MouseAction::Press,
                Modifiers::empty(),
                300,
                0
            ),
            Some(vec![0x1b, b'[', b'M', 32, 0xC5, 0x8D, 33])
        );
    }
}
