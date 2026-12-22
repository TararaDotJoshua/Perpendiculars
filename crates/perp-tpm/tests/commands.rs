//! Runs the real program, the way the engine does.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

struct Tpm(Child);

impl Tpm {
    fn new(state: &Path) -> Self {
        let child = Command::new(env!("CARGO_BIN_EXE_perp-tpm"))
            .arg(state)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        Self(child)
    }

    fn raw(&mut self, command: &[u8]) -> Vec<u8> {
        let input = self.0.stdin.as_mut().unwrap();
        let mut message = (command.len() as u32).to_le_bytes().to_vec();
        message.extend(command);
        input.write_all(&message).unwrap();
        let output = self.0.stdout.as_mut().unwrap();
        let mut len = [0; 4];
        output.read_exact(&mut len).unwrap();
        let mut response = vec![0; u32::from_le_bytes(len) as usize];
        output.read_exact(&mut response).unwrap();
        let size = u32::from_be_bytes(response[2..6].try_into().unwrap());
        assert_eq!(size as usize, response.len());
        response
    }

    /// Sends a command with the size filled in. Returns the response's code and the rest of it.
    fn run(&mut self, tag: u16, code: u32, rest: &[u8]) -> (u32, Vec<u8>) {
        let mut command = tag.to_be_bytes().to_vec();
        command.extend((10 + rest.len() as u32).to_be_bytes());
        command.extend(code.to_be_bytes());
        command.extend(rest);
        let response = self.raw(&command);
        let code = u32::from_be_bytes(response[6..10].try_into().unwrap());
        (code, response[10..].to_vec())
    }

    fn start(&mut self) {
        const CLEAR: [u8; 2] = [0, 0];
        assert_eq!(self.run(PLAIN, 0x144, &CLEAR), (0, vec![]));
    }

    /// One of its fixed properties.
    fn property(&mut self, property: u32) -> u32 {
        const PROPERTIES: u32 = 6;
        let request = [PROPERTIES, property, 1].map(u32::to_be_bytes);
        let (code, answer) = self.run(PLAIN, 0x17a, request.as_flattened());
        assert_eq!(code, 0);
        assert_eq!(answer[9..13], property.to_be_bytes());
        u32::from_be_bytes(answer[13..17].try_into().unwrap())
    }

    /// Makes a key from the seed of the owner. The same seed always gives the same key.
    fn primary_key(&mut self) -> Vec<u8> {
        const OWNER: u32 = 0x4000_0001;
        let mut request = OWNER.to_be_bytes().to_vec();
        request.extend(EMPTY_PASSWORD);
        // No password and data for the key.
        request.extend([0, 4, 0, 0, 0, 0]);
        // A P-256 key that only encrypts other keys, with AES-128.
        #[rustfmt::skip]
        let template = [
            0x00, 0x23, 0x00, 0x0b, 0x00, 0x03, 0x04, 0x72, 0, 0,
            0x00, 0x06, 0x00, 0x80, 0x00, 0x43,
            0x00, 0x10, 0x00, 0x03, 0x00, 0x10,
            0, 0, 0, 0,
        ];
        request.extend((template.len() as u16).to_be_bytes());
        request.extend(template);
        // No outside data, and no PCRs.
        request.extend([0, 0, 0, 0, 0, 0]);
        let (code, answer) = self.run(WITH_SESSIONS, 0x131, &request);
        assert_eq!(code, 0);
        // The handle, the size of the rest, and then the public part.
        let size = u16::from_be_bytes([answer[8], answer[9]]);
        answer[10..10 + usize::from(size)].to_vec()
    }
}

impl Drop for Tpm {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        let status = self.0.wait().unwrap();
        if !std::thread::panicking() {
            assert!(status.success());
        }
    }
}

const PLAIN: u16 = 0x8001;
const WITH_SESSIONS: u16 = 0x8002;
/// The size of what follows, and a session that is just a password without any characters.
const EMPTY_PASSWORD: [u8; 13] = [0, 0, 0, 9, 0x40, 0, 0, 9, 0, 0, 0, 0, 0];

fn new_state() -> (tempfile::TempDir, PathBuf) {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("tpm");
    (folder, path)
}

#[test]
fn it_is_a_tpm_2() {
    let (_folder, state) = new_state();
    let mut tpm = Tpm::new(&state);
    tpm.start();
    const FULL: [u8; 1] = [1];
    assert_eq!(
        tpm.run(PLAIN, 0x143, &FULL),
        (0, vec![]),
        "the self-test passes"
    );
    assert_eq!(tpm.property(0x100).to_be_bytes(), *b"2.0\0");
    assert_eq!(tpm.property(0x105).to_be_bytes(), *b"IBM\0");
    assert_eq!(tpm.property(0x11e), 3968, "the largest command");
    let (code, random) = tpm.run(PLAIN, 0x17b, &[0, 32]);
    assert_eq!((code, random.len()), (0, 34));
    assert_ne!(random[2..], tpm.run(PLAIN, 0x17b, &[0, 32]).1[2..]);
}

#[test]
fn it_keeps_its_secrets_when_turned_off() {
    use std::os::unix::fs::PermissionsExt;
    let (_folder, state) = new_state();
    let key = {
        let mut tpm = Tpm::new(&state);
        tpm.start();
        tpm.primary_key()
    };
    let mode = state.metadata().unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let mut tpm = Tpm::new(&state);
    tpm.start();
    assert_eq!(tpm.primary_key(), key);

    let (_folder, other) = new_state();
    let mut tpm = Tpm::new(&other);
    tpm.start();
    assert_ne!(tpm.primary_key(), key, "another TPM has other secrets");
}

#[test]
fn it_measures() {
    let (_folder, state) = new_state();
    let mut tpm = Tpm::new(&state);
    tpm.start();
    const SHA256: [u8; 2] = [0, 0x0b];
    let mut read = 1u32.to_be_bytes().to_vec();
    read.extend(SHA256);
    read.extend([3, 1, 0, 0]);
    let digest = |answer: Vec<u8>| answer[answer.len() - 32..].to_vec();
    let (code, before) = tpm.run(PLAIN, 0x17e, &read);
    assert_eq!((code, digest(before)), (0, vec![0; 32]));
    let mut extend = 0u32.to_be_bytes().to_vec();
    extend.extend(EMPTY_PASSWORD);
    extend.extend(1u32.to_be_bytes());
    extend.extend(SHA256);
    extend.extend([0; 32]);
    assert_eq!(tpm.run(WITH_SESSIONS, 0x182, &extend).0, 0);
    // SHA-256 of 64 zero bytes.
    let expected = [
        0xf5, 0xa5, 0xfd, 0x42, 0xd1, 0x6a, 0x20, 0x30, 0x27, 0x98, 0xef, 0x6e, 0xd3, 0x09, 0x97,
        0x9b, 0x43, 0x00, 0x3d, 0x23, 0x20, 0xd9, 0xf0, 0xe8, 0xea, 0x98, 0x31, 0xa9, 0x27, 0x59,
        0xfb, 0x4b,
    ];
    assert_eq!(digest(tpm.run(PLAIN, 0x17e, &read).1), expected);
}

#[test]
fn damaged_contents_are_never_replaced() {
    let (_folder, state) = new_state();
    drop(Tpm::new(&state));
    let good = std::fs::read(&state).unwrap();
    for damaged in [&good[..good.len() / 2], b"", b"something else"] {
        std::fs::write(&state, damaged).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_perp-tpm"))
            .arg(&state)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        assert!(!child.wait().unwrap().success());
        assert_eq!(std::fs::read(&state).unwrap(), damaged);
    }
}

#[test]
fn survives_nonsense() {
    let (_folder, state) = new_state();
    let mut tpm = Tpm::new(&state);
    tpm.start();
    let mut seed = 9u64;
    let mut random = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for round in 0..5_000 {
        let len = (random() % 200) as usize;
        let rest: Vec<u8> = (0..len)
            .map(|_| if random() % 3 == 0 { random() as u8 } else { 0 })
            .collect();
        let tag = [PLAIN, WITH_SESSIONS][round % 2];
        let code = 0x11f + random() as u32 % 0x80;
        tpm.run(tag, code, &rest);
    }
    let mut command = vec![0; 3968];
    command[..2].copy_from_slice(&PLAIN.to_be_bytes());
    tpm.raw(&command);
    tpm.raw(&[]);
    assert_eq!(
        tpm.property(0x100).to_be_bytes(),
        *b"2.0\0",
        "it still works"
    );
}
