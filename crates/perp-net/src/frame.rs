//! Takes apart and puts together the packets that we handle ourselves.

use crate::{GATEWAY_MAC, GUEST, MAX_FRAME};
use smoltcp::phy::ChecksumCapabilities;
use smoltcp::wire::*;

pub struct Ethernet<'a> {
    pub source: EthernetAddress,
    pub kind: EthernetProtocol,
    pub payload: &'a [u8],
}

pub fn ethernet(frame: &[u8]) -> Option<Ethernet<'_>> {
    let frame = EthernetFrame::new_checked(frame).ok()?;
    Some(Ethernet {
        source: frame.src_addr(),
        kind: frame.ethertype(),
        payload: frame.payload(),
    })
}

pub struct Packet<'a> {
    pub from: Ipv4Address,
    pub to: Ipv4Address,
    pub protocol: IpProtocol,
    pub payload: &'a [u8],
}

/// Fragments are not supported. Guests do not send them unless a program asks for it.
pub fn ipv4(payload: &[u8]) -> Option<Packet<'_>> {
    let packet = Ipv4Packet::new_checked(payload).ok()?;
    let is_whole = !packet.more_frags() && packet.frag_offset() == 0;
    (packet.version() == 4 && is_whole).then(|| Packet {
        from: packet.src_addr(),
        to: packet.dst_addr(),
        protocol: packet.next_header(),
        payload: packet.payload(),
    })
}

pub struct Datagram<'a> {
    pub from: u16,
    pub to: u16,
    pub payload: &'a [u8],
}

pub fn udp(payload: &[u8]) -> Option<Datagram<'_>> {
    let packet = UdpPacket::new_checked(payload).ok()?;
    Some(Datagram {
        from: packet.src_port(),
        to: packet.dst_port(),
        payload: packet.payload(),
    })
}

/// A whole frame for the guest with one datagram in it. Nothing if it does not fit in one.
pub fn datagram(
    mac: EthernetAddress,
    from: (Ipv4Address, u16),
    to: (Ipv4Address, u16),
    payload: &[u8],
) -> Option<Vec<u8>> {
    let checksums = ChecksumCapabilities::default();
    let udp = UdpRepr {
        src_port: from.1,
        dst_port: to.1,
    };
    let ip = Ipv4Repr {
        src_addr: from.0,
        dst_addr: to.0,
        next_header: IpProtocol::Udp,
        payload_len: udp.header_len() + payload.len(),
        hop_limit: 64,
    };
    let start = EthernetFrame::<&[u8]>::header_len();
    let len = start + ip.buffer_len() + ip.payload_len;
    if len > MAX_FRAME {
        return None;
    }
    let mut frame = vec![0; len];
    let mut ethernet = EthernetFrame::new_unchecked(&mut frame);
    ethernet.set_src_addr(GATEWAY_MAC);
    ethernet.set_dst_addr(mac);
    ethernet.set_ethertype(EthernetProtocol::Ipv4);
    let mut packet = Ipv4Packet::new_unchecked(ethernet.payload_mut());
    ip.emit(&mut packet, &checksums);
    let mut inner = UdpPacket::new_unchecked(packet.payload_mut());
    let (source, target) = (from.0.into(), to.0.into());
    let copy = |buffer: &mut [u8]| buffer.copy_from_slice(payload);
    udp.emit(
        &mut inner,
        &source,
        &target,
        payload.len(),
        copy,
        &checksums,
    );
    Some(frame)
}

/// As [`datagram`], from the internet to the guest.
pub fn answer(
    mac: EthernetAddress,
    from: (Ipv4Address, u16),
    port: u16,
    payload: &[u8],
) -> Option<Vec<u8>> {
    datagram(mac, from, (GUEST, port), payload)
}
