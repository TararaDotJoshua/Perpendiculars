//! Has the shortcuts of the Mac work in the guest: its left Command key is Control there. The right
//! one stays the Windows key.
//!
//! What Command is for shows only with the next key. Until then the guest hears nothing about it, so
//! that Command-Tab does not open its menu.

/// Usages of USB keys.
const LETTER_H: u8 = 0x0b;
const LETTER_M: u8 = 0x10;
const LETTER_Q: u8 = 0x14;
const LETTER_Y: u8 = 0x1c;
const LETTER_Z: u8 = 0x1d;
const CONTROL: u8 = 0xe0;
const LEFT_SHIFT: u8 = 0xe1;
const COMMAND: u8 = 0xe3;
const RIGHT_SHIFT: u8 = 0xe5;
const MODIFIERS: std::ops::RangeInclusive<u8> = 0xe0..=0xe7;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// For the guest: a key, and whether it goes down.
    Key(u8, bool),
    /// For the window that the keyboard belongs to, as the Mac does it with its own.
    Close,
    Minimize,
    /// For all of them.
    Hide,
}

/// The left Command key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Command {
    #[default]
    Up,
    /// Nothing else has happened yet.
    Alone,
    /// The guest does not know about it.
    Down,
    /// The guest thinks that it is Control.
    Control,
}

#[derive(Debug, Default)]
pub struct Shortcuts {
    pub is_on: bool,
    command: Command,
    /// The left and the right one.
    shift: [bool; 2],
    /// Whether Z is down, and the guest thinks that it is Y without Shift.
    is_redoing: bool,
}

impl Shortcuts {
    pub fn new(is_on: bool) -> Self {
        Self {
            is_on,
            ..Self::default()
        }
    }

    /// What a key means. Among the Mac's windows, more of its shortcuts make sense.
    pub fn key(&mut self, usage: u8, pressed: bool, is_apart: bool) -> Vec<Step> {
        use Step::Key;
        match usage {
            LEFT_SHIFT => self.shift[0] = pressed,
            RIGHT_SHIFT => self.shift[1] = pressed,
            _ => {}
        }
        if usage == COMMAND && (self.is_on || self.command != Command::Up) {
            let before = std::mem::take(&mut self.command);
            if pressed {
                self.command = Command::Alone;
                return Vec::new();
            }
            let mut steps = self.end_redo();
            match before {
                Command::Control => steps.push(Key(CONTROL, false)),
                // Among the Mac's windows, nobody would see the menu that this opens.
                Command::Alone if !is_apart => {
                    steps.extend([Key(COMMAND, true), Key(COMMAND, false)]);
                }
                _ => {}
            }
            return steps;
        }
        if usage == LETTER_Z && !pressed && self.is_redoing {
            return self.end_redo();
        }
        if !pressed || self.command == Command::Up {
            return vec![Key(usage, pressed)];
        }
        if MODIFIERS.contains(&usage) {
            if self.command == Command::Alone {
                self.command = Command::Down;
            }
            return vec![Key(usage, true)];
        }
        match usage {
            LETTER_M if is_apart => vec![Step::Minimize],
            LETTER_H if is_apart => vec![Step::Hide],
            LETTER_Q if is_apart => vec![Step::Close],
            LETTER_Z if self.shift != [false; 2] => {
                let mut steps = self.held_shift(false);
                steps.extend(self.control());
                steps.push(Key(LETTER_Y, true));
                self.is_redoing = true;
                steps
            }
            _ => {
                let mut steps = self.control();
                steps.push(Key(usage, true));
                steps
            }
        }
    }

    /// Before something else that Command can go with: a click or the wheel.
    pub fn control(&mut self) -> Vec<Step> {
        match self.command {
            Command::Alone | Command::Down => {
                self.command = Command::Control;
                vec![Step::Key(CONTROL, true)]
            }
            Command::Up | Command::Control => Vec::new(),
        }
    }

    fn held_shift(&self, pressed: bool) -> Vec<Step> {
        let keys = [LEFT_SHIFT, RIGHT_SHIFT].into_iter().zip(self.shift);
        keys.filter(|(_, is_down)| *is_down)
            .map(|(key, _)| Step::Key(key, pressed))
            .collect()
    }

    fn end_redo(&mut self) -> Vec<Step> {
        if !std::mem::take(&mut self.is_redoing) {
            return Vec::new();
        }
        let mut steps = vec![Step::Key(LETTER_Y, false)];
        steps.extend(self.held_shift(true));
        steps
    }

    /// The keyboard belongs to somebody else now, and nobody will say when these keys go up.
    pub fn release_all(&mut self) {
        *self = Self::new(self.is_on);
    }
}

#[cfg(test)]
mod tests {
    use super::Step::{Close, Hide, Key, Minimize};
    use super::*;

    const C: u8 = 0x06;

    /// `+` in front of a key that goes down, and `-` of one that goes up.
    fn after(is_on: bool, is_apart: bool, keys: &[i16]) -> Vec<Step> {
        let mut shortcuts = Shortcuts::new(is_on);
        let mut steps = Vec::new();
        for key in keys {
            steps.extend(shortcuts.key(key.unsigned_abs() as u8, *key > 0, is_apart));
        }
        steps
    }

    const COMMAND: i16 = super::COMMAND as i16;
    const SHIFT: i16 = LEFT_SHIFT as i16;
    const CC: i16 = C as i16;

    #[test]
    fn command_is_control() {
        for is_apart in [false, true] {
            let steps = after(true, is_apart, &[COMMAND, CC, -CC, CC, -CC, -COMMAND]);
            let press = [Key(C, true), Key(C, false)];
            let expected = [
                &[Key(CONTROL, true)][..],
                &press,
                &press,
                &[Key(CONTROL, false)],
            ];
            assert_eq!(steps, expected.concat());
        }
        // Command goes up first.
        assert_eq!(
            after(true, false, &[COMMAND, CC, -COMMAND, -CC])[2..],
            [Key(CONTROL, false), Key(C, false)]
        );
    }

    #[test]
    fn command_alone_opens_the_menu_where_it_can_be_seen() {
        let windows = super::COMMAND;
        assert_eq!(
            after(true, false, &[COMMAND, -COMMAND]),
            [Key(windows, true), Key(windows, false)]
        );
        assert_eq!(after(true, true, &[COMMAND, -COMMAND]), []);
        // Such as for a picture of the screen, whose last key only the Mac sees.
        assert_eq!(
            after(true, false, &[COMMAND, SHIFT, -SHIFT, -COMMAND]),
            [Key(LEFT_SHIFT, true), Key(LEFT_SHIFT, false)]
        );
    }

    #[test]
    fn redo_has_another_name_in_windows() {
        let z = i16::from(LETTER_Z);
        let begin = [
            Key(LEFT_SHIFT, true),
            Key(LEFT_SHIFT, false),
            Key(CONTROL, true),
            Key(LETTER_Y, true),
            Key(LETTER_Y, false),
        ];
        assert_eq!(
            after(true, false, &[SHIFT, COMMAND, z, -z, -COMMAND, -SHIFT]),
            [
                &begin[..],
                &[
                    Key(LEFT_SHIFT, true),
                    Key(CONTROL, false),
                    Key(LEFT_SHIFT, false),
                ],
            ]
            .concat()
        );
        // In another order.
        assert_eq!(
            after(true, false, &[SHIFT, COMMAND, z, -SHIFT, -COMMAND, -z])[4..],
            [
                Key(LEFT_SHIFT, false),
                Key(LETTER_Y, false),
                Key(CONTROL, false),
                Key(LETTER_Z, false),
            ]
        );
        assert_eq!(
            after(true, false, &[COMMAND, z, -z])[1..],
            [Key(LETTER_Z, true), Key(LETTER_Z, false)]
        );
    }

    #[test]
    fn the_mac_takes_care_of_its_windows() {
        let [m, h, q] = [LETTER_M, LETTER_H, LETTER_Q].map(i16::from);
        assert_eq!(
            after(true, true, &[COMMAND, m, h, q]),
            [Minimize, Hide, Close]
        );
        assert_eq!(
            after(true, false, &[COMMAND, m]),
            [Key(CONTROL, true), Key(LETTER_M, true)]
        );
    }

    #[test]
    fn switched_off_it_changes_nothing() {
        let windows = super::COMMAND;
        assert_eq!(
            after(false, true, &[COMMAND, CC, -CC, -COMMAND]),
            [
                Key(windows, true),
                Key(C, true),
                Key(C, false),
                Key(windows, false)
            ]
        );
    }

    #[test]
    fn a_click_goes_with_control_too() {
        let mut shortcuts = Shortcuts::new(true);
        assert_eq!(shortcuts.control(), []);
        shortcuts.key(super::COMMAND, true, true);
        assert_eq!(shortcuts.control(), [Key(CONTROL, true)]);
        assert_eq!(shortcuts.control(), []);
        shortcuts.release_all();
        assert_eq!(shortcuts.key(super::COMMAND, false, true), []);
    }
}
