//! What clients do with files.

use super::client::*;
use super::{Client, Folder};
use crate::Access;
use crate::signing::Algorithm;
use crate::status::Status;
use crate::time;
use crate::wire::{Command, Put, SIGNED, text};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, SystemTime};

const ALL: u32 = READ | WRITE | DELETE;

#[test]
fn files_are_written_and_read() {
    let folder = Folder::new();
    let mut client = folder.connect(Access::Full);
    let id = client.open("folder\\new", ALL, CREATE, 0).unwrap();
    let data: Vec<u8> = (0..1 << 20).map(|number: u32| (number / 7) as u8).collect();
    assert_eq!(client.write(id, 5, &data), Status::SUCCESS);
    // At the end, wherever that is
    assert_eq!(client.write(id, u64::MAX, b"end"), Status::SUCCESS);
    let reply = client.request(Command::Flush, flush(id));
    assert_eq!(reply.status, Status::SUCCESS);

    let written = fs::read(folder.share().join("folder/new")).unwrap();
    assert_eq!(written, [&[0; 5], &data[..], b"end"].concat());
    assert_eq!(client.read(id, 5, 1 << 20).unwrap(), data);
    assert_eq!(client.read(id, 5 + (1 << 20), 100).unwrap(), b"end");
    let end = client.read(id, 8 + (1 << 20), 1);
    assert_eq!(end, Err(Status::END_OF_FILE));

    let wrong = Err(Status::INVALID_PARAMETER);
    assert_eq!(client.read(id, 0, (1 << 20) + 1), wrong);
    assert_eq!(client.read(id, u64::MAX - 5, 10), wrong);
    assert_eq!(client.read(id, i64::MAX as u64, 10), wrong);
    let status = client.write(id, i64::MAX as u64, b"xx");
    assert_eq!(status, Status::INVALID_PARAMETER);
    assert_eq!(client.close(id), Status::SUCCESS);
    assert_eq!(client.close(id), Status::FILE_CLOSED);
}

#[test]
fn opening_does_what_was_asked_for() {
    let folder = Folder::new();
    let mut client = folder.connect(Access::Full);
    let action = |reply: Reply| match reply.status {
        Status::SUCCESS => Ok(reply.fields().u32(68).unwrap()),
        status => Err(status),
    };
    for (path, disposition, options, expected) in [
        ("missing", OPEN, 0, Err(Status::OBJECT_NAME_NOT_FOUND)),
        ("missing", OVERWRITE, 0, Err(Status::OBJECT_NAME_NOT_FOUND)),
        ("no\\file", OPEN, 0, Err(Status::OBJECT_PATH_NOT_FOUND)),
        ("file.txt\\x", OPEN, 0, Err(Status::OBJECT_PATH_NOT_FOUND)),
        ("file.txt", CREATE, 0, Err(Status::OBJECT_NAME_COLLISION)),
        ("file.txt", OPEN, DIRECTORY, Err(Status::NOT_A_DIRECTORY)),
        (
            "folder",
            OPEN,
            NOT_DIRECTORY,
            Err(Status::FILE_IS_A_DIRECTORY),
        ),
        ("folder", OVERWRITE_IF, 0, Err(Status::FILE_IS_A_DIRECTORY)),
        (
            "folder",
            CREATE,
            DIRECTORY,
            Err(Status::OBJECT_NAME_COLLISION),
        ),
        (
            "x",
            CREATE,
            DIRECTORY | NOT_DIRECTORY,
            Err(Status::INVALID_PARAMETER),
        ),
        ("x", OPEN, 0, Err(Status::OBJECT_NAME_NOT_FOUND)),
        ("x", 6, 0, Err(Status::INVALID_PARAMETER)),
        ("file.txt:stream", OPEN, 0, Err(Status::OBJECT_NAME_INVALID)),
        ("file.txt", OPEN, 0, Ok(1)),
        ("FILE.TXT", OPEN_IF, 0, Ok(1)),
        ("folder", OPEN, 0, Ok(1)),
        ("folder", OPEN_IF, DIRECTORY, Ok(1)),
        ("", OPEN, 0, Ok(1)),
        ("a", OPEN_IF, 0, Ok(2)),
        ("b", OVERWRITE_IF, 0, Ok(2)),
        ("c", SUPERSEDE, 0, Ok(2)),
        ("d", CREATE, DIRECTORY, Ok(2)),
        ("d", OPEN_IF, 0, Ok(1)),
        ("file.txt", OVERWRITE, 0, Ok(3)),
        ("file.txt", OVERWRITE_IF, 0, Ok(3)),
        ("file.txt", SUPERSEDE, 0, Ok(0)),
    ] {
        let reply = client.create(path, READ | DELETE, disposition, options);
        assert_eq!(action(reply), expected, "{path} {disposition} {options}");
    }
    assert_eq!(fs::read(folder.share().join("file.txt")).unwrap(), b"");
    assert!(folder.share().join("d").is_dir());
}

#[test]
fn rights_are_those_that_were_asked_for() {
    let folder = Folder::new();
    let mut client = folder.connect(Access::Full);
    let reading = client.open("file.txt", READ, OPEN, 0).unwrap();
    let denied = Status::ACCESS_DENIED;
    assert_eq!(client.write(reading, 0, b"x"), denied);
    assert_eq!(client.set(reading, 20, &0u64.to_le_bytes()), denied);
    assert_eq!(client.set(reading, 13, &[1]), denied);
    assert_eq!(client.rename(reading, "other", false), denied);
    let writing = client.open("file.txt", WRITE, OPEN, 0).unwrap();
    assert_eq!(client.read(writing, 0, 1), Err(denied));
    let most = client.open("file.txt", MAXIMUM, OPEN, 0).unwrap();
    assert_eq!(client.write(most, 0, b"C"), Status::SUCCESS);
    assert_eq!(client.read(most, 0, 9).unwrap(), b"Content");

    // What the Mac does not let us read can still be looked at.
    let path = folder.share().join("folder/inner.txt");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
    let result = client.open("folder\\inner.txt", READ, OPEN, 0);
    assert_eq!(result, Err(denied));
    let id = client.open("folder\\inner.txt", 0x80, OPEN, 0).unwrap();
    assert_eq!(client.query(id, 1, 5, 100).status, Status::SUCCESS);
    assert_eq!(client.list("folder", "*").unwrap()[2..], ["inner.txt"]);
}

#[test]
fn folders_are_listed() {
    let folder = Folder::new();
    for number in 0..200 {
        fs::write(folder.share().join(format!("empty/{number:03}.dat")), "x").unwrap();
    }
    fs::write(folder.share().join("empty/a:b?."), "x").unwrap();
    fs::write(folder.share().join("empty/e\u{301}"), "x").unwrap();
    let mut client = folder.connect(Access::Full);
    let all = client.list("empty", "*").unwrap();
    assert_eq!(all.len(), 204);
    assert_eq!(all[..3], [".", "..", "000.dat"]);
    assert!(all.contains(&"a\u{f022}b\u{f025}\u{f029}".into()));
    assert!(all.contains(&"\u{e9}".into()));
    assert_eq!(client.list("empty", "1?0.DAT").unwrap().len(), 10);
    assert_eq!(client.list("empty", "150.DAT").unwrap(), ["150.dat"]);
    let nothing = Err(Status::NO_SUCH_FILE);
    assert_eq!(client.list("empty", "*.txt"), nothing);
    assert_eq!(client.list("empty", "151"), nothing);
    // Both spellings are the same file.
    client.open("empty\\\u{e9}", READ, OPEN, 0).unwrap();
    client.open("empty\\e\u{301}", READ, OPEN, 0).unwrap();
    client
        .open("empty\\a\u{f022}b\u{f025}\u{f029}", READ, OPEN, 0)
        .unwrap();

    let id = client.open("empty", READ, OPEN, 0).unwrap();
    let mut next = |flags, len| {
        let reply = client.request(Command::QueryDirectory, list(id, 37, flags, "*", len));
        match reply.status {
            Status::SUCCESS => Ok(names(reply.buffer())),
            status => Err(status),
        }
    };
    const ONLY_ONE: u8 = 2;
    const RESTART: u8 = 1;
    assert_eq!(next(ONLY_ONE, 1000).unwrap(), ["."]);
    assert_eq!(next(ONLY_ONE, 1000).unwrap(), [".."]);
    assert_eq!(next(0, 250).unwrap(), ["000.dat", "001.dat"]);
    assert_eq!(next(0, 50), Err(Status::INFO_LENGTH_MISMATCH));
    assert_eq!(next(ONLY_ONE, 1000).unwrap(), ["002.dat"]);
    assert_eq!(next(RESTART | ONLY_ONE, 1000).unwrap(), ["."]);
    fs::remove_file(folder.share().join("empty/000.dat")).unwrap();
    assert_eq!(next(0, 1 << 16).unwrap().len(), 202);
    assert_eq!(next(0, 1 << 16), Err(Status::NO_MORE_FILES));
    assert_eq!(next(0, 1 << 16), Err(Status::NO_MORE_FILES));

    for class in [1, 2, 3, 12, 37, 38, 60] {
        let request = list(id, class, RESTART, "*", 1 << 16);
        let reply = client.request(Command::QueryDirectory, request);
        assert_eq!(reply.status, Status::SUCCESS);
    }
    let reply = client.request(Command::QueryDirectory, list(id, 99, 1, "*", 1000));
    assert_eq!(reply.status, Status::INVALID_INFO_CLASS);
}

#[test]
fn chains_are_about_one_file() {
    let folder = Folder::new();
    let mut client = folder.connect(Access::Full);
    let statuses =
        |replies: Vec<Reply>| -> Vec<_> { replies.iter().map(|reply| reply.status).collect() };
    let replies = client.chain(vec![
        (Command::Create, create("folder", READ, OPEN, 0)),
        (Command::QueryDirectory, list(LAST, 37, 0, "*", 1000)),
        (Command::QueryDirectory, list(LAST, 37, 0, "*", 1000)),
        (Command::QueryInfo, query(LAST, 1, 18, 1000)),
        (Command::Close, close(LAST)),
    ]);
    assert_eq!(names(replies[1].buffer()), [".", "..", "inner.txt"]);
    let id = opened(&replies[0]);
    let expected = [
        Status::SUCCESS,
        Status::SUCCESS,
        Status::NO_MORE_FILES,
        Status::SUCCESS,
        Status::SUCCESS,
    ];
    assert_eq!(statuses(replies), expected);
    assert_eq!(client.close(id), Status::FILE_CLOSED);

    let replies = client.chain(vec![
        (Command::Create, create("missing", READ, OPEN, 0)),
        (Command::Read, read(LAST, 0, 10)),
        (Command::Close, close(LAST)),
    ]);
    assert_eq!(statuses(replies), [Status::OBJECT_NAME_NOT_FOUND; 3]);

    // The answers of a chain have a limit together.
    let big = folder.share().join("big");
    fs::write(big, vec![1; 1 << 20]).unwrap();
    let mut chain = vec![(Command::Create, create("big", READ, OPEN, 0))];
    chain.extend((0..5).map(|_| (Command::Read, read(LAST, 0, 1 << 20))));
    let statuses = statuses(client.chain(chain));
    assert!(
        statuses[..3]
            .iter()
            .all(|status| *status == Status::SUCCESS)
    );
    assert_eq!(statuses[5], Status::INSUFFICIENT_RESOURCES);
}

#[test]
fn files_are_renamed() {
    let folder = Folder::new();
    let share = folder.share();
    let mut client = folder.connect(Access::Full);
    let id = client.open("file.txt", ALL, OPEN, 0).unwrap();
    let done = Status::SUCCESS;
    assert_eq!(client.rename(id, "File.TXT", false), done);
    let names = client.list("", "file.txt").unwrap();
    assert_eq!(names, ["File.TXT"]);
    assert_eq!(client.rename(id, "folder\\moved\u{f022}", false), done);
    assert_eq!(fs::read(share.join("folder/moved:")).unwrap(), b"content");

    let there = client.rename(id, "folder\\inner.txt", false);
    assert_eq!(there, Status::OBJECT_NAME_COLLISION);
    let in_use = client.open("folder\\inner.txt", READ, OPEN, 0).unwrap();
    let replaced = client.rename(id, "folder\\inner.txt", true);
    assert_eq!(replaced, Status::ACCESS_DENIED);
    client.close(in_use);
    assert_eq!(client.rename(id, "folder\\inner.txt", true), done);
    assert_eq!(
        fs::read(share.join("folder/inner.txt")).unwrap(),
        b"content"
    );

    assert_eq!(client.rename(id, "empty", true), Status::ACCESS_DENIED);
    for path in ["..\\x", "no\\x", "\\x", "", "bad folder link\\x"] {
        assert_ne!(client.rename(id, path, true), done, "{path}");
    }
    let reply = client.query(id, 1, 9, 100);
    let name = text(&reply.buffer()[4..]).unwrap();
    assert_eq!(name, "\\folder\\inner.txt");

    let id = client.open("folder", ALL, OPEN, DIRECTORY).unwrap();
    assert_eq!(client.rename(id, "empty\\folder", false), done);
    assert!(share.join("empty/folder/inner.txt").exists());
    let top = client.open("", ALL, OPEN, DIRECTORY).unwrap();
    assert_eq!(client.rename(top, "x", false), Status::ACCESS_DENIED);
}

#[test]
fn files_are_deleted_with_the_last_handle() {
    let folder = Folder::new();
    let share = folder.share();
    let mut client = folder.connect(Access::Full);
    let first = client.open("file.txt", ALL, OPEN, 0).unwrap();
    let second = client.open("file.txt", READ, OPEN, 0).unwrap();
    assert_eq!(client.set(first, 13, &[1]), Status::SUCCESS);
    client.close(first);
    let again = client.open("file.txt", READ, OPEN, 0);
    assert_eq!(again, Err(Status::DELETE_PENDING));
    assert!(share.join("file.txt").exists());
    client.close(second);
    assert!(!share.join("file.txt").exists());

    // Without the right to list it
    for path in ["folder", "empty"] {
        let id = client.open(path, DELETE, OPEN, 0).unwrap();
        let expected = match path {
            "folder" => Status::DIRECTORY_NOT_EMPTY,
            _ => Status::SUCCESS,
        };
        assert_eq!(client.set(id, 13, &[1]), expected);
        assert_eq!(client.set(id, 13, &[0]), Status::SUCCESS);
        client.close(id);
    }
    let id = client.open("empty", ALL, OPEN, DELETE_ON_CLOSE).unwrap();
    client.close(id);
    assert!(!share.join("empty").exists());

    // A link is deleted itself, not what it leads to.
    for link in [
        "good link",
        "folder link",
        "bad link",
        "absolute link",
        "dead link",
        "loop",
    ] {
        let id = client.open(link, DELETE | 0x80, OPEN, DELETE_ON_CLOSE);
        client.close(id.unwrap());
        assert!(share.join(link).symlink_metadata().is_err(), "{link}");
    }
    assert!(share.join("folder/inner.txt").exists());
    assert!(folder.all.path().join("secret").exists());

    let id = client.open("new", ALL, CREATE, DELETE_ON_CLOSE).unwrap();
    client.write(id, 0, b"x");
    assert!(share.join("new").exists());
    // Also if the connection just ends
    drop(client.stream);
    client.worker.join().unwrap().unwrap();
    assert!(!share.join("new").exists());
}

#[test]
fn replaced_files_are_not_deleted_by_mistake() {
    let folder = Folder::new();
    let path = folder.share().join("file.txt");
    let mut client = folder.connect(Access::Full);
    let id = client.open("file.txt", ALL, OPEN, 0).unwrap();
    client.set(id, 13, &[1]);
    fs::rename(&path, folder.share().join("kept")).unwrap();
    fs::write(&path, "somebody else's").unwrap();
    client.close(id);
    assert!(path.exists() && folder.share().join("kept").exists());
}

#[test]
fn attributes_can_be_changed() {
    let folder = Folder::new();
    let path = folder.share().join("file.txt");
    let mut client = folder.connect(Access::Full);
    let id = client.open("file.txt", ALL, OPEN, 0).unwrap();
    let past = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    let mut basic = Vec::new();
    basic.u64(time::from_unix(999_999_999, 0));
    basic.u64(0);
    basic.u64(time::from_unix(1_000_000_000, 0));
    basic.u64(u64::MAX);
    basic.u32(1);
    basic.u32(0);
    assert_eq!(client.set(id, 4, &basic), Status::SUCCESS);
    let data = fs::metadata(&path).unwrap();
    assert_eq!(data.modified().unwrap(), past);
    assert_eq!(data.created().unwrap(), past - Duration::from_secs(1));
    assert!(data.permissions().readonly());
    let reply = client.query(id, 1, 4, 40);
    assert_eq!(reply.buffer()[32..36], [1, 0, 0, 0]);

    assert_eq!(client.set(id, 13, &[1]), Status::CANNOT_DELETE);
    let looking = client.open("folder", 0x180, OPEN, DIRECTORY).unwrap();
    assert_eq!(client.set(looking, 4, &basic), Status::SUCCESS);
    let changed = fs::metadata(folder.share().join("folder")).unwrap();
    assert_eq!(changed.modified().unwrap(), past);
    let result = client.open("file.txt", WRITE, OPEN, 0);
    assert_eq!(result, Err(Status::ACCESS_DENIED));
    basic[32] = 0x80;
    assert_eq!(client.set(id, 4, &basic), Status::SUCCESS);
    assert!(!fs::metadata(&path).unwrap().permissions().readonly());

    assert_eq!(client.set(id, 20, &3u64.to_le_bytes()), Status::SUCCESS);
    assert_eq!(fs::read(&path).unwrap(), b"con");
    assert_eq!(client.set(id, 19, &100u64.to_le_bytes()), Status::SUCCESS);
    assert_eq!(client.set(id, 19, &1u64.to_le_bytes()), Status::SUCCESS);
    assert_eq!(fs::read(&path).unwrap(), b"c");
    let too_long = client.set(id, 20, &u64::MAX.to_le_bytes());
    assert_eq!(too_long, Status::INVALID_PARAMETER);
}

#[test]
fn questions_are_answered() {
    let folder = Folder::new();
    let mut client = folder.connect(Access::ReadOnly);
    let id = client.open("file.txt", READ, OPEN, 0).unwrap();
    for class in [4, 5, 6, 7, 8, 9, 14, 16, 17, 18, 22, 28, 34, 35, 59] {
        let reply = client.query(id, 1, class, 1000);
        assert_eq!(reply.status, Status::SUCCESS, "file {class}");
        let short = client.query(id, 1, class, 3).status;
        assert_eq!(short, Status::INFO_LENGTH_MISMATCH, "file {class}");
    }
    // Windows finds the name out in another way, which takes less time.
    assert_eq!(client.query(id, 1, 48, 1000).status, Status::NOT_SUPPORTED);
    for class in [1, 3, 4, 5, 7, 8, 11] {
        let reply = client.query(id, 2, class, 1000);
        assert_eq!(reply.status, Status::SUCCESS, "volume {class}");
    }
    let reply = client.query(id, 2, 5, 1000);
    assert_eq!(reply.buffer()[..4], [6, 0, 8, 0]);
    let cut = client.query(id, 1, 9, 8);
    assert_eq!(cut.status, Status::BUFFER_OVERFLOW);
    assert_eq!(cut.buffer().len(), 8);
    assert_eq!(
        client.query(id, 1, 99, 100).status,
        Status::INVALID_INFO_CLASS
    );
    assert_eq!(client.query(id, 4, 32, 100).status, Status::NOT_SUPPORTED);

    let reply = client.query(id, 3, 0, 1000);
    assert_eq!(reply.buffer().len(), 72);
    let reply = client.query(id, 3, 0, 0);
    assert_eq!(reply.status, Status::BUFFER_TOO_SMALL);
    assert_eq!(reply.message[72..], [4, 0, 0, 0, 0, 0, 0, 0, 72, 0, 0, 0]);
}

/// Everything that changes something, with a file that was opened as far as possible.
#[test]
fn nothing_changes_if_only_reading_is_allowed() {
    let folder = Folder::new();
    let before = folder.snapshot();
    let mut client = folder.connect(Access::ReadOnly);
    let denied = Status::ACCESS_DENIED;

    for path in ["file.txt", "folder", "new", "good link"] {
        for disposition in [SUPERSEDE, CREATE, OVERWRITE, OVERWRITE_IF] {
            for options in [0, DIRECTORY, NOT_DIRECTORY] {
                let result = client.open(path, READ, disposition, options);
                assert!(result.is_err(), "{path} {disposition} {options}");
            }
        }
        for bit in [1, 2, 4, 6, 8, 16, 18, 19, 28, 30] {
            let result = client.open(path, READ | 1 << bit, OPEN_IF, 0);
            assert_eq!(result, Err(denied), "{path} {bit}");
        }
        let result = client.open(path, READ | MAXIMUM, OPEN, DELETE_ON_CLOSE);
        assert_eq!(result, Err(denied));
    }
    assert_eq!(client.open("new", READ, OPEN_IF, 0), Err(denied));
    assert_eq!(client.open("new", READ, OPEN_IF, DIRECTORY), Err(denied));

    for path in ["file.txt", "folder", "bad link"] {
        let access = if path == "bad link" { 0x80 } else { MAXIMUM };
        let id = client.open(path, access, OPEN, 0).unwrap();
        assert_ne!(client.write(id, 0, b"x"), Status::SUCCESS);
        assert_ne!(client.write(id, u64::MAX, b"x"), Status::SUCCESS);
        let mut basic = vec![1; 32];
        basic.bytes(&[1, 0, 0, 0, 0, 0, 0, 0]);
        for (class, data) in [
            (4, basic),
            (10, rename("other", true)),
            (11, rename("other", true)),
            (13, vec![1]),
            (15, vec![0; 16]),
            (19, vec![0; 8]),
            (20, vec![0; 8]),
            (64, vec![1; 4]),
            (65, rename("other", true)),
        ] {
            let status = client.set(id, class, &data);
            assert!(status.is_error(), "{path} {class}: {status:?}");
        }
        for kind in 2..=4 {
            let request = set_info(id, kind, 0, &[0; 20]);
            let reply = client.request(Command::SetInfo, request);
            assert_eq!(reply.status, denied);
        }
        client.close(id);
    }
    assert_eq!(client.list("folder", "*").unwrap().len(), 3);
    let id = client.open("file.txt", READ, OPEN, 0).unwrap();
    assert_eq!(client.read(id, 0, 100).unwrap(), b"content");
    drop(client.stream);
    client.worker.join().unwrap().unwrap();
    assert_eq!(folder.snapshot(), before);
}

#[test]
fn nothing_outside_can_be_reached() {
    let folder = Folder::new();
    let before = folder.snapshot();
    let mut client = folder.connect(Access::Full);
    for path in [
        "..",
        "..\\secret",
        "folder\\..\\..\\secret",
        "../secret",
        "folder/../../secret",
        "/etc/passwd",
        "\\etc\\passwd",
        "\\..\\secret",
        ".\u{f029}\\secret",
        "\u{f029}\u{f029}\\secret",
        "file.txt\0",
        "bad link",
        "absolute link",
        "bad folder link",
        "bad folder link\\secret",
        "bad folder link\\new",
        "loop",
        "loop\\x",
        "dead link",
    ] {
        for access in [READ, WRITE, MAXIMUM | READ] {
            for disposition in 0..=5 {
                let result = client.open(path, access, disposition, 0);
                assert!(result.is_err(), "{path:?} {access:x} {disposition}");
            }
        }
        let is_listed = client.list(path, "*").is_ok();
        assert!(!is_listed, "{path:?}");
    }
    assert_eq!(folder.snapshot(), before);

    // Links that stay inside are fine, also absolute ones.
    let share = folder.share().canonicalize().unwrap();
    std::os::unix::fs::symlink(share.join("folder"), share.join("up")).unwrap();
    std::os::unix::fs::symlink("../up/../file.txt", share.join("folder/zigzag")).unwrap();
    for (path, content) in [
        ("good link", "inner"),
        ("folder link\\inner.txt", "inner"),
        ("up\\inner.txt", "inner"),
        ("up\\zigzag", "content"),
    ] {
        let id = client.open(path, READ, OPEN, 0).unwrap();
        assert_eq!(client.read(id, 0, 99).unwrap(), content.as_bytes());
    }
    // They look like what they lead to, or like nothing much.
    let id = client.open("", READ, OPEN, 0).unwrap();
    let reply = client.request(Command::QueryDirectory, list(id, 37, 0, "folder link", 999));
    assert_eq!(reply.buffer()[56], 0x10);
    let reply = client.request(Command::QueryDirectory, list(id, 37, 1, "bad*", 999));
    let expected = ["bad folder link", "bad link"];
    assert_eq!(names(reply.buffer()), expected);
    assert_eq!(reply.buffer()[40..48], [0; 8]);
}

#[test]
fn pipes_and_devices_are_left_alone() {
    let folder = Folder::new();
    let path = folder.share().join("fifo");
    let mode = rustix::fs::Mode::from_raw_mode(0o666);
    rustix::fs::mkfifoat(rustix::fs::CWD, &path, mode).unwrap();
    std::os::unix::net::UnixListener::bind(folder.share().join("socket")).unwrap();
    let mut client = folder.connect(Access::Full);
    for name in ["fifo", "socket"] {
        for access in [READ, WRITE, 0x80, MAXIMUM] {
            let result = client.open(name, access, OPEN_IF, 0);
            assert_eq!(result, Err(Status::ACCESS_DENIED));
        }
    }
    let names = client.list("", "*").unwrap();
    assert!(names.contains(&"fifo".into()) && names.contains(&"socket".into()));
    assert_eq!(client.list("", "fifo").unwrap(), ["fifo"]);
}

#[test]
fn parts_of_files_are_locked() {
    const SHARED: u32 = 1;
    const EXCLUSIVE: u32 = 2;
    const UNLOCK: u32 = 4;
    const AT_ONCE: u32 = 0x10;
    let folder = Folder::new();
    let server = server(&folder.share(), Access::Full);
    let mut first = Client::new(&server);
    let mut second = Client::new(&server);
    let mine = first.open("file.txt", ALL, OPEN, 0).unwrap();
    let theirs = second.open("file.txt", ALL, OPEN, 0).unwrap();
    let reply = first.request(Command::Lock, lock(mine, 0, 4, EXCLUSIVE | AT_ONCE));
    assert_eq!(reply.status, Status::SUCCESS);
    let conflict = Status::FILE_LOCK_CONFLICT;
    assert_eq!(second.read(theirs, 3, 2), Err(conflict));
    assert_eq!(second.write(theirs, 0, b"x"), conflict);
    assert_eq!(second.read(theirs, 4, 2).unwrap(), b"en");
    let reply = second.request(Command::Lock, lock(theirs, 0, 1, SHARED | AT_ONCE));
    assert_eq!(reply.status, Status::LOCK_NOT_GRANTED);

    // Without that flag, it waits.
    let reply = second.request(Command::Lock, lock(theirs, 0, 1, SHARED));
    assert_eq!(reply.status, Status::PENDING);
    let reply = second.request(Command::Echo, vec![4, 0, 0, 0]);
    assert_eq!(reply.status, Status::SUCCESS);
    let reply = first.request(Command::Lock, lock(mine, 0, 4, UNLOCK));
    assert_eq!(reply.status, Status::SUCCESS);
    let reply = second.receive();
    assert_eq!((reply.status, reply.credits()), (Status::SUCCESS, 0));

    let reply = first.request(Command::Lock, lock(mine, 0, 4, UNLOCK));
    assert_eq!(reply.status, Status::RANGE_NOT_LOCKED);
    let reply = first.request(Command::Lock, lock(mine, u64::MAX, 4, SHARED));
    assert_eq!(reply.status, Status::INVALID_LOCK_RANGE);
}

#[test]
fn changes_in_folders_are_noticed() {
    let folder = Folder::new();
    let mut client = folder.connect(Access::Full);
    let id = client.open("folder", READ, OPEN, 0).unwrap();
    let watch_it = |client: &mut Client| {
        let reply = client.request(Command::ChangeNotify, watch(id));
        assert_eq!(reply.status, Status::PENDING);
        reply.fields().u64(32).unwrap()
    };
    watch_it(&mut client);
    fs::write(folder.share().join("folder/new"), "").unwrap();
    assert_eq!(client.receive().status, Status::NOTIFY_ENUM_DIR);
    // Changes between two requests are not lost.
    fs::write(folder.share().join("folder/newer"), "").unwrap();
    watch_it(&mut client);
    assert_eq!(client.receive().status, Status::NOTIFY_ENUM_DIR);

    let number = watch_it(&mut client);
    let mut cancel = client.message(Command::Cancel, &[4, 0, 0, 0], 2);
    cancel[32..40].copy_from_slice(&number.to_le_bytes());
    client.signer.as_ref().unwrap().sign(&mut cancel);
    client.send_raw(&cancel).unwrap();
    let reply = client.receive();
    assert_eq!(reply.status, Status::CANCELLED);
    assert_eq!(reply.fields().u64(32), Ok(number));

    watch_it(&mut client);
    assert_eq!(client.close(id), Status::SUCCESS);
    assert_eq!(client.receive().status, Status::NOTIFY_CLEANUP);

    let file = client.open("file.txt", READ, OPEN, 0).unwrap();
    let reply = client.request(Command::ChangeNotify, watch(file));
    assert_eq!(reply.status, Status::INVALID_PARAMETER);
}

#[test]
fn numbers_are_not_used_twice_for_signatures() {
    let folder = Folder::new();
    let server = server(&folder.share(), Access::Full);
    for (algorithm, expected) in [(Algorithm::AesCmac, SIGNED), (Algorithm::AesGmac, 0)] {
        let mut client = Client::with_algorithm(&server, algorithm);
        let id = client.open("folder", READ, OPEN, 0).unwrap();
        let first = client.request(Command::ChangeNotify, watch(id));
        assert_eq!(first.status, Status::PENDING);
        assert_eq!(first.fields().u32(16).unwrap() & SIGNED, expected);
        client.close(id);
        let last = client.receive();
        assert_eq!(last.fields().u32(16).unwrap() & SIGNED, SIGNED);
        assert_eq!(last.fields().u64(24), first.fields().u64(24));
    }
}

#[test]
fn additional_questions_are_answered_when_opening() {
    let folder = Folder::new();
    let mut client = folder.connect(Access::ReadOnly);
    let mut body = create("file.txt", READ, OPEN, 0);
    body.align(0, 8);
    let at = 64 + body.len() as u32;
    body[48..52].copy_from_slice(&at.to_le_bytes());
    let start = body.len();
    for (name, next) in [(b"MxAc", 24), (b"RqLs", 24), (b"QFid", 0)] {
        body.u32(next);
        body.bytes(&[16, 0, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        body.bytes(name);
        body.u32(0);
    }
    let len = (body.len() - start) as u32;
    body[52..56].copy_from_slice(&len.to_le_bytes());
    let reply = client.request(Command::Create, body);
    assert_eq!(reply.status, Status::SUCCESS);
    let fields = reply.fields();
    assert_eq!((fields.u32(144), fields.u32(148)), (Ok(152), Ok(32 + 56)));
    assert_eq!(reply.message[152 + 16..][..4], *b"MxAc");
    assert_eq!(fields.u32(152 + 28), Ok(0x0012_00a9));
    assert_eq!(reply.message[184 + 16..][..4], *b"QFid");
    assert_eq!(reply.message.len(), 152 + 32 + 56);
}
