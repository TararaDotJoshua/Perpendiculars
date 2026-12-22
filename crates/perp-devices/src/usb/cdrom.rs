//! A USB DVD drive with a disc in it: SCSI commands in the "bulk-only" mass storage protocol.

use super::{Refusal, Setup, Standard, UsbDevice};
use crate::Disk;

const SECTOR: u64 = 2048;
const COMMAND_SIGNATURE: &[u8] = b"USBC";
const STATUS_SIGNATURE: &[u8] = b"USBS";

/// What the drive sends for a command.
enum Source {
    Bytes(Vec<u8>),
    Disc { offset: u64, len: u64 },
}

impl Source {
    fn len(&self) -> u64 {
        match self {
            Self::Bytes(bytes) => bytes.len() as u64,
            Self::Disc { len, .. } => *len,
        }
    }
}

enum Phase {
    /// Waiting for a command.
    Command,
    /// Sending `length` bytes: those of the source, and then zeros.
    Data {
        source: Source,
        sent: u64,
        length: u64,
    },
    /// Accepting data that no command of ours wants.
    Discard {
        left: u64,
    },
    Status,
    /// The host broke the protocol and must reset us.
    Broken,
}

/// Sense key, additional code and qualifier: why a command failed.
type Sense = [u8; 3];
const NO_SENSE: Sense = [0, 0, 0];
const READ_ERROR: Sense = [3, 0x11, 0];
const INVALID_COMMAND: Sense = [5, 0x20, 0];
const OUT_OF_RANGE: Sense = [5, 0x21, 0];
const INVALID_FIELD: Sense = [5, 0x24, 0];

pub struct CdRom {
    disc: Box<dyn Disk>,
    standard: Standard,
    phase: Phase,
    tag: [u8; 4],
    residue: u32,
    failed: bool,
    sense: Sense,
}

impl CdRom {
    pub fn new(disc: Box<dyn Disk>) -> Self {
        let interface = [
            // Mass storage, SCSI commands, bulk-only.
            &[9, 4, 0, 0, 2, 8, 6, 0x50, 0][..],
            // Bulk endpoints 1 IN and 2 OUT, 512 bytes a packet.
            &[7, 5, 0x81, 2, 0, 2, 0],
            &[7, 5, 0x02, 2, 0, 2, 0],
        ];
        Self {
            disc,
            standard: Standard::new(3, "Virtual DVD", "000000000001", &interface.concat()),
            phase: Phase::Command,
            tag: [0; 4],
            residue: 0,
            failed: false,
            sense: NO_SENSE,
        }
    }

    fn sectors(&self) -> u32 {
        u32::try_from(self.disc.len() / SECTOR).unwrap_or(u32::MAX)
    }

    fn start(&mut self, block: &[u8]) -> Result<(), Refusal> {
        let valid = block.len() == 31
            && &block[..4] == COMMAND_SIGNATURE
            && block[13] & 0xf == 0
            && (1..=16).contains(&(block[14] & 0x1f));
        if !valid {
            self.phase = Phase::Broken;
            return Err(Refusal::Stall);
        }
        self.tag.copy_from_slice(&block[4..8]);
        let wanted = u32::from_le_bytes([block[8], block[9], block[10], block[11]]);
        let is_in = block[12] & 0x80 != 0;
        let mut command = [0; 16];
        command.copy_from_slice(&block[15..31]);

        let source = match self.execute(&command) {
            Ok(source) => {
                self.failed = false;
                source
            }
            Err(sense) => {
                self.failed = true;
                self.sense = sense;
                Source::Bytes(vec![])
            }
        };
        self.phase = match (wanted, is_in) {
            (0, _) => {
                self.residue = 0;
                Phase::Status
            }
            (_, true) => {
                self.residue = wanted - source.len().min(wanted.into()) as u32;
                Phase::Data {
                    source,
                    sent: 0,
                    length: wanted.into(),
                }
            }
            (_, false) => {
                self.residue = wanted;
                Phase::Discard {
                    left: wanted.into(),
                }
            }
        };
        Ok(())
    }

    fn execute(&mut self, command: &[u8; 16]) -> Result<Source, Sense> {
        let be16 = |at: usize| u16::from_be_bytes([command[at], command[at + 1]]);
        let be32 = |at: usize| u32::from_be_bytes([0, 1, 2, 3].map(|i| command[at + i]));
        let limited = |mut bytes: Vec<u8>, limit: usize| {
            bytes.truncate(limit);
            Ok(Source::Bytes(bytes))
        };
        let last_sector = self.sectors().saturating_sub(1);
        match command[0] {
            // Ready; start or stop; lock the door; write what is in the cache; set the speed.
            0x00 | 0x1b | 0x1e | 0x35 | 0xbb => Ok(Source::Bytes(vec![])),
            // Request sense. Reading it clears it.
            0x03 => {
                let [key, code, qualifier] = std::mem::replace(&mut self.sense, NO_SENSE);
                let mut sense = vec![0; 18];
                (sense[0], sense[2], sense[7]) = (0x70, key, 10);
                (sense[12], sense[13]) = (code, qualifier);
                limited(sense, command[4].into())
            }
            // Inquiry
            0x12 if command[1] & 1 == 0 && command[2] == 0 => {
                // A CD or DVD drive, removable, SPC-3.
                let mut answer = vec![0x05, 0x80, 0x05, 0x02, 31, 0, 0, 0];
                answer.extend_from_slice(b"Perpend.Virtual DVD     1.0 ");
                limited(answer, be16(3).into())
            }
            0x12 => Err(INVALID_FIELD),
            // Mode sense: only what the drive can do, with nothing about writing.
            0x1a | 0x5a => {
                let page = command[2] & 0x3f;
                if !matches!(page, 0x2a | 0x3f) {
                    return Err(INVALID_FIELD);
                }
                let mut capabilities = vec![0; 22];
                (capabilities[0], capabilities[1]) = (0x2a, 20);
                // Reads CD-R, CD-RW and DVD-ROM; tray that can lock and eject.
                (capabilities[2], capabilities[6]) = (0x0b, 0x29);
                let mut answer = if command[0] == 0x1a {
                    vec![0; 4]
                } else {
                    vec![0; 8]
                };
                let total = answer.len() + capabilities.len();
                if command[0] == 0x1a {
                    answer[0] = total as u8 - 1;
                } else {
                    answer[1] = total as u8 - 2;
                }
                answer.extend(capabilities);
                let limit = if command[0] == 0x1a {
                    command[4].into()
                } else {
                    be16(7).into()
                };
                limited(answer, limit)
            }
            // Read capacity
            0x25 => {
                let mut answer = last_sector.to_be_bytes().to_vec();
                answer.extend((SECTOR as u32).to_be_bytes());
                Ok(Source::Bytes(answer))
            }
            // Read format capacities
            0x23 => {
                let mut answer = vec![0, 0, 0, 8];
                answer.extend((last_sector + 1).to_be_bytes());
                answer.extend((2 << 24 | SECTOR as u32).to_be_bytes());
                limited(answer, be16(7).into())
            }
            0x28 => self.read(be32(2), be16(7).into()),
            0xa8 => self.read(be32(2), be32(6)),
            // Read the table of contents: one data track and the end of the disc.
            0x43 => {
                let minutes = command[1] & 2 != 0;
                let address = |sector: u32| {
                    if !minutes {
                        return sector.to_be_bytes();
                    }
                    let frames = u64::from(sector) + 150;
                    [
                        0,
                        (frames / 75 / 60).min(255) as u8,
                        (frames / 75 % 60) as u8,
                        (frames % 75) as u8,
                    ]
                };
                let format = if command[2] & 0xf != 0 {
                    command[2] & 0xf
                } else {
                    command[9] >> 6
                };
                let answer = match format {
                    0 if command[6] <= 1 => {
                        let (start, end) = (address(0), address(last_sector + 1));
                        let tracks = [[0, 0x14, 1, 0], start, [0, 0x14, 0xaa, 0], end];
                        [&[0, 18, 1, 1], tracks.as_flattened()].concat()
                    }
                    0 if command[6] == 0xaa => {
                        [[0, 10, 1, 1], [0, 0x14, 0xaa, 0], address(last_sector + 1)].concat()
                    }
                    // One session.
                    1 => [[0, 10, 1, 1], [0, 0x14, 1, 0], address(0)].concat(),
                    _ => return Err(INVALID_FIELD),
                };
                limited(answer, be16(7).into())
            }
            // Get configuration: a DVD-ROM drive with a DVD-ROM.
            0x46 => {
                let dvd = [0x00, 0x10];
                let features: [&[u8]; 4] = [
                    &[0, 0, 0x03, 4, dvd[0], dvd[1], 1, 0],
                    // Core: connected over a serial bus. Removable: tray that can eject.
                    &[0, 1, 0x0b, 8, 0, 0, 0, 8, 1, 0, 0, 0],
                    &[0, 3, 0x03, 4, 0x29, 0, 0, 0],
                    // Random reads, one sector at a time.
                    &[0, 0x10, 0x01, 8, 0, 0, 8, 0, 0, 1, 0, 0],
                ];
                let (kind, first) = (command[1] & 3, be16(2));
                let features = features.into_iter().filter(|feature| {
                    let number = u16::from_be_bytes([feature[0], feature[1]]);
                    if kind == 2 {
                        number == first
                    } else {
                        number >= first
                    }
                });
                let body = features.collect::<Vec<_>>().concat();
                let mut answer = (body.len() as u32 + 4).to_be_bytes().to_vec();
                answer.extend([0, 0, dvd[0], dvd[1]]);
                answer.extend(body);
                limited(answer, be16(7).into())
            }
            // Get event status: asked about the disc, say that nothing changed and it is there.
            0x4a if command[1] & 1 != 0 => {
                let answer = if command[4] & 0x10 != 0 {
                    vec![0, 6, 4, 0x10, 0, 2, 0, 0]
                } else {
                    vec![0, 2, 0x80, 0x10]
                };
                limited(answer, be16(7).into())
            }
            // Read disc information: finished, one session, one track.
            0x51 if command[1] & 7 == 0 => {
                let mut answer = vec![0; 34];
                (answer[1], answer[2]) = (32, 0x0e);
                answer[3..7].fill(1);
                answer[7] = 0x20;
                limited(answer, be16(7).into())
            }
            // Read DVD structure: the physical format of a single-layer DVD-ROM.
            0xad if command[7] == 0 => {
                let mut answer = vec![0; 20];
                (answer[1], answer[4], answer[5], answer[6]) = (18, 0x01, 0x02, 0x01);
                const FIRST_SECTOR: u32 = 0x3_0000;
                answer[8..12].copy_from_slice(&FIRST_SECTOR.to_be_bytes());
                let end = FIRST_SECTOR.saturating_add(last_sector).min(0xff_ffff);
                answer[12..16].copy_from_slice(&end.to_be_bytes());
                limited(answer, be16(8).into())
            }
            // Report LUNs: just this one.
            0xa0 => {
                let mut answer = vec![0; 16];
                answer[3] = 8;
                limited(answer, be32(6) as usize)
            }
            0x4a | 0x51 | 0xad => Err(INVALID_FIELD),
            _ => Err(INVALID_COMMAND),
        }
    }

    fn read(&self, sector: u32, count: u32) -> Result<Source, Sense> {
        let end = u64::from(sector) + u64::from(count);
        if end > self.sectors().into() {
            return Err(OUT_OF_RANGE);
        }
        Ok(Source::Disc {
            offset: u64::from(sector) * SECTOR,
            len: u64::from(count) * SECTOR,
        })
    }
}

impl UsbDevice for CdRom {
    fn reset(&mut self) {
        self.standard.reset();
        self.phase = Phase::Command;
        self.sense = NO_SENSE;
    }

    fn control(&mut self, setup: Setup, _data: &[u8]) -> Result<Vec<u8>, Refusal> {
        match (setup.request_type, setup.request) {
            // Mass storage reset, and the number of the last logical unit.
            (0x21, 0xff) => {
                self.phase = Phase::Command;
                Ok(vec![])
            }
            (0xa1, 0xfe) => Ok(vec![0]),
            _ => self.standard.control(setup),
        }
    }

    fn send(&mut self, endpoint: u8, max: usize) -> Result<Vec<u8>, Refusal> {
        if endpoint != 1 || self.standard.is_halted(1, true) {
            return Err(Refusal::Stall);
        }
        match &mut self.phase {
            Phase::Command | Phase::Discard { .. } => Err(Refusal::NotReady),
            Phase::Broken => Err(Refusal::Stall),
            Phase::Data {
                source,
                sent,
                length,
            } => {
                let count = (*length - *sent).min(max as u64);
                let mut data = vec![0; count as usize];
                let filled = source.len().saturating_sub(*sent).min(count) as usize;
                match source {
                    Source::Bytes(bytes) => {
                        let start = (*sent as usize).min(bytes.len());
                        data[..filled].copy_from_slice(&bytes[start..start + filled]);
                    }
                    Source::Disc { offset, .. } => {
                        if self
                            .disc
                            .read_at(*offset + *sent, &mut data[..filled])
                            .is_err()
                        {
                            self.failed = true;
                            self.sense = READ_ERROR;
                        }
                    }
                }
                *sent += count;
                if *sent == *length {
                    self.phase = Phase::Status;
                }
                Ok(data)
            }
            Phase::Status => {
                self.phase = Phase::Command;
                let mut status =
                    [STATUS_SIGNATURE, &self.tag, &self.residue.to_le_bytes()].concat();
                status.push(u8::from(self.failed));
                if max < status.len() {
                    self.phase = Phase::Broken;
                    return Err(Refusal::Stall);
                }
                Ok(status)
            }
        }
    }

    fn receive(&mut self, endpoint: u8, data: &[u8]) -> Result<(), Refusal> {
        if endpoint != 2 || self.standard.is_halted(2, false) {
            return Err(Refusal::Stall);
        }
        match &mut self.phase {
            Phase::Command => self.start(data),
            Phase::Discard { left } => {
                *left = left.saturating_sub(data.len() as u64);
                if *left == 0 {
                    self.phase = Phase::Status;
                }
                Ok(())
            }
            Phase::Data { .. } | Phase::Status | Phase::Broken => {
                self.phase = Phase::Broken;
                Err(Refusal::Stall)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    struct Pattern;
    impl Disk for Pattern {
        fn len(&self) -> u64 {
            100 * SECTOR
        }
        fn read_at(&self, offset: u64, data: &mut [u8]) -> io::Result<()> {
            for (i, byte) in data.iter_mut().enumerate() {
                *byte = ((offset + i as u64) / SECTOR) as u8;
            }
            Ok(())
        }
        fn write_at(&self, _: u64, _: &[u8]) -> io::Result<()> {
            unreachable!("a DVD is read-only")
        }
        fn flush(&self) -> io::Result<()> {
            Ok(())
        }
    }

    fn run(drive: &mut CdRom, command: &[u8], wanted: u32) -> (Vec<u8>, u32, u8) {
        let mut block = b"USBCtag!".to_vec();
        block.extend(wanted.to_le_bytes());
        block.extend([0x80, 0, command.len() as u8]);
        block.extend(command);
        block.resize(31, 0);
        drive.receive(2, &block).unwrap();
        let mut data = vec![];
        while data.len() < wanted as usize {
            data.extend(drive.send(1, 5000).unwrap());
        }
        let status = drive.send(1, 512).unwrap();
        assert_eq!(&status[..8], b"USBStag!");
        (
            data,
            u32::from_le_bytes(status[8..12].try_into().unwrap()),
            status[12],
        )
    }

    #[test]
    fn reads_sectors() {
        let mut drive = CdRom::new(Box::new(Pattern));
        let (data, residue, status) = run(&mut drive, &[0x28, 0, 0, 0, 0, 97, 0, 0, 3, 0], 6144);
        assert_eq!((residue, status), (0, 0));
        assert_eq!((data[0], data[2048], data[6143]), (97, 98, 99));
        let (data, ..) = run(&mut drive, &[0x25], 8);
        assert_eq!(data, [0, 0, 0, 99, 0, 0, 8, 0]);
    }

    #[test]
    fn explains_failures_once() {
        let mut drive = CdRom::new(Box::new(Pattern));
        for (command, sense) in [
            ([0x28, 0, 0, 0, 0, 97, 0, 0, 4, 0], OUT_OF_RANGE),
            (
                [0x28, 0, 0xff, 0xff, 0xff, 0xff, 0, 0xff, 0xff, 0],
                OUT_OF_RANGE,
            ),
            ([0x2a, 0, 0, 0, 0, 0, 0, 0, 1, 0], INVALID_COMMAND),
        ] {
            assert_eq!(run(&mut drive, &command, 2048), (vec![0; 2048], 2048, 1));
            let (data, ..) = run(&mut drive, &[3, 0, 0, 0, 18, 0], 18);
            assert_eq!([data[2], data[12], data[13]], sense);
            let (data, ..) = run(&mut drive, &[3, 0, 0, 0, 18, 0], 18);
            assert_eq!([data[2], data[12], data[13]], NO_SENSE);
        }
    }

    #[test]
    fn needs_a_reset_after_nonsense() {
        let mut drive = CdRom::new(Box::new(Pattern));
        assert_eq!(drive.receive(2, b"hello"), Err(Refusal::Stall));
        assert_eq!(drive.send(1, 13), Err(Refusal::Stall));
        drive
            .control(Setup::new([0x21, 0xff, 0, 0, 0, 0, 0, 0]), &[])
            .unwrap();
        assert_eq!(run(&mut drive, &[0], 0), (vec![], 0, 0));
    }

    #[test]
    fn every_command_is_safe() {
        for opcode in 0..=255 {
            for fill in [0, 1, 2, 0x10, 0x3f, 0xaa, 0xff] {
                for wanted in [0, 1, 7, 300] {
                    let mut drive = CdRom::new(Box::new(Pattern));
                    let mut command = [fill; 16];
                    command[0] = opcode;
                    run(&mut drive, &command, wanted);
                }
            }
        }
    }
}
