//! How the guest reaches its TPM: the "command response buffer" of the TCG's platform profile.
//!
//! The guest writes a command into a buffer and starts it. The answer replaces the command.
//!
//! Windows is known to read these registers with instructions that load two registers at once, and
//! the processor does not tell a hypervisor what those want. So the guest reads all of this
//! straight from memory, and only its writes come here.

use crate::flash::Array;
use crate::{Device, reply, value_of};
use std::io;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;

/// The TPM itself.
pub trait Tpm: Send {
    /// Carries out one command and returns its response. Both start with the usual header.
    fn execute(&mut self, command: &[u8]) -> io::Result<Vec<u8>>;
}

pub const SIZE: u64 = 0x1000;

const LOCALITY_STATE: usize = 0x00;
const LOCALITY_CONTROL: usize = 0x08;
const LOCALITY_STATUS: usize = 0x0c;
const INTERFACE: usize = 0x30;
const REQUEST: usize = 0x40;
const STATUS: usize = 0x44;
const START: usize = 0x4c;
const COMMAND_SIZE: usize = 0x58;
const COMMAND_ADDRESS: usize = 0x5c;
const RESPONSE_SIZE: usize = 0x64;
const RESPONSE_ADDRESS: usize = 0x68;
const BUFFER: usize = 0x80;
const BUFFER_SIZE: usize = SIZE as usize - BUFFER;

const NEVER_LAUNCHED: u32 = 1;
const ASSIGNED: u32 = 1 << 1;
const STATE_VALID: u32 = 1 << 7;
const GRANTED: u32 = 1;
const IDLE: u32 = 1 << 1;

/// Tag, size and code.
const HEADER: usize = 10;
const WRONG_SIZE: u32 = 0x142;
const FAILURE: u32 = 0x101;

struct Shared {
    /// Holds all registers. The guest can read it, but not change it.
    page: Box<dyn Array>,
    /// Held while anything changes. True while a command runs.
    running: Mutex<bool>,
}

pub struct Crb {
    shared: Arc<Shared>,
    commands: Option<Sender<Vec<u8>>>,
    worker: Option<JoinHandle<()>>,
}

impl Crb {
    /// `page` is [`SIZE`] bytes of memory at `address`.
    pub fn new(address: u64, page: Box<dyn Array>, tpm: Box<dyn Tpm>) -> io::Result<Self> {
        let shared = Shared {
            page,
            running: Mutex::new(false),
        };
        shared.page.write(0, &[0; SIZE as usize]);
        shared.set(LOCALITY_STATE, NEVER_LAUNCHED | STATE_VALID);
        shared.set(STATUS, IDLE);
        // The active interface is this one, in its first version, and the only one there is. It
        // takes up to 64 bytes at once.
        const KIND: u32 = 1 | 1 << 4 | 3 << 11 | 1 << 14 | 1 << 17;
        shared.set(INTERFACE, KIND);
        // Goes with the implementation, which reports IBM as its maker.
        const VENDOR: u32 = 0x1014;
        shared.set(INTERFACE + 4, VENDOR);
        let buffer = address + BUFFER as u64;
        for (size, pointer) in [
            (COMMAND_SIZE, COMMAND_ADDRESS),
            (RESPONSE_SIZE, RESPONSE_ADDRESS),
        ] {
            shared.set(size, BUFFER_SIZE as u32);
            shared.set(pointer, buffer as u32);
            shared.set(pointer + 4, (buffer >> 32) as u32);
        }
        shared.page.show(true);

        let shared = Arc::new(shared);
        let (commands, waiting) = channel();
        let worker = std::thread::Builder::new().name("tpm".into()).spawn({
            let shared = shared.clone();
            move || shared.work(waiting, tpm)
        })?;
        Ok(Self {
            shared,
            commands: Some(commands),
            worker: Some(worker),
        })
    }

    fn write_register(&self, running: &mut bool, at: usize, value: u32) {
        let shared = &self.shared;
        match at {
            LOCALITY_CONTROL => {
                let state = shared.get(LOCALITY_STATE);
                const REQUEST_ACCESS: u32 = 1;
                const RELINQUISH: u32 = 1 << 1;
                if value & REQUEST_ACCESS != 0 {
                    shared.set(LOCALITY_STATE, state | ASSIGNED);
                    shared.set(LOCALITY_STATUS, GRANTED);
                } else if value & RELINQUISH != 0 {
                    shared.set(LOCALITY_STATE, state & !ASSIGNED);
                    shared.set(LOCALITY_STATUS, 0);
                }
            }
            REQUEST if !*running => {
                const READY: u32 = 1;
                const GO_IDLE: u32 = 1 << 1;
                if value & READY != 0 {
                    shared.set(STATUS, 0);
                } else if value & GO_IDLE != 0 {
                    shared.set(STATUS, IDLE);
                }
            }
            START if value & 1 != 0 && !*running && shared.get(LOCALITY_STATUS) & GRANTED != 0 => {
                self.start(running);
            }
            // The rest can only be read, or is about canceling, which nothing waits for.
            _ => {}
        }
    }

    fn start(&self, running: &mut bool) {
        let mut command = vec![0; BUFFER_SIZE];
        self.shared.page.read(BUFFER, &mut command);
        let size = [command[2], command[3], command[4], command[5]];
        let size = u32::from_be_bytes(size) as usize;
        if !(HEADER..=BUFFER_SIZE).contains(&size) {
            return self.shared.page.write(BUFFER, &error(WRONG_SIZE));
        }
        command.truncate(size);
        self.shared.set(START, 1);
        *running = true;
        if let Some(commands) = &self.commands {
            // The worker only ends after this sender is gone.
            let _ = commands.send(command);
        }
    }
}

impl Drop for Crb {
    fn drop(&mut self) {
        self.commands = None;
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, bool> {
        self.running
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn get(&self, at: usize) -> u32 {
        let mut value = [0; 4];
        self.page.read(at, &mut value);
        u32::from_le_bytes(value)
    }

    fn set(&self, at: usize, value: u32) {
        self.page.write(at, &value.to_le_bytes());
    }

    fn work(&self, waiting: Receiver<Vec<u8>>, mut tpm: Box<dyn Tpm>) {
        for command in waiting {
            let response = match tpm.execute(&command) {
                Ok(response) if (HEADER..=BUFFER_SIZE).contains(&response.len()) => response,
                Ok(_) => error(FAILURE),
                Err(problem) => {
                    eprintln!("the TPM does not answer: {problem}");
                    error(FAILURE)
                }
            };
            let mut running = self.lock();
            self.page.write(BUFFER, &response);
            // The guest looks at this without asking us, so it has to come last.
            self.set(START, 0);
            *running = false;
        }
    }
}

/// A response that only holds an error code.
fn error(code: u32) -> Vec<u8> {
    const NO_SESSIONS: u16 = 0x8001;
    let mut response = NO_SESSIONS.to_be_bytes().to_vec();
    response.extend((HEADER as u32).to_be_bytes());
    response.extend(code.to_be_bytes());
    response
}

impl Device for Crb {
    fn read(&self, offset: u64, data: &mut [u8]) {
        // Only when the memory cannot be read directly.
        let mut value = [0; 8];
        let len = data.len().min(8);
        self.shared.page.read(offset as usize, &mut value[..len]);
        reply(data, u64::from_le_bytes(value));
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let offset = offset as usize;
        let mut running = self.shared.lock();
        if offset >= BUFFER {
            if !*running {
                self.shared.page.write(offset, data);
            }
            return;
        }
        if !offset.is_multiple_of(4) {
            return;
        }
        for (i, part) in data.chunks(4).enumerate() {
            self.write_register(&mut running, offset + 4 * i, value_of(part) as u32);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    struct Page(Mutex<Vec<u8>>);
    impl Array for Page {
        fn read(&self, offset: usize, data: &mut [u8]) {
            data.copy_from_slice(&self.0.lock().unwrap()[offset..offset + data.len()]);
        }
        fn write(&self, offset: usize, data: &[u8]) {
            self.0.lock().unwrap()[offset..offset + data.len()].copy_from_slice(data);
        }
        fn show(&self, visible: bool) {
            assert!(visible);
        }
    }

    /// Answers with the command itself, or as the last byte of it asks.
    struct Echo;
    impl Tpm for Echo {
        fn execute(&mut self, command: &[u8]) -> io::Result<Vec<u8>> {
            match command[command.len() - 1] {
                1 => Err(io::Error::other("broken")),
                2 => Ok(vec![0; BUFFER_SIZE + 1]),
                3 => Ok(vec![]),
                _ => Ok(command.to_vec()),
            }
        }
    }

    const ADDRESS: u64 = 0x0c00_0000;

    fn setup() -> Crb {
        let page = Page(Mutex::new(vec![0xaa; SIZE as usize]));
        Crb::new(ADDRESS, Box::new(page), Box::new(Echo)).unwrap()
    }

    fn get(crb: &Crb, at: usize) -> u32 {
        let mut data = [0; 4];
        crb.read(at as u64, &mut data);
        u32::from_le_bytes(data)
    }

    fn set(crb: &Crb, at: usize, value: u32) {
        crb.write(at as u64, &value.to_le_bytes());
    }

    fn wait(crb: &Crb) {
        let started = Instant::now();
        while get(crb, START) != 0 {
            assert!(started.elapsed() < Duration::from_secs(5), "it hangs");
            std::thread::yield_now();
        }
    }

    fn run(crb: &Crb, command: &[u8]) -> Vec<u8> {
        for (i, byte) in command.iter().enumerate() {
            crb.write((BUFFER + i) as u64, &[*byte]);
        }
        set(crb, START, 1);
        wait(crb);
        let mut size = [0; 4];
        crb.read(BUFFER as u64 + 2, &mut size);
        (0..u32::from_be_bytes(size) as u64)
            .map(|i| {
                let mut byte = [0];
                crb.read(BUFFER as u64 + i, &mut byte);
                byte[0]
            })
            .collect()
    }

    fn command(len: usize, last: u8) -> Vec<u8> {
        let mut command = vec![0x80, 1];
        command.extend((len as u32).to_be_bytes());
        command.resize(len, 7);
        command[len - 1] = last;
        command
    }

    #[test]
    fn a_driver_can_run_commands() {
        let crb = setup();
        assert_eq!(get(&crb, INTERFACE) & 0xff, 0x11);
        assert_eq!(get(&crb, COMMAND_ADDRESS), ADDRESS as u32 + 0x80);
        assert_eq!(get(&crb, RESPONSE_ADDRESS), ADDRESS as u32 + 0x80);
        assert_eq!(get(&crb, COMMAND_SIZE), 3968);
        set(&crb, LOCALITY_CONTROL, 1);
        assert_eq!(get(&crb, LOCALITY_STATUS), GRANTED);
        assert_eq!(get(&crb, STATUS), IDLE);
        set(&crb, REQUEST, 1);
        assert_eq!(get(&crb, STATUS), 0);
        for len in [10, 11, 500, BUFFER_SIZE] {
            assert_eq!(run(&crb, &command(len, 9)), command(len, 9));
        }
        set(&crb, REQUEST, 2);
        assert_eq!(get(&crb, STATUS), IDLE);
    }

    #[test]
    fn nothing_runs_without_asking_for_access() {
        let crb = setup();
        crb.write(BUFFER as u64, &command(12, 1)[..8]);
        set(&crb, START, 1);
        assert_eq!(get(&crb, START), 0);
        set(&crb, LOCALITY_CONTROL, 1);
        set(&crb, LOCALITY_CONTROL, 2);
        assert_eq!(get(&crb, LOCALITY_STATUS), 0);
        assert_eq!(get(&crb, LOCALITY_STATE), NEVER_LAUNCHED | STATE_VALID);
    }

    #[test]
    fn wrong_sizes_and_broken_tpms_give_errors() {
        let crb = setup();
        set(&crb, LOCALITY_CONTROL, 1);
        for size in [0, 9, BUFFER_SIZE as u32 + 1, u32::MAX] {
            let mut wrong = command(12, 9);
            wrong[2..6].copy_from_slice(&size.to_be_bytes());
            assert_eq!(run(&crb, &wrong), error(WRONG_SIZE));
        }
        for last in [1, 2, 3] {
            assert_eq!(run(&crb, &command(12, last)), error(FAILURE));
        }
        assert_eq!(run(&crb, &command(12, 9)), command(12, 9));
    }

    #[test]
    fn survives_nonsense() {
        let crb = setup();
        let mut seed = 5u64;
        let mut random = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..100_000 {
            let len = 1usize << (random() % 4);
            // Mostly the registers and the header of the command.
            let limit = if random() % 8 == 0 { SIZE } else { 0x90 };
            let offset = random() % (limit - len as u64 + 1);
            crb.write(offset, &random().to_le_bytes()[..len]);
            crb.read(offset, &mut vec![0; len]);
        }
        wait(&crb);
        set(&crb, LOCALITY_CONTROL, 1);
        assert_eq!(run(&crb, &command(12, 9)), command(12, 9), "it still works");
    }
}
