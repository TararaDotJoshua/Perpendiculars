//! What clients may remember about files, and how they hear that it is no longer right.

use super::client::*;
use super::{Client, Folder};
use crate::Access;
use crate::status::Status;
use crate::wire::Command;
use std::fs;
use std::io::Write;
use std::time::{Duration, Instant};

const REMEMBER: u32 = 1;
const KEEP_OPEN: u32 = 2;
const WRITE_LATER: u32 = 4;
const ALL: u32 = REMEMBER | KEEP_OPEN | WRITE_LATER;
const BOTH: u32 = REMEMBER | KEEP_OPEN;
const KEY: [u8; 16] = [1; 16];
const OTHER: [u8; 16] = [2; 16];
const ANY: u32 = READ | WRITE | DELETE;

fn open(client: &mut Client, path: &str, key: [u8; 16]) -> Reply {
    let body = create(path, ANY, OPEN_IF, 0);
    client.request(Command::Create, create_with_lease(body, key, ALL, Some(6)))
}

fn lost(epoch: u16) -> Vec<Lost> {
    vec![Lost {
        key: KEY,
        from: BOTH,
        epoch,
        wants_answer: true,
    }]
}

fn answer(client: &mut Client, key: [u8; 16]) -> Status {
    client
        .request(Command::OplockBreak, acknowledge(key, 0))
        .status
}

#[test]
fn clients_get_what_is_safe() {
    let folder = Folder::new();
    let mut client = folder.connect(Access::Full);
    let mut ask = |path: &str, options, state, epoch, key| {
        let body = create(path, READ, OPEN, options);
        let body = create_with_lease(body, [key; 16], state, epoch);
        granted(&client.request(Command::Create, body))
    };
    // Never to write later, because programs on the Mac could not see it.
    assert_eq!(
        ask("file.txt", 0, ALL, Some(6), 1),
        Some((BOTH, 0, Some(7)))
    );
    assert_eq!(
        ask("FILE.txt", 0, ALL, Some(7), 1),
        Some((BOTH, 0, Some(7)))
    );
    let inner = "folder\\inner.txt";
    assert_eq!(ask(inner, 0, REMEMBER, None, 2), Some((REMEMBER, 0, None)));
    assert_eq!(ask(inner, 0, BOTH, None, 2), Some((BOTH, 0, None)));
    // Not for another file with the same key.
    assert_eq!(ask("file.txt", 0, ALL, Some(0), 2), None);
    assert_eq!(ask("folder", DIRECTORY, ALL, Some(0), 3), None);
    assert_eq!(ask("good link", 0, ALL, Some(0), 4), None);
    assert_eq!(ask("folder link\\inner.txt", 0, ALL, None, 5), None);
    assert_eq!(
        client.create("file.txt", READ, OPEN, 0).fields().u8(66),
        Ok(0)
    );
}

#[test]
fn changes_on_the_mac_take_leases_back() {
    let folder = Folder::new();
    let file = folder.share().join("folder/inner.txt");
    let append = || {
        let mut file = fs::File::options().append(true).open(&file).unwrap();
        file.write_all(b"!").unwrap();
    };
    type Change<'a> = &'a dyn Fn();
    let changes: [Change; 6] = [
        &append,
        &|| fs::write(&file, "other").unwrap(),
        &|| fs::remove_file(&file).unwrap(),
        &|| fs::rename(&file, folder.share().join("away")).unwrap(),
        &|| {
            fs::write(folder.share().join("new"), "new").unwrap();
            fs::rename(folder.share().join("new"), &file).unwrap();
        },
        // The last one, as it takes the folder away.
        &|| fs::rename(folder.share().join("folder"), folder.share().join("moved")).unwrap(),
    ];
    for change in changes {
        fs::write(&file, "inner").unwrap();
        let mut client = folder.connect(Access::Full);
        let reply = open(&mut client, "folder\\inner.txt", KEY);
        assert_eq!(granted(&reply), Some((BOTH, 0, Some(7))));
        let started = Instant::now();
        change();
        assert_eq!(client.lost_leases(), lost(8));
        assert!(started.elapsed() < Duration::from_millis(500));
        assert_eq!(answer(&mut client, KEY), Status::SUCCESS);
        assert_eq!(answer(&mut client, KEY), Status::UNSUCCESSFUL);
        assert_eq!(client.close(opened(&reply)), Status::SUCCESS);
        assert_eq!(answer(&mut client, KEY), Status::OBJECT_NAME_NOT_FOUND);
    }
}

#[test]
fn what_the_client_does_leaves_its_lease_alone() {
    let folder = Folder::new();
    let mut client = folder.connect(Access::Full);
    let reply = open(&mut client, "file.txt", KEY);
    let id = opened(&reply);
    for round in 0..50 {
        assert_eq!(client.write(id, round, b"text"), Status::SUCCESS);
        let len = (100 + round).to_le_bytes();
        assert_eq!(client.set(id, 20, &len), Status::SUCCESS);
        let body = create("file.txt", ANY, OVERWRITE, 0);
        let body = create_with_lease(body, KEY, ALL, Some(7));
        let again = client.request(Command::Create, body);
        assert_eq!(granted(&again), Some((BOTH, 0, Some(7))));
        assert_eq!(client.close(opened(&again)), Status::SUCCESS);
    }
    assert_eq!(client.lost, []);

    // But not if somebody else uses another lease, or none.
    let second = opened(&open(&mut client, "file.txt", OTHER));
    assert_eq!(client.write(second, 0, b"other"), Status::SUCCESS);
    assert_eq!(client.lost_leases(), lost(8));
    // Until it has answered, it gets nothing new.
    let reply = open(&mut client, "file.txt", KEY);
    assert_eq!(granted(&reply), Some((0, 2, Some(8))));
    assert_eq!(answer(&mut client, KEY), Status::SUCCESS);
    let reply = open(&mut client, "file.txt", KEY);
    assert_eq!(granted(&reply), Some((BOTH, 0, Some(9))));
}

#[test]
fn moved_files_get_no_lease_until_they_are_closed() {
    let folder = Folder::new();
    let mut client = folder.connect(Access::Full);
    let id = opened(&open(&mut client, "file.txt", KEY));
    let to = "folder\\moved.txt";
    assert_eq!(client.rename(id, to, false), Status::SUCCESS);
    assert_eq!(client.lost_leases(), lost(8));
    assert_eq!(answer(&mut client, KEY), Status::SUCCESS);
    let again = open(&mut client, to, KEY);
    assert_eq!(granted(&again), Some((0, 0, Some(8))));
    assert_eq!(client.close(opened(&again)), Status::SUCCESS);
    assert_eq!(client.close(id), Status::SUCCESS);
    let again = open(&mut client, to, KEY);
    assert_eq!(granted(&again), Some((BOTH, 0, Some(7))));
    fs::rename(folder.share().join("folder"), folder.share().join("x")).unwrap();
    assert_eq!(client.lost_leases(), lost(8));
}

#[test]
fn files_that_are_only_kept_open_make_room() {
    let folder = Folder::new();
    let mut client = folder.connect(Access::Full);
    let kept = opened(&open(&mut client, "file.txt", KEY));
    // This one shares it with nobody.
    let mut body = create("file.txt", READ, OPEN, 0);
    body[32] = 0;
    client.send(
        Command::Create,
        &create_with_lease(body, OTHER, ALL, Some(0)),
    );
    let first = client.receive();
    assert_eq!(first.status, Status::PENDING);
    assert_eq!(client.lost_leases(), lost(8));
    client.send(Command::Close, &close(kept));
    let (one, two) = (client.receive(), client.receive());
    assert_eq!((one.status, two.status), (Status::SUCCESS, Status::SUCCESS));
    let is_create = |reply: &&Reply| reply.fields().u16(12) == Ok(Command::Create as u16);
    let opened_it = [&one, &two].into_iter().find(is_create).unwrap();
    assert_eq!(granted(opened_it), Some((BOTH, 0, Some(1))));

    // If it really needs the file, the answer is no.
    let mut body = create("file.txt", READ, OPEN, 0);
    body[32] = 0;
    client.send(Command::Create, &create_with_lease(body, KEY, ALL, Some(0)));
    assert_eq!(client.receive().status, Status::PENDING);
    assert_eq!(client.lost_leases()[0].key, OTHER);
    assert_eq!(answer(&mut client, OTHER), Status::SUCCESS);
    assert_eq!(client.receive().status, Status::SHARING_VIOLATION);
}

#[test]
fn deleted_files_go_although_they_are_kept_open() {
    let folder = Folder::new();
    let mut client = folder.connect(Access::Full);
    let kept = opened(&open(&mut client, "file.txt", KEY));
    let id = client.open("file.txt", DELETE, OPEN, DELETE_ON_CLOSE);
    assert_eq!(client.close(id.unwrap()), Status::SUCCESS);
    assert_eq!(client.lost_leases(), lost(8));
    assert!(folder.share().join("file.txt").exists());
    assert_eq!(client.close(kept), Status::SUCCESS);
    assert!(!folder.share().join("file.txt").exists());
}
