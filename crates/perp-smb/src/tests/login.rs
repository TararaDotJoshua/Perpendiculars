//! From connecting to being logged in, and what happens to everybody else.

use super::Folder;
use super::client::{self, Client, PASSWORD, USER};
use crate::Access;
use crate::signing::Algorithm;
use crate::spnego;
use crate::status::Status;
use crate::wire::{Command, Fields, Put, text};
use std::time::Duration;

const VALIDATE_TERMS: u32 = 0x0014_0204;

#[test]
fn all_versions_work() {
    let folder = Folder::new();
    let server = client::server(&folder.share(), Access::Full);
    let all = [
        Algorithm::HmacSha256,
        Algorithm::AesCmac,
        Algorithm::AesGmac,
    ];
    for (dialects, algorithms, chosen) in [
        (&[0x202][..], &[][..], 0x202),
        (&[0x202, 0x210], &[], 0x210),
        (&[0x202, 0x210, 0x300], &[], 0x300),
        (&[0x302, 0x300], &[], 0x302),
        (&[0x302, 0x311], &[], 0x311),
        (&[0x311], &[Algorithm::AesCmac], 0x311),
        (&[0x311], &all, 0x311),
    ] {
        let mut client = Client::connect(&server);
        let reply = client.agree(dialects, algorithms);
        let fields = reply.fields();
        assert_eq!(fields.u16(68), Ok(chosen));
        assert_eq!(fields.u16(66), Ok(3), "signing has to be required");
        assert_eq!(client.log_in(USER, PASSWORD), Status::SUCCESS);
        assert_eq!(client.connect_tree("\\\\me\\MAC"), Status::SUCCESS);
        assert_eq!(client.list("folder", "*").unwrap()[2..], ["inner.txt"]);

        // What was said at the beginning, except for the fields that nobody needs again.
        let mut terms = client.hello[8..28].to_vec();
        terms.u16(1);
        terms.u16(dialects.len() as u16);
        dialects.iter().for_each(|dialect| terms.u16(*dialect));
        let request = client::control(client::LAST, VALIDATE_TERMS, &terms);
        let reply = client.request(Command::Ioctl, request);
        assert_eq!(reply.status, Status::SUCCESS);
        assert_eq!(reply.fields().u32(64 + 36), Ok(24));
        assert_eq!(reply.message[112..116], fields.0[88..92]);
        assert_eq!(reply.message[116..132], fields.0[72..88]);
        assert_eq!(
            reply.message[132..],
            [3, 0, chosen as u8, (chosen >> 8) as u8]
        );

        terms[0] ^= 1;
        let request = client::control(client::LAST, VALIDATE_TERMS, &terms);
        client.request(Command::Ioctl, request);
        client.receive_raw().unwrap_err();
    }
}

#[test]
fn unknown_versions_are_refused() {
    let folder = Folder::new();
    let server = client::server(&folder.share(), Access::Full);
    let mut client = Client::connect(&server);
    assert_eq!(client.agree(&[0x201], &[]).status, Status::NOT_SUPPORTED);
}

#[test]
fn old_hellos_lead_to_new_ones() {
    let folder = Folder::new();
    let server = client::server(&folder.share(), Access::Full);
    let mut client = Client::connect(&server);
    let mut hello = b"\xffSMB\x72".to_vec();
    hello.zeros(28);
    hello.bytes(b"\x22\0\x02NT LM 0.12\0\x02SMB 2.002\0\x02SMB 2.???\0");
    client.send_raw(&hello).unwrap();
    let answer = client.receive_raw().unwrap();
    assert_eq!(Fields(&answer).u16(68), Ok(0x2ff));
    client.next = 1;
    client.agree(&[0x210, 0x311], &[Algorithm::AesCmac]);
    assert_eq!(client.log_in(USER, PASSWORD), Status::SUCCESS);

    let mut client = Client::connect(&server);
    client
        .send_raw(b"\xffSMB\x72\0\0\0\x02NT LM 0.12\0")
        .unwrap();
    client.receive_raw().unwrap_err();
}

#[test]
fn only_the_right_password_opens() {
    let folder = Folder::new();
    let server = client::server(&folder.share(), Access::Full);
    let mut client = Client::connect(&server);
    client.agree(&[0x311], &[]);
    for (user, password) in [(USER, "password"), ("nobody", PASSWORD), ("", "")] {
        assert_eq!(client.log_in(user, password), Status::LOGON_FAILURE);
        let status = client.connect_tree("\\\\me\\mac");
        assert_eq!(status, Status::USER_SESSION_DELETED);
    }
    let status = client.log_in_with(USER, "password", false);
    assert_eq!(status, Status::LOGON_FAILURE);
    assert_eq!(client.log_in_with(USER, PASSWORD, false), Status::SUCCESS);
    assert_eq!(client.connect_tree("\\\\me\\mac"), Status::SUCCESS);
    // The case of the name does not matter.
    assert_eq!(client.log_in("GueSt", PASSWORD), Status::SUCCESS);
    assert_eq!(client.connect_tree("\\\\me\\mac"), Status::SUCCESS);
    let second = client.connect_tree("\\\\me\\other");
    assert_eq!(second, Status::BAD_NETWORK_NAME);
}

#[test]
fn guessing_ends_the_connection() {
    let folder = Folder::new();
    let server = client::server(&folder.share(), Access::Full);
    let mut client = Client::connect(&server);
    client.agree(&[0x311], &[]);
    let started = std::time::Instant::now();
    for _ in 0..5 {
        assert_eq!(client.log_in(USER, "wrong"), Status::LOGON_FAILURE);
    }
    assert!(started.elapsed() > Duration::from_secs(1));
    client.receive_raw().unwrap_err();
    assert!(client.worker.join().unwrap().is_ok());
}

#[test]
fn nobody_gets_in_without_a_password() {
    let folder = Folder::new();
    let server = client::server(&folder.share(), Access::Full);
    let mut client = Client::connect(&server);
    client.agree(&[0x311], &[]);
    let first = client.set_up(&crate::ntlm::client::negotiate());
    assert_eq!(first.status, Status::MORE_PROCESSING_REQUIRED);
    client.session = first.fields().u64(40).unwrap();
    // Not finished yet
    let status = client.connect_tree("\\\\me\\mac");
    assert_eq!(status, Status::ACCESS_DENIED);

    // An anonymous login has no user and no proof.
    let mut anonymous = b"NTLMSSP\0\x03\0\0\0".to_vec();
    anonymous.zeros(76);
    let reply = client.set_up(&anonymous);
    assert_eq!(reply.status, Status::LOGON_FAILURE);
    let again = client.set_up(&anonymous);
    assert_eq!(again.status, Status::USER_SESSION_DELETED);
}

#[test]
fn clients_with_other_ways_to_log_in_are_told_ours() {
    let folder = Folder::new();
    let server = client::server(&folder.share(), Access::Full);
    let mut client = Client::connect(&server);
    client.agree(&[0x311], &[]);
    let reply = client.set_up(&spnego::client::first(b"Kerberos"));
    assert_eq!(reply.status, Status::MORE_PROCESSING_REQUIRED);
    let answer = spnego::parse(&reply.message[72..]).unwrap();
    assert_eq!(answer.message, None);
}

#[test]
fn everything_has_to_be_signed() {
    let folder = Folder::new();
    let mut client = folder.connect(Access::Full);
    let body = client::create("new", client::WRITE, client::CREATE, 0);

    let unsigned = client.message(Command::Create, &body, 0);
    client.send_raw(&unsigned).unwrap();
    let answer = client.receive_raw().unwrap();
    assert_eq!(Fields(&answer).u32(8), Ok(Status::ACCESS_DENIED.0));

    let mut changed = client.message(Command::Create, &body, 0);
    client.signer.as_ref().unwrap().sign(&mut changed);
    let last = changed.len() - 2;
    changed[last] ^= 1;
    client.send_raw(&changed).unwrap();
    let answer = client.receive_raw().unwrap();
    assert_eq!(Fields(&answer).u32(8), Ok(Status::ACCESS_DENIED.0));
    assert!(!folder.share().join("new").exists());

    assert_eq!(
        client.request(Command::Create, body).status,
        Status::SUCCESS
    );
}

#[test]
fn logging_off_ends_everything() {
    let folder = Folder::new();
    let mut client = folder.connect(Access::Full);
    let done = vec![4, 0, 0, 0];
    let reply = client.request(Command::Echo, done.clone());
    assert_eq!(reply.status, Status::SUCCESS);

    let file = client.open("file.txt", client::READ, client::OPEN, 0);
    let reply = client.request(Command::TreeDisconnect, done.clone());
    assert_eq!(reply.status, Status::SUCCESS);
    let read = client.read(file.unwrap(), 0, 1);
    assert_eq!(read, Err(Status::NETWORK_NAME_DELETED));

    let reply = client.request(Command::Logoff, done);
    assert_eq!(reply.status, Status::SUCCESS);
    let status = client.connect_tree("\\\\me\\mac");
    assert_eq!(status, Status::USER_SESSION_DELETED);
}

#[test]
fn closing_ends_connections() {
    let folder = Folder::new();
    let server = client::server(&folder.share(), Access::Full);
    let mut clients = [Client::new(&server), Client::connect(&server)];
    clients[1].agree(&[0x311], &[]);
    server.close();
    for client in &mut clients {
        client.receive_raw().unwrap_err();
    }
    for client in clients {
        client.worker.join().unwrap().unwrap();
    }
    let late = Client::connect(&server);
    late.worker.join().unwrap().unwrap_err();
}

#[test]
fn numbers_are_limited() {
    let folder = Folder::new();
    let server = client::server(&folder.share(), Access::Full);
    let mut clients: Vec<_> = (0..32).map(|_| Client::connect(&server)).collect();
    // Each one is really connected.
    for client in &mut clients {
        client.agree(&[0x210], &[]);
    }
    let late = Client::connect(&server);
    late.worker.join().unwrap().unwrap_err();

    let client = &mut clients[0];
    let mut results = (0..17).map(|_| {
        client.session = 0;
        client.set_up(&crate::ntlm::client::negotiate()).status
    });
    let more = Status::MORE_PROCESSING_REQUIRED;
    assert!(results.by_ref().take(16).all(|status| status == more));
    assert_eq!(results.next(), Some(Status::INSUFFICIENT_RESOURCES));

    let client = &mut clients[1];
    client.log_in(USER, PASSWORD);
    let mut results = (0..33).map(|_| client.connect_tree("\\\\me\\mac"));
    assert!(results.by_ref().take(32).all(|it| it == Status::SUCCESS));
    assert_eq!(results.next(), Some(Status::INSUFFICIENT_RESOURCES));
    // Never more than 512 for all messages together.
    let reply = client.request(Command::Echo, vec![4, 0, 0, 0]);
    assert!(reply.credits() <= 64);
}

#[test]
fn shares_are_listed() {
    let folder = Folder::new();
    let mut client = folder.connect(Access::Full);
    assert_eq!(client.connect_tree("\\\\me\\ipc$"), Status::SUCCESS);
    let other = client.open("lsarpc", client::READ, client::OPEN, 0);
    assert_eq!(other, Err(Status::OBJECT_NAME_NOT_FOUND));
    let all = client::READ | client::WRITE;
    let pipe = client.open("SRVSVC", all, client::OPEN, 0).unwrap();

    let mut call = b"\x05\0\0\x03\x10\0\0\0\x30\0\0\0\x01\0\0\0".to_vec();
    call.zeros(6);
    call.u16(15);
    call.u32(0);
    call.u32(1);
    call.u32(1);
    call.zeros(12);
    const PIPE_TRANSCEIVE: u32 = 0x0011_c017;
    let request = client::control(pipe, PIPE_TRANSCEIVE, &call);
    let reply = client.request(Command::Ioctl, request);
    assert_eq!(reply.status, Status::SUCCESS);
    let is_there = |answer: &[u8]| text(&answer[answer.len() & 1..]).unwrap().contains("Mac\0");
    assert!(is_there(&reply.message[112..]));

    // The same in two steps
    assert_eq!(client.write(pipe, 0, &call), Status::SUCCESS);
    assert!(is_there(&client.read(pipe, 0, 1000).unwrap()));
    assert_eq!(client.read(pipe, 0, 1000), Err(Status::PIPE_EMPTY));
    assert_eq!(client.close(pipe), Status::SUCCESS);
}
