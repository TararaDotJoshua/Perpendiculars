//! Connections: we are the other end for the guest, and connect to the real one from the Mac.

use crate::frame::Packet;
use crate::stream::Stream;
use crate::udp::{DNS_PORT, name_server};
use crate::{GATEWAY, GATEWAY_MAC, MAX_FRAME, MAX_WAITING, PREFIX, Service, Shared, lock};
use mio::event::Event;
use mio::net::{TcpStream, UnixStream};
use mio::{Interest, Registry, Token};
use rustix::net::sockopt::{set_socket_recv_buffer_size, set_socket_send_buffer_size};
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Checksum, Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp::{Socket, SocketBuffer, State};
use smoltcp::time::Instant as Moment;
use smoltcp::wire::{IpCidr, Ipv4Address, TcpPacket};
use std::collections::{HashMap, VecDeque};
use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Tokens from here on are connections. The ones below are UDP ports.
const FIRST_TOKEN: usize = 1 << 16;
const MAX_FLOWS: usize = 1024;
const BUFFER: usize = 256 << 10;
const CONNECT_TIME: Duration = Duration::from_secs(20);

/// Who the guest is talking to, and from which of its ports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
    port: u16,
    to: (Ipv4Address, u16),
}

struct Flow {
    key: Key,
    stream: Stream,
    /// What we know from the last events. Reset when a call says that it would have to wait.
    readable: bool,
    writable: bool,
    stage: Stage,
}

enum Stage {
    /// Waiting for the real connection. The guest's request is answered when it is there.
    Connecting { request: Vec<u8>, since: Instant },
    Open {
        socket: SocketHandle,
        sent_end: bool,
        received_end: bool,
    },
}

pub struct Flows {
    link: Link,
    interface: Interface,
    sockets: SocketSet<'static>,
    flows: HashMap<Token, Flow>,
    tokens: HashMap<Key, Token>,
    next_token: usize,
    started: Instant,
    services: Vec<(u16, Service)>,
}

impl Flows {
    pub fn new(shared: Arc<Shared>, services: Vec<(u16, Service)>) -> Self {
        let mut link = Link {
            shared,
            received: VecDeque::new(),
        };
        let mut config = Config::new(GATEWAY_MAC.into());
        // Makes sequence numbers hard to guess.
        config.random_seed = std::hash::BuildHasher::hash_one(&std::hash::RandomState::new(), 0);
        let mut interface = Interface::new(config, &mut link, Moment::ZERO);
        interface.update_ip_addrs(|addresses| {
            let _ = addresses.push(IpCidr::new(GATEWAY.into(), PREFIX));
        });
        // Answers for every address on the internet.
        interface.set_any_ip(true);
        let _ = interface.routes_mut().add_default_ipv4_route(GATEWAY);
        Self {
            link,
            interface,
            sockets: SocketSet::new(Vec::new()),
            flows: HashMap::new(),
            tokens: HashMap::new(),
            next_token: FIRST_TOKEN,
            started: Instant::now(),
            services,
        }
    }

    /// Takes a frame that has nothing to do with a connection.
    pub fn receive(&mut self, frame: Vec<u8>) {
        self.link.received.push_back(frame);
    }

    pub fn receive_segment(&mut self, registry: &Registry, packet: &Packet, frame: &[u8]) {
        let Ok(segment) = TcpPacket::new_checked(packet.payload) else {
            return;
        };
        let key = Key {
            port: segment.src_port(),
            to: (packet.to, segment.dst_port()),
        };
        let flow = self
            .tokens
            .get(&key)
            .and_then(|token| self.flows.get(token));
        let is_waiting = flow.is_some_and(|flow| matches!(flow.stage, Stage::Connecting { .. }));
        if is_waiting {
            // The guest asks again while we are still connecting.
            return;
        }
        let is_request = segment.syn() && !segment.ack() && flow.is_none();
        if is_request && self.connect(registry, key, frame.to_vec()) {
            return;
        }
        // Without a socket for it, this answers with a refusal.
        self.receive(frame.to_vec());
    }

    /// Returns false if this cannot work.
    fn connect(&mut self, registry: &Registry, key: Key, request: Vec<u8>) -> bool {
        if self.flows.len() >= MAX_FLOWS {
            return false;
        }
        let stream = match key.to {
            (GATEWAY, DNS_PORT) => TcpStream::connect(name_server()).map(Stream::Network),
            (GATEWAY, port) => {
                let service = self.services.iter().find(|(own, _)| *own == port);
                let Some((_, service)) = service else {
                    return false;
                };
                connect_to(service).map(Stream::Service)
            }
            to => TcpStream::connect(SocketAddr::from(to)).map(Stream::Network),
        };
        let Ok(mut stream) = stream else {
            return false;
        };
        let token = Token(self.next_token);
        let interest = Interest::READABLE | Interest::WRITABLE;
        if registry.register(&mut stream, token, interest).is_err() {
            return false;
        }
        self.next_token += 1;
        let stage = Stage::Connecting {
            request,
            since: Instant::now(),
        };
        let flow = Flow {
            key,
            stream,
            readable: false,
            writable: false,
            stage,
        };
        self.flows.insert(token, flow);
        self.tokens.insert(key, token);
        true
    }

    /// Returns false if the event is not about a connection.
    pub fn on_event(&mut self, event: &Event) -> bool {
        if event.token().0 < FIRST_TOKEN {
            return false;
        }
        if let Some(flow) = self.flows.get_mut(&event.token()) {
            flow.readable |= event.is_readable() || event.is_read_closed() || event.is_error();
            flow.writable |= event.is_writable() || event.is_write_closed() || event.is_error();
        }
        true
    }

    /// Moves everything along as far as it goes now. Returns when to do so again at the latest.
    pub fn run(&mut self, registry: &Registry) -> Option<Duration> {
        let now = Moment::from_micros(self.started.elapsed().as_micros() as i64);
        self.open_connected();
        self.interface.poll(now, &mut self.link, &mut self.sockets);
        let mut finished = Vec::new();
        for (&token, flow) in &mut self.flows {
            if let Stage::Open {
                socket,
                sent_end,
                received_end,
            } = &mut flow.stage
            {
                let socket = self.sockets.get_mut::<Socket>(*socket);
                let mut ends = Ends {
                    socket,
                    stream: &mut flow.stream,
                };
                ends.copy(
                    &mut flow.readable,
                    &mut flow.writable,
                    sent_end,
                    received_end,
                );
                if ends.socket.state() == State::Closed {
                    finished.push(token);
                }
            }
        }
        self.interface.poll(now, &mut self.link, &mut self.sockets);
        for token in finished {
            // The refusal, if there was one, is on its way by now.
            if let Some(mut flow) = self.remove(token) {
                let _ = registry.deregister(&mut flow.stream);
            }
        }
        let next = self.interface.poll_delay(now, &self.sockets);
        let next = next.map(|delay| Duration::from_micros(delay.total_micros()));
        // Checks for connections that take too long.
        let is_connecting = |flow: &Flow| matches!(flow.stage, Stage::Connecting { .. });
        let check = self
            .flows
            .values()
            .any(is_connecting)
            .then_some(Duration::from_secs(1));
        [next, check].into_iter().flatten().min()
    }

    fn remove(&mut self, token: Token) -> Option<Flow> {
        let flow = self.flows.remove(&token)?;
        self.tokens.remove(&flow.key);
        if let Stage::Open { socket, .. } = flow.stage {
            self.sockets.remove(socket);
        }
        Some(flow)
    }

    /// Answers the guest's requests whose real connections were made, or failed.
    fn open_connected(&mut self) {
        let mut failed = Vec::new();
        for (&token, flow) in &mut self.flows {
            let Stage::Connecting { request, since } = &mut flow.stage else {
                continue;
            };
            let result = if flow.writable {
                match flow.stream.is_connected() {
                    Ok(true) => Some(true),
                    Ok(false) => None,
                    Err(_) => Some(false),
                }
            } else {
                None
            };
            let request = std::mem::take(request);
            match result {
                Some(true) => {
                    let buffer = || SocketBuffer::new(vec![0; BUFFER]);
                    let mut socket = Socket::new(buffer(), buffer());
                    socket.set_nagle_enabled(false);
                    socket.set_ack_delay(None);
                    socket.set_keep_alive(Some(smoltcp::time::Duration::from_secs(60)));
                    socket.set_timeout(Some(smoltcp::time::Duration::from_secs(300)));
                    if socket.listen(flow.key.to).is_err() {
                        failed.push(token);
                        continue;
                    }
                    let socket = self.sockets.add(socket);
                    flow.stage = Stage::Open {
                        socket,
                        sent_end: false,
                        received_end: false,
                    };
                    self.link.received.push_back(request);
                }
                None if since.elapsed() < CONNECT_TIME => {
                    flow.stage = Stage::Connecting {
                        request,
                        since: *since,
                    };
                }
                _ => {
                    failed.push(token);
                    // Nobody listens for it any more, so the guest gets a refusal.
                    self.link.received.push_back(request);
                }
            }
        }
        for token in failed {
            self.remove(token);
        }
    }
}

fn connect_to(service: &Service) -> std::io::Result<UnixStream> {
    let (ours, theirs) = std::os::unix::net::UnixStream::pair()?;
    ours.set_nonblocking(true)?;
    // The usual size only has room for a few packets. If this fails, it is only slower.
    let _ = set_socket_send_buffer_size(&ours, BUFFER);
    let _ = set_socket_recv_buffer_size(&ours, BUFFER);
    service(theirs);
    Ok(UnixStream::from_std(ours))
}

/// Both ends of a connection.
struct Ends<'a> {
    socket: &'a mut Socket<'static>,
    stream: &'a mut Stream,
}

impl Ends<'_> {
    fn copy(
        &mut self,
        readable: &mut bool,
        writable: &mut bool,
        sent_end: &mut bool,
        received_end: &mut bool,
    ) {
        while *readable && !*received_end && self.socket.can_send() {
            let stream = &mut *self.stream;
            let result = self.socket.send(|buffer| match stream.read(buffer) {
                Ok(count) => (count, Ok(count)),
                Err(error) => (0, Err(error)),
            });
            match result {
                Ok(Ok(0)) => {
                    *received_end = true;
                    self.socket.close();
                }
                Ok(Ok(_)) => {}
                Ok(Err(error)) if error.kind() == ErrorKind::WouldBlock => *readable = false,
                Ok(Err(error)) if error.kind() == ErrorKind::Interrupted => {}
                Ok(Err(_)) | Err(_) => return self.socket.abort(),
            }
        }
        while *writable && self.socket.can_recv() {
            let stream = &mut *self.stream;
            let result = self.socket.recv(|buffer| match stream.write(buffer) {
                Ok(count) => (count, Ok(count)),
                Err(error) => (0, Err(error)),
            });
            match result {
                Ok(Ok(_)) => {}
                Ok(Err(error)) if error.kind() == ErrorKind::WouldBlock => *writable = false,
                Ok(Err(error)) if error.kind() == ErrorKind::Interrupted => {}
                Ok(Err(_)) | Err(_) => return self.socket.abort(),
            }
        }
        let guest_is_done = matches!(
            self.socket.state(),
            State::CloseWait | State::LastAck | State::Closing | State::TimeWait
        );
        if guest_is_done && !self.socket.can_recv() && !*sent_end {
            *sent_end = true;
            let _ = self.stream.shutdown(Shutdown::Write);
        }
    }
}

/// The wire between the guest and the gateway.
struct Link {
    shared: Arc<Shared>,
    received: VecDeque<Vec<u8>>,
}

struct Received(Vec<u8>);
struct Sender<'a>(&'a Shared);

impl RxToken for Received {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

impl TxToken for Sender<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut frame = vec![0; len];
        let result = f(&mut frame);
        // There was room, and answers to what we received may go a little over.
        self.0.send_to_guest(frame);
        result
    }
}

impl Device for Link {
    type RxToken<'a> = Received;
    type TxToken<'a> = Sender<'a>;

    fn receive(&mut self, _: Moment) -> Option<(Received, Sender<'_>)> {
        Some((Received(self.received.pop_front()?), Sender(&self.shared)))
    }

    fn transmit(&mut self, _: Moment) -> Option<Sender<'_>> {
        // Connections wait for room instead of losing data.
        (lock(&self.shared.to_guest).len() < MAX_WAITING).then_some(Sender(&self.shared))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut capabilities = DeviceCapabilities::default();
        capabilities.medium = Medium::Ethernet;
        capabilities.max_transmission_unit = MAX_FRAME;
        // Nothing gets damaged on the way through memory, but the guest checks what it receives.
        capabilities.checksum.ipv4 = Checksum::Tx;
        capabilities.checksum.tcp = Checksum::Tx;
        capabilities
    }
}
