//! Datagrams: each port of the guest gets a socket on the Mac while it is in use.

use crate::{GATEWAY, MAX_FRAME, frame};
use mio::net::UdpSocket;
use mio::{Interest, Registry, Token};
use smoltcp::wire::{EthernetAddress, Ipv4Address};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

pub const DNS_PORT: u16 = 53;
const MAX_FLOWS: usize = 512;
const IDLE: Duration = Duration::from_secs(90);

struct Flow {
    socket: UdpSocket,
    last_used: Instant,
    /// The Mac's name server, if the guest used this port to ask the gateway for names.
    names: Option<SocketAddr>,
}

/// By the guest's port, which is also the token.
pub struct Flows(HashMap<u16, Flow>);

impl Flows {
    pub fn new() -> Self {
        Self(HashMap::new())
    }

    pub fn send(&mut self, registry: &Registry, from: u16, to: (Ipv4Address, u16), payload: &[u8]) {
        if !self.0.contains_key(&from) {
            if self.0.len() >= MAX_FLOWS {
                self.drop_oldest();
            }
            match open(registry, from) {
                Ok(flow) => self.0.insert(from, flow),
                Err(error) => return eprintln!("cannot open a socket for the guest: {error}"),
            };
        }
        let Some(flow) = self.0.get_mut(&from) else {
            return;
        };
        flow.last_used = Instant::now();
        let target = if to == (GATEWAY, DNS_PORT) {
            let server = name_server();
            flow.names = Some(server);
            server
        } else {
            (to.0, to.1).into()
        };
        // Datagrams may get lost, so there is nobody to tell.
        let _ = flow.socket.send_to(payload, target);
    }

    pub fn on_event(&mut self, token: Token, mac: EthernetAddress, mut send: impl FnMut(Vec<u8>)) {
        let Some((port, flow)) = u16::try_from(token.0)
            .ok()
            .and_then(|port| Some((port, self.0.get_mut(&port)?)))
        else {
            return;
        };
        let mut buffer = [0; MAX_FRAME];
        // Stops when there is nothing left. Other errors are answers to earlier datagrams.
        while let Ok((len, from)) = flow.socket.recv_from(&mut buffer) {
            flow.last_used = Instant::now();
            let from = match from {
                _ if Some(from) == flow.names => (GATEWAY, DNS_PORT),
                SocketAddr::V4(from) => (*from.ip(), from.port()),
                SocketAddr::V6(_) => continue,
            };
            if let Some(frame) = frame::answer(mac, from, port, &buffer[..len]) {
                send(frame);
            }
        }
    }

    pub fn expire(&mut self, now: Instant) {
        self.0
            .retain(|_, flow| now.duration_since(flow.last_used) < IDLE);
    }

    fn drop_oldest(&mut self) {
        let oldest = self.0.iter().min_by_key(|(_, flow)| flow.last_used);
        if let Some((&port, _)) = oldest {
            self.0.remove(&port);
        }
    }
}

fn open(registry: &Registry, port: u16) -> std::io::Result<Flow> {
    let mut socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0).into())?;
    registry.register(&mut socket, Token(port.into()), Interest::READABLE)?;
    Ok(Flow {
        socket,
        last_used: Instant::now(),
        names: None,
    })
}

/// Asked for each time, because it changes when the Mac moves to another network.
pub fn name_server() -> SocketAddr {
    let file = std::fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
    let address = file
        .lines()
        .filter_map(|line| line.trim().strip_prefix("nameserver"))
        .find_map(|address| address.trim().parse::<Ipv4Addr>().ok());
    const FALLBACK: Ipv4Addr = Ipv4Addr::new(1, 1, 1, 1);
    (IpAddr::V4(address.unwrap_or(FALLBACK)), DNS_PORT).into()
}
