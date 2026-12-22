//! A guest made of the same library, on the other end of the wire.

use super::*;
use smoltcp::iface::{Config, Interface, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium};
use smoltcp::socket::tcp;
use smoltcp::time::Instant as Moment;
use smoltcp::wire::{DhcpMessageType, DhcpPacket, DhcpRepr, IpCidr};
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, UdpSocket};
use std::sync::mpsc;

const MAC: EthernetAddress = EthernetAddress([2, 0, 0, 0, 0, 7]);
/// Stands for the Mac's loopback, which is only reachable in these tests.
const SERVER: Ipv4Address = Ipv4Address::new(127, 0, 0, 1);

const ECHO: u16 = 445;
fn echo(mut stream: UnixStream) {
    std::thread::spawn(move || {
        let mut heard = Vec::new();
        stream.read_to_end(&mut heard).unwrap();
        stream.write_all(&heard).unwrap();
    });
}

struct Wire {
    nat: Nat,
    woken: mpsc::Receiver<()>,
}

impl Wire {
    fn new(may_reach: fn(Ipv4Address) -> bool) -> Self {
        let (wake, woken) = mpsc::channel();
        let on_frames = Box::new(move || wake.send(()).unwrap_or_default());
        Self {
            nat: Nat::start(on_frames, vec![(ECHO, Box::new(echo))], || (), may_reach).unwrap(),
            woken,
        }
    }

    fn next(&self) -> Option<Vec<u8>> {
        loop {
            if let Some(frame) = self.nat.next_frame(MAX_FRAME) {
                return Some(frame);
            }
            self.woken.recv_timeout(Duration::from_millis(500)).ok()?;
        }
    }

    fn send(&self, frame: Vec<u8>) {
        self.nat.send(&frame);
        self.nat.flush();
    }
}

struct ToNat<'a>(&'a Nat);
impl smoltcp::phy::TxToken for ToNat<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut frame = vec![0; len];
        let result = f(&mut frame);
        self.0.send(&frame);
        self.0.flush();
        result
    }
}
struct FromNat(Vec<u8>);
impl smoltcp::phy::RxToken for FromNat {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}
impl Device for Wire {
    type RxToken<'a> = FromNat;
    type TxToken<'a> = ToNat<'a>;
    fn receive(&mut self, _: Moment) -> Option<(FromNat, ToNat<'_>)> {
        Some((FromNat(self.nat.next_frame(MAX_FRAME)?), ToNat(&self.nat)))
    }
    fn transmit(&mut self, _: Moment) -> Option<ToNat<'_>> {
        Some(ToNat(&self.nat))
    }
    fn capabilities(&self) -> DeviceCapabilities {
        let mut capabilities = DeviceCapabilities::default();
        capabilities.medium = Medium::Ethernet;
        capabilities.max_transmission_unit = MAX_FRAME;
        capabilities
    }
}

struct Guest {
    wire: Wire,
    interface: Interface,
    sockets: SocketSet<'static>,
    started: Instant,
}

impl Guest {
    fn new(may_reach: fn(Ipv4Address) -> bool) -> Self {
        let mut wire = Wire::new(may_reach);
        let mut interface = Interface::new(Config::new(MAC.into()), &mut wire, Moment::ZERO);
        interface.update_ip_addrs(|all| all.push(IpCidr::new(GUEST.into(), PREFIX)).unwrap());
        interface
            .routes_mut()
            .add_default_ipv4_route(GATEWAY)
            .unwrap();
        Self {
            wire,
            interface,
            sockets: SocketSet::new(vec![]),
            started: Instant::now(),
        }
    }

    fn connect(&mut self, to: (Ipv4Address, u16), port: u16) -> smoltcp::iface::SocketHandle {
        let buffer = || tcp::SocketBuffer::new(vec![0; 1 << 17]);
        let mut socket = tcp::Socket::new(buffer(), buffer());
        socket.connect(self.interface.context(), to, port).unwrap();
        self.sockets.add(socket)
    }

    /// Runs until `done` says so, for at most ten seconds.
    fn run(&mut self, mut done: impl FnMut(&mut SocketSet<'static>) -> bool) {
        while !done(&mut self.sockets) {
            assert!(self.started.elapsed() < Duration::from_secs(10), "it hangs");
            let now = Moment::from_millis(self.started.elapsed().as_millis() as i64);
            self.interface.poll(now, &mut self.wire, &mut self.sockets);
            let _ = self.wire.woken.recv_timeout(Duration::from_millis(1));
        }
    }
}

fn anywhere(_: Ipv4Address) -> bool {
    true
}

/// Sends all of `data` to somebody, ends that direction, and returns what comes back.
fn sent_and_back(to: (Ipv4Address, u16), data: &[u8]) -> Vec<u8> {
    let mut guest = Guest::new(anywhere);
    let socket = guest.connect(to, 50000);
    let (mut sent, mut back) = (0, vec![]);
    guest.run(|sockets| {
        let socket = sockets.get_mut::<tcp::Socket>(socket);
        if sent < data.len() && socket.can_send() {
            sent += socket.send_slice(&data[sent..]).unwrap();
            if sent == data.len() {
                socket.close();
            }
        }
        while socket.can_recv() {
            socket
                .recv(|part| (part.len(), back.extend_from_slice(part)))
                .unwrap();
        }
        back.len() == data.len() && !socket.may_recv()
    });
    back
}

#[test]
fn services_are_at_the_gateway() {
    let data = vec![7; 3 << 20];
    assert!(sent_and_back((GATEWAY, ECHO), &data) == data);
}

#[test]
fn carries_a_lot_both_ways_and_ends_cleanly() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    const SIZE: usize = 20 << 20;
    let data: Vec<u8> = (0..SIZE as u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
        .collect();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        // Sends everything back, but only after the guest said that it is done.
        let mut received = vec![];
        stream.read_to_end(&mut received).unwrap();
        stream.write_all(&received).unwrap();
        stream.shutdown(Shutdown::Write).unwrap();
        received
    });
    assert!(sent_and_back((SERVER, port), &data) == data);
    assert!(server.join().unwrap() == data);
}

#[test]
fn many_connections_at_once() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut name = [0; 2];
            stream.read_exact(&mut name).unwrap();
            stream.write_all(&name).unwrap();
        }
    });
    let mut guest = Guest::new(anywhere);
    let sockets: Vec<_> = (0..100)
        .map(|i| (50000 + i, guest.connect((SERVER, port), 50000 + i)))
        .collect();
    let (mut sent, mut answered) = (vec![false; 100], vec![false; 100]);
    guest.run(|all| {
        for (i, (name, socket)) in sockets.iter().enumerate() {
            let socket = all.get_mut::<tcp::Socket>(*socket);
            if !sent[i] && socket.can_send() {
                socket.send_slice(&name.to_be_bytes()).unwrap();
                sent[i] = true;
            }
            let mut answer = [0; 2];
            if socket.recv_queue() >= 2 {
                socket.recv_slice(&mut answer).unwrap();
                assert_eq!(answer, name.to_be_bytes());
                answered[i] = true;
            }
        }
        answered.iter().all(|&answered| answered)
    });
}

#[test]
fn refusals_reach_the_guest() {
    // A port that was free a moment ago.
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut guest = Guest::new(anywhere);
    let nobody = guest.connect((SERVER, port), 50000);
    let gateway = guest.connect((GATEWAY, 80), 50001);
    guest.run(|sockets| {
        [nobody, gateway]
            .iter()
            .all(|&socket| sockets.get::<tcp::Socket>(socket).state() == tcp::State::Closed)
    });
}

#[test]
fn the_mac_itself_is_out_of_reach() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let datagrams = UdpSocket::bind("127.0.0.1:0").unwrap();
    datagrams.set_nonblocking(true).unwrap();
    let mut guest = Guest::new(is_reachable);
    guest.connect((SERVER, port), 50000);
    let to = (SERVER, datagrams.local_addr().unwrap().port());
    let mut frame = frame::datagram(GATEWAY_MAC, (GUEST, 5000), to, b"hello").unwrap();
    frame[6..12].copy_from_slice(&MAC.0);
    guest.wire.send(frame);
    let end = Instant::now() + Duration::from_millis(300);
    guest.run(|_| Instant::now() > end);
    assert!(listener.accept().is_err());
    assert!(datagrams.recv(&mut [0; 9]).is_err());
    for address in [
        [0, 0, 0, 0],
        [127, 1, 2, 3],
        [255; 4],
        [224, 0, 0, 1],
        [10, 77, 0, 9],
    ] {
        assert!(!is_reachable(Ipv4Address::from(address)));
    }
    assert!(is_reachable(Ipv4Address::new(192, 168, 1, 1)));
}

#[test]
fn datagrams_find_their_way_back() {
    let server = UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let mut data = [0; 100];
        let (len, from) = server.recv_from(&mut data).unwrap();
        data[..len].reverse();
        server.send_to(&data[..len], from).unwrap();
    });
    let wire = Wire::new(anywhere);
    let mut frame = frame::datagram(GATEWAY_MAC, (GUEST, 5000), (SERVER, port), b"hello").unwrap();
    frame[6..12].copy_from_slice(&MAC.0);
    wire.send(frame);
    let answer = wire.next().unwrap();
    assert_eq!(answer[..6], MAC.0);
    let packet = frame::ipv4(frame::ethernet(&answer).unwrap().payload).unwrap();
    assert_eq!((packet.from, packet.to), (SERVER, GUEST));
    let datagram = frame::udp(packet.payload).unwrap();
    assert_eq!(
        (datagram.from, datagram.to, datagram.payload),
        (port, 5000, &b"olleh"[..])
    );
}

fn dhcp(
    wire: &Wire,
    kind: DhcpMessageType,
    wanted: Option<Ipv4Address>,
) -> (DhcpMessageType, Ipv4Address) {
    let request = DhcpRepr {
        message_type: kind,
        transaction_id: 7,
        secs: 0,
        client_hardware_address: MAC,
        client_ip: Ipv4Address::UNSPECIFIED,
        your_ip: Ipv4Address::UNSPECIFIED,
        server_ip: Ipv4Address::UNSPECIFIED,
        router: None,
        subnet_mask: None,
        relay_agent_ip: Ipv4Address::UNSPECIFIED,
        broadcast: false,
        requested_ip: wanted,
        client_identifier: Some(MAC),
        server_identifier: None,
        parameter_request_list: None,
        dns_servers: None,
        max_size: None,
        lease_duration: None,
        renew_duration: None,
        rebind_duration: None,
        additional_options: &[],
    };
    let mut payload = vec![0; request.buffer_len()];
    request
        .emit(&mut DhcpPacket::new_unchecked(&mut payload))
        .unwrap();
    let (from, to) = ((Ipv4Address::UNSPECIFIED, 68), (Ipv4Address::BROADCAST, 67));
    let mut frame = frame::datagram(EthernetAddress::BROADCAST, from, to, &payload).unwrap();
    frame[6..12].copy_from_slice(&MAC.0);
    wire.send(frame);
    let answer = wire.next().unwrap();
    let packet = frame::ipv4(frame::ethernet(&answer).unwrap().payload).unwrap();
    let datagram = frame::udp(packet.payload).unwrap();
    let answer = DhcpPacket::new_checked(datagram.payload).unwrap();
    let answer = DhcpRepr::parse(&answer).unwrap();
    assert_eq!(
        (answer.transaction_id, answer.server_identifier),
        (7, Some(GATEWAY))
    );
    if answer.message_type != DhcpMessageType::Nak {
        assert_eq!(
            (answer.router, answer.subnet_mask),
            (Some(GATEWAY), Some(Ipv4Address::new(255, 255, 255, 0)))
        );
        assert_eq!(answer.dns_servers.unwrap()[0], GATEWAY);
    }
    (answer.message_type, answer.your_ip)
}

#[test]
fn hands_out_the_address() {
    let wire = Wire::new(is_reachable);
    use DhcpMessageType::*;
    assert_eq!(dhcp(&wire, Discover, None), (Offer, GUEST));
    assert_eq!(dhcp(&wire, Request, Some(GUEST)), (Ack, GUEST));
    let elsewhere = Ipv4Address::new(192, 168, 0, 9);
    assert_eq!(
        dhcp(&wire, Request, Some(elsewhere)),
        (Nak, Ipv4Address::UNSPECIFIED)
    );
}

#[test]
fn survives_nonsense() {
    let wire = Wire::new(|_| false);
    let mut seed = 1u64;
    let mut random = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for round in 0..200_000u32 {
        let mut frame: Vec<u8> = (0..random() % 80).map(|_| random() as u8).collect();
        // Mostly packets that look right at first.
        if frame.len() > 34 && round % 8 != 0 {
            frame[12..14].copy_from_slice(&[8, if round % 5 == 0 { 6 } else { 0 }]);
            frame[14] = 0x45;
            let len = (frame.len() - 14) as u16;
            frame[16..18].copy_from_slice(&len.to_be_bytes());
            frame[20..22].fill(0);
            frame[23] = [1, 6, 17][random() as usize % 3];
            frame[26..30].copy_from_slice(&GUEST.octets());
            let to = if random() % 2 == 0 {
                GATEWAY
            } else {
                Ipv4Address::new(8, 8, 8, 8)
            };
            frame[30..34].copy_from_slice(&to.octets());
        }
        wire.nat.send(&frame);
        if round % 100 == 0 {
            wire.nat.flush();
            while wire.nat.next_frame(MAX_FRAME).is_some() {}
        }
    }
    while wire.next().is_some() {}
    assert_eq!(
        dhcp(&wire, DhcpMessageType::Discover, None).1,
        GUEST,
        "it still works"
    );
}
