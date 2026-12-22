//! The part behind the controller that turns numbers into sound: one converter that leads to one
//! pair of speakers. The guest asks it what it can do and sets it up with short commands.

/// The nodes of the codec.
const ROOT: u8 = 0;
const AUDIO: u8 = 1;
const CONVERTER: u8 = 2;
const SPEAKERS: u8 = 3;

/// From the numbers for virtual devices. Drivers go by what the nodes say.
const VENDOR: u32 = 0x1af4_0012;
const SUBSYSTEM: u32 = 0x1af4_0012;

/// 44.1, 48, 96 and 192 kHz, with 16, 24 or 32 bits.
const RATES_AND_SIZES: u32 = 1 << 5 | 1 << 6 | 1 << 8 | 1 << 10 | 1 << 17 | 1 << 19 | 1 << 20;

/// Built-in speakers that are always there, as the only member of the first group.
const SPEAKERS_DEFAULT: u32 = 0x9017_0110;

const POWER_ON: u8 = 0;

pub struct Codec {
    /// The kind of numbers that the converter expects, as in a stream's format register.
    format: u16,
    /// Which stream it listens to, in the upper half, and from which channel on.
    stream: u8,
    power: u8,
    pin_control: u8,
    unsolicited: u8,
    amplifier: u8,
    default: u32,
    subsystem: u32,
}

impl Default for Codec {
    fn default() -> Self {
        const OUTPUT: u8 = 1 << 6;
        Self {
            format: 0x11,
            stream: 0,
            power: POWER_ON,
            pin_control: OUTPUT,
            unsolicited: 0,
            amplifier: 1 << 1,
            default: SPEAKERS_DEFAULT,
            subsystem: SUBSYSTEM,
        }
    }
}

impl Codec {
    /// The number of the stream that is to be heard.
    pub fn stream(&self) -> Option<u8> {
        let stream = self.stream >> 4;
        (stream != 0).then_some(stream)
    }

    /// Carries out a command. There is no answer when nobody has its address.
    pub fn command(&mut self, command: u32) -> Option<u32> {
        let address = command >> 28;
        if address != 0 {
            return None;
        }
        let node = (command >> 20) as u8;
        // Commands with 16 bits of data have a shorter name.
        Some(match command >> 16 & 0xf {
            0x2 => {
                if node == CONVERTER {
                    self.format = command as u16;
                }
                0
            }
            0xa if node == CONVERTER => self.format.into(),
            0x7 | 0xf => self.short(node, (command >> 8 & 0xfff) as u16, command as u8),
            _ => 0,
        })
    }

    fn short(&mut self, node: u8, verb: u16, data: u8) -> u32 {
        match (verb, node) {
            (0xf00, _) => parameter(node, data),
            // What the speakers are connected to.
            (0xf02, SPEAKERS) if data == 0 => CONVERTER.into(),
            (0xf05, AUDIO..=SPEAKERS) => u32::from(self.power) << 4 | u32::from(self.power),
            (0x705, AUDIO) => set(&mut self.power, data & 0xf),
            (0xf06, CONVERTER) => self.stream.into(),
            (0x706, CONVERTER) => set(&mut self.stream, data),
            (0xf07, SPEAKERS) => self.pin_control.into(),
            (0x707, SPEAKERS) => set(&mut self.pin_control, data),
            (0xf08, SPEAKERS) => self.unsolicited.into(),
            (0x708, SPEAKERS) => set(&mut self.unsolicited, data),
            (0xf09, SPEAKERS) => {
                const PRESENT: u32 = 1 << 31;
                PRESENT
            }
            (0xf0c, SPEAKERS) => self.amplifier.into(),
            (0x70c, SPEAKERS) => set(&mut self.amplifier, data),
            (0xf1c, SPEAKERS) => self.default,
            (0x71c..=0x71f, SPEAKERS) => set_byte(&mut self.default, verb - 0x71c, data),
            (0xf20, AUDIO) => self.subsystem,
            (0x720..=0x723, AUDIO) => set_byte(&mut self.subsystem, verb - 0x720, data),
            (0x7ff, AUDIO) => {
                // Keeps what describes the hardware.
                *self = Self {
                    default: self.default,
                    subsystem: self.subsystem,
                    ..Self::default()
                };
                0
            }
            _ => 0,
        }
    }
}

fn set(place: &mut u8, value: u8) -> u32 {
    *place = value;
    0
}

fn set_byte(place: &mut u32, byte: u16, value: u8) -> u32 {
    let shift = 8 * u32::from(byte);
    *place = *place & !(0xff << shift) | u32::from(value) << shift;
    0
}

/// Something about a node that never changes.
fn parameter(node: u8, number: u8) -> u32 {
    const STEREO: u32 = 1;
    const OWN_FORMAT: u32 = 1 << 4;
    const HAS_INPUTS: u32 = 1 << 8;
    const PIN: u32 = 4 << 20;
    let nodes = |first: u8, count: u32| u32::from(first) << 16 | count;
    match (number, node) {
        (0x00, ROOT) => VENDOR,
        (0x02, ROOT) => 0x0010_0101,
        (0x04, ROOT) => nodes(AUDIO, 1),
        (0x04, AUDIO) => nodes(CONVERTER, 2),
        // An audio function.
        (0x05, AUDIO) => 1,
        (0x09, CONVERTER) => STEREO | OWN_FORMAT,
        (0x09, SPEAKERS) => PIN | STEREO | HAS_INPUTS,
        (0x0a, AUDIO | CONVERTER) => RATES_AND_SIZES,
        // Plain numbers, without compression.
        (0x0b, AUDIO | CONVERTER) => 1,
        // It can put out sound.
        (0x0c, SPEAKERS) => 1 << 4,
        // Inputs of the speakers.
        (0x0e, SPEAKERS) => 1,
        // Fully on, two kinds of idle, and off.
        (0x0f, AUDIO) => 0b1111,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(codec: &mut Codec, node: u8, verb: u32, data: u32) -> u32 {
        codec
            .command(u32::from(node) << 20 | verb << 8 | data)
            .unwrap()
    }

    #[test]
    fn leads_from_the_root_to_the_speakers() {
        let mut codec = Codec::default();
        let codec = &mut codec;
        assert_eq!(ask(codec, ROOT, 0xf00, 4), 0x1_0001);
        assert_eq!(ask(codec, AUDIO, 0xf00, 5), 1);
        assert_eq!(ask(codec, AUDIO, 0xf00, 4), 0x2_0002);
        assert_eq!(ask(codec, SPEAKERS, 0xf00, 9) >> 20, 4);
        assert_eq!(ask(codec, SPEAKERS, 0xf00, 0xe), 1);
        assert_eq!(ask(codec, SPEAKERS, 0xf02, 0), u32::from(CONVERTER));
        assert_eq!(codec.command(1 << 28 | 0xf_0000), None);
    }

    #[test]
    fn remembers_its_settings() {
        let mut codec = Codec::default();
        let codec = &mut codec;
        assert_eq!(codec.stream(), None);
        ask(codec, CONVERTER, 0x706, 0x50);
        assert_eq!(codec.stream(), Some(5));
        codec.command(0x0022_4011);
        assert_eq!(codec.command(0x002a_0000), Some(0x4011));
        ask(codec, SPEAKERS, 0x71d, 0xab);
        assert_eq!(ask(codec, SPEAKERS, 0xf1c, 0), 0x9017_ab10);
        ask(codec, AUDIO, 0x705, 3);
        assert_eq!(ask(codec, AUDIO, 0xf05, 0), 0x33);
        ask(codec, AUDIO, 0x7ff, 0);
        assert_eq!(codec.stream(), None);
        assert_eq!(ask(codec, AUDIO, 0xf05, 0), 0);
        assert_eq!(ask(codec, SPEAKERS, 0xf1c, 0), 0x9017_ab10);
    }

    #[test]
    fn answers_anything() {
        let mut codec = Codec::default();
        for command in (0..=u32::MAX).step_by(65_521) {
            let _ = codec.command(command);
        }
    }
}
