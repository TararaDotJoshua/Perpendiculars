//! Connects a guest to the Mac's network, without any special rights.
//!
//! The guest is alone on a small network with a gateway, which is us. We end its connections here
//! and open matching ones from the Mac with ordinary sockets. To everybody else, the guest's
//! traffic looks like that of any program on the Mac.
//!
//! The guest is not trusted: it cannot reach services that listen on the Mac only for programs on
//! the Mac itself, and it can only make us hold a limited number of connections.

mod dhcp;
mod frame;
mod stream;
mod tcp;
mod time;
mod udp;

use mio::{Events, Poll, Token, Waker};
use smoltcp::wire::{EthernetAddress, EthernetProtocol, IpProtocol, Ipv4Address};
use std::collections::VecDeque;
use std::io;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

/// Largest Ethernet frame, without its checksum. The guest's connections end here, so this can be
/// more than what the Mac's network takes.
pub const MAX_FRAME: usize = 9014;

/// Where the guest finds its [services](Service).
pub const GATEWAY: Ipv4Address = Ipv4Address::new(10, 77, 0, 1);
const GUEST: Ipv4Address = Ipv4Address::new(10, 77, 0, 2);
const PREFIX: u8 = 24;
/// Locally administered, so that it cannot belong to a real device.
const GATEWAY_MAC: EthernetAddress = EthernetAddress([0x52, 0x55, 0x0a, 0x4d, 0x00, 0x01]);

/// How many frames may wait in each direction before others have to wait elsewhere.
const MAX_WAITING: usize = 1024;
/// What does not even fit here is lost, as on a real network.
const MOST_WAITING: usize = 4 * MAX_WAITING;

const WAKE: Token = Token(usize::MAX);

struct Shared {
    to_guest: Mutex<VecDeque<Vec<u8>>>,
    from_guest: Mutex<VecDeque<Vec<u8>>>,
    /// The guest does not know yet of a frame for it, or that there is room again.
    has_news: AtomicBool,
    /// The guest found no room. Only changed while `from_guest` is locked.
    is_blocked: AtomicBool,
    /// Called when there are news for the guest.
    on_frames: Box<dyn Fn() + Send + Sync>,
    stopping: Mutex<bool>,
}

impl Shared {
    fn send_to_guest(&self, frame: Vec<u8>) {
        lock(&self.to_guest).push_back(frame);
        self.has_news.store(true, Ordering::Release);
    }

    fn tell_guest(&self) {
        // How many frames there are says nothing, as the guest takes some at the same time.
        if self.has_news.swap(false, Ordering::AcqRel) {
            (self.on_frames)();
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Something that the gateway itself offers to the guest and to nobody else. It gets the other end
/// of each connection, and must not keep the network waiting.
pub type Service = Box<dyn Fn(UnixStream) + Send>;

/// The guest's end of the network.
pub struct Nat {
    shared: Arc<Shared>,
    waker: Waker,
    worker: Option<JoinHandle<()>>,
}

impl Nat {
    /// Starts a network of its own for one guest. `on_frames` is called from another thread when
    /// [`next_frame`](Self::next_frame) has something new, and `prepare` once on that thread. Each
    /// service has its port.
    pub fn new(
        on_frames: Box<dyn Fn() + Send + Sync>,
        services: Vec<(u16, Service)>,
        prepare: fn(),
    ) -> io::Result<Self> {
        Self::start(on_frames, services, prepare, is_reachable)
    }

    fn start(
        on_frames: Box<dyn Fn() + Send + Sync>,
        services: Vec<(u16, Service)>,
        prepare: fn(),
        may_reach: fn(Ipv4Address) -> bool,
    ) -> io::Result<Self> {
        let poll = Poll::new()?;
        let waker = Waker::new(poll.registry(), WAKE)?;
        let shared = Arc::new(Shared {
            to_guest: Mutex::default(),
            from_guest: Mutex::default(),
            has_news: AtomicBool::new(false),
            is_blocked: AtomicBool::new(false),
            on_frames,
            stopping: Mutex::new(false),
        });
        let router = Router {
            guest_mac: EthernetAddress::BROADCAST,
            may_reach,
            udp: udp::Flows::new(),
            tcp: tcp::Flows::new(shared.clone(), services),
            shared: shared.clone(),
            poll,
        };
        let worker = std::thread::Builder::new()
            .name("network".into())
            .spawn(move || {
                prepare();
                router.run();
            })?;
        Ok(Self {
            shared,
            waker,
            worker: Some(worker),
        })
    }

    /// Whether there is room for more frames from the guest. If not, `on_frames` is called when
    /// there is.
    pub fn has_room(&self) -> bool {
        let waiting = lock(&self.shared.from_guest);
        let has_room = waiting.len() < MAX_WAITING;
        if !has_room {
            self.shared.is_blocked.store(true, Ordering::Relaxed);
        }
        has_room
    }

    /// Takes a frame from the guest.
    pub fn send(&self, frame: &[u8]) {
        let mut waiting = lock(&self.shared.from_guest);
        if waiting.len() < MOST_WAITING && frame.len() <= MAX_FRAME {
            waiting.push_back(frame.to_vec());
        }
    }

    /// Has the frames looked at that were [sent](Self::send).
    pub fn flush(&self) {
        let _ = self.waker.wake();
    }

    /// The next frame for the guest, if it is not longer than `max`.
    pub fn next_frame(&self, max: usize) -> Option<Vec<u8>> {
        let mut waiting = lock(&self.shared.to_guest);
        let was_full = waiting.len() >= MAX_WAITING;
        let fits = waiting.front().is_some_and(|frame| frame.len() <= max);
        let frame = if fits { waiting.pop_front() } else { None };
        if was_full && frame.is_some() {
            // The network may be waiting for room.
            let _ = self.waker.wake();
        }
        frame
    }
}

impl Drop for Nat {
    fn drop(&mut self) {
        *lock(&self.shared.stopping) = true;
        let _ = self.waker.wake();
        // `on_frames` may hold the last reference to us, and then this is the worker itself.
        let is_elsewhere =
            |worker: &JoinHandle<()>| worker.thread().id() != std::thread::current().id();
        if let Some(worker) = self.worker.take().filter(is_elsewhere) {
            let _ = worker.join();
        }
    }
}

/// Whether the guest may open connections to `address`. Its own network is not out there, and
/// loopback addresses would mean the Mac itself.
fn is_reachable(address: Ipv4Address) -> bool {
    let is_ours = address.octets()[..3] == GATEWAY.octets()[..3];
    let is_this_network = address.octets()[0] == 0;
    !(is_ours
        || is_this_network
        || address.is_loopback()
        || address.is_broadcast()
        || address.is_multicast())
}

struct Router {
    shared: Arc<Shared>,
    poll: Poll,
    guest_mac: EthernetAddress,
    may_reach: fn(Ipv4Address) -> bool,
    udp: udp::Flows,
    tcp: tcp::Flows,
}

impl Router {
    fn run(mut self) {
        let mut events = Events::with_capacity(256);
        while !*lock(&self.shared.stopping) {
            let frames = {
                let mut waiting = lock(&self.shared.from_guest);
                if self.shared.is_blocked.swap(false, Ordering::Relaxed) {
                    self.shared.has_news.store(true, Ordering::Release);
                }
                std::mem::take(&mut *waiting)
            };
            for frame in frames {
                self.route(frame);
            }
            let now = Instant::now();
            self.udp.expire(now);
            let next = self.tcp.run(self.poll.registry());
            self.shared.tell_guest();

            const LONGEST: Duration = Duration::from_secs(10);
            let timeout = next.map_or(LONGEST, |next| next.min(LONGEST));
            match self.poll.poll(&mut events, Some(timeout)) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    eprintln!("the guest's network stopped: {error}");
                    return;
                }
            }
            for event in &events {
                if event.token() == WAKE {
                    continue;
                }
                if !self.tcp.on_event(event) {
                    let send = |frame| push(&self.shared, frame);
                    self.udp.on_event(event.token(), self.guest_mac, send);
                }
            }
            self.shared.tell_guest();
        }
    }

    fn route(&mut self, frame: Vec<u8>) {
        let Some(ethernet) = frame::ethernet(&frame) else {
            return;
        };
        if ethernet.source.is_unicast() {
            self.guest_mac = ethernet.source;
        }
        match ethernet.kind {
            EthernetProtocol::Arp => self.tcp.receive(frame),
            EthernetProtocol::Ipv4 => {
                let Some(packet) = frame::ipv4(ethernet.payload) else {
                    return;
                };
                match packet.protocol {
                    IpProtocol::Udp => {
                        let Some(datagram) = frame::udp(packet.payload) else {
                            return;
                        };
                        if datagram.to == dhcp::SERVER_PORT {
                            if let Some(answer) = dhcp::answer(datagram.payload) {
                                push(&self.shared, answer);
                            }
                            return;
                        }
                        let to = (packet.to, datagram.to);
                        if packet.from == GUEST && to == (GATEWAY, time::PORT) {
                            let answer = time::answer(datagram.payload, SystemTime::now());
                            let frame = answer.and_then(|answer| {
                                frame::answer(self.guest_mac, to, datagram.from, &answer)
                            });
                            if let Some(frame) = frame {
                                push(&self.shared, frame);
                            }
                            return;
                        }
                        let is_dns = to == (GATEWAY, udp::DNS_PORT);
                        if packet.from == GUEST && (is_dns || (self.may_reach)(packet.to)) {
                            let registry = self.poll.registry();
                            self.udp.send(registry, datagram.from, to, datagram.payload);
                        }
                    }
                    IpProtocol::Tcp => {
                        let allowed = packet.to == GATEWAY || (self.may_reach)(packet.to);
                        if packet.from == GUEST && allowed {
                            let registry = self.poll.registry();
                            self.tcp.receive_segment(registry, &packet, &frame);
                        }
                    }
                    // Only the gateway itself answers a ping.
                    IpProtocol::Icmp if packet.to == GATEWAY => self.tcp.receive(frame),
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

fn push(shared: &Shared, frame: Vec<u8>) {
    if lock(&shared.to_guest).len() < MAX_WAITING {
        shared.send_to_guest(frame);
    }
}

#[cfg(test)]
mod tests;
