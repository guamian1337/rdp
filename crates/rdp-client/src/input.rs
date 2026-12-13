//! Translation from `rdp_core::InputEvent` to IronRDP `FastPathInputEvent` packets.

use ironrdp_input::{Database, MouseButton as RdpMouseButton, MousePosition, Operation, Scancode, WheelRotations};
use ironrdp_pdu::input::fast_path::FastPathInputEvent;
use rdp_core::{InputEvent, MouseButton};

/// Stateful translator that maintains keyboard and mouse state via [`ironrdp_input::Database`]
/// so duplicate presses/releases are deduplicated and focus loss cleanly releases stuck keys.
#[derive(Default)]
pub struct InputTranslator {
    db: Database,
}

impl InputTranslator {
    pub fn new() -> Self {
        Self {
            db: Database::new(),
        }
    }

    /// Translates a single [`rdp_core::InputEvent`] into zero or more [`FastPathInputEvent`]s.
    pub fn translate(&mut self, event: InputEvent) -> Vec<FastPathInputEvent> {
        let ops: Vec<Operation> = match event {
            InputEvent::Key {
                scancode,
                extended,
                pressed,
            } => {
                let Ok(code_u8) = u8::try_from(scancode) else {
                    return Vec::new();
                };
                let code = Scancode::from_u8(extended, code_u8);
                if pressed {
                    vec![Operation::KeyPressed(code)]
                } else {
                    vec![Operation::KeyReleased(code)]
                }
            }
            InputEvent::Unicode { codepoint, pressed } => {
                if pressed {
                    vec![Operation::UnicodeKeyPressed(codepoint)]
                } else {
                    vec![Operation::UnicodeKeyReleased(codepoint)]
                }
            }
            InputEvent::MouseMove { x, y } => {
                vec![Operation::MouseMove(clamp_mouse_pos(x, y))]
            }
            InputEvent::MouseButton {
                button,
                pressed,
                x,
                y,
            } => {
                let rdp_button = map_mouse_button(button);
                let mut ops = Vec::with_capacity(2);
                ops.push(Operation::MouseMove(clamp_mouse_pos(x, y)));
                if pressed {
                    ops.push(Operation::MouseButtonPressed(rdp_button));
                } else {
                    ops.push(Operation::MouseButtonReleased(rdp_button));
                }
                ops
            }
            InputEvent::MouseWheel {
                delta_x,
                delta_y,
                x,
                y,
            } => {
                let mut ops = Vec::with_capacity(3);
                ops.push(Operation::MouseMove(clamp_mouse_pos(x, y)));
                if delta_y != 0 {
                    ops.push(Operation::WheelRotations(WheelRotations {
                        is_vertical: true,
                        rotation_units: delta_y,
                    }));
                }
                if delta_x != 0 {
                    ops.push(Operation::WheelRotations(WheelRotations {
                        is_vertical: false,
                        rotation_units: delta_x,
                    }));
                }
                ops
            }
            InputEvent::FocusChanged { focused } => {
                if !focused {
                    return self.db.release_all().into_iter().collect();
                }
                return Vec::new();
            }
        };

        self.db.apply(ops).into_iter().collect()
    }

    /// Generates a complete `Ctrl + Alt + Delete` sequence (press then release).
    pub fn ctrl_alt_del(&mut self) -> Vec<FastPathInputEvent> {
        const SC_LCTRL: Scancode = Scancode::from_u8(false, 0x1D);
        const SC_LALT: Scancode = Scancode::from_u8(false, 0x38);
        const SC_DELETE: Scancode = Scancode::from_u8(true, 0x53);

        let ops = [
            Operation::KeyPressed(SC_LCTRL),
            Operation::KeyPressed(SC_LALT),
            Operation::KeyPressed(SC_DELETE),
            Operation::KeyReleased(SC_DELETE),
            Operation::KeyReleased(SC_LALT),
            Operation::KeyReleased(SC_LCTRL),
        ];

        self.db.apply(ops).into_iter().collect()
    }

    /// Releases all currently pressed keys and mouse buttons (e.g. on disconnect).
    pub fn release_all(&mut self) -> Vec<FastPathInputEvent> {
        self.db.release_all().into_iter().collect()
    }
}

#[inline]
fn clamp_mouse_pos(x: i32, y: i32) -> MousePosition {
    MousePosition {
        x: x.clamp(0, i32::from(u16::MAX)) as u16,
        y: y.clamp(0, i32::from(u16::MAX)) as u16,
    }
}

#[inline]
fn map_mouse_button(button: MouseButton) -> RdpMouseButton {
    match button {
        MouseButton::Left => RdpMouseButton::Left,
        MouseButton::Right => RdpMouseButton::Right,
        MouseButton::Middle => RdpMouseButton::Middle,
        MouseButton::X1 => RdpMouseButton::X1,
        MouseButton::X2 => RdpMouseButton::X2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_mouse_move_and_clamps_negative_coords() {
        let mut tr = InputTranslator::new();
        let events = tr.translate(InputEvent::MouseMove { x: 100, y: 200 });
        assert_eq!(events.len(), 1);

        // Moving to same coordinate produces no duplicate event.
        let dup = tr.translate(InputEvent::MouseMove { x: 100, y: 200 });
        assert!(dup.is_empty());

        // Negative coords clamp to (0, 0).
        let clamped = tr.translate(InputEvent::MouseMove { x: -50, y: -10 });
        assert_eq!(clamped.len(), 1);
    }

    #[test]
    fn translates_key_press_release_and_focus_loss() {
        let mut tr = InputTranslator::new();
        let down = tr.translate(InputEvent::Key {
            scancode: 0x1E, // 'A'
            extended: false,
            pressed: true,
        });
        assert_eq!(down.len(), 1);

        // Focus loss releases the held key automatically.
        let released = tr.translate(InputEvent::FocusChanged { focused: false });
        assert_eq!(released.len(), 1);

        // Out-of-range scancode (> 0xFF) is ignored rather than truncated.
        let invalid = tr.translate(InputEvent::Key {
            scancode: 0x11E,
            extended: false,
            pressed: true,
        });
        assert!(invalid.is_empty());
    }

    #[test]
    fn translates_ctrl_alt_del_sequence() {
        let mut tr = InputTranslator::new();
        let events = tr.ctrl_alt_del();
        assert_eq!(events.len(), 6);
    }

    #[test]
    fn translates_mouse_wheel_vertical_and_horizontal() {
        let mut tr = InputTranslator::new();
        let events = tr.translate(InputEvent::MouseWheel {
            delta_x: 120,
            delta_y: -120,
            x: 320,
            y: 240,
        });
        // Move + vertical wheel + horizontal wheel
        assert_eq!(events.len(), 3);
    }
}
