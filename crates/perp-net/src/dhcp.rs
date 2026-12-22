//! Tells the guest its address. There is only one, so there is nothing to keep track of.

use crate::{GATEWAY, GUEST, PREFIX, frame};
use smoltcp::wire::{
    DhcpMessageType, DhcpPacket, DhcpRepr, EthernetAddress, Ipv4Address, Ipv4Cidr,
};

pub const SERVER_PORT: u16 = 67;
const CLIENT_PORT: u16 = 68;
const LEASE_SECONDS: u32 = 24 * 60 * 60;

/// The frame that answers a request, if it needs one.
pub fn answer(request: &[u8]) -> Option<Vec<u8>> {
    let packet = DhcpPacket::new_checked(request).ok()?;
    let request = DhcpRepr::parse(&packet).ok()?;
    let is_for_us = request
        .server_identifier
        .is_none_or(|server| server == GATEWAY);
    let wanted = request.requested_ip.unwrap_or(request.client_ip);
    let kind = match request.message_type {
        DhcpMessageType::Discover => DhcpMessageType::Offer,
        DhcpMessageType::Request if !is_for_us => return None,
        DhcpMessageType::Request if wanted == GUEST => DhcpMessageType::Ack,
        // An address from another network, that the guest was on before.
        DhcpMessageType::Request => DhcpMessageType::Nak,
        DhcpMessageType::Inform => DhcpMessageType::Ack,
        _ => return None,
    };
    let is_refusal = kind == DhcpMessageType::Nak;
    let gets_address = matches!(kind, DhcpMessageType::Offer | DhcpMessageType::Ack)
        && request.message_type != DhcpMessageType::Inform;
    let reply = DhcpRepr {
        message_type: kind,
        client_ip: Ipv4Address::UNSPECIFIED,
        your_ip: if gets_address {
            GUEST
        } else {
            Ipv4Address::UNSPECIFIED
        },
        server_ip: GATEWAY,
        router: (!is_refusal).then_some(GATEWAY),
        subnet_mask: (!is_refusal).then(|| Ipv4Cidr::new(GATEWAY, PREFIX).netmask()),
        server_identifier: Some(GATEWAY),
        dns_servers: (!is_refusal).then(|| [GATEWAY].into_iter().collect()),
        lease_duration: gets_address.then_some(LEASE_SECONDS),
        requested_ip: None,
        client_identifier: None,
        parameter_request_list: None,
        max_size: None,
        renew_duration: None,
        rebind_duration: None,
        additional_options: &[],
        ..request
    };
    let mut payload = vec![0; reply.buffer_len()];
    reply
        .emit(&mut DhcpPacket::new_unchecked(&mut payload))
        .ok()?;
    let to = (Ipv4Address::BROADCAST, CLIENT_PORT);
    frame::datagram(
        EthernetAddress::BROADCAST,
        (GATEWAY, SERVER_PORT),
        to,
        &payload,
    )
}
