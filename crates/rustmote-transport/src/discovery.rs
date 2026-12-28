//! Local discovery: mDNS address lookup for LAN/USB-RNDIS peers plus explicit
//! direct-address hinting when multicast is blocked.

use std::net::{SocketAddr, UdpSocket};

use iroh::{Endpoint, EndpointAddr, EndpointId, RelayUrl};
use iroh_mdns_address_lookup::MdnsAddressLookup;

use crate::TransportError;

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

/// Local socket address used to reach `remote` (routes the direct path over
/// the interface that owns `remote`'s subnet, e.g. an RNDIS tether).
#[must_use]
pub fn local_addr_for_remote(remote: SocketAddr) -> Option<SocketAddr> {
    let bind: SocketAddr = match remote {
        SocketAddr::V4(_) => "0.0.0.0:0".parse().ok()?,
        SocketAddr::V6(_) => "[::]:0".parse().ok()?,
    };
    let socket = UdpSocket::bind(bind).ok()?;
    socket.connect(remote).ok()?;
    socket.local_addr().ok()
}
