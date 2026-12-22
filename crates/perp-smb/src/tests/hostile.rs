//! Clients that send anything at all. Nothing of it may stop the server, keep it busy, or get at
//! files that it should not reach.

use super::client::{self, *};
use super::{Client, Folder};
use crate::ntlm::{self, Account, Handshake};
use crate::signing::Algorithm;
use crate::wire::{Command, Fields, HEADER, Put, RELATED, set};
use crate::{Access, Server, spnego};
use std::io;
use std::sync::Arc;

/// Always the same numbers, so that failures can be repeated (xorshift64*).
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 8
    }

    fn below(&mut self, end: usize) -> usize {
        (self.next() % end as u64) as usize
    }

    fn one_in(&mut self, count: usize) -> bool {
        self.below(count) == 0
    }

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.next() as u8).collect()
    }

    /// Numbers at which something could go wrong.
    fn number(&mut self) -> u64 {
        let near = [0, 1, 7, 8, 64, 1 << 16, 1 << 20, 1 << 31, 1 << 32, 1 << 63];
        let number = near[self.below(near.len())];
        match self.below(4) {
            0 => number,
            1 => number.wrapping_sub(1),
            2 => number.wrapping_add(1),
            _ => self.next(),
        }
    }

    /// Changes something in `message` from `start` on.
    fn damage(&mut self, message: &mut Vec<u8>, start: usize) {
        for _ in 0..1 + self.below(3) {
            if message.len() <= start {
                return;
            }
            let at = start + self.below(message.len() - start);
            match self.below(8) {
                0 => message.truncate(at),
                1 => {
                    let len = self.below(100);
                    message.extend(self.bytes(len));
                }
                2 | 3 => message[at] = self.next() as u8,
                _ => {
                    let size = [1, 2, 4, 8][self.below(4)];
                    // Most fields begin at a multiple of their size.
                    let at = at / size * size;
                    let bytes = self.number().to_le_bytes();
                    let end = message.len().min(at + size);
                    message[at..end].copy_from_slice(&bytes[..end - at]);
                }
            }
        }
    }
}

/// How much memory the tests use, in KiB.
fn memory() -> i64 {
    let id = std::process::id().to_string();
    let output = std::process::Command::new("/bin/ps")
        .args(["-o", "rss=", "-p", &id])
        .output()
        .unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    text.trim().parse().unwrap()
}

/// Whether the connection was ended, which is fine. Taking too long is not.
fn is_over(result: &io::Result<Vec<u8>>) -> bool {
    match result {
        Ok(_) => false,
        Err(error) => {
            let is_late = matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            );
            assert!(!is_late, "the server does not answer");
            true
        }
    }
}

/// The files that were opened, if there are such answers in a message.
fn opened_in(mut message: &[u8]) -> Vec<u64> {
    let mut ids = Vec::new();
    while let Ok(next) = Fields(message).u32(20) {
        let fields = Fields(message);
        let is_create = fields.u16(12) == Ok(Command::Create as u16);
        if is_create && fields.u32(8) == Ok(0) {
            ids.extend(fields.u64(HEADER + 72));
        }
        if next == 0 {
            break;
        }
        message = &message[next as usize..];
    }
    ids
}

/// Sends a message, and then waits until the server has dealt with it. Adds what was opened to
/// `ids`. Returns false if the connection was ended.
fn exchange(client: &mut Client, message: &[u8], ids: &mut Vec<u64>) -> bool {
    let mut echo = client.message(Command::Echo, &[4, 0, 0, 0], 0);
    if let Some(signer) = &client.signer {
        signer.sign(&mut echo);
    }
    if client.send_raw(message).is_err() || client.send_raw(&echo).is_err() {
        return false;
    }
    loop {
        let answer = client.receive_raw();
        if is_over(&answer) {
            return false;
        }
        let answer = answer.unwrap();
        let fields = Fields(&answer);
        if fields.u16(12) == Ok(Command::Echo as u16) && answer[24..32] == echo[24..32] {
            return true;
        }
        ids.extend(opened_in(&answer));
    }
}

/// Makes sure that the server took it well, and connects again.
fn replace(client: &mut Client, new: Client) {
    let old = std::mem::replace(client, new);
    drop(old.stream);
    let _ = old.worker.join().expect("the server panicked");
}

#[test]
fn nonsense_before_the_login_does_no_harm() {
    let folder = Folder::new();
    let server = client::server(&folder.share(), Access::Full);
    let mut random = Random(0x5eed);
    let mut client = Client::connect(&server);
    for round in 0..4000 {
        let mut message = match random.below(4) {
            0 => {
                let len = random.below(300);
                random.bytes(len)
            }
            1 => {
                let len = random.below(300);
                [b"\xfeSMB\x40\0".to_vec(), random.bytes(len)].concat()
            }
            2 => {
                let body = hello(&[0x202, 0x311], &[Algorithm::AesCmac, Algorithm::AesGmac]);
                client.message(Command::Negotiate, &body, 0)
            }
            _ => {
                let command = [Command::Create, Command::Echo, Command::Ioctl][round % 3];
                client.message(command, &random.bytes(80), 0)
            }
        };
        random.damage(&mut message, if round % 2 == 0 { HEADER } else { 0 });
        if !exchange(&mut client, &message, &mut Vec::new()) {
            replace(&mut client, Client::connect(&server));
        }
    }
    // Lengths that nothing follows
    for len in [1, 0xffff, 0x10_0000, 0xff_ffff, u32::MAX] {
        let mut client = Client::connect(&server);
        io::Write::write_all(&mut client.stream, &len.to_be_bytes()).unwrap();
        client.stream.shutdown(std::net::Shutdown::Write).unwrap();
        client.worker.join().unwrap().unwrap_err();
    }
    replace(&mut client, Client::new(&server));
    assert!(client.open("file.txt", READ, OPEN, 0).is_ok());
}

#[test]
fn damaged_logins_do_no_harm() {
    let mut random = Random(0x106);
    let account = Account::new(USER, PASSWORD);
    let first = ntlm::client::negotiate();
    for _ in 0..5000 {
        let mut negotiate = first.clone();
        if random.one_in(2) {
            random.damage(&mut negotiate, 0);
        }
        let Ok(handshake) = Handshake::new(&negotiate, "SERVER", [7; 8]) else {
            continue;
        };
        let challenge = handshake.challenge();
        let (message, _) = ntlm::client::authenticate(&negotiate, challenge, USER, PASSWORD);
        assert!(handshake.finish(&message, &account).is_ok());
        let mut blob = spnego::client::later(&message, &[1; 16]);
        random.damage(&mut blob, 0);
        if let Ok(token) = spnego::parse(&blob)
            && let Some(damaged) = token.message.filter(|it| **it != message[..])
        {
            // The checksum covers everything, except how long it all is.
            let result = handshake.finish(damaged, &account);
            assert!(result.is_err() || damaged.starts_with(&message));
        }
    }

    let folder = Folder::new();
    let server = client::server(&folder.share(), Access::Full);
    for _ in 0..10 {
        let mut client = Client::connect(&server);
        client.agree(&[0x311], &[]);
        let mut blob = spnego::client::first(&first);
        random.damage(&mut blob, 0);
        client.set_up(&blob);
        replace(&mut client, Client::new(&server));
    }
}

/// Some request that would make sense.
fn request(random: &mut Random, id: u64) -> (Command, Vec<u8>) {
    let paths = [
        "",
        "file.txt",
        "folder",
        "folder\\inner.txt",
        "new",
        "bad link",
        "folder link",
    ];
    let path = paths[random.below(paths.len())];
    let small = random.below(3000) as u64;
    match random.below(16) {
        0 | 1 => {
            let access = [READ, WRITE | DELETE, MAXIMUM][random.below(3)];
            let options = [0, DIRECTORY, NOT_DIRECTORY, DELETE_ON_CLOSE][random.below(4)];
            let disposition = random.below(6) as u32;
            let body = create(path, access, disposition, options);
            (Command::Create, body)
        }
        2 => (Command::Close, close(id)),
        3 => (Command::Flush, flush(id)),
        4 => (Command::Read, read(id, small, 5000)),
        5 => (Command::Write, write(id, small, &[1; 100])),
        6 => {
            let flags = [1, 2, 4, 0x11, 0x12][random.below(5)];
            (Command::Lock, lock(id, small, 10, flags))
        }
        7 => {
            let codes = [0x0014_0204, 0x0011_c017, 0x0009_00a8, 0x0006_0194];
            let code = codes[random.below(codes.len())];
            let mut call = b"\x05\0\0\x03\x10\0\0\0\x30\0\0\0\x01\0\0\0".to_vec();
            call.zeros(32);
            call[2] = [0, 11][random.below(2)];
            call[22] = 15;
            (Command::Ioctl, control(id, code, &call))
        }
        8 | 9 => {
            let class = [1, 2, 3, 12, 37, 38, 60][random.below(7)];
            let pattern = ["*", "f*", "file.txt", "<\"*", ">>>>"][random.below(5)];
            let flags = random.below(4) as u8;
            let len = [100, 1000, 1 << 16][random.below(3)];
            let body = list(id, class, flags, pattern, len);
            (Command::QueryDirectory, body)
        }
        10 => (Command::ChangeNotify, watch(id)),
        11 | 12 => {
            let kind = 1 + random.below(3) as u8;
            let class = random.below(65) as u8;
            (Command::QueryInfo, query(id, kind, class, 1000))
        }
        13 => (Command::Cancel, vec![4, 0, 0, 0]),
        _ => {
            let (class, data) = match random.below(5) {
                0 => (4, random.bytes(40)),
                1 => (10, rename(path, random.one_in(2))),
                2 => (13, vec![1]),
                3 => (19, small.to_le_bytes().to_vec()),
                _ => (20, small.to_le_bytes().to_vec()),
            };
            (Command::SetInfo, set_info(id, 1, class, &data))
        }
    }
}

/// Puts one to three requests in a message, damages it, and signs it properly.
fn message(random: &mut Random, client: &mut Client, ids: &[u64]) -> Vec<u8> {
    let mut whole = Vec::new();
    let count = if random.one_in(3) {
        1 + random.below(4)
    } else {
        1
    };
    for number in 0..count {
        let id = match random.below(8) {
            0..4 if number > 0 => LAST,
            0 => random.number(),
            _ => ids[random.below(ids.len())],
        };
        let (command, body) = request(random, id);
        let flags = if number > 0 && !random.one_in(4) {
            RELATED
        } else {
            0
        };
        let mut part = client.message(command, &body, flags);
        if !random.one_in(4) {
            let start = if random.one_in(5) { 12 } else { HEADER };
            random.damage(&mut part, start);
        }
        part.resize(part.len().max(HEADER), 0);
        let mut next = 0;
        if number + 1 < count {
            part.align(0, 8);
            next = part.len() as u32;
        }
        if random.one_in(100) {
            next = random.number() as u32;
        }
        set(&mut part, 20, &next.to_le_bytes());
        client.signer.as_ref().unwrap().sign(&mut part);
        whole.bytes(&part);
    }
    whole
}

fn attack(server: &Arc<Server>, seed: u64, rounds: usize) {
    /// How many files to be about. Older ones stay open.
    const RECENT: usize = 12;
    let mut random = Random(seed);
    let mut client = Client::new(server);
    let mut ids = Vec::new();
    for round in 0..rounds {
        if round % 500 == 499 {
            replace(&mut client, Client::new(server));
            ids.clear();
        }
        if ids.is_empty() {
            for (path, access) in [("file.txt", MAXIMUM), ("folder", MAXIMUM), ("", READ)] {
                ids.extend(client.open(path, access, OPEN_IF, 0));
            }
            let files = client.tree;
            client.connect_tree("\\\\me\\ipc$");
            ids.extend(client.open("srvsvc", READ | WRITE, OPEN, 0));
            // Most of the time, it is about files.
            client.tree = if random.one_in(10) {
                client.tree
            } else {
                files
            };
        }
        let message = message(&mut random, &mut client, &ids);
        if exchange(&mut client, &message, &mut ids) {
            ids.drain(..ids.len().saturating_sub(RECENT));
        } else {
            replace(&mut client, Client::new(server));
            ids.clear();
        }
    }
    replace(&mut client, Client::new(server));
}

#[test]
fn damaged_requests_do_no_harm() {
    let folder = Folder::new();
    let outside = folder.snapshot();
    let outside = |now: &[String]| {
        let share = format!("{:?}", folder.share());
        let share = share.trim_end_matches('"').to_string();
        let of = |lines: &[String]| -> Vec<String> {
            let others = lines.iter().filter(|line| !line.starts_with(&share));
            // The folder above has the share in it.
            others.skip(1).cloned().collect()
        };
        assert_eq!(of(now), of(&outside));
    };
    let server = client::server(&folder.share(), Access::Full);
    attack(&server, 1, 1000);
    let before = memory();
    attack(&server, 2, 12_000);
    let growth = memory() - before;
    assert!(growth < 100 << 10, "{growth} KiB more than before");

    std::fs::remove_dir_all(folder.share()).unwrap();
    outside(&folder.snapshot());
}

#[test]
fn damaged_requests_change_nothing_if_only_reading_is_allowed() {
    let folder = Folder::new();
    let before = folder.snapshot();
    let server = client::server(&folder.share(), Access::ReadOnly);
    attack(&server, 3, 6000);
    assert_eq!(folder.snapshot(), before);
}
