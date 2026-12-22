use super::*;
use perp_agent_proto::{Kind, Offer};
use std::io::Read;
use std::time::Instant;

/// A clipboard that nobody else changes.
#[derive(Default)]
struct TestBoard(Mutex<(u64, Offer, Option<clipboard::Fetch>)>);

impl TestBoard {
    fn copy(&self, kinds: &[Kind]) -> u64 {
        let mut board = lock(&self.0);
        board.0 += 1;
        board.1 = Offer {
            offer: board.0,
            kinds: kinds.into(),
            files: 0,
        };
        board.2 = None;
        board.0
    }

    /// What pasting gives, if the content comes from the guest.
    fn paste(&self, kind: Kind) -> Option<io::Result<Vec<u8>>> {
        let (offer, fetch) = {
            let board = lock(&self.0);
            (board.1.offer, board.2.clone()?)
        };
        let file = None;
        Some(fetch(Piece { offer, kind, file }).and_then(|mut contents| {
            let mut all = Vec::new();
            contents.read_to_end(&mut all)?;
            Ok(all)
        }))
    }
}

impl Board for TestBoard {
    fn count(&self) -> u64 {
        lock(&self.0).0
    }

    fn offer(&self) -> Offer {
        lock(&self.0).1.clone()
    }

    fn read(&self, piece: Piece) -> Option<Contents> {
        let is_there = lock(&self.0).0 == piece.offer;
        is_there.then(|| Box::new(io::Cursor::new(format!("the Mac's {:?}", piece.kind))) as _)
    }

    fn put(&self, offer: Offer, fetch: clipboard::Fetch) -> u64 {
        let mut board = lock(&self.0);
        board.0 += 1;
        board.1 = offer;
        board.2 = Some(fetch);
        board.0
    }
}

const BOTH: Directions = Directions {
    to_guest: true,
    to_host: true,
};

fn setup() -> (Arc<Host>, Arc<TestBoard>) {
    let board = Arc::new(TestBoard::default());
    let program = Program {
        build: "new".into(),
        content: b"class Agent {}".into(),
    };
    let host = Host::new("s3cret".into(), Some(program), board.clone());
    host.set_clipboard(BOTH);
    host.set_focus(true);
    (host, board)
}

struct Guest {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
}

impl Guest {
    fn connect(host: &Arc<Host>, secret: &str, wants: Wants) -> (Self, Option<Welcome>) {
        let (mut stream, other) = UnixStream::pair().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        host.serve(other);
        let hello = Hello {
            protocol: PROTOCOL,
            secret: secret.into(),
            build: "old".into(),
            wants,
        };
        framing::write(&mut stream, &hello).unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let welcome = framing::read(&mut reader).unwrap();
        (Self { stream, reader }, welcome)
    }

    fn talk(host: &Arc<Host>) -> Self {
        let (guest, welcome) = Self::connect(host, "s3cret", Wants::Talk);
        assert!(matches!(welcome, Some(Welcome::Welcome { .. })));
        guest
    }

    fn hears(&mut self) -> ToGuest {
        framing::read(&mut self.reader).unwrap().unwrap()
    }

    fn hears_nothing(&mut self) {
        let wait = |time| self.stream.set_read_timeout(Some(time)).unwrap();
        wait(Duration::from_millis(600));
        assert!(self.reader.read(&mut [0]).is_err());
        wait(Duration::from_secs(5));
    }

    fn copies(&mut self, offer: u64, kinds: &[Kind]) {
        let offer = Offer {
            offer,
            kinds: kinds.into(),
            files: 0,
        };
        framing::write(&mut self.stream, &ToHost::Clipboard(offer)).unwrap();
    }
}

fn get(host: &Arc<Host>, offer: u64, kind: Kind) -> io::Result<Vec<u8>> {
    let file = None;
    let wants = Wants::Get(Piece { offer, kind, file });
    let (guest, _) = Guest::connect(host, "s3cret", wants);
    Receiver::new(guest.reader, 1000).all()
}

fn until(mut is_so: impl FnMut() -> bool) {
    let start = Instant::now();
    while !is_so() {
        assert!(start.elapsed() < Duration::from_secs(5), "waited in vain");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn what_the_mac_copies_can_be_pasted_in_the_guest() {
    let (host, board) = setup();
    let mut guest = Guest::talk(&host);
    let first = board.copy(&[Kind::Text]);
    let ToGuest::Clipboard(offer) = guest.hears() else {
        panic!()
    };
    assert_eq!((offer.offer, offer.kinds), (first, vec![Kind::Text]));
    assert_eq!(get(&host, first, Kind::Text).unwrap(), b"the Mac's Text");
    // Not what was not offered, and not what is over.
    assert!(get(&host, first, Kind::Png).is_err());
    let second = board.copy(&[Kind::Png]);
    guest.hears();
    assert!(get(&host, first, Kind::Text).is_err());
    assert_eq!(get(&host, second, Kind::Png).unwrap(), b"the Mac's Png");
    // A secret takes back what was there.
    board.copy(&[]);
    let ToGuest::Clipboard(offer) = guest.hears() else {
        panic!()
    };
    assert_eq!(offer.kinds, []);
}

#[test]
fn what_the_guest_copies_can_be_pasted_on_the_mac() {
    let (host, board) = setup();
    let mut guest = Guest::talk(&host);
    guest.copies(41, &[Kind::Html, Kind::Unknown, Kind::Text]);
    until(|| board.count() == 1);
    assert_eq!(board.offer().kinds, [Kind::Text, Kind::Html]);
    // It must not come back.
    guest.hears_nothing();
    let agent = std::thread::spawn({
        let host = host.clone();
        move || {
            let ToGuest::Send { ticket, piece } = guest.hears() else {
                panic!()
            };
            assert_eq!((piece.offer, piece.kind), (41, Kind::Text));
            let (other, _) = Guest::connect(&host, "s3cret", Wants::Bring { ticket });
            let mut sender = Sender::new(other.stream);
            sender.write_all(b"from Windows").unwrap();
            sender.finish().unwrap();
        }
    });
    let pasted = board.paste(Kind::Text).unwrap();
    assert_eq!(pasted.unwrap(), b"from Windows");
    agent.join().unwrap();
    assert!(board.paste(Kind::Png).unwrap().is_err());
}

#[test]
fn nothing_moves_in_a_direction_that_is_off() {
    let (host, board) = setup();
    let mut guest = Guest::talk(&host);
    let count = board.copy(&[Kind::Text]);
    guest.hears();
    host.set_clipboard(Directions {
        to_guest: false,
        to_host: true,
    });
    // The guest hears that it is gone, and could not get it anyway.
    let ToGuest::Clipboard(offer) = guest.hears() else {
        panic!()
    };
    assert_eq!(offer.kinds, []);
    assert!(get(&host, count, Kind::Text).is_err());
    board.copy(&[Kind::Text]);
    guest.hears_nothing();
    host.set_clipboard(Directions {
        to_guest: true,
        to_host: false,
    });
    guest.hears();
    guest.copies(1, &[Kind::Text]);
    std::thread::sleep(Duration::from_millis(200));
    assert!(board.paste(Kind::Text).is_none());
}

#[test]
fn clipboards_are_apart_while_the_user_is_elsewhere() {
    let (host, board) = setup();
    host.set_focus(false);
    // As if the user had left long ago.
    lock(&host.clipboard.focus).left = None;
    let mut guest = Guest::talk(&host);
    let count = board.copy(&[Kind::Text]);
    guest.hears_nothing();
    assert!(get(&host, count, Kind::Text).is_err());
    guest.copies(1, &[Kind::Text]);
    std::thread::sleep(Duration::from_millis(200));
    assert!(board.paste(Kind::Text).is_none());
    host.set_focus(true);
    guest.hears();
    assert!(get(&host, count, Kind::Text).is_ok());
}

#[test]
fn only_the_agent_gets_in_and_the_last_one_counts() {
    let (host, board) = setup();
    let (_, welcome) = Guest::connect(&host, "guess", Wants::Talk);
    assert!(matches!(welcome, Some(Welcome::Refused { .. })));
    let (_, welcome) = Guest::connect(&host, "guess", Wants::Update);
    assert!(matches!(welcome, Some(Welcome::Refused { .. })));
    let mut first = Guest::talk(&host);
    let mut second = Guest::talk(&host);
    assert_eq!(framing::read::<ToGuest>(&mut first.reader).unwrap(), None);
    board.copy(&[Kind::Text]);
    second.hears();
    let (update, _) = Guest::connect(&host, "s3cret", Wants::Update);
    let program = Receiver::new(update.reader, 1000).all().unwrap();
    assert_eq!(program, b"class Agent {}");
}

#[test]
fn windows_are_only_of_interest_to_a_watcher() {
    let (host, board) = setup();
    let window = |id| Window {
        id,
        ..Window::default()
    };
    let has = |guest: &mut Guest, windows: &[Window]| {
        let windows = windows.to_vec();
        let covered = windows.is_empty();
        let news = ToHost::Windows { windows, covered };
        framing::write(&mut guest.stream, &news).unwrap();
    };
    let mut guest = Guest::talk(&host);
    // Nobody asked, so this one does not count.
    has(&mut guest, &[window(1)]);
    guest.copies(1, &[Kind::Text]);
    until(|| board.count() == 1);
    let (send, news) = std::sync::mpsc::channel();
    let next = || news.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(host.order_window(1, Order::Close));
    let watcher: Watcher = Arc::new(move |windows| {
        send.send(windows.map(<[Window]>::to_vec)).unwrap();
    });
    let room = Some(Area::from([0, 50, 800, 550]));
    let watch = ToGuest::Watch {
        windows: true,
        room,
    };
    host.watch_windows(Some(watcher), room);
    let order = Order::Close;
    assert_eq!(guest.hears(), ToGuest::Window { id: 1, order });
    assert_eq!(guest.hears(), watch);
    has(&mut guest, &[window(2), window(1)]);
    assert_eq!(next(), Some(vec![window(2), window(1)]));
    // The same again is no news.
    has(&mut guest, &[window(2), window(1)]);
    has(&mut guest, &[window(2)]);
    assert_eq!(next(), Some(vec![window(2)]));
    assert_eq!(host.windows(), Some(vec![window(2)]));
    // The lock screen.
    has(&mut guest, &[]);
    assert_eq!(next(), None);
    // Another agent hears that somebody watches, and brings its own.
    let mut other = Guest::talk(&host);
    assert_eq!(other.hears(), watch);
    has(&mut other, &[window(3)]);
    assert_eq!(next(), Some(vec![window(3)]));
    drop(other);
    assert_eq!(next(), None);
    host.watch_windows(None, None);
}

#[test]
fn programs_run_until_somebody_hangs_up() {
    use perp_agent_proto::content;
    use perp_agent_proto::run::{Launch, Part};
    let (host, _) = setup();
    let launch = Launch {
        program: "sort".into(),
        ..Launch::default()
    };
    assert!(host.run(launch.clone()).is_err(), "there is no agent yet");
    let mut guest = Guest::talk(&host);
    let agent = std::thread::spawn({
        let host = host.clone();
        move || {
            let ToGuest::Run { ticket, launch } = guest.hears() else {
                panic!("not what it should do");
            };
            assert_eq!(launch.program, "sort");
            let (mut link, _) = Guest::connect(&host, "s3cret", Wants::Bring { ticket });
            let mut input = String::new();
            let mut content = content::Receiver::new(&mut link.reader, 100);
            content.read_to_string(&mut input).unwrap();
            Part::Output(input.into()).write(&mut link.stream).unwrap();
            Part::Ended(3).write(&mut link.stream).unwrap();
            // Until the host has heard it.
            assert_eq!(link.reader.read(&mut [0]).unwrap(), 0);
        }
    });
    let mut link = host.run(launch).unwrap();
    let mut input = content::Sender::new(link.get_ref().try_clone().unwrap());
    input.write_all(b"b a").unwrap();
    input.finish().unwrap();
    assert_eq!(Part::read(&mut link).unwrap(), Part::Output(b"b a".into()));
    assert_eq!(Part::read(&mut link).unwrap(), Part::Ended(3));
    drop(link);
    agent.join().unwrap();
}

#[test]
fn whoever_looks_at_the_screen_hears_about_the_pointer() {
    let (host, board) = setup();
    let shape = |width| Shape {
        width,
        ..Shape::default()
    };
    let has = |guest: &mut Guest, shape| {
        framing::write(&mut guest.stream, &ToHost::Pointer { shape }).unwrap();
    };
    let mut guest = Guest::talk(&host);
    // Nobody looks, so this one does not count.
    has(&mut guest, Some(shape(1)));
    guest.copies(1, &[Kind::Text]);
    until(|| board.count() == 1);
    let (send, news) = std::sync::mpsc::channel();
    let next = || news.recv_timeout(Duration::from_secs(5)).unwrap();
    host.watch_screen(Some(Arc::new(move |shape| {
        send.send(shape.cloned()).unwrap();
    })));
    assert_eq!(host.pointer(), None);
    assert_eq!(guest.hears(), ToGuest::Screen { watched: true });
    has(&mut guest, Some(shape(2)));
    assert_eq!(next(), Some(shape(2)));
    assert_eq!(host.pointer(), Some(shape(2)));
    // A program hides it.
    has(&mut guest, None);
    assert_eq!(next(), None);
    let mut other = Guest::talk(&host);
    assert_eq!(other.hears(), ToGuest::Screen { watched: true });
    has(&mut other, Some(shape(3)));
    assert_eq!(next(), Some(shape(3)));
    // Without an agent, the guest draws it again.
    drop(other);
    assert_eq!(next(), None);
    host.watch_screen(None);
    let mut last = Guest::talk(&host);
    let order = Order::Close;
    until(|| host.order_window(1, order));
    let heard: Vec<_> = std::iter::from_fn(|| Some(last.hears()))
        .take_while(|message| !matches!(message, ToGuest::Window { .. }))
        .collect();
    let is_asked = |message: &ToGuest| matches!(message, ToGuest::Screen { .. });
    assert!(!heard.iter().any(is_asked), "{heard:?}");
}

#[test]
fn programs_are_listed_and_opened() {
    let (host, _) = setup();
    let none = host.open(Some("notepad".into()), Vec::new()).unwrap_err();
    assert_eq!(none.kind(), io::ErrorKind::NotConnected);
    let (send, news) = std::sync::mpsc::channel();
    host.watch_apps(Arc::new(move |list| send.send(list).unwrap()));
    let mut guest = Guest::talk(&host);
    let fingerprint = "f1".to_owned();
    framing::write(&mut guest.stream, &ToHost::Apps { fingerprint }).unwrap();
    assert_eq!(news.recv_timeout(Duration::from_secs(5)).unwrap(), "f1");
    let agent = std::thread::spawn({
        let host = host.clone();
        move || {
            let ToGuest::Apps { ticket } = guest.hears() else {
                panic!()
            };
            let (bring, _) = Guest::connect(&host, "s3cret", Wants::Bring { ticket });
            let list = br#"[{"id":"n","name":"Notepad","icon":3}]"#;
            let mut sender = Sender::new(bring.stream);
            let length = list.len() as u32;
            sender.write_all(&length.to_le_bytes()).unwrap();
            sender.write_all(list).unwrap();
            sender.write_all(b"png").unwrap();
            sender.finish().unwrap();
            for problem in [None, Some("it is gone".to_owned())] {
                let ToGuest::Open { ticket, app, files } = guest.hears() else {
                    panic!()
                };
                assert_eq!(
                    (app.as_deref(), files),
                    (Some("n"), vec!["\\\\s\\f".into()])
                );
                let (mut bring, _) = Guest::connect(&host, "s3cret", Wants::Bring { ticket });
                framing::write(&mut bring.stream, &Opened { problem }).unwrap();
            }
            guest
        }
    });
    let apps = host.apps().unwrap();
    let icon = Some(b"png".to_vec());
    let (id, name) = ("n".into(), "Notepad".into());
    assert_eq!(apps, [App { id, name, icon }]);
    let open = || host.open(Some("n".into()), vec!["\\\\s\\f".into()]);
    open().unwrap();
    assert_eq!(open().unwrap_err().to_string(), "it is gone");
    agent.join().unwrap();
}
