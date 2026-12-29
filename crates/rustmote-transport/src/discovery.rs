//! Local discovery: mDNS address lookup for LAN/USB-RNDIS peers plus explicit
//! direct-address hinting when multicast is blocked.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};

use iroh::{Endpoint, EndpointAddr, EndpointId, RelayUrl};
use iroh_mdns_address_lookup::MdnsAddressLookup;

use crate::TransportError;

/// Gateway/peer addresses probed (UDP connect only, no packet sent) to learn the
/// local IPv4 address bound to each USB-tethering RNDIS subnet.
const RNDIS_PROBE_TARGETS: [Ipv4Addr; 5] = [
    Ipv4Addr::new(192, 168, 42, 129), // Android USB tethering (phone side)
    Ipv4Addr::new(192, 168, 42, 1),   // Android USB tethering (gateway)
    Ipv4Addr::new(192, 168, 44, 1),
    Ipv4Addr::new(192, 168, 137, 1),  // Windows ICS / RNDIS host
    Ipv4Addr::new(192, 168, 137, 2),
];

/// True when `ip` belongs to a well-known USB tethering / RNDIS subnet.
#[must_use]
pub fn is_usb_rndis_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 192 && o[1] == 168 && matches!(o[2], 42 | 44 | 137)
}

/// Sort direct addresses so USB RNDIS sockets are dialed before Wi-Fi/LAN,
/// preserving relative order otherwise.
pub fn prioritize_direct_addrs(addrs: &mut [SocketAddr]) {
    addrs.sort_by_key(|addr| match addr.ip() {
        IpAddr::V4(v4) if is_usb_rndis_ipv4(v4) => 0u8,
        _ => 1u8,
    });
}

/// Local IPv4 used to reach `probe`, if the OS has a route for it.
///
/// A connected UDP socket performs route selection only; no datagram is sent.
#[must_use]
pub fn detect_ipv4_via_route(probe: Ipv4Addr) -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect(SocketAddr::new(IpAddr::V4(probe), 80)).ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V4(v4) if !v4.is_unspecified() => Some(v4),
        _ => None,
    }
}

/// Detect the local IPv4 address on any USB tethering / RNDIS subnet.
#[must_use]
pub fn detect_usb_rndis_ipv4() -> Option<Ipv4Addr> {
    RNDIS_PROBE_TARGETS
        .into_iter()
        .find_map(detect_ipv4_via_route)
        .filter(|ip| is_usb_rndis_ipv4(*ip))
}

/// Build prioritized direct socket candidates for a bound endpoint port:
/// USB RNDIS addresses first, then the default-route LAN address.
#[must_use]
pub fn local_direct_candidates(port: u16, fallback_ip: Option<Ipv4Addr>) -> Vec<SocketAddr> {
    let mut out = Vec::with_capacity(2);
    if let Some(rndis) = detect_usb_rndis_ipv4() {
        out.push(SocketAddr::new(IpAddr::V4(rndis), port));
    }
    if let Some(fallback) = fallback_ip
        && !out.iter().any(|addr| addr.ip() == IpAddr::V4(fallback))
    {
        out.push(SocketAddr::new(IpAddr::V4(fallback), port));
    }
    prioritize_direct_addrs(&mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rndis_subnets_are_prioritized_and_classified() {
        assert!(is_usb_rndis_ipv4(Ipv4Addr::new(192, 168, 42, 10)));
        assert!(is_usb_rndis_ipv4(Ipv4Addr::new(192, 168, 44, 1)));
        assert!(is_usb_rndis_ipv4(Ipv4Addr::new(192, 168, 137, 1)));
        assert!(!is_usb_rndis_ipv4(Ipv4Addr::new(192, 168, 1, 50)));
        assert!(!is_usb_rndis_ipv4(Ipv4Addr::new(10, 0, 0, 5)));

        let mut addrs = vec![
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50)), 5555),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 42, 10)), 5555),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 44, 10)), 5555),
        ];
        prioritize_direct_addrs(&mut addrs);
        assert_eq!(addrs[0].ip(), IpAddr::V4(Ipv4Addr::new(192, 168, 42, 10)));
        assert_eq!(addrs[1].ip(), IpAddr::V4(Ipv4Addr::new(192, 168, 44, 10)));
        assert_eq!(addrs[2].ip(), IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50)));

        let candidates = local_direct_candidates(4242, Some(Ipv4Addr::new(192, 168, 1, 50)));
        assert!(candidates.len() <= 2);
        assert!(candidates.iter().all(|addr| addr.port() == 4242));
    }
}

/// Attach mDNS address lookup to a bound endpoint and return the lookup handle.
pub fn attach_mdns(endpoint: &Endpoint) -> Result<MdnsAddressLookup, TransportError> {
    let mdns = MdnsAddressLookup::builder()
        .build(endpoint.id())
        .map_err(TransportError::from_display)?;
    endpoint
        .address_lookup()
        .map_err(TransportError::from_display)?
        .add(mdns.clone());
    Ok(mdns)
}

/// Build an [`EndpointAddr`] from optional relay and direct-address hints.
///
/// Used when mDNS multicast is blocked (e.g. Windows Firewall on USB RNDIS
/// adapters) so the caller can dial a known direct socket address.
#[must_use]
pub fn endpoint_addr_with_hints(
    peer: EndpointId,
    relay_url: Option<RelayUrl>,
    direct: &[SocketAddr],
) -> EndpointAddr {
    let mut addr = EndpointAddr::new(peer);
    if let Some(relay_url) = relay_url {
        addr = addr.with_relay_url(relay_url);
    }
    for socket in direct {
        addr = addr.with_ip_addr(*socket);
    }
    addr
}
