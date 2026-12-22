use crate::keysym::iced_key_to_keysym;
use crate::rfb::{FrameStrip, VncFrame};
use iced::keyboard;
use iced::mouse;
use iced::widget::canvas;
use iced::widget::canvas::{Action, Event, Frame, Geometry, Program};
use iced::{Element, Length, Rectangle, Renderer, Theme};

/// Largest number of wheel clicks sent for one wheel event.
const MAX_WHEEL_STEPS: f32 = 10.0;

#[derive(Debug, Clone)]
pub enum VncUiEvent {
    Pointer {
        x: u16,
        y: u16,
        mask: u8,
    },
    /// Wheel movement: forward it with [`crate::VncClientHandle::send_wheel`], which sends
    /// the press and the release RFB needs for every click.
    Wheel {
        x: u16,
        y: u16,
        held_mask: u8,
        wheel_bit: u8,
        steps: u8,
    },
    Key {
        keysym: u32,
        down: bool,
    },
    Focused,
}

/// The remote screen, drawn band by band (see [`crate::FrameStrip`]), and the input it
/// receives.
pub fn vnc_viewport<'a>(
    frame: &'a VncFrame,
    fit_to_window: bool,
    focused: bool,
) -> Element<'a, VncUiEvent> {
    let (width, height) = if fit_to_window {
        (Length::Fill, Length::Fill)
    } else {
        (
            Length::Fixed(frame.width as f32),
            Length::Fixed(frame.height as f32),
        )
    };
    canvas(VncInputOverlay {
        frame_w: frame.width,
        frame_h: frame.height,
        strips: frame.strips().to_vec(),
        fit_to_window,
        focused,
    })
    .width(width)
    .height(height)
    .into()
}

struct VncInputOverlay {
    frame_w: u16,
    frame_h: u16,
    /// Cloning a strip does not copy its pixels.
    strips: Vec<FrameStrip>,
    fit_to_window: bool,
    focused: bool,
}

#[derive(Default)]
struct OverlayState {
    buttons_mask: u8,
    last_xy: (u16, u16),
    /// Keysym sent for each physical key that is down, so the release carries the same
    /// keysym even if modifiers changed in between.
    pressed: Vec<(keyboard::key::Physical, u32)>,
}

/// RFB button bit and click count for a wheel movement, or `None` if it rounds to nothing.
/// Buttons 4/5 are vertical, 6/7 horizontal.
fn wheel_clicks(delta: &mouse::ScrollDelta) -> Option<(u8, u8)> {
    let (dx, dy, unit) = match delta {
        mouse::ScrollDelta::Lines { x, y } => (*x, *y, 1.0),
        mouse::ScrollDelta::Pixels { x, y } => (*x, *y, 40.0),
    };
    let (amount, positive_bit, negative_bit) = if dy != 0.0 {
        (dy, 1 << 3, 1 << 4)
    } else if dx != 0.0 {
        (dx, 1 << 5, 1 << 6)
    } else {
        return None;
    };
    let steps = (amount.abs() / unit).ceil().clamp(1.0, MAX_WHEEL_STEPS) as u8;
    let bit = if amount > 0.0 {
        positive_bit
    } else {
        negative_bit
    };
    Some((bit, steps))
}

impl VncInputOverlay {
    /// Scale and top-left offset of the remote screen inside `bounds`: fitted and
    /// centred, or at its own size in the corner.
    fn placement(&self, bounds: Rectangle) -> (f32, f32, f32) {
        let fw = self.frame_w.max(1) as f32;
        let fh = self.frame_h.max(1) as f32;
        if self.fit_to_window && bounds.width > 0.0 && bounds.height > 0.0 {
            let scale = (bounds.width / fw).min(bounds.height / fh);
            let off_x = (bounds.width - fw * scale) * 0.5;
            let off_y = (bounds.height - fh * scale) * 0.5;
            (scale, off_x, off_y)
        } else {
            (1.0, 0.0, 0.0)
        }
    }

    fn map_cursor(&self, bounds: Rectangle, cursor: mouse::Cursor) -> Option<(u16, u16)> {
        let pos = cursor.position_in(bounds)?;
        let fw = self.frame_w.max(1) as f32;
        let fh = self.frame_h.max(1) as f32;

        let (scale, off_x, off_y) = self.placement(bounds);
        let rx = (pos.x - off_x) / scale;
        let ry = (pos.y - off_y) / scale;
        if rx < 0.0 || ry < 0.0 || rx > fw || ry > fh {
            return None;
        }

        let x = rx
            .round()
            .clamp(0.0, (self.frame_w.saturating_sub(1)) as f32) as u16;
        let y = ry
            .round()
            .clamp(0.0, (self.frame_h.saturating_sub(1)) as f32) as u16;
        Some((x, y))
    }
}

impl Program<VncUiEvent> for VncInputOverlay {
    type State = OverlayState;

    fn draw(
        &self,
        _state: &Self::State,
        _renderer: &Renderer,
        _theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        let mut frame = Frame::new(_renderer, bounds.size());
        let (scale, off_x, off_y) = self.placement(bounds);
        for strip in &self.strips {
            // Both edges come from the same formula, so neighbouring bands meet
            // without a gap or an overlap at any scale.
            let top = off_y + strip.y as f32 * scale;
            let bottom = off_y + (strip.y + strip.height) as f32 * scale;
            frame.draw_image(
                Rectangle {
                    x: off_x,
                    y: top,
                    width: strip.width as f32 * scale,
                    height: bottom - top,
                },
                canvas::Image::new(strip.image_handle()),
            );
        }
        vec![frame.into_geometry()]
    }

    fn update(
        &self,
        state: &mut Self::State,
        event: &Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Option<Action<VncUiEvent>> {
        match event {
            Event::Mouse(me) => match me {
                mouse::Event::CursorMoved { .. } => {
                    let (x, y) = self.map_cursor(bounds, cursor)?;
                    state.last_xy = (x, y);
                    Some(
                        Action::publish(VncUiEvent::Pointer {
                            x,
                            y,
                            mask: state.buttons_mask,
                        })
                        .and_capture(),
                    )
                }
                mouse::Event::ButtonPressed(btn) => {
                    let bit = button_bit(*btn);
                    if let Some((x, y)) = self.map_cursor(bounds, cursor) {
                        state.last_xy = (x, y);
                        state.buttons_mask |= bit;
                        return Some(
                            Action::publish(VncUiEvent::Pointer {
                                x,
                                y,
                                mask: state.buttons_mask,
                            })
                            .and_capture(),
                        );
                    }
                    if cursor.is_over(bounds) {
                        return Some(Action::publish(VncUiEvent::Focused).and_capture());
                    }
                    None
                }
                mouse::Event::ButtonReleased(btn) => {
                    let bit = button_bit(*btn);
                    state.buttons_mask &= !bit;
                    let (x, y) = self.map_cursor(bounds, cursor).unwrap_or(state.last_xy);
                    Some(
                        Action::publish(VncUiEvent::Pointer {
                            x,
                            y,
                            mask: state.buttons_mask,
                        })
                        .and_capture(),
                    )
                }
                mouse::Event::WheelScrolled { delta } => {
                    let (x, y) = self.map_cursor(bounds, cursor)?;
                    let (wheel_bit, steps) = wheel_clicks(delta)?;
                    Some(
                        Action::publish(VncUiEvent::Wheel {
                            x,
                            y,
                            held_mask: state.buttons_mask,
                            wheel_bit,
                            steps,
                        })
                        .and_capture(),
                    )
                }
                _ => None,
            },
            // A release is handled even without focus if this overlay sent the press, so
            // no key is left held down on the remote side.
            Event::Keyboard(keyboard::Event::KeyReleased {
                key, physical_key, ..
            }) => {
                let sent = state
                    .pressed
                    .iter()
                    .position(|(physical, _)| physical == physical_key)
                    .map(|i| state.pressed.swap_remove(i).1);
                let ks = match sent {
                    Some(ks) => ks,
                    None if self.focused || cursor.is_over(bounds) => {
                        iced_key_to_keysym(key, None)?
                    }
                    None => return None,
                };
                Some(
                    Action::publish(VncUiEvent::Key {
                        keysym: ks,
                        down: false,
                    })
                    .and_capture(),
                )
            }
            Event::Keyboard(keyboard::Event::KeyPressed {
                key,
                physical_key,
                text,
                ..
            }) if self.focused || cursor.is_over(bounds) => {
                let txt = text.as_ref().map(|s| s.as_str());
                let ks = iced_key_to_keysym(key, txt)?;
                state
                    .pressed
                    .retain(|(physical, _)| physical != physical_key);
                state.pressed.push((*physical_key, ks));
                Some(
                    Action::publish(VncUiEvent::Key {
                        keysym: ks,
                        down: true,
                    })
                    .and_capture(),
                )
            }
            _ => None,
        }
    }
}

fn button_bit(btn: mouse::Button) -> u8 {
    match btn {
        mouse::Button::Left => 1 << 0,
        mouse::Button::Middle => 1 << 1,
        mouse::Button::Right => 1 << 2,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wheel_movement_maps_to_rfb_wheel_buttons() {
        let lines = |x, y| mouse::ScrollDelta::Lines { x, y };
        assert_eq!(wheel_clicks(&lines(0.0, 1.0)), Some((1 << 3, 1)));
        assert_eq!(wheel_clicks(&lines(0.0, -3.0)), Some((1 << 4, 3)));
        assert_eq!(wheel_clicks(&lines(2.0, 0.0)), Some((1 << 5, 2)));
        assert_eq!(wheel_clicks(&lines(-1.0, 0.0)), Some((1 << 6, 1)));
        assert_eq!(wheel_clicks(&lines(0.0, 0.0)), None);
        // A burst is capped.
        assert_eq!(wheel_clicks(&lines(0.0, 500.0)), Some((1 << 3, 10)));
        // Small touchpad movements still produce one click.
        assert_eq!(
            wheel_clicks(&mouse::ScrollDelta::Pixels { x: 0.0, y: -4.0 }),
            Some((1 << 4, 1))
        );
    }
}
