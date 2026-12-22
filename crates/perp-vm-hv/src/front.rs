//! What a person sees and touches of the machine: its picture, keyboard and pointer.

use crate::layout::POWER_BUTTON_INTERRUPT;
use crate::power::{Outcome, Power};
use perp_agent_host::Host;
use perp_devices::Interrupts;
use perp_devices::gpu::{self, Gpu, Look, Mode, Watcher};
use perp_devices::hda::Hda;
use perp_devices::ramfb::{Picture, RamFb};
use perp_devices::usb::hid::{KEYBOARD_REPORT, POINTER_MAX};
use perp_devices::xhci::Xhci;
use perp_sound::MacSpeakers;
use std::fs::File;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

/// Where [`machine`](crate::machine) plugs in the keyboard and the pointer.
pub const KEYBOARD_PORT: usize = 0;
pub const POINTER_PORT: usize = 1;
pub const NETWORK_PORT: usize = 2;

/// The machine that is running now, if any. A reset replaces it.
#[derive(Default)]
pub struct Front {
    parts: Mutex<Option<Parts>>,
    /// Wants to know when the graphics driver shows something new.
    watcher: Mutex<Option<Watcher>>,
    agent: OnceLock<Arc<Host>>,
    /// What the guest's picture should be, if anybody said so. Also after a reset.
    mode: Mutex<Option<Mode>>,
}

/// Where a picture is from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seen {
    Nothing,
    /// From before there is a graphics driver. Nobody says when it changes.
    Early,
    Driver,
}

pub struct Parts {
    /// What the firmware shows, and the guest until it has a graphics driver.
    pub screen: Arc<RamFb>,
    pub gpu: Option<Arc<Gpu>>,
    pub usb: Arc<Xhci>,
    pub sound: Sound,
    pub power: Arc<Power>,
    pub interrupts: Arc<dyn Interrupts>,
    keyboard: Keyboard,
}

impl Parts {
    pub fn new(
        screen: Arc<RamFb>,
        gpu: Option<Arc<Gpu>>,
        usb: Arc<Xhci>,
        sound: Sound,
        power: Arc<Power>,
        interrupts: Arc<dyn Interrupts>,
    ) -> Self {
        Self {
            screen,
            gpu,
            usb,
            sound,
            power,
            interrupts,
            keyboard: Keyboard::default(),
        }
    }
}

/// The sound card, and what it is connected to.
pub struct Sound {
    pub card: Arc<Hda>,
    pub speakers: Arc<MacSpeakers>,
}

/// Where the pointer is, in the guest's pixels.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Pointer {
    /// One bit each for the left, right and middle button.
    pub buttons: u8,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub wheel: i8,
}

impl Front {
    fn lock(&self) -> MutexGuard<'_, Option<Parts>> {
        self.parts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn attach(&self, parts: Parts) {
        let mode = *self.mode();
        if let (Some(gpu), Some(mode)) = (&parts.gpu, mode) {
            gpu.resize(mode);
        }
        *self.lock() = Some(parts);
        self.tell_display();
    }

    /// Who talks to the agent in the guest. It stays the same after a reset.
    pub fn set_agent(&self, host: Arc<Host>) {
        let _ = self.agent.set(host);
    }

    pub fn agent(&self) -> Option<&Arc<Host>> {
        self.agent.get()
    }

    /// Whether the user works in the guest.
    pub fn set_focus(&self, has_focus: bool) {
        if let Some(host) = self.agent() {
            host.set_focus(has_focus);
        }
    }

    /// Has `watcher` called, from any thread, when there may be something new to see.
    pub fn watch(&self, watcher: Option<Watcher>) {
        let lock = self.watcher.lock();
        *lock.unwrap_or_else(|poisoned| poisoned.into_inner()) = watcher;
        self.tell_display();
    }

    fn mode(&self) -> MutexGuard<'_, Option<Mode>> {
        self.mode
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn tell_display(&self) {
        let lock = self.watcher.lock();
        let watcher = lock
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(display) = self.display() {
            display.watch(watcher);
        }
    }

    fn display(&self) -> Option<Arc<gpu::Display>> {
        let parts = self.lock();
        let gpu = parts.as_ref()?.gpu.as_ref()?;
        Some(gpu.display().clone())
    }

    /// Brings `look` up to date with what there is to see.
    pub fn look(&self, look: &mut Look) -> Seen {
        let screen = self.lock().as_ref().map(|parts| parts.screen.clone());
        if self.display().is_some_and(|display| display.look(look)) {
            if let Some(screen) = screen {
                screen.retire();
            }
            return Seen::Driver;
        }
        let mut picture = Picture::default();
        if !screen.is_some_and(|screen| screen.copy_to(&mut picture)) {
            return Seen::Nothing;
        }
        if look.frame.take().is_some() || look.picture != picture {
            look.picture = picture;
            look.picture_version = gpu::next_version();
        }
        look.is_pointer_visible = false;
        Seen::Early
    }

    pub fn detach(&self) {
        *self.lock() = None;
    }

    /// Returns false if there is nothing to see.
    pub fn copy_picture(&self, picture: &mut Picture) -> bool {
        let screens = self.lock().as_ref().map(|parts| {
            let display = parts.gpu.as_ref().map(|gpu| gpu.display().clone());
            (parts.screen.clone(), display)
        });
        screens.is_some_and(|(screen, display)| {
            display.is_some_and(|display| display.copy_to(picture)) || screen.copy_to(picture)
        })
    }

    /// Tells the guest how large its picture should be. Only its graphics driver can follow.
    pub fn resize(&self, mode: Mode) {
        *self.mode() = Some(mode);
        // Under the lock, so that nobody else has the device when the machine ends.
        if let Some(parts) = self.lock().as_ref()
            && let Some(gpu) = &parts.gpu
        {
            gpu.resize(mode);
        }
    }

    /// Presses or releases a key, given as its number in the USB keyboard page.
    pub fn key(&self, usage: u8, pressed: bool) {
        if let Some(parts) = self.lock().as_mut()
            && parts.keyboard.set(usage, pressed)
        {
            parts.usb.input(KEYBOARD_PORT, &parts.keyboard.report());
        }
    }

    pub fn release_all_keys(&self) {
        if let Some(parts) = self.lock().as_mut() {
            parts.keyboard = Keyboard::default();
            parts.usb.input(KEYBOARD_PORT, &parts.keyboard.report());
        }
    }

    pub fn pointer(&self, pointer: Pointer) {
        if let Some(parts) = self.lock().as_ref() {
            parts.usb.input(POINTER_PORT, &pointer.report());
        }
    }

    /// Prints where every vCPU is, and how the graphics card and the sound are doing.
    pub fn report(&self) {
        if let Some(parts) = self.lock().as_ref() {
            parts.power.report();
            println!("{}", parts.sound.card.report());
            println!("{}", parts.sound.speakers.report());
            if let Some(gpu) = &parts.gpu {
                gpu.report();
            }
        }
        let mut look = Look::default();
        self.look(&mut look);
        println!(
            "picture {:?}, pointer {}x{} at {:?}, {}",
            look.size(),
            look.pointer.width,
            look.pointer.height,
            look.position,
            if look.is_pointer_visible {
                "for the Mac to draw"
            } else {
                "hidden, or a part of the picture"
            },
        );
        let permission = perp_agent_host::permission();
        println!("clipboard: if a program reads what the user has copied, macOS {permission}");
    }

    /// For experiments with the graphics card.
    pub fn set_patience(&self, patience: u32) {
        if let Some(gpu) = self.lock().as_ref().and_then(|parts| parts.gpu.as_ref()) {
            gpu.set_patience(patience);
        }
    }

    /// Also writes the guest's sound to a file from now on, or no longer.
    pub fn record(&self, file: Option<File>) {
        if let Some(parts) = self.lock().as_ref() {
            parts.sound.speakers.record(file);
        }
    }

    /// Asks the guest to shut down.
    pub fn press_power_button(&self) {
        /// How long Windows takes to turn its screen on.
        const WAKE_UP: Duration = Duration::from_millis(700);
        // While its screen is off, Windows takes the button only as the wish to see something. So
        // somebody moves the mouse first.
        for x in [0.5, 0.501] {
            self.pointer(Pointer {
                x,
                y: 0.5,
                width: 2.0,
                height: 2.0,
                ..Pointer::default()
            });
        }
        let Some(interrupts) = self.lock().as_ref().map(|parts| parts.interrupts.clone()) else {
            return;
        };
        std::thread::spawn(move || {
            std::thread::sleep(WAKE_UP);
            // The guest only notices the rise.
            interrupts.set_line(POWER_BUTTON_INTERRUPT, true);
            interrupts.set_line(POWER_BUTTON_INTERRUPT, false);
        });
    }

    pub fn pause(&self) {
        if let Some(parts) = self.lock().as_ref() {
            parts.power.pause();
            parts.sound.card.pause();
        }
    }

    pub fn resume(&self) {
        if let Some(parts) = self.lock().as_ref() {
            parts.sound.card.resume();
            parts.power.resume();
        }
    }

    /// Starts the guest over without asking it.
    pub fn reset(&self) {
        if let Some(parts) = self.lock().as_ref() {
            parts.power.stop(Outcome::Reset);
        }
    }

    /// Cuts the power.
    pub fn turn_off(&self) {
        if let Some(parts) = self.lock().as_ref() {
            parts.power.stop(Outcome::Off);
        }
    }
}

#[derive(Default)]
struct Keyboard {
    modifiers: u8,
    keys: Vec<u8>,
}

impl Keyboard {
    /// Returns whether anything changed.
    fn set(&mut self, usage: u8, pressed: bool) -> bool {
        const MODIFIERS: std::ops::RangeInclusive<u8> = 0xe0..=0xe7;
        const MOST_KEYS: usize = 6;
        if MODIFIERS.contains(&usage) {
            let bit = 1 << (usage - MODIFIERS.start());
            let before = self.modifiers;
            self.modifiers = if pressed { before | bit } else { before & !bit };
            return self.modifiers != before;
        }
        let place = self.keys.iter().position(|&key| key == usage);
        match (place, pressed) {
            (None, true) if self.keys.len() < MOST_KEYS => self.keys.push(usage),
            (Some(place), false) => {
                self.keys.remove(place);
            }
            _ => return false,
        }
        true
    }

    fn report(&self) -> [u8; KEYBOARD_REPORT] {
        let mut report = [0; KEYBOARD_REPORT];
        report[0] = self.modifiers;
        report[2..2 + self.keys.len()].copy_from_slice(&self.keys);
        report
    }
}

impl Pointer {
    fn report(&self) -> [u8; 6] {
        let scale = |at: f64, size: f64| {
            let share = if size > 1.0 { at / (size - 1.0) } else { 0.0 };
            // `as` turns anything odd, such as NaN, into zero.
            (share.clamp(0.0, 1.0) * f64::from(POINTER_MAX)).round() as u16
        };
        let [x_low, x_high] = scale(self.x, self.width).to_le_bytes();
        let [y_low, y_high] = scale(self.y, self.height).to_le_bytes();
        let wheel = self.wheel.max(-127) as u8;
        [self.buttons, x_low, x_high, y_low, y_high, wheel]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_go_into_the_report_and_out_again() {
        let mut keyboard = Keyboard::default();
        assert!(keyboard.set(0xe1, true));
        assert!(keyboard.set(4, true));
        assert!(!keyboard.set(4, true));
        assert_eq!(keyboard.report(), [2, 0, 4, 0, 0, 0, 0, 0]);
        for key in 5..20 {
            keyboard.set(key, true);
        }
        assert_eq!(keyboard.report(), [2, 0, 4, 5, 6, 7, 8, 9]);
        assert!(keyboard.set(5, false));
        assert!(!keyboard.set(5, false));
        assert_eq!(keyboard.report(), [2, 0, 4, 6, 7, 8, 9, 0]);
    }

    #[test]
    fn corners_are_corners() {
        let at = |x, y| {
            let report = Pointer {
                x,
                y,
                width: 1024.0,
                height: 768.0,
                ..Pointer::default()
            }
            .report();
            (
                u16::from_le_bytes([report[1], report[2]]),
                u16::from_le_bytes([report[3], report[4]]),
            )
        };
        assert_eq!(at(0.0, 0.0), (0, 0));
        assert_eq!(at(1023.0, 767.0), (POINTER_MAX, POINTER_MAX));
        assert_eq!(at(-5.0, 1e9), (0, POINTER_MAX));
        assert_eq!(at(f64::NAN, 0.0), (0, 0));
    }
}
